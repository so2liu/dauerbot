use crate::{db, db::Project, work};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Value, json};

const STOP_REASON: &str = "Stopped by user/ticket stop";

#[derive(Serialize)]
pub(crate) struct Ticket {
    pub id: String,
    pub channel: String,
    pub title: String,
    pub origin_event_id: String,
    pub state: String,
    pub stage: String,
    pub work_dir: String,
    pub worker_generation: Option<String>,
    pub question: Option<String>,
    pub last_error: Option<String>,
}

const FIELDS: &str = "id,title,origin_event_id,state,stage,work_dir,worker_generation,question,last_error,channel_id";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Ticket> {
    Ok(Ticket {
        id: r.get(0)?,
        channel: r.get(9)?,
        title: r.get(1)?,
        origin_event_id: r.get(2)?,
        state: r.get(3)?,
        stage: r.get(4)?,
        work_dir: r.get(5)?,
        worker_generation: r.get(6)?,
        question: r.get(7)?,
        last_error: r.get(8)?,
    })
}

pub(crate) fn migrate(c: &Connection) -> Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS tickets(
            id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            channel_id TEXT NOT NULL,
            title TEXT NOT NULL,
            origin_event_id TEXT NOT NULL,
            state TEXT NOT NULL CHECK(state IN ('open','ended','stopped')),
            stage TEXT NOT NULL CHECK(stage IN ('queued','working','waiting_human','ready','blocked','failed','idle','stopped')),
            work_dir TEXT NOT NULL,
            worker_generation TEXT,
            question TEXT,
            last_error TEXT,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS ticket_subscriptions(
            ticket_id TEXT NOT NULL REFERENCES tickets(id) ON DELETE CASCADE,
            thread_key TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            PRIMARY KEY(ticket_id,thread_key)
        );
        CREATE INDEX IF NOT EXISTS ticket_subscriptions_thread ON ticket_subscriptions(thread_key);
        CREATE INDEX IF NOT EXISTS tickets_project_channel ON tickets(project_id,channel_id,updated_at);",
    )?;
    let has_ticket: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('work_runs') WHERE name='ticket_id')",
        [],
        |r| r.get(0),
    )?;
    if !has_ticket {
        c.execute("ALTER TABLE work_runs ADD COLUMN ticket_id TEXT", [])?;
    }
    c.execute_batch(
        "CREATE INDEX IF NOT EXISTS work_runs_ticket ON work_runs(ticket_id);
         CREATE INDEX IF NOT EXISTS ticket_work_events ON work_events(json_extract(payload,'$.ticket_id'))
            WHERE source='manager_worker' AND json_valid(payload);",
    )?;
    Ok(())
}

pub(crate) fn get(c: &Connection, project: &str, channel: &str, id: &str) -> Result<Ticket> {
    c.query_row(
        &format!("SELECT {FIELDS} FROM tickets WHERE id=? AND project_id=? AND channel_id=?"),
        params![id, project, channel],
        row,
    )
    .optional()?
    .context("Ticket not found in this channel")
}

pub(crate) fn by_project(c: &Connection, project: &str, id: &str) -> Result<Ticket> {
    c.query_row(
        &format!("SELECT {FIELDS} FROM tickets WHERE id=? AND project_id=?"),
        params![id, project],
        row,
    )
    .optional()?
    .context("Ticket not found in this project")
}

