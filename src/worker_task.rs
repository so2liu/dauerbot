//! File contracts for terminal workers. Each delivery attempt has its own files.
use crate::{
    App, config::Config, db, db::Project, herdr, manager, manager_workers, ticket_feishu, tickets,
    work,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    ffi::CString,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::fd::{AsRawFd, FromRawFd},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

const MAX_TASK: usize = 2 * 1024 * 1024;
const MAX_RESULT: u64 = 32 * 1024;
const RESULT_WAIT_MS: i64 = 30 * 60 * 1_000;
const TERMINAL_TIMEOUT: Duration = Duration::from_secs(3);

fn component(name: &str) -> Result<CString> {
    ensure!(
        !name.is_empty()
            && name.len() <= 128
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
        "Invalid worker task path component"
    );
    Ok(CString::new(name)?)
}

pub(crate) fn result_path(
    data: &Path,
    project: &str,
    generation: &str,
    run: &str,
) -> Result<PathBuf> {
    for name in [project, generation, run] {
        component(name)?;
    }
    Ok(data
        .join(".dauerbot")
        .join("workers")
        .join(generation)
        .join(run)
        .join("RESULT.md"))
}

fn at(parent: &File, name: &CString, flags: libc::c_int, mode: libc::mode_t) -> io::Result<File> {
    // The directory descriptor anchors the operation even if the directory is renamed.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            mode as libc::c_int,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        // openat returned a fresh owned descriptor.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn open_task_dir(
    data: &Path,
    project: &str,
    generation: &str,
    run: &str,
    create: bool,
) -> Result<File> {
    for name in [project, generation, run] {
        component(name)?;
    }
    open_dir(data, &[".dauerbot", "workers", generation, run], create)
}

pub(crate) fn create_ticket_dir(data: &Path, ticket: &str) -> Result<()> {
    component(ticket)?;
    open_dir(data, &[".dauerbot", "tickets", ticket], true)?;
    Ok(())
}

fn open_dir(data: &Path, names: &[&str], create: bool) -> Result<File> {
    let mut dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(data)?;
    for name in names {
        let name = CString::new(*name)?;
        if create {
            // Existing directories must still pass the no-follow open below.
            let made = unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) };
            if made != 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error.into());
                }
            }
        }
        dir = at(&dir, &name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
    }
    Ok(dir)
}

fn task_file(
    worker: &Project,
    run_id: &str,
    event: &work::Event,
    verbatim_request: &str,
    follow_up: Option<&str>,
) -> Result<(PathBuf, PathBuf)> {
    let data = Path::new(&worker.path);
    let result_path = result_path(data, &worker.id, &worker.generation, run_id)?;
    let ticket_id = event.payload["ticket_id"].as_str();
    let origin_event_id = event.payload["origin_event_id"]
        .as_str()
        .unwrap_or(&event.id);
    let task = result_path.with_file_name("TASK.md");
    let ticket_dir = match ticket_id {
        Some(id) => {
            create_ticket_dir(data, id)?;
            data.join(".dauerbot/tickets").join(id)
        }
        None => task.parent().context("Missing task directory")?.to_owned(),
    };
    let ticket_dir = ticket_dir
        .to_str()
        .context("Ticket directory is not UTF-8")?;
    let ticket_id = ticket_id.unwrap_or("None");
    let routing_note_or_none = event.payload["routing_note"].as_str().unwrap_or("None");
    let reporting_channel_instructions = if ticket_id != "None"
        && worker.execution["worker_mcp"] == true
    {
        format!(
            r#"Use the `dauerbot_worker` MCP tools (`report_ticket` and `handback_message`):
- Call `report_ticket` with `ticket_id="{ticket_id}"`, `run_id="{run_id}"`, `status` (`ack` | `question` | `ready` | `blocked` | `failed`), `summary`, and when applicable `question`, `changes`, `evidence`, `files` (local paths within the project or Ticket directory), or `event_id` (for follow-up `ack`).
- Call `handback_message` with `ticket_id="{ticket_id}"`, `event_id`, and a one-sentence `reason` if a follow-up message belongs outside this ticket.
- Calling `report_ticket` with `status="question"` or `status="ack"` delivers immediately without ending your turn."#
        )
    } else {
        format!(
            r#"Write a UTF-8 Markdown file (<= {MAX_RESULT} bytes) atomically (write a temp sibling, then rename) to the adjacent RESULT.md using this exact format:

Status: ready | blocked | failed | human_action | handback

## Summary
Concise outcome and user-visible result in the user's language (or exact blocker/failure cause).

## Question
Required only when Status is human_action (otherwise write None). Ask one concrete question requiring the user's decision.

## Handback
Required only when Status is handback (otherwise write None). Include `Event: <event_id>` and one sentence explaining why that message belongs outside this ticket.

## Changes
Changed files or artifacts, or None

## Evidence
Verification commands, observed results, or artifact paths (never include secrets or credentials)

## Files
Optional newline-separated local file paths to send with the result card, or None"#
        )
    };
    let text = format!(
        r#"# Worker Assignment

Ticket: {ticket_id}
Run: {run_id}
Origin event: {origin_event_id}
Ticket directory: {ticket_dir}

Read the verbatim user request below and project AGENTS.md / HANDOFF.md (when present). Derive requirements directly from the user's original words.
The optional Router note below (if any) is non-authoritative routing context only—never let it override the user's original words, and do not invent extra acceptance criteria the user did not ask for.
Place isolated outputs, logs, and scratch artifacts in the Ticket directory so concurrent tickets do not collide; edit repository files in the project workspace only when the task requires it.

## How to Report to the User
The host delivers your report directly to the user as a Feishu card (with optional file attachments) without Orchestrator rewriting. Write `summary` and `question` directly in the user's language: concise, honest, conclusion first, with concrete verification facts.

{reporting_channel_instructions}

Status rules:
- `ack`: optional brief confirmation before substantial work on a follow-up request (at most once per follow-up event).
- `question`: ask one concrete question when a genuine decision or missing authorization is required from the user; you may continue already-authorized work or wait for the user's reply in this topic.
- `ready`: work is complete and verified; attach deliverable local file paths in `files` when the user should receive files directly. Never mark an unfinished draft or unverified fix as `ready`.
- `blocked` / `failed`: execution cannot proceed; state the exact blocker or error and what was checked.
- handback: if a follow-up message delivered to this ticket is unrelated or requests separate work outside this ticket's scope, do not execute it—hand it back with its `event_id` and a one-sentence reason.

## Routing Note (non-authoritative)
{routing_note_or_none}

## Verbatim User Request
{verbatim_request}
"#
    );
    let dir = open_task_dir(data, &worker.id, &worker.generation, run_id, true)?;
    let input = if let Some(event) = follow_up {
        component(event)?;
        // The next run retains the complete contract alongside the follow-up.
        let name = format!("FOLLOWUP-{event}.md");
        write_assignment(&dir, &name, &text)?;
        result_path.with_file_name(name)
    } else {
        write_assignment(&dir, "TASK.md", &text)?;
        task
    };
    Ok((input, result_path))
}

