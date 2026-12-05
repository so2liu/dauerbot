//! The managed worker's reporting-only stdio server and daemon operations.
use crate::{
    App, db, manager_workers, mcp::Credentials, ticket_feishu, tickets, work, worker_task,
};
use anyhow::{Context, Result, ensure};
use rmcp::{
    ErrorData, ServerHandler, ServiceExt,
    handler::server::{tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
};
use rusqlite::{Connection, OptionalExtension, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use subtle::ConstantTimeEq;

pub(crate) const MAX_FILES: usize = 5;

#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Ack,
    Question,
    Ready,
    Blocked,
    Failed,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Report {
    ticket_id: String,
    /// Defaults to the latest active run of this ticket and generation.
    run_id: Option<String>,
    status: Status,
    /// Required except when asking a question.
    summary: Option<String>,
    /// Required for question, with at most 1000 characters.
    question: Option<String>,
    changes: Option<String>,
    evidence: Option<String>,
    /// Up to five project-local files on a terminal report.
    files: Option<Vec<String>>,
    /// The direct follow-up event being acknowledged.
    event_id: Option<String>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Handback {
    ticket_id: String,
    event_id: String,
    /// One sentence of 1 to 300 characters explaining why this belongs elsewhere.
    reason: String,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "tool", content = "arguments", rename_all = "snake_case")]
pub(crate) enum Operation {
    ReportTicket(Report),
    HandbackMessage(Handback),
}

#[derive(Clone)]
struct WorkerMcp {
    credentials: Credentials,
    http: reqwest::Client,
    #[expect(dead_code, reason = "rmcp tool_handler macro registers the router")]
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl WorkerMcp {
    #[tool(
        description = "Report a ticket acknowledgement, question or terminal result to the host."
    )]
    async fn report_ticket(
        &self,
        Parameters(input): Parameters<Report>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self.post(Operation::ReportTicket(input)).await)
    }

    #[tool(description = "Return an unrelated direct follow-up to the project router.")]
    async fn handback_message(
        &self,
        Parameters(input): Parameters<Handback>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self.post(Operation::HandbackMessage(input)).await)
    }
}

#[tool_handler]
impl ServerHandler for WorkerMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
}

impl WorkerMcp {
    async fn post(&self, operation: Operation) -> CallToolResult {
        match self.request(operation).await {
            Ok(content) => CallToolResult::success(vec![ContentBlock::text(content.to_string())]),
            Err(error) => CallToolResult::error(vec![ContentBlock::text(error.to_string())]),
        }
    }

    async fn request(&self, operation: Operation) -> Result<Value> {
        let credentials = &self.credentials;
        let response = self
            .http
            .post(format!(
                "{}/api/projects/{}/worker-reporting",
                credentials.url, credentials.project
            ))
            .bearer_auth(&credentials.token)
            .header("x-hfb-generation", &credentials.generation)
            .json(&operation)
            .send()
            .await
            .context("Cannot connect to the Dauerbot daemon")?;
        let status = response.status();
        let body: Value = response
            .json()
            .await
            .context("Invalid worker reporting response")?;
        ensure!(
            status.is_success(),
            "{}",
            body["error"].as_str().unwrap_or("Worker reporting failed")
        );
        Ok(body)
    }
}

pub async fn serve(path: &Path) -> Result<()> {
    let credentials: Credentials = serde_json::from_slice(&tokio::fs::read(path).await?)?;
    let url = reqwest::Url::parse(&credentials.url)?;
    ensure!(
        url.scheme() == "http"
            && url.host_str() == Some("127.0.0.1")
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none()
            && url.username().is_empty()
            && url.password().is_none(),
        "Worker reporting requires the local daemon URL"
    );
    WorkerMcp {
        credentials,
        http: reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()?,
        tool_router: WorkerMcp::tool_router(),
    }
    .serve(rmcp::transport::stdio())
    .await?
    .waiting()
    .await?;
    Ok(())
}

