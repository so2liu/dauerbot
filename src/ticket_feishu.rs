//! Ticket cards are rendered and authorized by the host.
use crate::{
    App,
    bot::Binding,
    manager::{self, Purpose},
    tickets::{self, Ticket},
};
use anyhow::{Context, Result, ensure};
use open_lark::ws_client::{CardActionTrigger, CardActionTriggerResponse, CardToast};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::sync::Arc;

const STOP_ACTION: &str = "dauerbot_ticket_stop";

fn truncate(text: &str, bytes: usize) -> &str {
    let end = text.floor_char_boundary(bytes.min(text.len()));
    &text[..end]
}

pub(crate) fn card_text(text: &str) -> &str {
    // JSON escaping can use six bytes for a single input byte.
    truncate(text, 3_000)
}

pub(crate) fn card(c: &Connection, ticket: &Ticket, purpose: Purpose, text: &str) -> Result<Value> {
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
    if matches!(purpose, Purpose::Result) {
        let report: Option<String> = c.query_row(
            "SELECT json_extract(e.payload,'$.worker_result') FROM work_runs r JOIN work_events e ON e.id=r.event_id
             WHERE r.ticket_id=? AND r.status!='cancelled' AND json_extract(e.payload,'$.worker_result.run_id')=r.id
             ORDER BY r.rowid DESC LIMIT 1",
            [&ticket.id], |r| r.get(0),
        ).optional()?;
        if let Some(report) = report {
            let report: Value = serde_json::from_str(&report)?;
            for (key, label) in [("changes", "Changes"), ("evidence", "Evidence")] {
                if let Some(value) = report[key].as_str() {
                    footer.push_str(&format!("\n{label}: {}", truncate(value, 500)));
                }
            }
        }
    }
    if matches!(purpose, Purpose::Attention) {
        footer.push_str(
            "\nReply directly in this topic to answer; your reply goes straight to the worker.",
        );
    }
    let mut elements = vec![
        json!({"tag":"markdown","content":card_text(text)}),
        json!({"tag":"div","text":{"tag":"plain_text","content":footer}}),
    ];
    if matches!(purpose, Purpose::Ack | Purpose::Attention) {
        elements.push(json!({
            "tag":"button","text":{"tag":"plain_text","content":"Stop Ticket"},"type":"default",
            "behaviors":[{"type":"callback","value":{"action":STOP_ACTION,"ticket_id":ticket.id}}],
        }));
    }
    let card = json!({
        "schema":"2.0","config":{"enable_forward":false},
        "header":{"title":{"tag":"plain_text","content":format!("{title} · {}",ticket.title)},"template":color},
        "body":{"elements":elements},
    });
    crate::feishu::ensure_card(&card)?;
    Ok(card)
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
         JOIN messages origin ON origin.id=e.message_id AND origin.direction='in'
         WHERE b.project_id=?1 AND b.app_id=?2 AND card.direction='out' AND card.status='sent'
           AND json_extract(card.attachment,'$.bot_app_id')=?2
           AND json_extract(card.attachment,'$.sent_chat_id')=?3
           AND json_extract(card.attachment,'$.sent_message_id')=?4
           AND json_extract(card.attachment,'$.ticket_id')=?6
           AND json_extract(card.attachment,'$.purpose') IN ('ack','attention')
           AND json_extract(card.attachment,'$.interactive_card.body.elements[2].behaviors[0].value.action')=?8
           AND json_extract(card.attachment,'$.interactive_card.body.elements[2].behaviors[0].value.ticket_id')=?6
           AND json_extract(origin.attachment,'$.bot_app_id')=?2
           AND json_extract(origin.attachment,'$.source.chat_id')=?3
           AND json_extract(origin.attachment,'$.source.sender.open_id')=?7)",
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
                let rendered = card(c, &ticket, purpose, &"问\u{1}".repeat(9_000))?;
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
            let sent = card(c, &ticket, Purpose::Ack, "Accepted")?;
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