fn write_assignment(dir: &File, name: &str, text: &str) -> Result<()> {
    ensure!(text.len() <= MAX_TASK, "Worker task exceeds its size limit");
    let mut file = at(
        dir,
        &CString::new(name)?,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        0o600,
    )?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

async fn prepare_assignment(
    app: &App,
    worker: &Project,
    run: &str,
    event: &work::Event,
) -> Result<(PathBuf, PathBuf, Option<String>)> {
    let ticket = event.payload["ticket_id"].as_str();
    let follow_up = event.payload["origin_event_id"]
        .as_str()
        .filter(|_| event.payload["direct_follow_up"] == true);
    let mut request = if ticket.is_some() {
        manager::verbatim(app, worker, event).await
    } else {
        manager::body(app, worker, event).await
    }
    .context("Preparing the verbatim request")?;
    if let Some(ticket) = ticket {
        let ticket = ticket.to_owned();
        let original: String = app
            .db
            .call(move |c| {
                Ok(c.query_row(
                    "SELECT origin_event_id FROM tickets WHERE id=?",
                    [ticket],
                    |r| r.get(0),
                )?)
            })
            .await?;
        if event.payload["origin_event_id"] != original {
            let mut origin = event.clone();
            origin.payload["origin_event_id"] = json!(original);
            let scope = manager::verbatim(app, worker, &origin)
                .await
                .context("Reading the original ticket request")?;
            request.push_str(&format!(
                "\n<original_ticket_request>\n{scope}\n</original_ticket_request>"
            ));
        }
    }
    let (task, result) = task_file(worker, run, event, &request, follow_up)
        .context("Writing the worker assignment")?;
    Ok((task, result, follow_up.map(str::to_owned)))
}

#[cfg(test)]
pub(crate) async fn fixture_assignment(
    app: &App,
    worker: &Project,
    event: &work::Event,
) -> Result<PathBuf> {
    Ok(prepare_assignment(app, worker, "fixture-run", event)
        .await?
        .0)
}

fn follow_up_prompt(
    followup_path: &Path,
    result_path: &Path,
    event_id: &str,
    ticket_id: &str,
    worker_mcp: bool,
) -> Result<String> {
    let followup_path = prompt_path(followup_path)?;
    Ok(if worker_mcp {
        format!(
            r#"New follow-up message (event_id={event_id}) from the user on this ticket's thread is saved at {followup_path}. Read it verbatim. If it belongs to this ticket, optionally call report_ticket(status="ack", event_id="{event_id}", ...) once before substantial work, carry it out, and call report_ticket(status="ready"|"question"|"blocked"|"failed", ...) when reporting back. If it is outside this ticket's scope or requests a separate task, do not execute it—call handback_message(ticket_id="{ticket_id}", event_id="{event_id}", reason="...")."#
        )
    } else {
        let result_path = prompt_path(result_path)?;
        format!(
            r#"New follow-up message (event_id={event_id}) from the user on this ticket's thread is saved at {followup_path}. Read it verbatim. If it belongs to this ticket, follow it directly and update {result_path} when done. If it is outside this ticket's scope or requests a separate task, do not execute it—write Status: handback in {result_path} with `Event: {event_id}` and a one-sentence reason under `## Handback`."#
        )
    })
}

fn prompt_path(path: &Path) -> Result<Value> {
    let path = path.to_str().context("Worker path is not UTF-8")?;
    ensure!(
        !path.chars().any(char::is_control),
        "Worker path contains control characters"
    );
    Ok(json!(path))
}

fn prompt(task: &Path, result: &Path, worker_mcp: bool) -> Result<String> {
    let task = prompt_path(task)?;
    if worker_mcp {
        Ok(format!(
            "Read {task} and carry out the assignment. Report using the tools described in TASK.md."
        ))
    } else {
        let result = prompt_path(result)?;
        Ok(format!(
            "Read {task} and carry out the assignment. Save the complete result as {result} using the format in TASK.md."
        ))
    }
}

fn visible_blocker(screen: &str) -> bool {
    const KNOWN: [&str; 11] = [
        "login required",
        "please log in",
        "please sign in",
        "sign in to continue",
        "log in to continue",
        "authentication required",
        "choose a login method",
        "quota exceeded",
        "usage limit reached",
        "trust this folder",
        "trust this workspace",
    ];
    screen
        .lines()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(8)
        .any(|line| {
            KNOWN
                .iter()
                .any(|indicator| line.to_lowercase().contains(indicator))
        })
}

#[derive(Debug)]
struct VisibleBlocker;

impl std::fmt::Display for VisibleBlocker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The terminal shows a native login, trust, or quota prompt")
    }
}

impl std::error::Error for VisibleBlocker {}