pub(crate) fn authorized(
    c: &Connection,
    project: &str,
    generation: &str,
    token: &str,
) -> Result<bool> {
    if token.is_empty() || generation.is_empty() {
        return Ok(false);
    }
    let saved: Option<String> = c.query_row(
        "SELECT report_token FROM manager_workers WHERE project_id=? AND generation=? AND report_token!=''",
        params![project,generation], |row| row.get(0),
    ).optional()?;
    Ok(saved.is_some_and(|saved| bool::from(saved.as_bytes().ct_eq(token.as_bytes()))))
}

pub(crate) async fn apply(
    app: &App,
    project: String,
    generation: String,
    operation: Operation,
) -> Result<Value> {
    let lock = app.project_lock(&project).await;
    let _guard = lock.lock().await;
    let result = app.db.call(move |c| {
        let tx = c.unchecked_transaction()?;
        let parent = db::project_by_key(&tx, &project)?;
        let ticket_id = match &operation {
            Operation::ReportTicket(input) => &input.ticket_id,
            Operation::HandbackMessage(input) => &input.ticket_id,
        };
        let ticket = tickets::by_project(&tx, &parent.id, ticket_id)?;
        ensure!(ticket.state != "stopped", "Ticket is stopped; do not continue or report");
        ensure!(ticket.worker_generation.as_deref() == Some(&generation), "Ticket belongs to a different worker generation");
        let seat = manager_workers::authorize(&tx, &parent, &generation, true)?;
        ensure!(seat.project.execution["worker_mcp"] == true, "Worker reporting is unavailable for this seat");
        let latest: String = tx.query_row(
            "SELECT id FROM work_runs WHERE project_id=? AND ticket_id=? ORDER BY rowid DESC LIMIT 1",
            params![parent.id,ticket.id], |row| row.get(0),
        ).context("No active run for this ticket")?;
        let run = work::run(&tx, &parent.id, &latest)?;
        // A seat can later serve a different ticket. Its previous task is no longer writable.
        let seat_run: String = tx.query_row(
            "SELECT id FROM work_runs WHERE project_id=? AND generation=? ORDER BY rowid DESC LIMIT 1",
            params![parent.id,generation], |row| row.get(0),
        )?;
        ensure!(run.generation == generation && run.id == seat_run, "Ticket belongs to a different worker run");
        let event = work::event(&tx, &parent.id, &run.event_id)?;
        ensure!(event.source == "manager_worker", "This run does not accept worker reports");
        match operation {
            Operation::ReportTicket(input) => report(&tx, &parent, &ticket, &run, event, input)?,
            Operation::HandbackMessage(input) => handback(&tx, &run, event, input)?,
        }
        tx.commit()?;
        Ok(json!({"status":"recorded","ticket_id":ticket.id,"run_id":run.id}))
    }).await?;
    app.notify.notify_one();
    Ok(result)
}

