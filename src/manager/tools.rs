use super::*;
use rig_core::completion::ToolDefinition;

#[derive(Clone)]
pub(super) struct ToolCall {
    pub occurrence: String,
    pub name: String,
    pub arguments: Value,
}

pub(super) const NAMES: [&str; 12] = [
    "read_file",
    "write_file",
    "delegate",
    "stop_ticket",
    "worker_status",
    "steer_worker",
    "send_md",
    "send_file",
    "close_agent",
    "cli_send_keys",
    "cli_view",
    "schedule_run",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendText {
    to: String,
    text: String,
    reply_to_message_id: Option<String>,
    intent: Option<ReplyIntent>,
    purpose: Option<Purpose>,
    ticket_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendFile {
    to: String,
    path: String,
    reply_to_message_id: Option<String>,
    intent: Option<ReplyIntent>,
    purpose: Option<Purpose>,
    ticket_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReplyIntent {
    Progress,
    Result,
}

#[derive(Clone, Copy, Default, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Purpose {
    Ack,
    Result,
    Attention,
    Answer,
    #[default]
    Notice,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DelegateArgs {
    title: String,
    note: Option<String>,
    ack: Option<String>,
    target_cli: Option<String>,
    source_event_id: Option<String>,
    ticket_id: Option<String>,
}

impl DelegateArgs {
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.title.trim().is_empty() && self.title.chars().count() <= 120,
            "title must contain 1 to 120 characters"
        );
        for (field, text) in [("note", &self.note), ("ack", &self.ack)] {
            if let Some(text) = text {
                ensure!(
                    text.chars().count() <= 120 && text.split_whitespace().count() <= 30,
                    "{field} must contain at most 120 Unicode characters and 30 words"
                );
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StopArgs {
    ticket_id: String,
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SteerArgs {
    instructions: String,
    generation: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleArgs {
    name: String,
    prompt: String,
    kind: String,
    at: Option<Value>,
    interval_seconds: Option<i64>,
    cron: Option<String>,
    timezone: Option<String>,
    to: Option<String>,
    purpose: String,
}

pub(super) async fn execute(
    app: &Arc<App>,
    ctx: &Context,
    call: ToolCall,
    effect_id: &str,
    channel: &str,
) -> Result<Value> {
    let Some(_permit) = app.service.gate.enter() else {
        bail!("Service ownership changed")
    };
    let effect = effect_id.to_owned();
    let result = perform(app, ctx, call, &effect, channel).await;
    // Result persistence belongs to the admitted effect even if steering arrived
    // meanwhile. Only the actor checkpoint has the stricter current-revision CAS.
    let value = match result {
        Ok(value) => value,
        Err(error) => json!({"error":error.to_string()}),
    };
    let id = effect.clone();
    let run = ctx.run.clone();
    let saved = value.clone();
    app.db
        .call(move |c| {
            let status = if saved["status"] == "uncertain" {
                "uncertain"
            } else {
                "complete"
            };
            let tx = c.unchecked_transaction()?;
            tx.execute(
                "UPDATE manager_effects SET status=?,result=? WHERE id=? AND status='submitting'",
                params![status, saved.to_string(), id],
            )?;
            wake_detached(&tx, &id)?;
            settle_detached_run(&tx, &run)?;
            tx.commit()?;
            Ok(())
        })
        .await?;
    app.notify.notify_one();
    Ok(value)
}

async fn perform(
    app: &Arc<App>,
    ctx: &Context,
    call: ToolCall,
    effect: &str,
    channel: &str,
) -> Result<Value> {
    let lock = app.project_lock(&ctx.project).await;
    let guard = lock.clone().lock_owned().await;
    let context = ctx.clone();
    let tool_name = call.name.clone();
    let approved_proposal = app
        .db
        .call(move |c| {
            valid(c, &context)?;
            if tool_name != "delegate" {
                check_follow_up_tool(c, &context.run, &tool_name)?;
            }
            proposal_run(c, &context.run)
        })
        .await?;
    let p = app.db.project(&ctx.project).await?;
    match call.name.as_str() {
        "read_file" => {
            let a: FileArgs = serde_json::from_value(call.arguments)?;
            drop(guard);
            tokio::task::spawn_blocking(move || read_file(Path::new(&p.path), a)).await?
        }
        "write_file" => {
            let a: WriteArgs = serde_json::from_value(call.arguments)?;
            let db = app.db.clone();
            let context = ctx.clone();
            tokio::task::spawn_blocking(move || {
                let _guard = guard;
                write_file_checked(Path::new(&p.path), a, |mutate| {
                    db.sync(|c| {
                        valid(c, &context)?;
                        mutate()
                    })
                })
            })
            .await?
        }
        "delegate" => {
            let args: DelegateArgs = serde_json::from_value(call.arguments)?;
            args.validate()?;
            let context = ctx.clone();
            let channel = channel.to_owned();
            let request = effect.to_owned();
            let scope = channel.clone();
            let requested = args.source_event_id.clone();
            let attach = args.ticket_id.clone();
            let (origin, existing_agent) = app
                .db
                .call(move |c| {
                    let p = valid(c, &context)?;
                    let origin = delegation_source(
                        c,
                        &context,
                        &scope,
                        requested.as_deref(),
                        approved_proposal,
                    )?;
                    let agent = if let Some(id) = attach {
                        let ticket = tickets::get(c, &p.id, &scope, &id)?;
                        ensure!(ticket.state != "stopped", "Ticket {id} is stopped");
                        Some(tickets::agent(c, &id)?)
                    } else {
                        None
                    };
                    Ok((origin, agent))
                })
                .await?;
            ensure!(
                !approved_proposal || args.target_cli.is_none() && args.ticket_id.is_none(),
                "Approved proposal must use its own request and current CLI"
            );
            drop(guard);
            let agent = if let Some(agent) = existing_agent {
                ensure!(
                    args.target_cli
                        .as_deref()
                        .is_none_or(|target| target == agent),
                    "Attached work must use this ticket's CLI"
                );
                agent
            } else {
                match crate::manager_workers::select(
                    app,
                    &p,
                    args.target_cli.as_deref().unwrap_or(""),
                )
                .await?
                {
                    crate::manager_workers::Selection::Target(agent) => agent,
                    crate::manager_workers::Selection::Unavailable(mut result) => {
                        if result["catalog"].is_null() {
                            result["catalog"] = crate::manager_workers::catalog(&p).await;
                        }
                        return Ok(result);
                    }
                }
            };
            let _guard = lock.lock().await;
            let result =
                accept_delegation(app, ctx, args, &channel, &request, origin, agent).await?;
            app.notify.notify_one();
            Ok(result)
        }
        "steer_worker" => {
            let args: SteerArgs = serde_json::from_value(call.arguments)?;
            ensure!(
                !args.instructions.trim().is_empty(),
                "Worker instructions are empty"
            );
            let generation = args.generation.unwrap_or_else(|| p.generation.clone());
            let legacy = generation == p.generation && p.agent != "auto";
            let context = ctx.clone();
            let target = generation.clone();
            let request = effect.to_owned();
            let instructions = args.instructions.clone();
            let task_run = app
                .db
                .call(move |c| {
                    let p = valid(c, &context)?;
                    ensure!(!approved_proposal, "Approved proposal must use delegate");
                    if legacy {
                        ensure!(
                            generation == p.generation && p.terminal.is_some() && p.ready,
                            "Worker is not ready; delegate to wake it"
                        );
                        ensure!(
                            !crate::cli_switch::latest(c, &p.id)?
                                .as_ref()
                                .is_some_and(crate::cli_switch::blocks_worker),
                            "Worker steering is held by a CLI transition"
                        );
                        let origin: Option<String> = c.query_row(
                            "SELECT origin_event_id FROM manager_runs WHERE id=?",
                            [&context.run],
                            |r| r.get(0),
                        )?;
                        let id = intent(c, &p, &request, &instructions, origin.as_deref(), true)?;
                        return Ok(Err(id));
                    }
                    crate::manager_workers::authorize(c, &p, &generation, true)?;
                    let active = work::active_execution_run(c, &p.id, &generation)?
                        .filter(|run| matches!(run.status.as_str(), "submitted" | "running"))
                        .context("No active task is running on the selected worker")?;
                    ensure!(
                        active.ticket_id.is_none(),
                        "Use the ticket's topic to follow up"
                    );
                    Ok(Ok(active.id))
                })
                .await?;
            match task_run {
                Err(id) => Ok(json!({"event_id":id,"status":"queued","work_queued":true})),
                Ok(task_run) => {
                    drop(guard);
                    crate::manager_terminal::send(
                        app,
                        ctx,
                        crate::manager_terminal::SendArgs {
                            generation: target,
                            task_run: Some(task_run),
                            segments: vec![
                                crate::herdr::terminal_control::Segment::Text {
                                    text: args.instructions,
                                },
                                crate::herdr::terminal_control::Segment::Key {
                                    key: "enter".into(),
                                },
                            ],
                        },
                        effect,
                    )
                    .await
                }
            }
        }
        "stop_ticket" => {
            let args: StopArgs = serde_json::from_value(call.arguments)?;
            let context = ctx.clone();
            let scope = channel.to_owned();
            let id = args.ticket_id;
            let ticket = app
                .db
                .call(move |c| {
                    let p = valid(c, &context)?;
                    tickets::get(c, &p.id, &scope, &id)
                })
                .await?;
            let _guard = guard;
            super::stop_ticket(app, &p, &ticket, args.reason.as_deref()).await
        }
        "worker_status" => {
            drop(guard);
            ensure!(
                call.arguments
                    .as_object()
                    .is_some_and(|arguments| arguments.is_empty()),
                "worker_status takes no arguments"
            );
            let obsolete = crate::manager_close::inspect(app, &p).await?;
            let authority = ctx.clone();
            let mut snapshot = app
                .db
                .call(move |c| {
                    let current = valid(c, &authority)?;
                    worker_snapshot(c, &current.id, &current.generation)
                })
                .await?;
            let project = p.id.clone();
            let scope = channel.to_owned();
            snapshot["tickets"] = app
                .db
                .call(move |c| Ok(json!(tickets::list(c, &project, &scope)?)))
                .await?;
            crate::manager_workers::model_warnings(app, &p, &mut snapshot["workers"]).await;
            snapshot["agent"] = json!(p.agent);
            snapshot["generation"] = json!(p.generation);
            snapshot["native_session"] = json!(p.native_session);
            snapshot["ready"] = json!(p.ready);
            snapshot["paused"] = json!(p.paused);
            snapshot["mcp_registered"] = json!(p.execution["mcp_registered"] == true);
            snapshot["available_clis"] = crate::manager_workers::catalog(&p).await;
            snapshot["obsolete_executions"] = json!(obsolete);
            Ok(snapshot)
        }
        "cli_send_keys" => {
            drop(guard);
            let args: crate::manager_terminal::SendArgs = serde_json::from_value(call.arguments)?;
            crate::manager_terminal::send(app, ctx, args, effect).await
        }
        "cli_view" => {
            drop(guard);
            let args: crate::manager_terminal::ViewArgs = serde_json::from_value(call.arguments)?;
            crate::manager_terminal::view(app, ctx, args).await
        }
        "close_agent" => {
            let args: crate::manager_close::CloseArgs = serde_json::from_value(call.arguments)?;
            crate::manager_close::close(app, &p, ctx, effect, args).await
        }
        "schedule_run" => {
            let args: ScheduleArgs = serde_json::from_value(call.arguments)?;
            let input = work::TimerInput {
                name: args.name,
                prompt: args.prompt,
                kind: args.kind,
                at: args.at,
                interval_seconds: args.interval_seconds,
                cron: args.cron,
                timezone: args.timezone.unwrap_or_else(|| "UTC".into()),
                to: args.to,
                purpose: args.purpose,
                request_id: Some(effect.to_owned()),
            };
            ensure!(
                matches!(input.purpose.as_str(), "user" | "internal"),
                "Choose user or internal schedule purpose"
            );
            if let Some(to) = input.to.as_deref() {
                crate::feishu::recipient_type(to)?;
            }
            let context = ctx.clone();
            app.db
                .call(move |c| {
                    let tx = c.unchecked_transaction()?;
                    valid(&tx, &context)?;
                    let timer = work::create_timer(&tx, &context.project, input, db::now())?;
                    tx.commit()?;
                    Ok(json!(timer))
                })
                .await
        }
        "send_md" | "send_file" => {
            let (to, text, anchor, path, intent, purpose, ticket_id) = if call.name == "send_md" {
                let a: SendText = serde_json::from_value(call.arguments)?;
                (
                    a.to,
                    a.text,
                    a.reply_to_message_id,
                    None,
                    a.intent,
                    a.purpose.unwrap_or_default(),
                    a.ticket_id,
                )
            } else {
                let a: SendFile = serde_json::from_value(call.arguments)?;
                let path = crate::feishu::manager_file(&p, Path::new(&a.path))?;
                (
                    a.to,
                    String::new(),
                    a.reply_to_message_id,
                    Some(path),
                    a.intent,
                    a.purpose.unwrap_or_default(),
                    a.ticket_id,
                )
            };
            ensure!(
                ticket_id.is_none(),
                "The daemon delivers ticket cards and files"
            );
            crate::feishu::recipient_type(&to)?;
            ensure!(
                !text.trim().is_empty() || path.is_some(),
                "Message content is empty"
            );
            let context = ctx.clone();
            let request = effect.to_owned();
            let message = app
                .db
                .call(move |c| {
                    let tx = c.unchecked_transaction()?;
                    let p = valid(&tx, &context)?;
                    if approved_proposal {
                        let origin: String = tx.query_row(
                            "SELECT origin_event_id FROM manager_runs WHERE id=?",
                            [&context.run],
                            |row| row.get(0),
                        )?;
                        let proposal = work::event(&tx, &p.id, &origin)?;
                        ensure!(
                            approved_origin(&tx, &p.id, &origin)?
                                && proposal.payload["to"].as_str() == Some(&to)
                                && proposal.payload["anchor"].as_str() == anchor.as_deref(),
                            "Reply to the approved proposal's destination and anchor"
                        );
                    }
                    let binding =
                        crate::bot::get(&tx, &p.id)?.context("Connect this project's bot first")?;
                    validate_purpose(purpose, None)?;
                    let mut attachment =
                        json!({"to":to,"manager_effect":request,"reply_to_message_id":anchor,"purpose":purpose});
                    if matches!(intent, Some(ReplyIntent::Progress)) || matches!(purpose, Purpose::Ack | Purpose::Attention) {
                        attachment["discussion_intent"] = json!("progress");
                    }
                    if let Some(path) = path {
                        attachment["path"] = json!(path);
                    }
                    let id = db::enqueue_out_request(
                        &tx,
                        &p.id,
                        &binding.app_id,
                        &request,
                        &text,
                        attachment,
                    )?;
                    tx.commit()?;
                    Ok(id)
                })
                .await?;
            drop(guard);
            let send_error = app.send_out(&message).await.err().map(|e| e.to_string());
            let m = app.db.message(&message).await?;
            let mut result = json!({
                "message_id": m.attachment["sent_message_id"],
                "root_id": m.attachment["sent_root_id"].as_str().filter(|id| !id.is_empty()),
                "thread_id": m.attachment["sent_thread_id"].as_str().filter(|id| !id.is_empty()),
                "reply_to_message_id": m.attachment["resolved_reply_to_message_id"],
                "status": m.status,
                "outbox_id": m.id,
                "dispatch_error": send_error,
            });
            if !m.error.is_empty() {
                result["error"] = json!(m.error);
            }
            Ok(result)
        }
        _ => bail!("This management tool is not available"),
    }
}
pub(super) fn follow_up_only(c: &Connection, run: &str) -> Result<bool> {
    Ok(c.query_row(
        "SELECT COUNT(*)>0 AND COUNT(*)=SUM(i.kind='follow_up')
         FROM manager_run_inputs r JOIN manager_inputs i ON i.id=r.input_id WHERE r.run_id=?",
        [run],
        |r| r.get(0),
    )?)
}

fn check_follow_up_tool(c: &Connection, run: &str, tool: &str) -> Result<()> {
    if matches!(tool, "worker_status" | "stop_ticket") || !follow_up_only(c, run)? {
        return Ok(());
    }
    if matches!(tool, "delegate" | "send_md") {
        let stopped: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM manager_effects WHERE run_id=? AND name='stop_ticket'
             AND status='complete' AND json_extract(result,'$.state')='stopped')",
            [run],
            |r| r.get(0),
        )?;
        if stopped {
            return Ok(());
        }
    }
    bail!(
        "This tool is unavailable for follow-up notices. Use stop_ticket to stop the old ticket first."
    )
}

pub(super) fn delegation_source(
    c: &Connection,
    ctx: &Context,
    channel: &str,
    requested: Option<&str>,
    approved: bool,
) -> Result<work::Event> {
    let run_origin: Option<String> = c.query_row(
        "SELECT origin_event_id FROM manager_runs WHERE id=?",
        [&ctx.run],
        |r| r.get(0),
    )?;
    let origin = requested
        .or(run_origin.as_deref())
        .context("No trusted request for delegation")?;
    ensure!(
        !approved || run_origin.as_deref() == Some(origin),
        "Approved proposal must use its own source_event_id"
    );
    let trusted: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM manager_inputs WHERE project_id=? AND channel_id=? AND origin_event_id=?
         AND (kind IN ('user','follow_up') OR (kind='schedule' AND ?)
              OR (kind='proposal' AND ?)))",
        params![ctx.project, channel, origin, requested.is_none(), approved], |r| r.get(0),
    )?;
    ensure!(
        trusted,
        "source_event_id must reference a trusted request in this channel"
    );
    if let Some(id) = tickets::direct_delivery(c, &ctx.project, origin)? {
        bail!(
            "This message was already delivered directly to ticket {id}; only stop_ticket is allowed for follow-up notices"
        );
    }
    check_follow_up_tool(c, &ctx.run, "delegate")?;
    work::event(c, &ctx.project, origin)
}

async fn accept_delegation(
    app: &App,
    ctx: &Context,
    args: DelegateArgs,
    channel: &str,
    request: &str,
    origin: work::Event,
    agent: String,
) -> Result<Value> {
    let context = ctx.clone();
    let channel = channel.to_owned();
    let request = request.to_owned();
    app.db.call(move |c| {
        let tx = c.unchecked_transaction()?;
        let p = valid(&tx, &context)?;
        crate::manager_workers::controls(&tx, &p)?;
        if let Some(id) = tickets::direct_delivery(&tx, &p.id, &origin.id)? {
            bail!("This message was already delivered directly to ticket {id}; only stop_ticket is allowed for follow-up notices");
        }
        if let Some(id) = tx.query_row(
            "SELECT id FROM work_events WHERE project_id=? AND source='manager_worker' AND source_id=?",
            params![p.id,request], |r| r.get::<_,String>(0),
        ).optional()? {
            let event = work::event(&tx, &p.id, &id)?;
            return Ok(json!({"event_id":id,"ticket_id":event.payload["ticket_id"],"status":event.status}));
        }
        if origin.source == "autonomy" {
            ensure!(approved_origin(&tx, &p.id, &origin.id)?, "Approved proposal authority changed");
            if let Some(existing) = tx.query_row(
                &format!("SELECT e.id FROM work_events e WHERE e.project_id=? AND e.source IN ('management','manager_worker')
                 AND json_extract(e.payload,'$.origin_event_id')=? AND NOT ({FAILED_BEFORE_SUBMISSION}) ORDER BY e.rowid LIMIT 1"),
                params![p.id, origin.id], |row| row.get::<_,String>(0),
            ).optional()? {
                let event = work::event(&tx, &p.id, &existing)?;
                return Ok(json!({"event_id":existing,"ticket_id":event.payload["ticket_id"],
                    "status":event.status,"proposal_id":origin.payload["proposal_id"]}));
            }
        }
        let ticket = if let Some(id) = args.ticket_id.as_deref() {
            tickets::get(&tx, &p.id, &channel, id)?
        } else {
            tickets::create(&tx, &p, &channel, args.title.trim(), &origin.id)?
        };
        let id = queue_ticket(&tx, &p, &ticket, &origin, TicketAssignment {
            request: &request, channel: &channel, agent: &agent, note: args.note.as_deref(), direct: false,
        })?;
        if args.ticket_id.is_none() {
            let default_ack = format!("Accepted: {}", ticket.title);
            let ack = args.ack.as_deref().filter(|text| !text.trim().is_empty()).unwrap_or(&default_ack);
            crate::ticket_feishu::enqueue(&tx, &p.id, &ticket, "accepted", ack,
                crate::ticket_feishu::Delivery::Accepted)?;
        }
        tx.commit()?;
        Ok(json!({"effect_id":request,"event_id":id,"ticket_id":ticket.id,"status":"queued",
            "worker_agent":agent,"work_queued":true,"assignment_pending":true}))
    }).await
}

pub(super) fn validate_purpose(purpose: Purpose, ticket: Option<&tickets::Ticket>) -> Result<()> {
    match purpose {
        Purpose::Result if let Some(ticket) = ticket => ensure!(
            matches!(
                ticket.stage.as_str(),
                "ready" | "failed" | "blocked" | "stopped"
            ),
            "Ticket {} has no result at stage {}",
            ticket.id,
            ticket.stage
        ),
        Purpose::Ack if let Some(ticket) = ticket => {
            ensure!(ticket.state != "stopped", "Ticket {} is stopped", ticket.id)
        }
        Purpose::Attention => {
            let ticket = ticket.context("attention requires ticket_id")?;
            ensure!(
                ticket.stage == "waiting_human"
                    && ticket
                        .question
                        .as_deref()
                        .is_some_and(|q| !q.trim().is_empty()),
                "Ticket {} has no active worker question",
                ticket.id
            );
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn detach(c: &Connection, project: &str, channel: &str, id: &str) -> Result<Value> {
    let result: Option<String> = c
        .query_row(
            "SELECT result FROM manager_effects WHERE id=? AND status IN ('complete','uncertain')",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(result) = result {
        return Ok(serde_json::from_str(&result)?);
    }
    c.execute(
        "INSERT OR IGNORE INTO manager_detached_effects(effect_id,project_id,channel_id) VALUES(?,?,?)",
        params![id,project,channel],
    )?;
    Ok(json!({"status":"running_in_background","task_id":id}))
}

pub(super) fn wake_detached(c: &Connection, effect: &str) -> Result<()> {
    let arguments: Option<(String, String)> = c
        .query_row(
            "SELECT e.arguments,p.api_key FROM manager_detached_effects d
         JOIN manager_effects e ON e.id=d.effect_id CROSS JOIN manager_provider_config p
         WHERE e.id=? AND e.status IN ('complete','uncertain') AND p.id=1",
            [effect],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((arguments, key)) = arguments else {
        return Ok(());
    };
    let arguments = crate::manager_telemetry::redact_arguments(&arguments, &key);
    c.execute(
        "INSERT OR IGNORE INTO manager_inputs(id,project_id,kind,payload,created_at,channel_id,signal)
         SELECT 'bg-tool:'||e.id,d.project_id,'worker',
            json_object('kind','background_tool_result','task_id',e.id,'tool',e.name,'arguments',?,'result',json(e.result)),
            ?,d.channel_id,'wake'
         FROM manager_detached_effects d JOIN manager_effects e ON e.id=d.effect_id
         WHERE e.id=? AND e.status IN ('complete','uncertain')",
        params![arguments,db::now(),effect],
    )?;
    Ok(())
}
pub(super) fn recover_unattached_effects(
    c: &Connection,
    context: &Context,
    channel: &str,
) -> Result<()> {
    let effects = c
        .prepare("SELECT id FROM manager_effects WHERE run_id=? AND transcript_recorded=0")?
        .query_map([&context.run], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for effect in effects {
        c.execute(
            "INSERT OR IGNORE INTO manager_detached_effects(effect_id,project_id,channel_id) VALUES(?,?,?)",
            params![effect,context.project,channel],
        )?;
        wake_detached(c, &effect)?;
    }
    Ok(())
}

pub(super) fn settle_detached_run(c: &Connection, run: &str) -> Result<()> {
    c.execute(
        "UPDATE manager_runs SET status='complete'
         WHERE id=? AND status='working' AND json_extract(checkpoint,'$.actor_done')=1
         AND NOT EXISTS(SELECT 1 FROM manager_effects e JOIN manager_detached_effects d ON d.effect_id=e.id
             WHERE e.run_id=manager_runs.id AND e.status NOT IN ('complete','uncertain'))",
        [run],
    )?;
    Ok(())
}

pub(crate) fn definitions() -> Vec<ToolDefinition> {
    let reply_to = json!({
        "type": "string",
        "description": "Feishu message ID to reply to in its topic, such as the message_id in the relevant incoming <dauerbot_event> metadata. Omit for a top-level message to the recipient."
    });
    let purpose = json!({"type":"string","enum":["ack","result","attention","answer","notice"]});
    let schemas = [
        (
            "Read a UTF-8 file up to 8 MiB in chunks of up to 128 KiB; returns content, sha256, total_bytes, and next_offset when truncated. Relative paths start at the project workspace.",
            json!({"path":{"type":"string"},"offset":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1,"maximum":131072}}),
            vec!["path"],
        ),
        (
            "Write a file and create missing parent directories. Relative paths start at the project workspace. Supply expected_sha256 to check existing content before writing.",
            json!({"path":{"type":"string"},"content":{"type":"string"},"expected_sha256":{"type":"string"}}),
            vec!["path", "content"],
        ),
        (
            "Create a ticket or attach a trusted request to an existing ticket. The host passes the user's original request and context to the worker.",
            json!({"title":{"type":"string","maxLength":120},"note":{"type":"string","maxLength":120},"ack":{"type":"string","maxLength":120,"description":"One brief acceptance sentence, up to 30 words, delivered by the host."},"target_cli":{"type":"string","enum":["codex","claude","pi","agy","custom"]},"source_event_id":{"type":"string"},"ticket_id":{"type":"string"}}),
            vec!["title"],
        ),
        (
            "Stop a ticket, cancel its queued work and terminate its own active execution.",
            json!({"ticket_id":{"type":"string"},"reason":{"type":"string"}}),
            vec!["ticket_id"],
        ),
        (
            "Inspect available CLIs and worker status.",
            json!({}),
            vec![],
        ),
        (
            "Steer an active task on its exact worker generation from worker_status. Legacy primary-conversation steering can omit generation. Use delegate with target_cli for separate new work.",
            json!({"instructions":{"type":"string"},"generation":{"type":"string"}}),
            vec!["instructions"],
        ),
        (
            "Send Markdown to a recipient or Feishu topic.",
            json!({"to":{"type":"string"},"text":{"type":"string"},"reply_to_message_id":reply_to,"purpose":purpose}),
            vec!["to", "text"],
        ),
        (
            "Send a regular file to a recipient or Feishu topic. Relative paths start at the project workspace. Use send_md with the same anchor for accompanying text in a topic.",
            json!({"to":{"type":"string"},"path":{"type":"string"},"reply_to_message_id":reply_to,"purpose":purpose}),
            vec!["to", "path"],
        ),
        (
            "Explicitly close an obsolete owned execution selected from worker_status. Never close automatically: verify task completion, give a reason, and retain unknown/current/live/referenced targets. Returns an audited refusal, verified closure or uncertain receipt.",
            json!({"generation":{"type":"string"},"terminal_id":{"type":"string"},"reason":{"type":"string"},"task_finished":{"type":"boolean"}}),
            vec!["generation", "terminal_id", "reason", "task_finished"],
        ),
        (
            "Send an ordered, compact text/key sequence, with each segment exactly {text: string} or {key: string} to the current project's owned CLI. Use generation from worker_status. Text is UTF-8 with LF unchanged; keys are separate segments. Text never implies a key. Keys: enter, tab, esc, backspace, delete, up/down/left/right, home/end, pageup/pagedown, space; ctrl/alt/shift modifiers and modified letters, for example alt+m. Unknown keys fail before sending. Use cli_view to inspect results; a submitted sequence does not prove task completion. Do not repeat uncertain input.",
            json!({"generation":{"type":"string"},"segments":{"type":"array","minItems":1,"items":{"oneOf":[{"type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false},{"type":"object","properties":{"key":{"type":"string"}},"required":["key"],"additionalProperties":false}]}}}),
            vec!["segments"],
        ),
        (
            "Read the current project's owned CLI visible rendered text. This does not send keys, resize, or take over its terminal. Known credential-like lines are redacted. Missing cursor/viewport metadata is explicit; internal execution identifiers are diagnostic, not user-facing task results.",
            json!({"generation":{"type":"string"}}),
            vec![],
        ),
        (
            "Create a project schedule. Use user for work explicitly requested by the user; internal for your own follow-up checks. Use RFC3339 for at, 5-field Unix syntax for cron, an IANA timezone, and an oc_ or ou_ ID for to.",
            json!({"name":{"type":"string"},"prompt":{"type":"string"},"kind":{"type":"string","enum":["once","interval","cron"]},"at":{"type":"string"},"interval_seconds":{"type":"integer"},"cron":{"type":"string"},"timezone":{"type":"string"},"to":{"type":"string"},"purpose":{"type":"string","enum":["user","internal"]}}),
            vec!["name", "prompt", "kind", "purpose"],
        ),
    ];
    NAMES.into_iter().zip(schemas).map(|(name,(description,properties,required))|ToolDefinition::new(name.try_into().expect("static tool name"),description,json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_follow_up_can_confirm_a_successful_stop_and_delegate_the_new_direction() -> Result<()>
    {
        use axum::{Json, Router, routing::post};

        let (_dir, app, project) = super::super::tests::fixture().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        app.config.write().await.feishu_base = format!("http://{}", listener.local_addr()?);
        let feishu = Router::new()
            .route(
                "/open-apis/auth/v3/tenant_access_token/internal",
                post(|| async {
                    Json(json!({"code":0,"tenant_access_token":"fixture-token","expire":3600}))
                }),
            )
            .route(
                "/open-apis/im/v1/messages/{anchor}/reply",
                post(
                    |axum::extract::Path(anchor): axum::extract::Path<String>| async move {
                        Json(
                            json!({"code":0,"data":{"message_id":format!("om_card_{anchor}"),
                        "chat_id":"oc_ticket","root_id":"om_request","thread_id":"omt_ticket"}}),
                        )
                    },
                ),
            );
        let server = tokio::spawn(async move { axum::serve(listener, feishu).await.unwrap() });

        let channel = "feishu:cli_fixture:oc_ticket";
        let inbound = |id, body, root| {
            app.db.ingest_bot(&project.id, "cli_fixture", "oc_ticket", id, body, &json!({
                "source":{"chat_id":"oc_ticket","chat_type":"p2p","root_id":root,"message_type":"text"},
            })).map(Option::unwrap)
        };
        let origin = inbound("om_request", "Do the original task.", "")?;
        let ticket = app.db.sync(|c| {
            c.execute(
                "UPDATE projects SET agent='custom',extra_args='[\"/bin/echo\"]' WHERE id=?",
                [&project.id],
            )?;
            work::sync_inbound(c)?;
            let ticket = tickets::create(c, &project, channel, "Original task", &origin)?;
            queue_ticket(
                c,
                &project,
                &ticket,
                &work::event(c, &project.id, &origin)?,
                TicketAssignment {
                    request: "initial-ticket",
                    channel,
                    agent: "custom",
                    note: None,
                    direct: false,
                },
            )?;
            Ok(ticket)
        })?;
        let follow = inbound(
            "om_follow",
            "Stop the old ticket and start the new task.",
            "om_request",
        )?;
        let context = app.db.sync(|c| {
            work::sync_inbound(c)?;
            c.execute("INSERT INTO manager_runs(id,project_id,revision,input_revision,origin_event_id,checkpoint,status,owner,created_at)
                SELECT 'follow-turn',project_id,revision,input_revision,?,?,'working',?,0 FROM manager_config WHERE project_id=?",
                params![follow,json!({"channel_id":channel}).to_string(),owner(),project.id])?;
            c.execute("INSERT INTO manager_run_inputs(run_id,input_id)
                SELECT 'follow-turn',id FROM manager_inputs WHERE origin_event_id=? AND kind='follow_up'", [&follow])?;
            let ctx = c.query_row("SELECT revision,input_revision FROM manager_runs WHERE id='follow-turn'", [], |r| {
                Ok(Context { project:project.id.clone(), run:"follow-turn".into(), revision:r.get(0)?, input_revision:r.get(1)? })
            })?;
            assert!(follow_up_only(c, &ctx.run)?);
            assert!(check_follow_up_tool(c, &ctx.run, "worker_status").is_ok());
            Ok(ctx)
        })?;
        let invoke = |name: &str, arguments: Value| {
            let name = name.to_owned();
            let app = app.clone();
            let ctx = context.clone();
            async move {
                let id = db::id();
                app.db.sync(|c| {
                    c.execute(
                        "INSERT INTO manager_effects(id,run_id,occurrence,name,arguments,status)
                        VALUES(?,?,?,?,?,'submitting')",
                        params![id, ctx.run, id, name, arguments.to_string()],
                    )?;
                    Ok(())
                })?;
                execute(
                    &app,
                    &ctx,
                    ToolCall {
                        occurrence: id.clone(),
                        name,
                        arguments,
                    },
                    &id,
                    channel,
                )
                .await
            }
        };
        let send = json!({"to":"oc_ticket","reply_to_message_id":"om_follow","text":"Stopped.",
            "purpose":"result","ticket_id":ticket.id});
        let delegate =
            json!({"title":"New task","target_cli":"custom","ack":"I’ll handle the new task."});
        assert!(
            invoke("delegate", delegate.clone()).await?["error"]
                .as_str()
                .unwrap()
                .contains(&ticket.id)
        );
        assert!(
            invoke("send_md", send.clone()).await?["error"]
                .as_str()
                .unwrap()
                .contains("follow-up")
        );
        assert!(invoke("stop_ticket", json!({"ticket_id":"unknown"})).await?["error"].is_string());
        assert!(
            invoke("send_md", send.clone()).await?["error"]
                .as_str()
                .unwrap()
                .contains("follow-up")
        );

        let stop = invoke("stop_ticket", json!({"ticket_id":ticket.id})).await?;
        assert_eq!(stop["state"], "stopped");
        assert!(invoke("send_md", send).await?["error"].is_string());
        assert_eq!(
            invoke("stop_ticket", json!({"ticket_id":ticket.id})).await?["state"],
            "stopped"
        );
        let stopped = app.db.pending("out").await?;
        assert_eq!(stopped.len(), 1);
        assert_eq!(stopped[0].attachment["reply_to_message_id"], "om_request");
        assert_eq!(
            stopped[0].attachment["interactive_card"]["header"]["template"],
            "grey"
        );
        app.send_out(&stopped[0].id).await?;
        assert_eq!(app.db.message(&stopped[0].id).await?.status, "sent");
        let queued = invoke("delegate", delegate).await?;
        assert_eq!(queued["status"], "queued", "{queued}");
        let new = queued["ticket_id"].as_str().unwrap();
        assert_ne!(new, ticket.id);
        app.db.sync(|c| {
            assert_eq!(
                tickets::get(c, &project.id, channel, new)?.origin_event_id,
                follow
            );
            assert!(check_follow_up_tool(c, &context.run, "send_file").is_err());
            Ok(())
        })?;
        let accepted = app.db.pending("out").await?;
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].content, "I’ll handle the new task.");
        let card = &accepted[0].attachment["interactive_card"];
        assert_eq!(card["header"]["template"], "blue");
        assert_eq!(card["header"]["title"]["content"], "Accepted · New task");
        assert_eq!(
            card["body"]["elements"][2]["text"]["content"],
            "Stop Ticket"
        );
        assert_eq!(accepted[0].attachment["reply_to_message_id"], "om_follow");
        app.send_out(&accepted[0].id).await?;
        assert_eq!(app.db.message(&accepted[0].id).await?.status, "sent");
        app.db.sync(|c| {
            let event = work::event(c, &project.id, queued["event_id"].as_str().unwrap())?;
            c.execute("INSERT INTO manager_workers(generation,project_id,agent,state,execution,created_at)
                      VALUES('unverified-worker',?,'custom','ready',?,?)",
                      params![project.id,json!({"terminal_id":"fixture"}).to_string(),db::now()])?;
            tickets::working(c, new, "unverified-worker", db::now())?;
            c.execute(
                "INSERT INTO work_runs(id,project_id,task_id,event_id,generation,status,outcome,ticket_id,started_at,updated_at)
                 VALUES('unverified-run',?,?,?,'unverified-worker','settled','ready',?,?,?)",
                params![project.id,event.task_id,event.id,new,db::now(),db::now()],
            )?;
            Ok(())
        })?;
        for _ in 0..2 {
            let stop = invoke("stop_ticket", json!({"ticket_id":new})).await?;
            assert_eq!(stop["status"], "uncertain");
        }
        app.db.pause(&project.id, true).await?;
        let uncertain = app.db.pending("out").await?;
        assert_eq!(uncertain.len(), 1);
        assert!(
            uncertain[0]
                .content
                .contains("could not verify the worker exited")
        );
        assert_eq!(uncertain[0].attachment["reply_to_message_id"], "om_follow");
        app.send_out(&uncertain[0].id).await?;
        assert_eq!(app.db.message(&uncertain[0].id).await?.status, "sent");
        app.db
            .sync(|c| crate::manager_workers::closed(c, "unverified-worker"))?;
        let stopped = app.db.pending("out").await?;
        assert_eq!(stopped.len(), 1);
        assert_eq!(
            stopped[0].attachment["interactive_card"]["header"]["template"],
            "grey"
        );
        app.send_out(&stopped[0].id).await?;
        assert_eq!(app.db.message(&stopped[0].id).await?.status, "sent");
        server.abort();
        Ok(())
    }

    #[test]
    fn routing_note_and_ack_have_independent_unicode_and_word_limits() -> Result<()> {
        for field in ["note", "ack"] {
            for (text, valid) in [
                ("汉".repeat(120), true),
                ("汉".repeat(121), false),
                (vec!["说"; 31].join("\u{3000}"), false),
                (vec!["说"; 30].join("\u{3000}"), true),
            ] {
                let args: DelegateArgs =
                    serde_json::from_value(json!({"title":"Route this", field:text}))?;
                assert_eq!(args.validate().is_ok(), valid, "{field}");
            }
        }
        Ok(())
    }

    #[test]
    fn outbound_purpose_requires_a_terminal_result_or_active_question() {
        let mut ticket = tickets::Ticket {
            id: "fixture".into(),
            title: "Ticket".into(),
            channel: "local:default".into(),
            origin_event_id: "event".into(),
            state: "open".into(),
            stage: "working".into(),
            work_dir: ".dauerbot/tickets/fixture".into(),
            worker_generation: None,
            question: None,
            last_error: None,
        };
        assert!(validate_purpose(Purpose::Result, Some(&ticket)).is_err());
        ticket.stage = "queued".into();
        assert!(validate_purpose(Purpose::Result, Some(&ticket)).is_err());
        assert!(validate_purpose(Purpose::Attention, None).is_err());
        ticket.stage = "waiting_human".into();
        assert!(validate_purpose(Purpose::Attention, Some(&ticket)).is_err());
        ticket.question = Some("Which artifact should I use?".into());
        assert!(validate_purpose(Purpose::Attention, Some(&ticket)).is_ok());
        ticket.stage = "ready".into();
        assert!(validate_purpose(Purpose::Attention, Some(&ticket)).is_err());
        assert!(validate_purpose(Purpose::Result, Some(&ticket)).is_ok());
    }
}