pub(crate) fn list(c: &Connection, project: &str, channel: &str) -> Result<Vec<Ticket>> {
    Ok(c.prepare(&format!(
        "SELECT {FIELDS} FROM tickets WHERE project_id=? AND channel_id=? ORDER BY updated_at DESC,rowid DESC LIMIT 24"
    ))?
    .query_map(params![project, channel], row)?
    .collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn create(
    c: &Connection,
    p: &Project,
    channel: &str,
    title: &str,
    origin: &str,
) -> Result<Ticket> {
    let id = db::id();
    let dir = format!(".dauerbot/tickets/{id}");
    crate::worker_task::create_ticket_dir(p.path.as_ref(), &id)?;
    c.execute(
        "INSERT INTO tickets(id,project_id,channel_id,title,origin_event_id,state,stage,work_dir,created_at,updated_at)
         VALUES(?,?,?,?,?,'open','queued',?,?,?)",
        params![id, p.id, channel, title, origin, dir, db::now(), db::now()],
    )?;
    get(c, &p.id, channel, &id)
}

/// Prefer the native thread ID. The root remains an alias when Feishu first
/// assigns a thread ID to a reply to an existing root message.
pub(crate) fn feishu_keys(source: &Value, message_id: &str) -> Vec<String> {
    let Some(chat) = source["chat_id"].as_str().filter(|id| !id.is_empty()) else {
        return Vec::new();
    };
    let thread = source["thread_id"].as_str().filter(|id| !id.is_empty());
    let root = source["root_id"].as_str().filter(|id| !id.is_empty());
    thread
        .map(|id| format!("feishu:thread:{chat}:{id}"))
        .into_iter()
        .chain(
            root.or_else(|| (!message_id.is_empty()).then_some(message_id))
                .map(|id| format!("feishu:root:{chat}:{id}")),
        )
        .collect()
}

pub(crate) fn keys(event: &work::Event, channel: &str) -> Vec<String> {
    if event.source == "feishu" {
        feishu_keys(&event.payload["attachment"]["source"], &event.source_id)
    } else {
        vec![format!("local:{channel}:{}", event.id)]
    }
}

pub(crate) fn subscribed(
    c: &Connection,
    project: &str,
    channel: &str,
    keys: &[String],
) -> Result<Vec<Ticket>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    Ok(c.prepare(&format!(
        "SELECT {FIELDS} FROM tickets WHERE project_id=? AND channel_id=? AND state!='stopped'
         AND id IN (SELECT ticket_id FROM ticket_subscriptions WHERE thread_key IN (SELECT value FROM json_each(?)))
         ORDER BY rowid"
    ))?
    .query_map(params![project, channel, json!(keys).to_string()], row)?
    .collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn subscribe(c: &Connection, id: &str, keys: &[String]) -> Result<()> {
    for key in keys {
        c.execute(
            "INSERT OR IGNORE INTO ticket_subscriptions(ticket_id,thread_key,created_at) VALUES(?,?,?)",
            params![id, key, db::now()],
        )?;
    }
    Ok(())
}

pub(crate) fn agent(c: &Connection, id: &str) -> Result<String> {
    Ok(c.query_row(
        "SELECT json_extract(payload,'$.expected_agent') FROM work_events
         WHERE source='manager_worker' AND json_valid(payload) AND json_extract(payload,'$.ticket_id')=?
         ORDER BY rowid DESC LIMIT 1",
        [id], |r| r.get(0),
    )?)
}

pub(crate) fn queued(c: &Connection, id: &str) -> Result<()> {
    ensure!(c.execute(
        "UPDATE tickets SET state='open',stage=CASE WHEN stage='working' THEN stage ELSE 'queued' END,
         question=NULL,last_error=NULL,updated_at=? WHERE id=? AND state!='stopped'",
        params![db::now(), id],
    )? == 1, "Ticket {id} is stopped");
    Ok(())
}

pub(crate) fn working(c: &Connection, id: &str, generation: &str, now: i64) -> Result<()> {
    ensure!(
        c.execute(
            "UPDATE tickets SET state='open',stage='working',worker_generation=?,question=NULL,
         last_error=NULL,updated_at=? WHERE id=? AND state!='stopped'",
            params![generation, now, id],
        )? == 1,
        "Ticket {id} is stopped"
    );
    Ok(())
}

pub(crate) fn report(
    c: &Connection,
    id: &str,
    stage: &str,
    question: Option<&str>,
    error: Option<&str>,
) -> Result<()> {
    c.execute(
        "UPDATE tickets SET state=CASE WHEN ?1='ready' THEN 'ended' ELSE 'open' END,
         stage=?1,question=?2,last_error=?3,updated_at=?4 WHERE id=?5 AND state!='stopped'",
        params![stage, question, error, db::now(), id],
    )?;
    Ok(())
}

pub(crate) fn direct_delivery(
    c: &Connection,
    project: &str,
    origin: &str,
) -> Result<Option<String>> {
    Ok(c.query_row(
        "SELECT t.id FROM work_events e
         JOIN tickets t ON t.id=json_extract(e.payload,'$.ticket_id') AND t.project_id=e.project_id
         WHERE e.project_id=? AND e.source='manager_worker' AND json_extract(e.payload,'$.origin_event_id')=?
         AND json_extract(e.payload,'$.direct_follow_up')=1 AND json_extract(e.payload,'$.handed_back') IS NULL
         AND t.state!='stopped' ORDER BY e.rowid LIMIT 1",
        params![project, origin], |r| r.get(0),
    ).optional()?)
}

pub(crate) fn stop_project(c: &Connection, project: &str) -> Result<()> {
    let open = c
        .prepare(&format!(
            "SELECT {FIELDS} FROM tickets WHERE project_id=? AND state='open'"
        ))?
        .query_map([project], row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for ticket in open {
        stop(c, &ticket)?;
    }
    Ok(())
}

/// Caller holds the project lock. Return the exact generation that still owns
/// the native turn, including a cancelled run whose close is unverified.
pub(crate) fn stop(c: &Connection, ticket: &Ticket) -> Result<(usize, Option<String>)> {
    let owned: Option<(String, String)> = c.query_row(
        &format!("SELECT r.generation,r.id FROM work_runs r JOIN manager_workers w ON w.generation=r.generation
         WHERE r.ticket_id=? AND r.generation=? AND w.state!='closed'
         AND r.rowid=(SELECT MAX(rowid) FROM work_runs WHERE generation=r.generation)
         AND (r.status IN ('submitting','submitted','running','uncertain')
             OR {}
             OR (r.status='cancelled' AND w.state='stopping'))", work::REPORTED_WORKER_TURN_SQL),
        params![ticket.id, ticket.worker_generation], |r| Ok((r.get(0)?,r.get(1)?)),
    ).optional()?;
    if let Some((generation, _)) = &owned {
        c.execute(
            "UPDATE manager_workers SET state='stopping' WHERE generation=?",
            [generation],
        )?;
        // The seat may already be reserved for another ticket whose input has
        // not been submitted. Reassign that input after closing this seat.
        c.execute(
            "UPDATE work_events SET payload=json_remove(payload,'$.target_generation') WHERE source='manager_worker'
             AND status='worker_waiting' AND json_extract(payload,'$.target_generation')=?",
            [generation],
        )?;
    }
    let owning_run = owned.as_ref().map(|(_, run)| run);
    let now = db::now();
    c.execute(
        "UPDATE tickets SET state='stopped',stage='stopped',question=NULL,last_error=NULL,updated_at=? WHERE id=?",
        params![now, ticket.id],
    )?;
    let runs = c.execute(
        "UPDATE work_runs SET status='cancelled',error=?,finished_at=?,updated_at=? WHERE ticket_id=?
         AND (status IN ('queued','submitting','submitted','running','uncertain','failed','interrupted')
              OR (id=? AND status='settled'))",
        params![STOP_REASON, now, now, ticket.id, owning_run],
    )?;
    c.execute(
        "UPDATE work_events SET status='cancelled',error=?,updated_at=? WHERE source='manager_worker'
         AND json_valid(payload) AND json_extract(payload,'$.ticket_id')=?
         AND (status IN ('queued','worker_waiting','submitting','submitted','acknowledged','uncertain','failed')
              OR (status='delivered' AND id=(SELECT event_id FROM work_runs WHERE id=?)))",
        params![STOP_REASON, now, ticket.id, owning_run],
    )?;
    c.execute(
        "UPDATE work_tasks SET status='cancelled',updated_at=? WHERE id IN (
            SELECT task_id FROM work_events WHERE source='manager_worker' AND json_valid(payload)
            AND json_extract(payload,'$.ticket_id')=? AND status='cancelled')",
        params![now, ticket.id],
    )?;
    Ok((runs, owned.map(|(generation, _)| generation)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v0619_work_run_schema_keeps_existing_attempts() -> Result<()> {
        let c = Connection::open_in_memory()?;
        c.execute_batch(
            "CREATE TABLE projects(id TEXT PRIMARY KEY);
             CREATE TABLE work_events(source TEXT,payload TEXT);
             CREATE TABLE work_runs(
                 id TEXT PRIMARY KEY,project_id TEXT NOT NULL,task_id TEXT NOT NULL,event_id TEXT NOT NULL,
                 generation TEXT NOT NULL,status TEXT NOT NULL,outcome TEXT NOT NULL DEFAULT '',
                 summary TEXT NOT NULL DEFAULT '',error TEXT NOT NULL DEFAULT '',started_at INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL,finished_at INTEGER,native_seq INTEGER
             );
             INSERT INTO work_runs(id,project_id,task_id,event_id,generation,status,started_at,updated_at,native_seq)
                VALUES('legacy','project','task','event','seat','uncertain',10,11,9);",
        )?;
        for _ in 0..2 {
            migrate(&c)?;
        }
        let run = work::run(&c, "project", "legacy")?;
        assert_eq!(run.status, "uncertain");
        assert!(run.ticket_id.is_none());
        let count: i64 = c.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name IN ('tickets','ticket_subscriptions')",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(count, 2);
        Ok(())
    }
}