fn report(
    c: &Connection,
    project: &db::Project,
    ticket: &tickets::Ticket,
    run: &work::Run,
    event: work::Event,
    input: Report,
) -> Result<()> {
    ensure!(
        input.run_id.as_ref().is_none_or(|id| *id == run.id),
        "Run is no longer current"
    );
    let summary = input.summary.as_deref().unwrap_or_default();
    ensure!(
        input.status == Status::Question || !summary.trim().is_empty(),
        "A summary is required"
    );
    let terminal = matches!(
        input.status,
        Status::Ready | Status::Blocked | Status::Failed
    );
    let files = input.files.unwrap_or_default();
    ensure!(
        files.len() <= MAX_FILES,
        "At most {MAX_FILES} files can be attached"
    );
    ensure!(
        files.is_empty() || terminal,
        "Attach files to a terminal report"
    );
    let previous = &event.payload["worker_result"];
    if run.status == "settled"
        && previous["via_mcp"] == true
        && matches!(
            previous["reported_status"].as_str(),
            Some("ready" | "blocked" | "failed")
        )
    {
        ensure!(
            terminal
                && previous["reported_status"] == json!(input.status)
                && previous["summary"] == summary
                && previous["changes"] == json!(input.changes)
                && previous["evidence"] == json!(input.evidence)
                && previous["files"] == json!(files),
            "This run already has a terminal report"
        );
        return Ok(());
    }
    ensure!(
        matches!(run.status.as_str(), "submitted" | "running" | "uncertain")
            || (run.status == "settled"
                && previous["via_mcp"] == true
                && previous["reported_status"] == "human_action"
                && terminal),
        "No active run for this ticket"
    );
    if input.status == Status::Ack {
        let id = input
            .event_id
            .as_deref()
            .or_else(|| event.payload["origin_event_id"].as_str())
            .context("Pass the follow-up event_id")?;
        ensure!(
            event.payload["direct_follow_up"] == true
                && event.payload["origin_event_id"] == id
                && event.payload["handed_back"].is_null(),
            "The event does not belong to this ticket follow-up"
        );
        ensure!(
            summary.len() <= crate::feishu::MAX_MARKDOWN_BYTES,
            "Acknowledgement is too long"
        );
        let origin = work::event(c, &project.id, id)?;
        ticket_feishu::enqueue(
            c,
            &project.id,
            ticket,
            &format!("ack:{id}"),
            summary,
            ticket_feishu::Delivery::FollowUp(&origin),
        )?;
        c.execute(
            "UPDATE work_events SET payload=json_insert(payload,'$.worker_ack',?) WHERE id=?",
            params![summary, event.id],
        )?;
        return Ok(());
    }
    if input.status == Status::Question {
        let question = input
            .question
            .as_deref()
            .context("A question is required")?;
        ensure!(
            !question.trim().is_empty() && question.chars().count() <= 1000,
            "Question must contain 1 to 1000 characters"
        );
    }
    let mut paths = Vec::with_capacity(files.len());
    for file in &files {
        paths.push(ticket_feishu::ticket_file(project, Path::new(file))?);
    }
    let status = if input.status == Status::Question {
        json!("human_action")
    } else {
        json!(input.status)
    };
    let result = json!({"status":"reported","reported_status":status,"run_id":run.id,"via_mcp":true,
        "summary":summary,"question":input.question,"changes":input.changes,"evidence":input.evidence,
        "files":files,"semantic_task_success":"unconfirmed"});
    if terminal {
        worker_task::settle_reported(
            c,
            run,
            status.as_str().context("Missing terminal status")?,
            summary,
        )?;
    }
    worker_task::record_report(c, event, run, result, &paths)
}

