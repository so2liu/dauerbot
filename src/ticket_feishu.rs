//! Ticket cards are rendered and authorized by the host.
use crate::{
    App,
    bot::Binding,
    db,
    manager::{self, Purpose},
    tickets::{self, Ticket},
    work,
};
use anyhow::{Context, Result, ensure};
use open_lark::ws_client::{CardActionTrigger, CardActionTriggerResponse, CardToast};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

const STOP_ACTION: &str = "dauerbot_ticket_stop";

fn truncate(text: &str, bytes: usize) -> &str {
    let end = text.floor_char_boundary(bytes.min(text.len()));
    &text[..end]
}

pub(crate) fn card_text(text: &str) -> &str {
    // JSON escaping can use six bytes for a single input byte.
    truncate(text, 3_000)
}

fn card(
    c: &Connection,
    ticket: &Ticket,
    purpose: Purpose,
    text: &str,
    report: Option<&Value>,
) -> Result<Value> {
    let (title, color) = match (purpose, ticket.stage.as_str()) {
        (Purpose::Ack, _) => ("Accepted", "blue"),
        (Purpose::Attention, _) => ("Needs Decision", "orange"),
        (Purpose::Result, "ready") => ("Ready", "green"),
        (Purpose::Result, "blocked") => ("Blocked", "orange"),
        (Purpose::Result, "failed") => ("Failed", "red"),
        (Purpose::Result, "stopped") => ("Stopped", "grey"),
        _ => anyhow::bail!("No Feishu card for this ticket purpose and stage"),
    };
    let cli = tickets::agent(c, &ticket.id)?;
    let model: Option<String> = c.query_row(
        "SELECT json_extract(execution,'$.running_model') FROM manager_workers WHERE generation=?",
        [ticket.worker_generation.as_deref()], |r| r.get(0),
    ).optional()?.flatten();
    let mut footer = format!(
        "{} · {} · {cli}",
        truncate(&ticket.id, 8),
        ticket.stage.replace('_', " ")
    );
    if let Some(model) = model {
        footer.push_str(&format!(" · {}", truncate(&model, 120)));
    }
    if let Some(report) = report {
        for (key, label) in [("changes", "Changes"), ("evidence", "Evidence")] {
            if let Some(value) = report[key].as_str() {
                footer.push_str(&format!("\n{label}: {}", truncate(value, 500)));
            }
        }
    }
    if matches!(purpose, Purpose::Attention) {
        footer.push_str(
            "\nReply directly in this topic to answer; your reply goes straight to the worker.",
        );
    }
    let mut elements = vec![
        json!({"tag":"markdown","content":text}),
        json!({"tag":"div","text":{"tag":"plain_text","content":footer}}),
    ];
    if matches!(purpose, Purpose::Ack | Purpose::Attention) {
        elements.push(json!({
            "tag":"button","text":{"tag":"plain_text","content":"Stop Ticket"},"type":"default",
            "behaviors":[{"type":"callback","value":{"action":STOP_ACTION,"ticket_id":ticket.id}}],
        }));
    }
    let mut card = json!({
        "schema":"2.0","config":{"enable_forward":false},
        "header":{"title":{"tag":"plain_text","content":format!("{title} · {}",ticket.title)},"template":color},
        "body":{"elements":elements},
    });
    if crate::feishu::ensure_card(&card).is_err() {
        card["body"]["elements"][0]["content"] = json!(card_text(text));
    }
    crate::feishu::ensure_card(&card)?;
    Ok(card)
}

pub(crate) fn ticket_file(p: &db::Project, path: &Path) -> Result<PathBuf> {
    let path = crate::feishu::manager_file(p, path)?;
    ensure!(
        path.starts_with(Path::new(&p.path).canonicalize()?),
        "Report files must resolve inside the project workspace"
    );
    ensure!(
        (1..=crate::feishu::MAX_FILE).contains(&path.metadata()?.len()),
        "File size must be greater than 0 and at most 100 MB"
    );
    Ok(path)
}