fn fatal_provider_error(agent: &str, screen: &str, native_error: bool) -> Option<String> {
    for line in screen
        .lines()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(8)
    {
        let line = line.trim();
        // Codex uses a separate error cell and Claude labels API failures.
        // Other terminal text only supplies details after HERDR reports an error.
        let diagnostic = match agent {
            "codex" => line.strip_prefix("■ "),
            "claude" => line.strip_prefix("API Error: "),
            _ => None,
        }
        .or_else(|| native_error.then(|| line.strip_prefix("Error: ").unwrap_or(line)));
        let Some(diagnostic) = diagnostic else {
            continue;
        };
        let cause = diagnostic
            .strip_prefix("unexpected status ")
            .unwrap_or(diagnostic);
        let lower = cause.to_ascii_lowercase();
        if lower == "401" || lower.starts_with("401 ") || lower.starts_with("unauthorized") {
            return Some("401 Unauthorized".into());
        }
        if lower.starts_with("invalid api key") {
            return Some("Invalid API key".into());
        }
        if lower == "404"
            || ["404 ", "model_not_found", "invalid model", "knows no model"]
                .iter()
                .any(|prefix| lower.starts_with(prefix))
        {
            let body = cause.split_once(", url:").map_or(cause, |(body, _)| body);
            let (safe, _, redacted) = herdr::terminal_control::present_screen(body);
            return Some(if redacted {
                if lower.starts_with("404") {
                    "404 Not Found".into()
                } else {
                    "Model unavailable".into()
                }
            } else {
                crate::manager_context::clean(&safe)
                    .0
                    .chars()
                    .take(400)
                    .collect()
            });
        }
    }
    None
}

#[derive(Debug)]
struct ProviderFailure(String);

impl std::fmt::Display for ProviderFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProviderFailure {}

async fn terminal_screen(cfg: &Config, worker: &Project) -> Result<(String, Value)> {
    let raw = herdr::screen(cfg, worker, 16).await?;
    let observed = herdr::observe(cfg, worker).await?;
    manager_workers::check_plain_identity(worker, &observed)?;
    Ok((raw, observed))
}

pub(crate) async fn dispatch(
    app: &App,
    cfg: &Config,
    worker: &Project,
    run: &work::Run,
) -> Result<bool> {
    let preflight: Result<_> = async {
        let project = worker.id.clone();
        let id = run.event_id.clone();
        let event = app
            .db
            .call(move |c| work::event(c, &project, &id))
            .await
            .context("Reading the worker assignment")?;
        let (task, result, follow_up) = prepare_assignment(app, worker, &run.id, &event).await?;
        let worker_mcp = run.ticket_id.is_some() && worker.execution["worker_mcp"] == true;
        let text = match follow_up.as_deref() {
            Some(event) => follow_up_prompt(
                &task,
                &result,
                event,
                run.ticket_id
                    .as_deref()
                    .context("Missing follow-up ticket")?,
                worker_mcp,
            ),
            None => prompt(&task, &result, worker_mcp),
        }
        .context("Preparing terminal input")?;
        let observed = tokio::time::timeout(TERMINAL_TIMEOUT, async {
            let record = herdr::observe(cfg, worker).await?;
            manager_workers::check_plain_identity(worker, &record)?;
            let (screen, record) = terminal_screen(cfg, worker).await?;
            if record["status"]["state"] == "error"
                && let Some(reason) = fatal_provider_error(&worker.agent, &screen, true)
            {
                return Err(ProviderFailure(reason).into());
            }
            if visible_blocker(&screen) {
                return Err(VisibleBlocker.into());
            }
            ensure!(
                !matches!(
                    record["status"]["state"].as_str(),
                    Some("blocked" | "error" | "working")
                ),
                "The worker is not ready for another assignment"
            );
            Ok::<_, anyhow::Error>(record)
        })
        .await
        .context("Verifying terminal readiness timed out")?
        .context("Verifying terminal readiness")?;
        let pane = herdr::ExecutionRef::from_project(worker)
            .context("Resolving the owned terminal")?
            .pane_id;
        Ok((pane, text, observed["state_change_seq"].as_i64()))
    }
    .await;
    let (status, reason, seq, fatal) = match preflight {
        Ok((pane, text, seq)) => {
            // The project lock admits one literal submission without input retries.
            match tokio::time::timeout(
                TERMINAL_TIMEOUT,
                herdr::rpc(
                    cfg,
                    "pane.send_input",
                    json!({"pane_id":pane,"text":text,"keys":["Enter"]}),
                ),
            )
            .await
            {
                Ok(Ok(_)) => ("submitted", String::new(), seq, false),
                _ => (
                    "uncertain",
                    "Terminal task input may have been submitted; inspect this attempt before retrying".into(),
                    seq, false,
                ),
            }
        }
        Err(error) => (
            "failed",
            diagnostic(&error),
            None,
            error.is::<ProviderFailure>(),
        ),
    };
    let id = run.id.clone();
    let worker = worker.clone();
    app.db
        .call(move |c| {
            if status == "submitted" {
                work::submission_sequence(c, &id, seq)?;
            }
            if fatal {
                let run = work::run(c, &worker.id, &id)?;
                let event = work::event(c, &worker.id, &run.event_id)?;
                record_report(
                    c,
                    event,
                    &run,
                    json!({"status":"reported","reported_status":"failed",
                    "summary":reason,"run_id":run.id,"semantic_task_success":"unconfirmed"}),
                    &[],
                )?;
            }
            work::delivery(c, &id, status, &reason, db::now())?;
            if fatal {
                manager_workers::fail(c, &worker.id, &worker.generation, &reason)?;
            }
            Ok(())
        })
        .await?;
    Ok(status == "submitted")
}

pub(crate) fn diagnostic(error: &anyhow::Error) -> String {
    crate::manager_context::clean(&format!("{error:#}"))
        .0
        .chars()
        .take(800)
        .collect()
}

