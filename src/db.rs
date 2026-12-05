use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub(crate) fn validate_out_anchor(
    c: &Connection,
    project: &str,
    app_id: &str,
    to: &str,
    anchor: &str,
) -> Result<()> {
    anyhow::ensure!(
        anchor.starts_with("om_")
            && anchor.len() <= 200
            && anchor
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
        "Provide a valid reply_to_message_id from trusted message metadata"
    );
    // The reply endpoint ignores `to`; check one existing source/receipt so
    // an accidental anchor cannot silently send into another conversation.
    let known: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM messages WHERE project_id=?
         AND json_extract(attachment,'$.bot_app_id')=? AND (
          (direction='in' AND (source_id=? OR json_extract(attachment,'$.source.root_id')=?
            OR json_extract(attachment,'$.source.parent_id')=?) AND (
            json_extract(attachment,'$.source.chat_id')=? OR (
              json_extract(attachment,'$.source.chat_type')='p2p' AND
              json_extract(attachment,'$.source.sender.open_id')=?))) OR
          (direction='out' AND json_extract(attachment,'$.sent_message_id')=? AND (
            json_extract(attachment,'$.to')=? OR json_extract(attachment,'$.sent_chat_id')=?))))",
        params![
            project, app_id, anchor, anchor, anchor, to, to, anchor, to, to
        ],
        |r| r.get(0),
    )?;
    anyhow::ensure!(
        known,
        "reply_to_message_id must belong to this project's bot and the explicit to recipient; use the original chat ID and its trusted discussion anchor"
    );
    Ok(())
}