pub(crate) enum Delivery<'a> {
    Accepted,
    FollowUp(&'a work::Event),
    Question,
    Result {
        report: &'a Value,
        files: &'a [PathBuf],
    },
    Stopped(Option<&'a str>),
    StopUncertain(&'a str),
}

/// Queue the card and its attachments in the transaction that records the ticket change.
pub(crate) fn enqueue(
    c: &Connection,
    project: &str,
    ticket: &Ticket,
    key: &str,
    text: &str,
    delivery: Delivery<'_>,
) -> Result<bool> {
    if !ticket.channel.starts_with("feishu:") {
        return Ok(false);
    }
    let origin = work::event(c, project, &ticket.origin_event_id)?;
    let anchor_event = match delivery {
        Delivery::FollowUp(event) => event,
        _ => &origin,
    };
    let (anchor, app, chat) = match anchor_event.source.as_str() {
        "feishu" => {
            let attachment = &anchor_event.payload["attachment"];
            (
                Some(anchor_event.source_id.as_str()),
                attachment["bot_app_id"].as_str(),
                attachment["source"]["chat_id"].as_str(),
            )
        }
        "autonomy" => {
            let payload = &anchor_event.payload;
            (
                payload["anchor"].as_str(),
                payload["app_id"].as_str(),
                payload["to"].as_str(),
            )
        }
        _ => return Ok(false),
    };
    let (Some(anchor), Some(app), Some(chat)) = (anchor, app, chat) else {
        return Ok(false);
    };
    if ticket.channel != format!("feishu:{app}:{chat}")
        || crate::feishu::recipient_type(chat).ok() != Some("chat_id")
    {
        return Ok(false);
    }
    if let Err(error) = db::validate_out_anchor(c, project, app, chat, anchor) {
        return if error.is::<rusqlite::Error>() {
            Err(error)
        } else {
            Ok(false)
        };
    }
    let key = format!("ticket:{}:{key}", ticket.id);
    if c.query_row(
        "SELECT EXISTS(SELECT 1 FROM messages WHERE project_id=? AND direction='out' AND source_id=?)",
        params![project,key], |row| row.get::<_, bool>(0),
    )? {
        return Ok(true);
    }
    let purpose = match delivery {
        Delivery::Accepted | Delivery::FollowUp(_) => Purpose::Ack,
        Delivery::Question => Purpose::Attention,
        Delivery::Result { .. } | Delivery::Stopped(_) | Delivery::StopUncertain(_) => {
            Purpose::Result
        }
    };
    let (report, files) = match delivery {
        Delivery::Result { report, files } => (Some(report), files),
        _ => (None, &[][..]),
    };
    let base = json!({
        "to":chat,"reply_to_message_id":anchor,"ticket_id":ticket.id,"purpose":purpose,
        "ticket_delivery":true,"ticket_origin":anchor_event.id,
        "ticket_stopped":matches!(delivery, Delivery::Stopped(_) | Delivery::StopUncertain(_)),
    });
    let mut attachment = base.clone();
    match delivery {
        Delivery::FollowUp(_) => {}
        Delivery::StopUncertain(generation) => {
            attachment["ticket_stop_uncertain_generation"] = json!(generation);
        }
        _ => {
            attachment["interactive_card"] = card(c, ticket, purpose, text, report)?;
            if let Delivery::Stopped(Some(generation)) = delivery {
                attachment["ticket_stop_generation"] = json!(generation);
            }
        }
    }
    let card_id = db::enqueue_out_request(c, project, app, &key, text, attachment)?;
    for (index, path) in files.iter().enumerate() {
        let mut attachment = base.clone();
        attachment["path"] = json!(path);
        attachment["ticket_card_id"] = json!(card_id);
        db::enqueue_out_request(
            c,
            project,
            app,
            &format!("{key}:file:{index}"),
            "",
            attachment,
        )?;
    }
    Ok(true)
}

pub(crate) fn admit(c: &Connection, project: &str, attachment: &Value) -> Result<bool> {
    let ticket = tickets::by_project(
        c,
        project,
        attachment["ticket_id"].as_str().unwrap_or_default(),
    )?;
    ensure!(
        (ticket.state == "stopped") == (attachment["ticket_stopped"] == true),
        "Ticket delivery was superseded by stop"
    );
    if ticket.state == "stopped" {
        let stopping = |generation: &str| {
            c.query_row(
            "SELECT EXISTS(SELECT 1 FROM manager_workers WHERE project_id=? AND generation=? AND state='stopping')",
            params![project,generation], |row| row.get::<_, bool>(0),
        )
        };
        if let Some(generation) = attachment["ticket_stop_generation"].as_str()
            && stopping(generation)?
        {
            return Ok(false);
        }
        if let Some(generation) = attachment["ticket_stop_uncertain_generation"].as_str() {
            ensure!(
                stopping(generation)?,
                "The stop receipt was superseded by verified termination"
            );
        }
    } else if db::project_by_key(c, project)?.paused || work::has_project_takeover(c, project)? {
        return Ok(false);
    }
    if let Some(card) = attachment["ticket_card_id"].as_str() {
        let state: String = c.query_row(
            "SELECT status FROM messages WHERE project_id=? AND id=?",
            params![project, card],
            |row| row.get(0),
        )?;
        if matches!(state.as_str(), "pending" | "sending" | "uncertain") {
            return Ok(false);
        }
        ensure!(state == "sent", "The ticket result card was not delivered");
    }
    Ok(true)
}

fn authorize(c: &Connection, binding: &Binding, event: &CardActionTrigger) -> Result<Ticket> {
    let action = event
        .event
        .action
        .as_ref()
        .context("Missing ticket control")?;
    ensure!(
        event.header.event_type == "card.action.trigger"
            && event.header.app_id == binding.app_id
            && !event.header.event_id.is_empty()
            && event.event.host == "im_message"
            && action.tag == "button",
        "Invalid ticket callback context",
    );
    let operator = event
        .event
        .operator
        .as_ref()
        .context("Missing ticket operator")?;
    let context = event
        .event
        .context
        .as_ref()
        .context("Missing original card context")?;
    ensure!(
        !operator.open_id.is_empty()
            && !context.open_chat_id.is_empty()
            && !context.open_message_id.is_empty(),
        "Incomplete ticket callback context"
    );
    let ticket_id = action
        .value
        .as_ref()
        .and_then(|v| v["ticket_id"].as_str())
        .context("Missing ticket ID")?;
    let channel = format!("feishu:{}:{}", binding.app_id, context.open_chat_id);
    let ticket = tickets::get(c, &binding.project_id, &channel, ticket_id)?;
    let allowed: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM messages card JOIN project_bots b ON b.project_id=card.project_id
         JOIN work_events e ON e.id=?5 AND e.project_id=b.project_id
         LEFT JOIN messages origin ON origin.id=e.message_id AND origin.direction='in'
         LEFT JOIN proposals approved ON approved.execution_event_id=e.id AND approved.project_id=e.project_id
            AND approved.status='approved'
         LEFT JOIN autonomy_settings settings ON settings.project_id=e.project_id
            AND settings.app_id=?2 AND settings.chat_id=?3
         WHERE b.project_id=?1 AND b.app_id=?2 AND card.direction='out' AND card.status='sent'
           AND json_extract(card.attachment,'$.bot_app_id')=?2
           AND json_extract(card.attachment,'$.sent_chat_id')=?3
           AND json_extract(card.attachment,'$.sent_message_id')=?4
           AND json_extract(card.attachment,'$.ticket_id')=?6
           AND json_extract(card.attachment,'$.purpose') IN ('ack','attention')
           AND json_extract(card.attachment,'$.interactive_card.body.elements[2].behaviors[0].value.action')=?8
           AND json_extract(card.attachment,'$.interactive_card.body.elements[2].behaviors[0].value.ticket_id')=?6
           AND ((e.source='feishu' AND json_extract(origin.attachment,'$.bot_app_id')=?2
                 AND json_extract(origin.attachment,'$.source.chat_id')=?3
                 AND json_extract(origin.attachment,'$.source.sender.open_id')=?7)
              OR (e.source='autonomy' AND json_extract(e.payload,'$.app_id')=?2
                 AND json_extract(e.payload,'$.to')=?3
                 AND (approved.decided_by=?7 OR
                      (approved.decided_by='local-admin' AND settings.owner_open_id=?7)))))",
        params![binding.project_id,binding.app_id,context.open_chat_id,context.open_message_id,
            ticket.origin_event_id,ticket_id,operator.open_id,STOP_ACTION], |r| r.get(0),
    )?;
    ensure!(
        allowed,
        "Only the ticket requester can stop it from its original card"
    );
    Ok(ticket)
}