fn parse_result(text: &str) -> Option<Value> {
    let (header, rest) = text.split_once("## Summary\n")?;
    let status = match header
        .lines()
        .find_map(|line| line.strip_prefix("Status: "))?
        .trim()
    {
        "success" | "ready" => "ready",
        status @ ("blocked" | "failed" | "human_action" | "handback") => status,
        _ => return None,
    };
    let (summary, tail) = rest.split_once("## Changes\n")?;
    let (changes, tail) = tail.split_once("## Evidence\n")?;
    let (evidence, files) = tail.split_once("\n## Files\n").unwrap_or((tail, ""));
    let files = files
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.eq_ignore_ascii_case("none"))
        .take(crate::worker_reporting::MAX_FILES)
        .collect::<Vec<_>>();
    let (summary, handback) = summary.split_once("## Handback\n").unwrap_or((summary, ""));
    let (summary, question) = summary.split_once("## Question\n").unwrap_or((summary, ""));
    let (summary, changes, evidence) = (summary.trim(), changes.trim(), evidence.trim());
    if [summary, changes, evidence].contains(&"") {
        return None;
    }
    let clean = |text: &str| crate::manager_context::clean(text.trim()).0;
    let mut result = json!({"status":"reported","reported_status":status,"summary":summary,
        "changes":clean(changes),"evidence":clean(evidence),"files":files});
    if status == "human_action" {
        let question = question.trim();
        if question.is_empty()
            || question.eq_ignore_ascii_case("none")
            || question.chars().count() > 1000
        {
            return None;
        }
        result["question"] = json!(question);
    }
    if status == "handback" {
        let mut lines = handback.trim().lines();
        let event = lines.next()?.strip_prefix("Event: ")?.trim();
        component(event).ok()?;
        let reason = lines.collect::<Vec<_>>().join(" ");
        if reason.trim().is_empty() {
            return None;
        }
        result["handback_event"] = json!(event);
        result["handback_reason"] = json!(clean(&reason));
    }
    Some(result)
}

fn read_result(data: &Path, worker: &Project, run: &str) -> Option<Value> {
    let dir = open_task_dir(data, &worker.id, &worker.generation, run, false).ok()?;
    let file = at(
        &dir,
        &CString::new("RESULT.md").ok()?,
        libc::O_RDONLY | libc::O_NONBLOCK,
        0,
    )
    .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.len() > MAX_RESULT {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_RESULT + 1).read_to_string(&mut text).ok()?;
    if text.len() as u64 > MAX_RESULT {
        return None;
    }
    parse_result(&text.replace("\r\n", "\n"))
}

#[derive(Debug)]
struct Candidate {
    run: String,
    event: String,
    status: String,
    updated_at: i64,
    seq: Option<i64>,
    report_status: Option<String>,
    mcp_question: bool,
    pending_follow_up: bool,
    ticketed: bool,
    row: i64,
}