/// Store the Agent's explicit destination and optional reply anchor unchanged.
/// Callers authorize the current session inside this same database operation.
pub(crate) fn enqueue_out_request(
    c: &Connection,
    project: &str,
    app_id: &str,
    request_id: &str,
    content: &str,
    mut attachment: serde_json::Value,
) -> Result<String> {
    use serde_json::{Value, json};
    anyhow::ensure!(
        !request_id.is_empty() && request_id.len() <= 200,
        "request_id must contain 1 to 200 characters"
    );
    if attachment["reply_to_message_id"].is_null()
        && let Some(object) = attachment.as_object_mut()
    {
        object.remove("reply_to_message_id");
    }
    let to = attachment["to"].as_str().context("Provide a recipient")?;
    crate::feishu::recipient_type(to)?;
    let previous: Option<(String, String, String)> = c
        .query_row(
            "SELECT id,content,attachment FROM messages
         WHERE project_id=? AND direction='out' AND source_id=?",
            params![project, request_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if previous.is_none()
        && let Some(anchor) = attachment["reply_to_message_id"].as_str()
    {
        validate_out_anchor(c, project, app_id, to, anchor)?;
    }
    attachment["bot_app_id"] = json!(app_id);
    if let Some((id, saved_content, raw)) = previous {
        let mut saved: Value = serde_json::from_str(&raw)?;
        if let Some(object) = saved.as_object_mut() {
            for key in [
                "sent_message_id",
                "sent_chat_id",
                "sent_thread_id",
                "sent_root_id",
                "discussion_root",
                "resolved_reply_to_message_id",
            ] {
                object.remove(key);
            }
        }
        anyhow::ensure!(
            saved_content == content && saved == attachment,
            "This request_id refers to different content, recipient or reply anchor; use a new ID"
        );
        return Ok(id);
    }
    let key = id();
    c.execute(
        "INSERT INTO messages(id,project_id,direction,source_id,content,status,attachment,created_at,updated_at)
         VALUES(?,?,'out',?,?,'pending',?,?,?)",
        params![key,project,request_id,content,attachment.to_string(),now(),now()],
    )?;
    Ok(key)
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
pub fn id() -> String {
    Uuid::new_v4().to_string()
}

#[derive(Clone)]
pub struct Db(Arc<Mutex<Connection>>);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub path: String,
    pub agent: String,
    pub chat_id: String,
    pub paused: bool,
    #[serde(default)]
    pub debug_mode: bool,
    pub terminal: Option<String>,
    pub terminal_pid: Option<i64>,
    pub generation: String,
    pub ready: bool,
    pub execution: serde_json::Value,
    pub native_session: String,
    pub extra_args: Vec<String>,
    pub created_at: i64,
    #[serde(skip_serializing)]
    pub mcp_token: String,
}

#[derive(Debug, Deserialize)]
pub struct ProjectInput {
    pub name: String,
    #[serde(default)]
    pub path: String,
    #[serde(default = "default_agent")]
    pub agent: String,
    #[serde(default)]
    pub chat_id: String,
    #[serde(default)]
    pub native_session: String,
    #[serde(default)]
    pub extra_args: Vec<String>,
}
fn default_agent() -> String {
    "codex".into()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    pub project_id: String,
    pub direction: String,
    pub source_id: String,
    pub content: String,
    pub status: String,
    pub error: String,
    pub attempts: i64,
    pub attachment: serde_json::Value,
    pub created_at: i64,
    pub updated_at: i64,
}

pub(crate) fn project_by_key(c: &Connection, key: &str) -> Result<Project> {
    c.query_row(
        &format!("SELECT {PROJECT} FROM projects WHERE id=?1 OR name=?1"),
        [key],
        project,
    )
    .context("Project not found")
}
fn project(row: &rusqlite::Row<'_>) -> rusqlite::Result<Project> {
    Ok(Project {
        id: row.get(0)?,
        name: row.get(1)?,
        path: row.get(2)?,
        agent: row.get(3)?,
        chat_id: row.get(4)?,
        paused: row.get(5)?,
        terminal: row.get(6)?,
        terminal_pid: row.get(7)?,
        generation: row.get(8)?,
        ready: row.get(9)?,
        native_session: row.get(10)?,
        extra_args: serde_json::from_str(&row.get::<_, String>(11)?).unwrap_or_default(),
        created_at: row.get(12)?,
        mcp_token: row.get(13)?,
        execution: serde_json::from_str(&row.get::<_, String>(14)?).unwrap_or_default(),
        debug_mode: row.get(15)?,
    })
}
const PROJECT: &str = "id,name,path,agent,chat_id,paused,terminal,terminal_pid,generation,ready,native_session,extra_args,created_at,mcp_token,execution,debug_mode";
fn message(row: &rusqlite::Row<'_>) -> rusqlite::Result<Message> {
    Ok(Message {
        id: row.get(0)?,
        project_id: row.get(1)?,
        direction: row.get(2)?,
        source_id: row.get(3)?,
        content: row.get(4)?,
        status: row.get(5)?,
        error: row.get(6)?,
        attempts: row.get(7)?,
        attachment: serde_json::from_str(&row.get::<_, String>(8)?).unwrap_or_default(),
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}
const MESSAGE: &str = "id,project_id,direction,source_id,content,status,error,attempts,attachment,created_at,updated_at";

#[allow(clippy::too_many_arguments)]
fn ingest_message(
    c: &Connection,
    project: &str,
    app_id: &str,
    chat: &str,
    source: &str,
    content: &str,
    attachment: &serde_json::Value,
    routed: bool,
) -> Result<Option<String>> {
    let tx = c.unchecked_transaction()?;
    let bound: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM project_bots WHERE project_id=? AND app_id=?)",
        params![project, app_id],
        |r| r.get(0),
    )?;
    anyhow::ensure!(
        bound,
        "The receiving bot is no longer bound to this project"
    );
    if routed && tx.query_row("SELECT EXISTS(SELECT 1 FROM feishu_group_intake WHERE project_id=? AND app_id=? AND source_id=? AND status='cancelled')",params![project,app_id,source],|r|r.get::<_,bool>(0))? {tx.commit()?;return Ok(None);}
    if routed && tx.query_row("SELECT EXISTS(SELECT 1 FROM messages WHERE project_id=? AND direction='in' AND source_id=?)",params![project,source],|r|r.get::<_,bool>(0))? {tx.commit()?;return Ok(None);}
    // Preserve the first undecided native payload across event retries.
    let original: Option<(String, String, String)> = if routed {
        tx.query_row("SELECT chat_id,content,attachment FROM feishu_group_intake WHERE project_id=? AND app_id=? AND source_id=?",params![project,app_id,source],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?
    } else {
        None
    };
    let original_attachment = original
        .as_ref()
        .map(|(_, _, raw)| serde_json::from_str::<serde_json::Value>(raw))
        .transpose()?;
    let chat = original.as_ref().map(|row| row.0.as_str()).unwrap_or(chat);
    let content = original
        .as_ref()
        .map(|row| row.1.as_str())
        .unwrap_or(content);
    let attachment = original_attachment.as_ref().unwrap_or(attachment);
    let decision = if routed {
        crate::group_ingress::classify(&tx, project, app_id, chat, attachment)?
    } else {
        crate::group_ingress::Decision::Accept
    };
    if decision == crate::group_ingress::Decision::Ignore {
        tx.execute(
            "DELETE FROM feishu_group_intake WHERE project_id=? AND app_id=? AND source_id=?",
            params![project, app_id, source],
        )?;
        tx.commit()?;
        return Ok(None);
    }
    if decision == crate::group_ingress::Decision::AwaitIdentity {
        let reason = "identity";
        tx.execute("INSERT OR IGNORE INTO feishu_group_intake(project_id,app_id,chat_id,source_id,content,attachment,created_at,reason) VALUES(?,?,?,?,?,?,?,?)",params![project,app_id,chat,source,content,attachment.to_string(),now(),reason])?;
        tx.execute("UPDATE feishu_group_intake SET reason=? WHERE project_id=? AND app_id=? AND source_id=? AND status='pending'",params![reason,project,app_id,source])?;
        tx.commit()?;
        return Ok(None);
    }
    let mut attachment = attachment.clone();
    attachment["bot_app_id"] = serde_json::json!(app_id);
    {
        let kind = attachment["source"]["chat_type"]
            .as_str()
            .unwrap_or("unknown");
        tx.execute("INSERT INTO conversations(project_id,chat_id,kind,seen_at,preview) VALUES(?,?,?,?,?) ON CONFLICT(project_id,chat_id) DO UPDATE SET seen_at=excluded.seen_at,preview=excluded.preview,kind=CASE WHEN excluded.kind='unknown' THEN conversations.kind ELSE excluded.kind END",params![project,chat,kind,now(),content.chars().take(96).collect::<String>()])?;
        if routed {
            attachment["source"]["group_admission"] = serde_json::json!(match decision {
                crate::group_ingress::Decision::OwnMention => "own_mention",
                crate::group_ingress::Decision::MentionAll => "mention_all",
                _ => "topic",
            });
        }
    }
    if routed
        && let Some(parent) = attachment["source"]["parent_id"]
            .as_str()
            .filter(|parent| !parent.is_empty())
    {
        let cached = if parent == source {
            None
        } else {
            crate::feishu::cached_quote(&tx, project, app_id, chat, parent)?
        };
        if let Some(quote) = cached {
            attachment["quoted_message"] = quote;
        } else {
            attachment["quote_pending"] = serde_json::json!(true);
        }
    }
    if routed
        && attachment["source"]["chat_type"] == "group"
        && attachment["source"]["parent_id"].as_str().unwrap_or_default().is_empty()
        && crate::feishu::attachment_resources(&attachment, source).is_empty()
        && crate::feishu::bare_mention(content, &attachment["source"]["mentions"])
    {
        attachment["preceding_pending"] = serde_json::json!(true);
    }
    let key = id();
    let inserted=tx.execute("INSERT OR IGNORE INTO messages(id,project_id,direction,source_id,content,status,attachment,created_at,updated_at) VALUES(?,?,'in',?,?,'queued',?,?,?)",params![key,project,source,content,attachment.to_string(),now(),now()])?;
    if inserted == 1 && attachment["daemon_control"] == "model" {
        crate::model_control::journal_source(
            &tx,
            project,
            app_id,
            chat,
            source,
            content,
            &attachment,
        )?;
    }
    if routed {
        tx.execute(
            "DELETE FROM feishu_group_intake WHERE project_id=? AND app_id=? AND source_id=?",
            params![project, app_id, source],
        )?;
    }
    let result = (inserted == 1).then_some(key);
    tx.commit()?;
    Ok(result)
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_mode(path, true)
    }
    /// Open only after journal authorization and predecessor drain.
    pub fn open_handover(path: &Path) -> Result<Self> {
        Self::open_mode(path, false)
    }
    fn open_mode(path: &Path, recover: bool) -> Result<Self> {
        let conn = Connection::open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        let schema: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        anyhow::ensure!(
            schema <= 7,
            "This data directory requires a newer Dauerbot version"
        );
        anyhow::ensure!(
            schema == 0 || schema >= 4,
            "Migrate this pre-refactor data directory with Dauerbot 0.4.1 before upgrading"
        );
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;
        let migration = conn.unchecked_transaction()?;
        migration.execute_batch("
            CREATE TABLE IF NOT EXISTS projects (
              id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, path TEXT NOT NULL, agent TEXT NOT NULL,
              chat_id TEXT NOT NULL DEFAULT '', paused INTEGER NOT NULL DEFAULT 0,
              terminal TEXT, terminal_pid INTEGER, generation TEXT NOT NULL DEFAULT '',
              ready INTEGER NOT NULL DEFAULT 0, native_session TEXT NOT NULL DEFAULT '',
              extra_args TEXT NOT NULL DEFAULT '[]', created_at INTEGER NOT NULL, mcp_token TEXT NOT NULL,
              execution TEXT NOT NULL DEFAULT 'null', debug_mode INTEGER NOT NULL DEFAULT 0);
            CREATE TABLE IF NOT EXISTS messages (
              id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id),
              direction TEXT NOT NULL, source_id TEXT NOT NULL, content TEXT NOT NULL,
              status TEXT NOT NULL, error TEXT NOT NULL DEFAULT '', attempts INTEGER NOT NULL DEFAULT 0,
              attachment TEXT NOT NULL DEFAULT '{}', created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
              UNIQUE(project_id,direction,source_id));
            CREATE INDEX IF NOT EXISTS message_pending ON messages(direction,status,created_at);
            CREATE INDEX IF NOT EXISTS message_project_time ON messages(project_id, created_at DESC);

        ")?;
        if schema == 4 {
            migration.execute_batch("DROP TABLE IF EXISTS archived_core_executions;")?;
        }
        // A stopped execution must never disable future message-triggered wakeup.
        // Keep explicit pauses, credentials and native conversation references.
        let has_enabled: bool = migration.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('projects') WHERE name='enabled')",
            [],
            |row| row.get(0),
        )?;
        if has_enabled {
            migration.execute_batch("ALTER TABLE projects DROP COLUMN enabled;")?;
        }
        let has_debug_mode: bool = migration.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('projects') WHERE name='debug_mode')",
            [],
            |row| row.get(0),
        )?;
        if !has_debug_mode {
            migration.execute_batch(
                "ALTER TABLE projects ADD COLUMN debug_mode INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        crate::conversation::migrate(&migration)?;
        // Even a drained v7 predecessor may have abandoned Manager effects
        // and preparation locks that its commit did not recover.
        crate::discussion::migrate(&migration, true)?;
        crate::bot::migrate(&migration)?;
        crate::group_ingress::migrate(&migration)?;
        if recover {
            migration.execute("UPDATE messages SET status='uncertain',error='The service exited during this operation; verify the result before retrying manually',updated_at=? WHERE status IN ('submitting','sending')", [now()])?;
        }
        crate::manager::migrate(&migration, true)?;
        crate::manager_workers::migrate(&migration)?;
        crate::work::migrate(&migration)?;
        crate::autonomy::migrate(&migration)?;
        crate::manager::migrate_queued(&migration)?;
        crate::handoff::migrate(&migration)?;
        crate::cli_switch::migrate(&migration, recover)?;
        crate::models::migrate(&migration)?;
        crate::model_control::migrate(&migration, recover)?;
        crate::feishu::recover_resource_preparation(&migration, true)?;
        migration.pragma_update(None, "user_version", 7)?;
        migration.commit()?;
        Ok(Self(Arc::new(Mutex::new(conn))))
    }
    pub fn sync<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("Database lock is poisoned"))?;
        f(&conn)
    }
    pub async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let db = self.clone();
        tokio::task::spawn_blocking(move || db.sync(f)).await?
    }
    pub async fn projects(&self) -> Result<Vec<Project>> {
        self.call(|c| {
            Ok(c.prepare(&format!(
                "SELECT {PROJECT} FROM projects ORDER BY created_at"
            ))?
            .query_map([], project)?
            .collect::<rusqlite::Result<_>>()?)
        })
        .await
    }
    pub async fn project(&self, key: &str) -> Result<Project> {
        let key = key.to_owned();
        self.call(move |c| {
            c.query_row(
                &format!("SELECT {PROJECT} FROM projects WHERE id=?1 OR name=?1"),
                [key],
                project,
            )
            .context("Project not found")
        })
        .await
    }
    pub async fn create(&self, input: ProjectInput) -> Result<Project> {
        self.create_project(input, false).await
    }
    pub(crate) async fn create_from_api(&self, input: ProjectInput) -> Result<Project> {
        self.create_project(input, true).await
    }
    async fn create_project(&self, mut input: ProjectInput, choose_mode: bool) -> Result<Project> {
        validate(&input)?;
        let requested = input.path.clone();
        let name = input.name.clone();
        let path = tokio::task::spawn_blocking(move || -> Result<_> {
            if requested.trim().is_empty() {
                crate::workspace::create(&name)
            } else {
                std::fs::canonicalize(&requested).context("Project directory does not exist")
            }
        })
        .await??;
        if !path.is_dir() {
            bail!("Project path must be a directory");
        }
        let key = id();
        let out = key.clone();
        self.call(move |c| {
            let tx = c.unchecked_transaction()?;
            let legacy_custom = input.agent == "custom" && input.extra_args.iter().any(|arg|
                arg.contains("{bridge_exe}") || arg.contains("{credentials}"));
            let automatic_default = choose_mode && !legacy_custom;
            let native = automatic_default && crate::manager::public_provider(&tx)?["configured"] != true;
            if automatic_default && !native {
                input.agent = "auto".into();
            } else if native && input.agent == "auto" {
                input.agent = default_agent();
            }
            tx.execute("INSERT INTO projects(id,name,path,agent,chat_id,native_session,extra_args,created_at,mcp_token) VALUES(?,?,?,?,?,?,?,?,?)",
            params![key,input.name.trim(),path.to_string_lossy(),input.agent,input.chat_id.trim(),input.native_session,serde_json::to_string(&input.extra_args)?,now(),id()])?;
            tx.execute("INSERT INTO manager_config(project_id,mode) VALUES(?,'manager')", [&key])?;
            if native {
                tx.execute("INSERT INTO standalone_projects(project_id) VALUES(?)", [&key])?;
            }
            crate::conversation::primary(&tx, &key, input.chat_id.trim(), "")?;
            tx.commit()?;
            Ok(())
        }).await?;
        self.project(&out).await
    }
    pub async fn update(&self, key: &str, input: ProjectInput) -> Result<Project> {
        validate(&input)?;
        let p = self.project(key).await?;
        if (p.agent == "auto") != (input.agent == "auto") {
            bail!("Use the execution mode control to change an automatic worker project");
        }
        let path = std::fs::canonicalize(&input.path)?;
        if !path.is_dir() {
            bail!("Project path must be a directory");
        }
        if p.terminal.is_some()
            && (p.path != path.to_string_lossy()
                || p.agent != input.agent
                || p.extra_args != input.extra_args)
        {
            bail!("Stop the session before changing the directory, agent, or launch arguments");
        }
        let out = p.id.clone();
        self.call(move |c| {
            let tx = c.unchecked_transaction()?;
            crate::conversation::primary(&tx, &p.id, input.chat_id.trim(), &p.chat_id)?;
            tx.execute("UPDATE projects SET name=?,path=?,agent=?,chat_id=?,native_session=?,extra_args=? WHERE id=?",
            params![input.name.trim(),path.to_string_lossy(),input.agent,input.chat_id.trim(),input.native_session,serde_json::to_string(&input.extra_args)?,p.id])?;
            tx.commit()?; Ok(())
        }).await?;
        self.project(&out).await
    }
    pub async fn pause(&self, key: &str, value: bool) -> Result<()> {
        let key = self.project(key).await?.id;
        self.call(move |c| {
            c.execute(
                "UPDATE projects SET paused=? WHERE id=?",
                params![value, key],
            )?;
            Ok(())
        })
        .await
    }
    pub async fn set_debug_mode(&self, key: &str, value: bool) -> Result<()> {
        let id = self.project(key).await?.id;
        self.call(move |c| {
            c.execute(
                "UPDATE projects SET debug_mode=? WHERE id=?",
                params![value, id],
            )?;
            Ok(())
        })
        .await
    }
    pub async fn set_session(
        &self,
        key: &str,
        terminal: Option<String>,
        pid: Option<i64>,
        generation: String,
    ) -> Result<()> {
        let key = key.to_owned();
        self.call(move |c| {
            c.execute(
                "UPDATE projects SET terminal=?,terminal_pid=?,generation=?,ready=0,execution=CASE WHEN ?1 IS NULL THEN 'null' ELSE execution END WHERE id=?",
                params![terminal, pid, generation, key],
            )?;
            Ok(())
        })
        .await
    }
    pub async fn save_execution(
        &self,
        key: &str,
        execution: serde_json::Value,
        generation: &str,
    ) -> Result<()> {
        let key = key.to_owned();
        let generation = generation.to_owned();
        self.call(move |c| {
            c.execute("UPDATE projects SET terminal=?,terminal_pid=?,generation=?,ready=0,execution=? WHERE id=?",
                params![execution["terminal_id"].as_str(),execution["shell_pid"].as_i64(),generation,execution.to_string(),key])?;
            Ok(())
        }).await
    }
    pub(crate) async fn observe_native(
        &self,
        key: &str,
        generation: &str,
        native: &str,
    ) -> Result<bool> {
        let key = key.to_owned();
        let generation = generation.to_owned();
        let native = native.to_owned();
        self.call(move|c|{
            let tx=c.unchecked_transaction()?;
            let changed=tx.execute("UPDATE projects SET native_session=?,execution=json_set(execution,'$.native_confirmed',json('true')) WHERE id=? AND generation=? AND terminal IS NOT NULL AND json_type(execution,'$.repair_lane') IS NULL",params![native,key,generation])?;
            if changed==1 {crate::work::set_native_session(&tx,&key,&generation,&native,now())?;}
            tx.commit()?;Ok(changed==1)
        }).await
    }
    pub async fn native_session(&self, key: &str, native: &str) -> Result<()> {
        let key = key.to_owned();
        let native = native.to_owned();
        self.call(move |c| {
            c.execute(
                "UPDATE projects SET native_session=?,
                 execution=CASE WHEN terminal IS NOT NULL AND execution!='null'
                   THEN json_set(execution,'$.native_confirmed',json('true')) ELSE execution END
                 WHERE id=? AND ?<>'' AND json_type(execution,'$.repair_lane') IS NULL",
                params![native, key, native],
            )?;
            Ok(())
        })
        .await
    }
    pub async fn switch_agent(&self, key: &str, agent: &str) -> Result<()> {
        anyhow::ensure!(
            ["codex", "claude", "pi", "agy"].contains(&agent),
            "Unsupported agent"
        );
        let key = self.project(key).await?.id;
        let agent = agent.to_owned();
        self.call(move |c| {
            let n = c.execute(
                "UPDATE projects SET agent=?,native_session='',extra_args='[]',generation='',ready=0
                 WHERE id=? AND terminal IS NULL",
                params![agent,key],
            )?;
            anyhow::ensure!(n == 1, "Stop the current agent before switching");
            Ok(())
        })
        .await
    }
    pub async fn ready(
        &self,
        key: &str,
        generation: &str,
        terminal: &str,
        native: &str,
    ) -> Result<()> {
        let (key, generation, terminal, native) = (
            key.to_owned(),
            generation.to_owned(),
            terminal.to_owned(),
            native.to_owned(),
        );
        self.call(move|c|{
            let n=c.execute("UPDATE projects SET ready=1,native_session=CASE WHEN ?1='' THEN native_session ELSE ?1 END,
                execution=CASE WHEN ?1!='' AND execution!='null' THEN json_set(execution,'$.native_confirmed',json('true')) ELSE execution END
                WHERE id=?2 AND generation=?3 AND terminal=?4 AND json_type(execution,'$.repair_lane') IS NULL",
                params![native,key,generation,terminal])?;
            if n!=1 {bail!("Session identity changed; reconnect MCP");} Ok(())
        }).await
    }
    /// The receiving Bot supplies the project; chat IDs are source metadata only.
    pub fn ingest_bot(
        &self,
        project: &str,
        app_id: &str,
        chat: &str,
        source: &str,
        content: &str,
        attachment: &serde_json::Value,
    ) -> Result<Option<String>> {
        self.sync(|c| ingest_message(c, project, app_id, chat, source, content, attachment, false))
    }
    pub(crate) fn ingest_routed_bot(
        &self,
        project: &str,
        app_id: &str,
        chat: &str,
        source: &str,
        content: &str,
        attachment: &serde_json::Value,
    ) -> Result<Option<String>> {
        self.sync(|c| ingest_message(c, project, app_id, chat, source, content, attachment, true))
    }

    pub async fn enqueue_out(
        &self,
        key: &str,
        source: &str,
        content: &str,
        attachment: serde_json::Value,
    ) -> Result<Message> {
        let (key, source, content) = (key.to_owned(), source.to_owned(), content.to_owned());
        let (k, s) = (key.clone(), source.clone());
        self.call(move|c|{c.execute("INSERT OR IGNORE INTO messages(id,project_id,direction,source_id,content,status,attachment,created_at,updated_at) VALUES(?,?,'out',?,?,'pending',?,?,?)",
            params![id(),key,source,content,serde_json::to_string(&attachment)?,now(),now()])?; Ok(())}).await?;
        self.call(move|c|Ok(c.query_row(&format!("SELECT {MESSAGE} FROM messages WHERE project_id=? AND direction='out' AND source_id=?"),params![k,s],message)?)).await
    }
    pub async fn messages(&self, key: &str) -> Result<Vec<Message>> {
        let key = key.to_owned();
        self.call(move|c|Ok(c.prepare(&format!("SELECT {MESSAGE} FROM messages WHERE project_id=? ORDER BY created_at DESC LIMIT 150"))?
            .query_map([key],message)?.collect::<rusqlite::Result<_>>()?)).await
    }
    pub async fn pending(&self, direction: &str) -> Result<Vec<Message>> {
        let direction = direction.to_owned();
        self.call(move|c|{
            // One head per project: a paused project's backlog must not starve other projects.
            let sql=if direction=="in"{
                format!("SELECT {MESSAGE} FROM messages WHERE rowid IN (SELECT MIN(rowid) FROM messages WHERE direction='in' AND status='queued' GROUP BY project_id) ORDER BY rowid")
            }else{
                // Deferred proposal cards should not use the rest of the outbox's delivery slots.
                format!("SELECT {MESSAGE} FROM messages WHERE direction='out' AND status='pending'
                  AND (json_type(attachment,'$.autonomy_publication_revision') IS NULL OR
                       NOT EXISTS(SELECT 1 FROM projects p WHERE p.id=messages.project_id AND NOT ({})))
                  AND (COALESCE(json_extract(attachment,'$.ticket_delivery'),0)=0
                       OR json_extract(attachment,'$.ticket_stopped')=1
                       OR NOT EXISTS(SELECT 1 FROM projects p WHERE p.id=messages.project_id
                                      AND (p.paused=1 OR {})))
                  AND NOT EXISTS(SELECT 1 FROM messages card
                      WHERE card.id=json_extract(messages.attachment,'$.ticket_card_id')
                      AND card.status IN ('sending','uncertain'))
                  AND NOT EXISTS(SELECT 1 FROM manager_workers w
                      WHERE w.generation=json_extract(messages.attachment,'$.ticket_stop_generation')
                      AND w.state='stopping')
                  ORDER BY rowid LIMIT 32", crate::autonomy::PROJECT_READY_SQL, crate::work::PROJECT_TAKEOVER_SQL)
            };
            Ok(c.prepare(&sql)?.query_map([],message)?.collect::<rusqlite::Result<_>>()?)
        }).await
    }
    pub async fn message(&self, key: &str) -> Result<Message> {
        let key = key.to_owned();
        self.call(move |c| {
            Ok(c.query_row(
                &format!("SELECT {MESSAGE} FROM messages WHERE id=?"),
                [key],
                message,
            )?)
        })
        .await
    }
    pub async fn state(&self, key: &str, status: &str, error: &str) -> Result<()> {
        let (key, status, error) = (key.to_owned(), status.to_owned(), error.to_owned());
        self.call(move|c|{c.execute("UPDATE messages SET status=?,error=?,updated_at=?,attempts=attempts+CASE WHEN ? IN ('submitting','sending') THEN 1 ELSE 0 END WHERE id=?",
            params![status,error,now(),status,key])?;Ok(())}).await
    }
    pub async fn remove_project(&self, key: &str) -> Result<()> {
        let p = self.project(key).await?;
        if p.terminal.is_some() {
            bail!("Stop the session before removing the project");
        }
        self.call(move |c| {
            c.execute_batch("BEGIN IMMEDIATE")?;
            let result = (|| -> Result<()> {
                let running: bool = c.query_row(
                    "SELECT terminal IS NOT NULL FROM projects WHERE id=?",
                    [&p.id],
                    |r| r.get(0),
                )?;
                anyhow::ensure!(!running, "Stop the session before removing the project");
                c.execute("DELETE FROM messages WHERE project_id=?", [&p.id])?;
                c.execute("DELETE FROM projects WHERE id=?", [&p.id])?;
                Ok(())
            })();
            match result {
                Ok(()) => {
                    c.execute_batch("COMMIT")?;
                    Ok(())
                }
                Err(e) => {
                    let _ = c.execute_batch("ROLLBACK");
                    Err(e)
                }
            }
        })
        .await
    }
}

fn validate(p: &ProjectInput) -> Result<()> {
    if p.name.trim().is_empty() || p.name.len() > 120 {
        bail!("Project name must contain 1 to 120 characters");
    }
    if !["codex", "claude", "pi", "agy", "custom", "auto"].contains(&p.agent.as_str()) {
        bail!("Unsupported agent");
    }
    if p.agent == "custom" && p.extra_args.is_empty() {
        bail!("Custom agents require a complete argv");
    }
    if !p.chat_id.is_empty() && !p.chat_id.starts_with("oc_") {
        bail!("Enter a Feishu chat_id starting with oc_");
    }
    Ok(())
}