async fn stop(app: &App, binding: &Binding, event: &CardActionTrigger) -> Result<Value> {
    let lock = app.project_lock(&binding.project_id).await;
    let _guard = lock.lock().await;
    let ticket = app.db.sync(|c| authorize(c, binding, event))?;
    let project = app.db.project(&binding.project_id).await?;
    manager::stop_ticket(app, &project, &ticket, None).await
}

pub(crate) fn callback(
    app: &Arc<App>,
    binding: &Binding,
    event: &CardActionTrigger,
) -> Option<CardActionTriggerResponse> {
    let value = event.event.action.as_ref()?.value.as_ref()?;
    if value["action"] != STOP_ACTION {
        return None;
    }
    let (kind, content) = if app.db.sync(|c| authorize(c, binding, event)).is_err() {
        (
            "error",
            "Only the ticket requester can stop it from its original card.",
        )
    } else if let Some(permit) = app.service.gate.enter() {
        let (app, binding, event) = (app.clone(), binding.clone(), event.clone());
        // The Feishu SDK invokes this callback synchronously. Closing the
        // process is admitted asynchronously under the same lock as dispatch.
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = stop(&app, &binding, &event).await {
                let reason = crate::worker_task::diagnostic(&error);
                tracing::warn!(project=%binding.project_id, "Ticket stop could not be applied: {reason}");
            }
        });
        ("info", "Ticket stop requested.")
    } else {
        ("error", "Dauerbot is updating. Try again shortly.")
    };
    Some(CardActionTriggerResponse {
        toast: Some(CardToast {
            r#type: kind.into(),
            title: None,
            content: Some(content.into()),
        }),
        card: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, db, work};

    #[tokio::test]
    async fn cards_are_bounded_and_only_the_requester_can_stop_from_the_sent_card() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let app = App::new(dir.path().join("store"), Config::default())?;
        let p = app
            .db
            .create(db::ProjectInput {
                name: "Ticket card fixture".into(),
                path: dir.path().to_string_lossy().into(),
                agent: "auto".into(),
                chat_id: String::new(),
                native_session: String::new(),
                extra_args: vec![],
            })
            .await?;
        let channel = "feishu:cli_ticket:oc_card";
        app.db
            .sync(|c| crate::bot::save(c, &p.id, "cli_ticket", "fixture-card-secret", false))?;
        let origin = app.db.ingest_bot(&p.id, "cli_ticket", "oc_card", "om_origin", "Plan it", &json!({
            "source":{"chat_id":"oc_card","chat_type":"p2p","sender":{"open_id":"ou_requester"}}
        }))?.unwrap();
        let (ticket, binding) = app.db.sync(|c| {
            work::sync_inbound(c)?;
            let mut ticket = tickets::create(c, &p, channel, "Ship the change", &origin)?;
            let now = db::now();
            c.execute(
                "INSERT INTO work_events(id,project_id,task_id,source,source_id,payload,status,created_at,updated_at)
                 VALUES('queued',?,?,'manager_worker','effect',?,'worker_waiting',?,?)",
                params![p.id,origin,json!({"ticket_id":ticket.id,"expected_agent":"custom","origin_event_id":origin}).to_string(),now,now],
            )?;
            c.execute(
                "INSERT INTO work_runs(id,project_id,task_id,event_id,generation,status,started_at,updated_at,ticket_id)
                 VALUES('attempt',?,?,'queued','old-worker','failed',?,?,?)",
                params![p.id,origin,now,now,ticket.id],
            )?;
            for (purpose, stage, color, label, button) in [
                (Purpose::Ack,"queued","blue","Accepted",true),
                (Purpose::Attention,"waiting_human","orange","Needs Decision",true),
                (Purpose::Result,"ready","green","Ready",false),
                (Purpose::Result,"blocked","orange","Blocked",false),
                (Purpose::Result,"failed","red","Failed",false),
                (Purpose::Result,"stopped","grey","Stopped",false),
            ] {
                ticket.stage = stage.into();
                let rendered = card(c, &ticket, purpose, &"问\u{1}".repeat(9_000), None)?;
                crate::feishu::ensure_card(&rendered)?;
                assert_eq!(rendered["header"]["template"], color);
                assert_eq!(rendered["header"]["title"]["content"], format!("{label} · Ship the change"));
                let elements = rendered["body"]["elements"].as_array().unwrap();
                assert_eq!(elements.iter().any(|e| e["tag"] == "button"), button);
                if button {
                    assert_eq!(elements[2]["behaviors"][0]["value"]["ticket_id"], ticket.id);
                }
            }
            let binding = crate::bot::get(c, &p.id)?.unwrap();
            let sent = card(c, &ticket, Purpose::Ack, "Accepted", None)?;
            c.execute(
                "INSERT INTO messages(id,project_id,direction,source_id,content,status,attachment,created_at,updated_at)
                 VALUES('card',?,'out','effect','Accepted','sent',?,?,?)",
                params![p.id,json!({"ticket_id":ticket.id,"purpose":"ack","sent_message_id":"om_sent_card",
                    "sent_chat_id":"oc_card","bot_app_id":"cli_ticket","interactive_card":sent}).to_string(),now,now],
            )?;
            Ok((ticket,binding))
        })?;
        let event = |app: &str, actor: &str, card: &str| {
            serde_json::from_value::<CardActionTrigger>(json!({
            "schema":"2.0","header":{"app_id":app,"event_id":"fixture-stop","event_type":"card.action.trigger"},
            "event":{"operator":{"open_id":actor},"host":"im_message",
                "context":{"open_chat_id":"oc_card","open_message_id":card},
                "action":{"tag":"button","value":{"action":STOP_ACTION,"ticket_id":ticket.id}}}
        })).unwrap()
        };
        for forged in [
            event("cli_other", "ou_requester", "om_sent_card"),
            event("cli_ticket", "ou_other", "om_sent_card"),
            event("cli_ticket", "ou_requester", "om_forged_card"),
        ] {
            assert_eq!(
                callback(&app, &binding, &forged)
                    .unwrap()
                    .toast
                    .unwrap()
                    .r#type,
                "error"
            );
        }
        let valid = event("cli_ticket", "ou_requester", "om_sent_card");
        assert_eq!(
            callback(&app, &binding, &valid)
                .unwrap()
                .toast
                .unwrap()
                .r#type,
            "info"
        );
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let current = app
                    .db
                    .sync(|c| tickets::get(c, &p.id, channel, &ticket.id))
                    .unwrap();
                if current.state == "stopped" {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await?;
        // A duplicate callback still resolves to the same persisted stop receipt.
        stop(&app, &binding, &valid).await?;
        let outbound = app.db.pending("out").await?;
        assert_eq!(outbound.len(), 1);
        assert_eq!(outbound[0].attachment["reply_to_message_id"], "om_origin");
        assert_eq!(
            outbound[0].attachment["interactive_card"]["header"]["template"],
            "grey"
        );
        let later = app.db.ingest_bot(&p.id, "cli_ticket", "oc_card", "om_later", "New request", &json!({
            "source":{"chat_id":"oc_card","chat_type":"p2p","root_id":"om_origin","sender":{"open_id":"ou_requester"}}
        }))?.unwrap();
        app.db.sync(|c| {
            let stopped = tickets::get(c, &p.id, channel, &ticket.id)?;
            assert_eq!(stopped.stage, "stopped");
            assert!(stopped.question.is_none());
            assert_eq!(work::event(c, &p.id, "queued")?.status, "cancelled");
            assert_eq!(work::run(c, &p.id, "attempt")?.status, "cancelled");
            assert!(work::resolve_event(c, &p.id, "queued", true, db::now()).is_err());
            assert!(tickets::queued(c, &ticket.id).is_err());
            work::sync_inbound(c)?;
            let kind: String = c.query_row(
                "SELECT kind FROM manager_inputs WHERE origin_event_id=?",
                [&later],
                |r| r.get(0),
            )?;
            assert_eq!(kind, "user");
            Ok(())
        })?;
        Ok(())
    }
}