fn handback(c: &Connection, run: &work::Run, event: work::Event, input: Handback) -> Result<()> {
    ensure!(
        !input.reason.trim().is_empty() && input.reason.chars().count() <= 300,
        "Reason must contain 1 to 300 characters"
    );
    ensure!(
        event.payload["direct_follow_up"] == true
            && event.payload["origin_event_id"] == input.event_id,
        "The event does not belong to this ticket follow-up"
    );
    if event.payload["handed_back"] == 1 {
        return Ok(());
    }
    ensure!(
        matches!(run.status.as_str(), "submitted" | "running" | "uncertain"),
        "No active run for this ticket"
    );
    let result = json!({"status":"reported","reported_status":"handback","run_id":run.id,"via_mcp":true,
        "summary":input.reason,"handback_event":input.event_id,"handback_reason":input.reason,
        "semantic_task_success":"unconfirmed"});
    worker_task::settle_reported(c, run, "handback", &input.reason)?;
    worker_task::record_report(c, event, run, result, &[])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use axum::{Json, Router, routing::post};
    use std::sync::{Arc, Mutex};

    fn attempt(c: &Connection, project: &str, ticket: &str, origin: &str, run: &str) -> Result<()> {
        let now = db::now();
        c.execute(
            "INSERT INTO work_events(id,project_id,task_id,source,source_id,payload,status,created_at,updated_at)
             VALUES(?1,?2,?3,'manager_worker',?1,?4,'submitted',?5,?5)",
            params![run,project,origin,json!({"ticket_id":ticket,"origin_event_id":origin,
                "direct_follow_up":true,"target_generation":"worker","expected_agent":"codex"}).to_string(),now],
        )?;
        c.execute(
            "INSERT INTO work_runs(id,project_id,task_id,event_id,generation,status,ticket_id,started_at,updated_at)
             VALUES(?1,?2,?3,?1,'worker','submitted',?4,?5,?5)",
            params![run,project,origin,ticket,now],
        )?;
        tickets::working(c, ticket, "worker", now)
    }

    #[tokio::test]
    async fn worker_reports_are_scoped_and_delivered_without_manager_rewrites() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("project");
        std::fs::create_dir(&workspace)?;
        std::fs::write(workspace.join("artifact.txt"), "fixture artifact")?;
        std::fs::write(temp.path().join("outside.txt"), "outside the workspace")?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let cfg = Config {
            port: listener.local_addr()?.port(),
            feishu_base: format!("http://{}", listener.local_addr()?),
            token: "admin-fixture".into(),
            ..Config::default()
        };
        let app = App::new(temp.path().join("data"), cfg.clone())?;
        let project = app
            .db
            .create(db::ProjectInput {
                name: "Worker reporting".into(),
                agent: "auto".into(),
                path: workspace.to_str().unwrap().into(),
                chat_id: String::new(),
                native_session: String::new(),
                extra_args: vec![],
            })
            .await?;
        let channel = "feishu:cli_worker:oc_ticket";
        app.db
            .sync(|c| crate::bot::save(c, &project.id, "cli_worker", "fixture-secret", false))?;
        let ingest = |id, text| {
            app.db.ingest_bot(&project.id, "cli_worker", "oc_ticket", id, text,
                &json!({"source":{"chat_id":"oc_ticket","chat_type":"p2p","sender":{"open_id":"ou_fixture"}}}))
                .map(Option::unwrap)
        };
        let origin = ingest("om_origin", "Original request")?;
        let follow = ingest("om_first", "First follow-up")?;
        let unrelated = ingest("om_second", "Different request")?;
        let ticket = app.db.sync(|c| {
            work::sync_inbound(c)?;
            let ticket = tickets::create(c, &project, channel, "Build it", &origin)?;
            for (generation, token) in [("worker","worker-fixture"),("different","other-fixture")] {
                c.execute("INSERT INTO manager_workers(generation,project_id,agent,state,execution,created_at,report_token)
                    VALUES(?,?,'codex','ready','{\"worker_mcp\":true,\"running_model\":\"fixture-model\"}',?,?)",
                    params![generation,project.id,db::now(),token])?;
            }
            attempt(c, &project.id, &ticket.id, &follow, "attempt")?;
            Ok(ticket)
        })?;
        let sends = Arc::new(Mutex::new(Vec::new()));
        let sends_copy = sends.clone();
        let server = crate::api::router(app.clone()).merge(Router::new()
            .route("/open-apis/auth/v3/tenant_access_token/internal", post(|| async {
                Json(json!({"code":0,"tenant_access_token":"fixture-tenant","expire":7200}))
            }))
            .route("/open-apis/im/v1/files", post(|| async {
                Json(json!({"code":0,"data":{"file_key":"file_fixture"}}))
            }))
            .route("/open-apis/im/v1/messages/{anchor}/reply", post(move |
                axum::extract::Path(anchor): axum::extract::Path<String>,
                Json(body): Json<Value>,
            | {
                let sends = sends_copy.clone();
                async move {
                    let mut sends = sends.lock().unwrap();
                    assert_eq!(body["reply_in_thread"], true);
                    sends.push((anchor, body));
                    Json(json!({"code":0,"data":{"message_id":format!("om_sent_{}",sends.len()),
                        "chat_id":"oc_ticket","thread_id":"omt_ticket","root_id":"om_origin"}}))
                }
            })));
        let server = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        let http = reqwest::Client::builder().no_proxy().build()?;
        let post = |project: &str, generation: &str, token: &str, tool: &str, args: Value| {
            http.post(format!(
                "{}/api/projects/{project}/worker-reporting",
                cfg.url()
            ))
            .header("x-hfb-generation", generation)
            .bearer_auth(token)
            .json(&json!({"tool":tool,"arguments":args}))
            .send()
        };
        let report = |args: Value| {
            post(
                &project.id,
                "worker",
                "worker-fixture",
                "report_ticket",
                args,
            )
        };
        let question = "Which build target? **Keep this wording.**";
        let ask = json!({"ticket_id":ticket.id,"status":"question","question":question});
        for (project, generation, token) in [
            (project.id.as_str(), "worker", "wrong"),
            (project.id.as_str(), "different", "worker-fixture"),
            ("unknown", "worker", "worker-fixture"),
            (project.id.as_str(), "worker", "admin-fixture"),
        ] {
            assert_eq!(
                post(project, generation, token, "report_ticket", ask.clone())
                    .await?
                    .status(),
                401
            );
        }
        assert_eq!(
            post(
                &project.id,
                "different",
                "other-fixture",
                "report_ticket",
                ask.clone()
            )
            .await?
            .status(),
            400
        );
        assert_eq!(
            http.post(format!("{}/api/projects/{}/outbox", cfg.url(), project.id))
                .header("x-hfb-generation", "worker")
                .bearer_auth("worker-fixture")
                .json(&json!({}))
                .send()
                .await?
                .status(),
            401
        );
        for _ in 0..2 {
            report(json!({"ticket_id":ticket.id,"status":"ack","summary":"I’ll check that.","event_id":follow}))
                .await?.error_for_status()?;
            report(ask.clone()).await?.error_for_status()?;
        }
        app.db.sync(|c| {
            let current = tickets::get(c, &project.id, channel, &ticket.id)?;
            assert_eq!(current.stage, "waiting_human");
            assert_eq!(current.question.as_deref(), Some(question));
            assert_eq!(work::run(c, &project.id, "attempt")?.status, "submitted");
            Ok(())
        })?;
        assert_eq!(app.db.pending("out").await?.len(), 2);
        let summary = "已通过 **验证**。";
        let invalid = json!({"ticket_id":ticket.id,"status":"ready","summary":summary,"files":["../outside.txt"]});
        assert_eq!(report(invalid).await?.status(), 400);
        let ready = json!({"ticket_id":ticket.id,"run_id":"attempt","status":"ready","summary":summary,
            "changes":"artifact.txt","evidence":"Verified against the fixture","files":["artifact.txt"]});
        for _ in 0..2 {
            report(ready.clone()).await?.error_for_status()?;
        }
        let worker = app.db.sync(|c| {
            Ok(manager_workers::seat(c, &project, "worker")?
                .unwrap()
                .project)
        })?;
        worker_task::collect(&app, &cfg, &worker, None).await?;
        let pending = app.db.pending("out").await?;
        assert_eq!(pending.len(), 4);
        app.db.pause(&project.id, true).await?;
        assert!(app.db.pending("out").await?.is_empty());
        app.send_out(&pending[2].id).await?;
        assert_eq!(app.db.message(&pending[2].id).await?.status, "pending");
        app.db.pause(&project.id, false).await?;
        app.db
            .sync(|c| work::set_takeover(c, &project.id, "worker", true, db::now()))?;
        assert!(app.db.pending("out").await?.is_empty());
        app.send_out(&pending[2].id).await?;
        assert_eq!(app.db.message(&pending[2].id).await?.status, "pending");
        app.db
            .sync(|c| work::set_takeover(c, &project.id, "worker", false, db::now()))?;
        // A restart or direct send request can encounter the file before the card.
        app.send_out(&pending[3].id).await?;
        assert_eq!(app.db.message(&pending[3].id).await?.status, "pending");
        for message in pending {
            app.send_out(&message.id).await?;
        }
        {
            let sends = sends.lock().unwrap();
            assert_eq!(sends.len(), 4);
            assert_eq!(sends[0].0, "om_first");
            assert_eq!(sends[0].1["msg_type"], "post");
            assert!(
                sends[0].1["content"]
                    .as_str()
                    .unwrap()
                    .contains("I’ll check that.")
            );
            for (index, color, text) in [(1, "orange", question), (2, "green", summary)] {
                assert_eq!(sends[index].0, "om_origin");
                let card: Value =
                    serde_json::from_str(sends[index].1["content"].as_str().unwrap())?;
                assert_eq!(card["header"]["template"], color);
                assert_eq!(card["body"]["elements"][0]["content"], text);
                if index == 2 {
                    let footer = card["body"]["elements"][1]["text"]["content"]
                        .as_str()
                        .unwrap();
                    assert!(
                        footer.contains("fixture-model")
                            && footer.contains("Changes: artifact.txt")
                            && footer.contains("Evidence: Verified against the fixture")
                    );
                }
            }
            assert_eq!(sends[3].0, "om_origin");
            assert_eq!(sends[3].1["msg_type"], "file");
        }
        app.db.sync(|c| {
            let current = tickets::get(c, &project.id, channel, &ticket.id)?;
            assert_eq!(
                (current.state.as_str(), current.stage.as_str()),
                ("ended", "ready")
            );
            let run = work::run(c, &project.id, "attempt")?;
            assert_eq!(run.status, "settled");
            assert!(run.finished_at.is_none());
            work::submission_sequence(c, &run.id, Some(5))?;
            work::finish_reported_worker_turn(c, &project.id, "worker", Some(5), db::now())?;
            assert!(work::run(c, &project.id, &run.id)?.finished_at.is_none());
            work::finish_reported_worker_turn(c, &project.id, "worker", Some(6), db::now())?;
            assert!(work::run(c, &project.id, &run.id)?.finished_at.is_some());
            assert_eq!(
                work::event(c, &project.id, "attempt")?.payload["worker_result"]["summary"],
                summary
            );
            assert_eq!(
                c.query_row(
                    "SELECT count(*) FROM manager_inputs WHERE kind='worker'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                0
            );
            attempt(c, &project.id, &ticket.id, &unrelated, "next")?;
            assert_eq!(
                tickets::direct_delivery(c, &project.id, &unrelated)?.as_deref(),
                Some(ticket.id.as_str())
            );
            Ok(())
        })?;
        let handback = |event_id: &str| {
            post(
                &project.id,
                "worker",
                "worker-fixture",
                "handback_message",
                json!({"ticket_id":ticket.id,"event_id":event_id,"reason":"This is a separate request."}),
            )
        };
        assert_eq!(handback(&follow).await?.status(), 400);
        for _ in 0..2 {
            handback(&unrelated).await?.error_for_status()?;
        }
        app.db.sync(|c| {
            assert!(tickets::direct_delivery(c, &project.id, &unrelated)?.is_none());
            let handbacks: i64 = c.query_row(
                "SELECT count(*) FROM manager_inputs WHERE origin_event_id=? AND kind='user'
                 AND json_extract(payload,'$.handed_back')=1 AND json_extract(payload,'$.handback_reason')='This is a separate request.'",
                [&unrelated], |row| row.get(0),
            )?;
            assert_eq!(handbacks, 1);
            let current = tickets::get(c, &project.id, channel, &ticket.id)?;
            let (cancelled, owned) = tickets::stop(c, &current)?;
            assert_eq!(cancelled, 1);
            assert_eq!(owned.as_deref(), Some("worker"));
            assert_eq!(work::run(c, &project.id, "next")?.status, "cancelled");
            Ok(())
        })?;
        let stopped = report(ask).await?;
        assert_eq!(stopped.status(), 400);
        assert_eq!(
            stopped.json::<Value>().await?["error"],
            "Ticket is stopped; do not continue or report"
        );
        server.abort();
        Ok(())
    }
}