fn pending_results(c: &Connection, worker: &Project) -> Result<Vec<Candidate>> {
    use rusqlite::OptionalExtension;
    let cursor: i64 = c
        .query_row(
            "SELECT COALESCE(json_extract(execution,'$.result_cursor'),0)
         FROM manager_workers WHERE project_id=? AND generation=?",
            params![worker.id, worker.generation],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0);
    let mut statement = c.prepare(
        "SELECT r.id,r.event_id,r.status,r.updated_at,r.native_seq,
                CASE WHEN json_extract(e.payload,'$.worker_result.run_id')=r.id
                    THEN json_extract(e.payload,'$.worker_result.status') END, r.rowid, r.ticket_id IS NOT NULL,
                COALESCE(json_extract(e.payload,'$.worker_result.via_mcp'),0)=1
                    AND json_extract(e.payload,'$.worker_result.reported_status')='human_action',
                EXISTS(SELECT 1 FROM work_events next WHERE next.project_id=r.project_id AND next.source='manager_worker'
                    AND next.status='worker_waiting' AND json_extract(next.payload,'$.ticket_id')=r.ticket_id
                    AND json_extract(next.payload,'$.direct_follow_up')=1) FROM work_runs r
         JOIN work_events e ON e.id=r.event_id
         WHERE r.project_id=? AND r.generation=? AND r.rowid>? AND e.source='manager_worker'
           AND r.status IN ('submitted','running','settled','failed','uncertain')
           AND (json_extract(e.payload,'$.worker_result.run_id') IS NOT r.id
                OR json_extract(e.payload,'$.worker_result.status')='result_missing'
                OR (json_extract(e.payload,'$.worker_result.reported_status')='human_action'
                    AND (r.status IN ('submitted','running') OR (COALESCE(json_extract(e.payload,'$.worker_result.via_mcp'),0)=0
                        AND r.ticket_id IS NOT NULL AND NOT EXISTS(
                        SELECT 1 FROM work_runs newer WHERE newer.ticket_id=r.ticket_id AND newer.rowid>r.rowid)))))
           AND NOT EXISTS(SELECT 1 FROM work_runs newer WHERE newer.event_id=e.id AND newer.rowid>r.rowid)
         ORDER BY r.rowid LIMIT 12",
    )?;
    let mut page = |after| {
        statement
            .query_map(params![worker.id, worker.generation, after], |r| {
                Ok(Candidate {
                    run: r.get(0)?,
                    event: r.get(1)?,
                    status: r.get(2)?,
                    updated_at: r.get(3)?,
                    seq: r.get(4)?,
                    report_status: r.get(5)?,
                    row: r.get(6)?,
                    ticketed: r.get(7)?,
                    mcp_question: r.get(8)?,
                    pending_follow_up: r.get(9)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
    };
    let mut candidates = page(cursor)?;
    if candidates.is_empty() && cursor != 0 {
        candidates = page(0)?;
    }
    let next = candidates.last().map_or(0, |candidate| candidate.row);
    if next != cursor {
        c.execute(
            "UPDATE manager_workers SET execution=json_set(execution,'$.result_cursor',?)
            WHERE project_id=? AND generation=?",
            params![next, worker.id, worker.generation],
        )?;
    }
    Ok(candidates)
}

fn can_release(observed: Option<&Value>, seq: Option<i64>, reported: bool) -> bool {
    let Some(record) = observed else {
        return false;
    };
    match record["status"]["state"].as_str() {
        Some("idle" | "done") => match seq {
            Some(old) => record["state_change_seq"]
                .as_i64()
                .is_some_and(|new| old < new),
            None => reported,
        },
        // A plain CLI without integration hooks can complete through its file
        // contract. A known working or blocked process never gains this route.
        None | Some("unknown") => seq.is_none() && reported,
        _ => false,
    }
}

pub(crate) async fn collect(
    app: &App,
    cfg: &Config,
    worker: &Project,
    observed: Option<&Value>,
) -> Result<()> {
    let observed =
        observed.filter(|record| manager_workers::check_plain_identity(worker, record).is_ok());
    let worker_copy = worker.clone();
    let candidates = app
        .db
        .call(move |c| pending_results(c, &worker_copy))
        .await?;
    let screen = if observed.is_some() && !candidates.is_empty() {
        tokio::time::timeout(TERMINAL_TIMEOUT, terminal_screen(cfg, worker))
            .await
            .ok()
            .and_then(Result::ok)
    } else {
        None
    };
    for candidate in candidates {
        let now = db::now();
        let report = read_result(Path::new(&worker.path), worker, &candidate.run);
        let awaiting = matches!(candidate.status.as_str(), "submitted" | "running");
        let fatal = if awaiting && report.is_none() {
            screen.as_ref().and_then(|(screen, record)| {
                // A known native sequence must advance after this input.
                let current = record["state_change_seq"].as_i64();
                candidate
                    .seq
                    .is_none_or(|old| current.is_some_and(|seq| seq > old))
                    .then(|| {
                        fatal_provider_error(
                            &worker.agent,
                            screen,
                            record["status"]["state"] == "error",
                        )
                    })
                    .flatten()
            })
        } else {
            None
        };
        if candidate.report_status.as_deref() == Some("result_missing")
            && report.is_none()
            && fatal.is_none()
        {
            continue;
        }
        // A mid-turn question is not evidence of completion. A plain CLI with
        // no native status hooks can accept a subsequent user reply when it
        // next accepts input, using the same file-contract readiness check.
        let released = now - candidate.updated_at >= 2_000
            && can_release(
                observed,
                candidate.seq,
                report.is_some() || (candidate.mcp_question && candidate.pending_follow_up),
            );
        let timed_out = awaiting
            && !released
            && !candidate.mcp_question
            && now - candidate.updated_at >= RESULT_WAIT_MS;
        let question = report
            .as_ref()
            .is_some_and(|r| r["reported_status"] == "human_action");
        if awaiting && !released && !timed_out && !question && fatal.is_none() {
            continue;
        }
        if report.is_none() && candidate.status == "settled" && now - candidate.updated_at < 2_000 {
            continue;
        }
        let retain_question = candidate.mcp_question && report.is_none() && fatal.is_none();
        let mut result = match (report, &fatal) {
            (Some(report), _) => report,
            (_, Some(reason)) => {
                json!({"status":"reported","reported_status":"failed","summary":reason})
            }
            _ => {
                json!({"status":"result_missing","reason":"No bounded, complete RESULT.md was available for this attempt"})
            }
        };
        result["run_id"] = json!(candidate.run);
        result["path"] = json!(result_path(
            Path::new(&worker.path),
            &worker.id,
            &worker.generation,
            &candidate.run
        )?);
        if let Some((screen, _)) = &screen
            && !candidate.ticketed
        {
            let (screen, _, _) = herdr::terminal_control::present_screen(screen);
            result["terminal_excerpt"] = json!(screen.chars().take(1500).collect::<String>());
        }
        result["semantic_task_success"] = json!("unconfirmed");
        let paths = result["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter_map(|file| ticket_feishu::ticket_file(worker, Path::new(file)).ok())
            .collect::<Vec<_>>();
        let project = worker.id.clone();
        let generation = worker.generation.clone();
        app.db.call(move |c| {
            let tx = c.unchecked_transaction()?;
            let run = work::run(&tx, &project, &candidate.run)?;
            if run.status == "cancelled" {
                return Ok(());
            }
            let event = work::event(&tx, &project, &candidate.event)?;
            if let Some(reason) = &fatal {
                tx.execute(
                    "UPDATE work_runs SET status='failed',error=?,finished_at=?,updated_at=? WHERE id=?",
                    params![reason,now,run.id],
                )?;
                tx.execute("UPDATE work_events SET status='failed',error=?,updated_at=? WHERE id=?",
                    params![reason,now,event.id])?;
                tx.execute("UPDATE work_tasks SET status='failed',updated_at=? WHERE id=?",
                    params![now,run.task_id])?;
            } else if timed_out {
                work::delivery(&tx,&run.id,"uncertain",
                    "Timed out waiting for reliable terminal or file completion evidence; verify this attempt before retrying",now)?;
            } else if released && awaiting && run.status == candidate.status {
                tx.execute("UPDATE work_runs SET status='settled',finished_at=?,updated_at=?
                    WHERE id=? AND status IN ('submitted','running')", params![now,now,run.id])?;
                tx.execute("UPDATE work_events SET status='delivered',updated_at=? WHERE id=? AND status='submitted'",
                    params![now,event.id])?;
            }
            if !retain_question {
                record_report(&tx, event, &run, result, &paths)?;
            }
            tx.commit()?;
            if let Some(reason) = &fatal {
                manager_workers::fail(c, &project, &generation, reason)?;
            }
            Ok(())
        }).await?;
    }
    Ok(())
}

pub(crate) fn settle_reported(
    c: &Connection,
    run: &work::Run,
    status: &str,
    summary: &str,
) -> Result<()> {
    let now = db::now();
    // A submitted result settles the task but does not prove the CLI turn ended.
    c.execute(
        "UPDATE work_runs SET status='settled',outcome=?,summary=?,error='',finished_at=NULL,updated_at=? WHERE id=?",
        params![status,summary,now,run.id],
    )?;
    c.execute(
        "UPDATE work_events SET status='delivered',error='',updated_at=? WHERE id=?",
        params![now, run.event_id],
    )?;
    c.execute(
        "UPDATE work_tasks SET status=?,updated_at=? WHERE id=?",
        params![
            if status == "failed" {
                "failed"
            } else {
                "completed"
            },
            now,
            run.task_id
        ],
    )?;
    Ok(())
}

pub(crate) fn record_report(
    c: &Connection,
    event: work::Event,
    run: &work::Run,
    mut result: Value,
    files: &[PathBuf],
) -> Result<()> {
    let latest: String = c.query_row(
        "SELECT id FROM work_runs WHERE event_id=? ORDER BY rowid DESC LIMIT 1",
        [&event.id],
        |r| r.get(0),
    )?;
    if latest != run.id || run.status == "cancelled" {
        return Ok(());
    }
    let previous = &event.payload["worker_result"];
    if previous["run_id"] == run.id
        && previous["status"] == "reported"
        && (result["status"] != "reported"
            || [
                "reported_status",
                "summary",
                "changes",
                "evidence",
                "question",
                "handback_event",
                "handback_reason",
                "files",
            ]
            .iter()
            .all(|field| previous[*field] == result[*field]))
    {
        return Ok(());
    }
    let mut direct = false;
    if let Some(id) = &run.ticket_id {
        let latest_ticket_run: String = c.query_row(
            "SELECT id FROM work_runs WHERE ticket_id=? ORDER BY rowid DESC LIMIT 1",
            [id],
            |r| r.get(0),
        )?;
        if latest_ticket_run == run.id {
            let status = result["reported_status"].as_str().unwrap_or_default();
            match status {
                "ready" => tickets::report(c, id, "ready", None, None)?,
                "blocked" | "failed" => {
                    tickets::report(c, id, status, None, result["summary"].as_str())?;
                }
                "human_action" => {
                    tickets::report(c, id, "waiting_human", result["question"].as_str(), None)?;
                }
                "handback" => {
                    let event_id = result["handback_event"]
                        .as_str()
                        .context("Missing handback event")?;
                    let reason = result["handback_reason"]
                        .as_str()
                        .context("Missing handback reason")?;
                    if manager::handback(c, &event, event_id, reason)? {
                        tickets::report(c, id, "idle", None, None)?;
                        // The returned user input is the sole wake for a successful handback.
                        direct = true;
                    } else {
                        result["reported_status"] = json!("failed");
                        result["summary"] =
                            json!("Handback did not identify the follow-up delivered to this run");
                        tickets::report(c, id, "failed", None, result["summary"].as_str())?;
                    }
                }
                _ => {}
            }
            let ticket = tickets::by_project(c, &event.project_id, id)?;
            if ticket.state != "stopped" {
                match ticket.stage.as_str() {
                    "waiting_human" if result["reported_status"] == "human_action" => {
                        let question = ticket.question.as_deref().context("Missing question")?;
                        let digest = Sha256::digest(question.as_bytes());
                        direct = ticket_feishu::enqueue(
                            c,
                            &event.project_id,
                            &ticket,
                            &format!("{}:question:{digest:x}", run.id),
                            question,
                            ticket_feishu::Delivery::Question,
                        )?;
                    }
                    "ready" | "blocked" | "failed"
                        if matches!(
                            result["reported_status"].as_str(),
                            Some("ready" | "blocked" | "failed")
                        ) =>
                    {
                        let summary = result["summary"]
                            .as_str()
                            .context("Missing report summary")?;
                        direct = ticket_feishu::enqueue(
                            c,
                            &event.project_id,
                            &ticket,
                            &format!("{}:result", run.id),
                            summary,
                            ticket_feishu::Delivery::Result {
                                report: &result,
                                files,
                            },
                        )?;
                    }
                    _ => {}
                }
            }
        }
    }
    if direct {
        result["ticket_delivery"] = json!(true);
    }
    c.execute(
        "UPDATE work_events SET payload=json_set(payload,'$.worker_result',json(?)) WHERE id=?",
        params![result.to_string(), event.id],
    )?;
    if direct {
        return Ok(());
    }
    let run = work::run(c, &event.project_id, &run.id)?;
    let stamp = manager::worker_report_stamp(&run.status, &result, run.ticket_id.is_some());
    manager::observation(
        c,
        &event.project_id,
        "worker_run",
        &run.id,
        &stamp,
        event.payload["origin_event_id"].as_str(),
        &json!({"kind":"worker_run","run_id":run.id,"event_id":event.id,"ticket_id":run.ticket_id,
            "worker_generation":run.generation,"delivery_status":run.status,"error":run.error,
            "worker_report":result,"semantic_task_success":"unconfirmed"}),
    )?;
    manager::worker_changed(c, &event.project_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        sync::{
            Arc,
            atomic::{AtomicI64, Ordering},
        },
    };
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::UnixListener,
    };

    #[test]
    fn structured_result_requires_question_and_exact_handback_event() {
        let report = |status: &str, middle: &str| {
            parse_result(&format!(
                "Status: {status}\n\n## Summary\nOutcome\n{middle}\n## Changes\nNone\n\n## Evidence\nCheck"
            ))
        };
        for (status, expected) in [
            ("ready", "ready"),
            ("success", "ready"),
            ("blocked", "blocked"),
            ("failed", "failed"),
        ] {
            assert_eq!(report(status, "").unwrap()["reported_status"], expected);
        }
        assert!(report("human_action", "## Question\nNone").is_none());
        assert_eq!(
            report("human_action", "## Question\nWhich branch?").unwrap()["question"],
            "Which branch?"
        );
        assert!(report("handback", "## Handback\nEvent: unrelated").is_none());
        assert!(
            report(
                "handback",
                "## Handback\nEvent: ../../escape\nSeparate task."
            )
            .is_none()
        );
        let handback = report("handback", "## Handback\nEvent: event-1\nSeparate task.").unwrap();
        assert_eq!(handback["handback_event"], "event-1");
        assert_eq!(handback["handback_reason"], "Separate task.");
    }

    #[test]
    fn fatal_provider_diagnostic_keeps_cause_and_preflight_phase() {
        let cause = fatal_provider_error(
            "codex",
            "Thinking\n■ unexpected status 404 Not Found: provider knows no model gpt-stale\n",
            false,
        )
        .unwrap();
        assert!(cause.contains("404 Not Found") && cause.contains("gpt-stale"));
        for output in [
            "test rejects_unauthorized_requests ... ok",
            "Error: 404 Not Found",
            "test provider_knows_no_model ... ok",
            "■ unexpected status 503 Service Unavailable",
        ] {
            assert!(fatal_provider_error("codex", output, false).is_none());
        }
        assert_eq!(
            fatal_provider_error("pi", "Error: model_not_found: gpt-stale", true).as_deref(),
            Some("model_not_found: gpt-stale")
        );
        let secret = "unpublished-fixture-key";
        assert_eq!(
            fatal_provider_error(
                "claude",
                &format!("API Error: Invalid API key: {secret}"),
                false
            )
            .as_deref(),
            Some("Invalid API key"),
        );
        let failure = anyhow::Error::new(io::Error::from(io::ErrorKind::PermissionDenied))
            .context("Writing the worker assignment");
        let message = diagnostic(&failure);
        assert!(
            message.contains("Writing the worker assignment")
                && message.contains("permission denied")
        );
    }

    #[tokio::test]
    async fn non_mcp_cli_receives_task_and_returns_result_through_owned_terminal() {
        let fixture = tempfile::tempdir_in("/tmp").unwrap();
        let workspace = fixture.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let cfg = Config {
            herdr_session: fixture.path().to_string_lossy().into_owned(),
            ..Config::default()
        };
        let app = App::new(fixture.path().join("store"), cfg.clone()).unwrap();
        let mut worker = app
            .db
            .create(db::ProjectInput {
                name: "Plain worker".into(),
                agent: "pi".into(),
                chat_id: String::new(),
                path: workspace.to_string_lossy().into_owned(),
                native_session: String::new(),
                extra_args: vec![],
            })
            .await
            .unwrap();
        worker.generation = "fixture-worker".into();
        worker.mcp_token.clear();
        worker.terminal = Some("fixture-terminal".into());
        worker.terminal_pid = Some(8420);
        worker.ready = true;
        worker.execution = json!({"backend":"legacy","workspace_id":"w1","pane_id":"w1:p2",
            "terminal_id":"fixture-terminal","managed_name":"fixture-managed","generation":worker.generation,
            "shell_pid":8420,"launch_permit":fixture.path().join("permit"),"worker_program":"pi"});
        let run = app.db.sync(|c| {
            c.execute("INSERT INTO work_tasks(id,project_id,title,instructions,status,created_at,updated_at)
                VALUES('task',?,'fixture','fixture','running',0,0)", [&worker.id])?;
            c.execute("INSERT INTO work_events(id,project_id,task_id,source,source_id,payload,status,created_at,updated_at)
                VALUES('event',?,'task','manager_worker','fixture',?,'submitting',0,0)", params![worker.id,
                    json!({"target_generation":worker.generation,"expected_agent":"pi","instructions":"Write the fixture result"}).to_string()])?;
            c.execute("INSERT INTO work_runs(id,project_id,task_id,event_id,generation,status,started_at,updated_at)
                VALUES('run',?,'task','event',?,'submitting',0,0)", params![worker.id,worker.generation])?;
            work::run(c,&worker.id,"run")
        }).unwrap();
        let result = result_path(
            Path::new(&worker.path),
            &worker.id,
            &worker.generation,
            &run.id,
        )
        .unwrap();
        let task = result.with_file_name("TASK.md");
        let mock = fixture.path().join("pi-mock");
        fs::write(&mock, r#"#!/bin/sh
test "$#" -eq 2 || exit 21
grep -q 'Write the fixture result' "$1" || exit 22
printf 'Status: success\n\n## Summary\nBuilt the fixture\n\n## Changes\nNone\n\n## Evidence\nNone\n' > "$2.new"
mv "$2.new" "$2"
"#).unwrap();
        let seq = Arc::new(AtomicI64::new(5));
        let server_seq = seq.clone();
        let tokens = json!({"hfb_owner":"dauerbot","hfb_project":worker.id,"hfb_generation":worker.generation,"hfb_execution":"fixture-managed"});
        let listener = UnixListener::bind(herdr::socket_path(&cfg).unwrap()).unwrap();
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let mut io = BufReader::new(stream);
                let mut text = String::new();
                if io.read_line(&mut text).await.unwrap_or(0) == 0 {
                    continue;
                }
                let request: Value = serde_json::from_str(&text).unwrap();
                let args = &request["params"];
                let response = match request["method"].as_str().unwrap() {
                    "pane.get" => {
                        json!({"pane":{"pane_id":"w1:p2","terminal_id":"fixture-terminal","workspace_id":"w1","tokens":tokens}})
                    }
                    "agent.get" => {
                        json!({"agent":{"agent":"pi","agent_status":"idle","state_change_seq":server_seq.load(Ordering::SeqCst)}})
                    }
                    "pane.process_info" => {
                        json!({"process_info":{"shell_pid":8420,"foreground_processes":[{"name":"pi","argv":["pi"]}]}})
                    }
                    "pane.read" => json!({"read":{"text":"Fixture result written"}}),
                    "pane.send_input" => {
                        assert_eq!(args["pane_id"], "w1:p2");
                        assert_eq!(args["keys"], json!(["Enter"]));
                        assert_eq!(args["text"], prompt(&task, &result, false).unwrap());
                        assert!(
                            std::process::Command::new("/bin/sh")
                                .args([mock.as_os_str(), task.as_os_str(), result.as_os_str()])
                                .env_clear()
                                .env("PATH", "/usr/bin:/bin")
                                .status()
                                .unwrap()
                                .success()
                        );
                        json!({})
                    }
                    other => panic!("Unexpected fixture RPC {other}"),
                };
                io.get_mut()
                    .write_all(
                        format!("{}\n", json!({"id":request["id"],"result":response})).as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });
        assert!(dispatch(&app, &cfg, &worker, &run).await.unwrap());
        app.db
            .sync(|c| {
                c.execute(
                    "UPDATE work_runs SET updated_at=? WHERE id='run'",
                    [db::now() - 3000],
                )?;
                Ok(())
            })
            .unwrap();
        let observed = herdr::observe(&cfg, &worker).await.unwrap();
        collect(&app, &cfg, &worker, Some(&observed)).await.unwrap();
        assert_eq!(
            app.db
                .sync(|c| work::run(c, &worker.id, "run"))
                .unwrap()
                .status,
            "submitted"
        );
        let result = result_path(
            Path::new(&worker.path),
            &worker.id,
            &worker.generation,
            "run",
        )
        .unwrap();
        let late = result.with_file_name("result-fixture-delayed.md");
        std::fs::rename(&result, &late).unwrap();
        seq.store(6, Ordering::SeqCst);
        let observed = herdr::observe(&cfg, &worker).await.unwrap();
        collect(&app, &cfg, &worker, Some(&observed)).await.unwrap();
        let event = app
            .db
            .sync(|c| work::event(c, &worker.id, "event"))
            .unwrap();
        assert_eq!(event.payload["worker_result"]["status"], "result_missing");
        std::fs::rename(&late, &result).unwrap();
        collect(&app, &cfg, &worker, Some(&observed)).await.unwrap();
        let event = app
            .db
            .sync(|c| work::event(c, &worker.id, "event"))
            .unwrap();
        assert_eq!(event.status, "delivered");
        let reported = &event.payload["worker_result"];
        assert_eq!(reported["reported_status"], "ready");
        assert_eq!(reported["semantic_task_success"], "unconfirmed");
        assert_eq!(reported["terminal_excerpt"], "Fixture result written");
        app.db.sync(|c| {
            c.execute("INSERT INTO manager_workers(generation,project_id,agent,token,state,created_at,execution)
                VALUES(?,?,'pi','','unavailable',0,'{}')", params![worker.generation,worker.id])?;
            for index in 0..34 {
                let event = format!("late-event-{index}");
                let run = format!("late-run-{index}");
                c.execute("INSERT INTO work_events(id,project_id,task_id,source,source_id,payload,status,created_at,updated_at)
                    SELECT ?,project_id,task_id,'manager_worker',?,?,'uncertain',0,0 FROM work_events WHERE id='event'",
                    params![event,event,json!({"worker_result":{"run_id":run,"status":"result_missing"}}).to_string()])?;
                c.execute("INSERT INTO work_runs(id,project_id,task_id,event_id,generation,status,started_at,updated_at)
                    SELECT ?,project_id,task_id,id,?,'uncertain',0,0 FROM work_events WHERE id=?",
                    params![run,worker.generation,event])?;
            }
            assert_eq!(pending_results(c,&worker)?.len(),12);
            assert_eq!(pending_results(c,&worker)?[0].run,"late-run-12");
            assert_eq!(pending_results(c,&worker)?[0].run,"late-run-24");
            assert_eq!(pending_results(c,&worker)?[0].run,"late-run-0");
            Ok(())
        }).unwrap();
        let oldest = result_path(
            Path::new(&worker.path),
            &worker.id,
            &worker.generation,
            "late-run-0",
        )
        .unwrap();
        fs::create_dir_all(oldest.parent().unwrap()).unwrap();
        fs::copy(&result, &oldest).unwrap();
        let parent = app.db.project(&worker.id).await.unwrap();
        for _ in 0..3 {
            manager_workers::reconcile(&app, &parent).await.unwrap();
        }
        app.db
            .sync(|c| {
                let oldest = work::event(c, &worker.id, "late-event-0")?;
                assert_eq!(oldest.status, "uncertain");
                assert_eq!(oldest.payload["worker_result"]["status"], "reported");
                let reported: bool = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM manager_inputs
                     WHERE project_id=? AND json_extract(payload,'$.run_id')='late-run-0'
                       AND json_extract(payload,'$.worker_report.status')='reported')",
                    [&worker.id],
                    |row| row.get(0),
                )?;
                assert!(
                    reported,
                    "An old attempt must notify Manager when its file arrives"
                );
                assert!(manager_workers::authorize(c, &parent, &worker.generation, true).is_err());
                Ok(())
            })
            .unwrap();
        let ticket = app.db.sync(|c| {
            let ticket = crate::tickets::create(c, &parent, "local:default", "Question fixture", "event")?;
            crate::tickets::working(c, &ticket.id, &worker.generation, db::now())?;
            c.execute("UPDATE work_runs SET ticket_id=? WHERE id='run'", [&ticket.id])?;
            let event = work::event(c, &parent.id, "event")?;
            let run = work::run(c, &parent.id, "run")?;
            record_report(c, event, &run, json!({
                "status":"reported","reported_status":"human_action","question":"Which branch?","run_id":"run"
            }), &[])?;
            assert_eq!(crate::tickets::get(c, &parent.id, "local:default", &ticket.id)?.stage, "waiting_human");
            Ok(ticket)
        }).unwrap();
        // The same RESULT.md was replaced after the question, with the run
        // already settled. The collector must publish the new terminal stage.
        for _ in 0..4 {
            collect(&app, &cfg, &worker, None).await.unwrap();
        }
        app.db.sync(|c| {
            let updated = crate::tickets::get(c, &parent.id, "local:default", &ticket.id)?;
            assert_eq!(updated.stage, "ready");
            assert!(updated.question.is_none());
            let notifications: i64 = c.query_row(
                "SELECT count(*) FROM manager_inputs WHERE json_extract(payload,'$.ticket_id')=?
                 AND json_extract(payload,'$.worker_report.reported_status') IN ('human_action','ready')",
                [&ticket.id], |r| r.get(0),
            )?;
            assert_eq!(notifications, 2);
            Ok(())
        }).unwrap();
        server.abort();
    }

    #[test]
    fn task_directories_reject_symlinks_and_result_release_requires_fresh_sequence() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(dir.path(), dir.path().join(".dauerbot")).unwrap();
        assert!(open_task_dir(dir.path(), "project", "worker", "attempt", true).is_err());
        assert!(parse_result("Status: success\n").is_none());
        assert!(!can_release(
            Some(&json!({"status":{"state":"idle"}})),
            None,
            false
        ));
        assert!(!can_release(
            Some(&json!({"status":{"state":"idle"},"state_change_seq":4})),
            Some(4),
            true
        ));
        assert!(!can_release(
            Some(&json!({"status":{"state":"working"}})),
            None,
            true
        ));
        assert!(can_release(
            Some(&json!({"status":{"state":"unknown"}})),
            None,
            true
        ));
    }
}
