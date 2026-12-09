use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tau_net::{ClientRequest, PromptDisposition, ServerMessage};
use std::{path::Path, time::{Duration, Instant}};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use crate::transcript::{Event, QueueState};

pub(crate) use tau_net::settings::DEFAULT_TITLE_PROMPT;
pub use tau_net::SessionModel;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct StoredSession {
    pub title: String,
    #[serde(default = "tau_net::general_project_id")]
    pub project_id: String,
    #[serde(default)]
    pub project_prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub parent_id: Option<String>,
    pub model: SessionModel,
    pub thinking: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub tokens: Option<u64>,
    #[serde(default)]
    pub context_window: Option<u64>,
    pub needs_turn: bool,
    pub head: Option<String>,
    pub next_order: u64,
    pub revision: u64,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Receipt {
    pub id: String,
    #[serde(default)] pub command: Option<String>,
    pub text: String,
    pub disposition: PromptDisposition,
    pub finished: bool,
    pub notice: Option<String>,
    pub error: Option<String>,
}
#[derive(Clone)]
pub struct StateStore { connection: Arc<Mutex<Connection>>, readers: Arc<Readers>, path: PathBuf, #[cfg(test)] pub(crate) context_gate:Arc<std::sync::Mutex<Option<Arc<tokio::sync::Notify>>>> }

impl StateStore {
    pub async fn load(path: PathBuf) -> Result<Self> {
        let location = path.clone();
        let connection = tokio::task::spawn_blocking(move || -> Result<Connection> {
            if let Some(parent) = location.parent() { std::fs::create_dir_all(parent)?; }
            // SQLite inherits the database's private permissions for its WAL/SHM files.
            let mut options = std::fs::OpenOptions::new(); options.create(true).truncate(false).write(true);
            #[cfg(unix)] { use std::os::unix::fs::OpenOptionsExt; options.mode(0o600).custom_flags(libc::O_NOFOLLOW); }
            let file = options.open(&location)?;
            if !file.metadata()?.is_file() { bail!("Database is not a regular file"); }
            #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; file.set_permissions(std::fs::Permissions::from_mode(0o600))?; }
            let mut db = Connection::open(&location).context("Could not open Tau SQLite database")?;
            db.busy_timeout(std::time::Duration::from_secs(5))?;
            db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
            let version: u32 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
            if version > 6 { bail!("Unsupported Tau database version {version}"); }
            let page_size:u64=db.query_row("PRAGMA page_size",[],|r|r.get(0))?;
            let pages:u64=db.query_row("PRAGMA page_count",[],|r|r.get(0))?;
            anyhow::ensure!(pages<=8u64*1024*1024*1024/page_size,"Source exceeds the 8 GiB database quota; archive it offline before migration");
            db.pragma_update(None,"max_page_count",(8u64*1024*1024*1024)/page_size)?;
            if version == 0 {
                let tx = db.transaction()?;
                tx.execute_batch(include_str!("schema.sql"))?;
                tx.commit()?;
            }
            if version < 2 {
                let tx = db.transaction()?;
                tx.execute_batch(include_str!("schema_projects.sql"))?;
                tx.commit()?;
            }
            if version < 4 {
                let tx = db.transaction()?;
                tx.execute_batch("CREATE TABLE IF NOT EXISTS operations(id TEXT PRIMARY KEY,payload TEXT NOT NULL,response TEXT); CREATE INDEX IF NOT EXISTS receipts_request ON receipts(request_id); PRAGMA user_version=4;")?;
                tx.commit()?;
            }
            if version < 5 {
                let tx = db.transaction()?;
                tx.execute_batch("CREATE TABLE IF NOT EXISTS file_publications(id TEXT PRIMARY KEY,session TEXT NOT NULL,path TEXT NOT NULL,size INTEGER NOT NULL,created INTEGER NOT NULL,sealed INTEGER NOT NULL DEFAULT 0);
                    CREATE TABLE IF NOT EXISTS file_owners(id TEXT NOT NULL REFERENCES file_publications(id) ON DELETE CASCADE,session TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,PRIMARY KEY(id,session));
                    CREATE TABLE IF NOT EXISTS restore_guards(session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,lineage TEXT NOT NULL);
                    CREATE TABLE IF NOT EXISTS catalogue_clock(singleton INTEGER PRIMARY KEY,revision INTEGER NOT NULL);
                    INSERT OR IGNORE INTO catalogue_clock VALUES(1,1);
                    CREATE TRIGGER IF NOT EXISTS catalogue_insert AFTER INSERT ON sessions BEGIN UPDATE catalogue_clock SET revision=revision+1; END;
                    CREATE TRIGGER IF NOT EXISTS catalogue_delete AFTER DELETE ON sessions BEGIN UPDATE catalogue_clock SET revision=revision+1; END;
                    CREATE TRIGGER IF NOT EXISTS catalogue_session AFTER UPDATE OF data ON sessions WHEN json_extract(NEW.data,'$.title')!=json_extract(OLD.data,'$.title') OR json_extract(NEW.data,'$.project_id')!=json_extract(OLD.data,'$.project_id') OR json_extract(NEW.data,'$.model')!=json_extract(OLD.data,'$.model') OR NEW.starter!=OLD.starter BEGIN UPDATE catalogue_clock SET revision=revision+1; END;
                    CREATE TRIGGER IF NOT EXISTS catalogue_project_insert AFTER INSERT ON projects BEGIN UPDATE catalogue_clock SET revision=revision+1; END;
                    CREATE TRIGGER IF NOT EXISTS catalogue_project_update AFTER UPDATE ON projects BEGIN UPDATE catalogue_clock SET revision=revision+1; END;
                    CREATE TRIGGER IF NOT EXISTS catalogue_project_delete AFTER DELETE ON projects BEGIN UPDATE catalogue_clock SET revision=revision+1; END;
                    CREATE TRIGGER IF NOT EXISTS session_admission BEFORE INSERT ON sessions WHEN (SELECT count(*) FROM sessions)>=20000 BEGIN SELECT RAISE(ABORT,'Session quota reached; archive/delete old chats'); END;
                    PRAGMA user_version=5;")?;
                tx.commit()?;
            }
            if version < 6 {
                let tx = db.transaction()?;
                let existing_lineage: Option<String> = tx
                    .query_row("SELECT name FROM sqlite_master WHERE type='table' AND name='block_state'", [], |r| r.get::<_, String>(0))
                    .optional()?
                    .map(|_| tx.query_row("SELECT lineage FROM block_state WHERE singleton=1", [], |r| r.get::<_, String>(0)).optional())
                    .transpose()?
                    .flatten();
                let lineage = existing_lineage.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                tx.execute_batch("CREATE TABLE IF NOT EXISTS sync_state(singleton INTEGER PRIMARY KEY CHECK(singleton=1),lineage TEXT NOT NULL,sequence INTEGER NOT NULL);")?;
                tx.execute("INSERT OR IGNORE INTO sync_state(singleton,lineage,sequence) VALUES(1,?1,0)", [&lineage])?;
                let has_event_seq: bool = tx.prepare("PRAGMA table_info(events)")?
                    .query_map([], |r| r.get::<_, String>(1))?
                    .any(|col| col.as_deref() == Ok("seq"));
                if !has_event_seq {
                    tx.execute_batch("ALTER TABLE events ADD COLUMN seq INTEGER NOT NULL DEFAULT 0;")?;
                }
                let has_head_seq: bool = tx.prepare("PRAGMA table_info(sessions)")?
                    .query_map([], |r| r.get::<_, String>(1))?
                    .any(|col| col.as_deref() == Ok("head_seq"));
                if !has_head_seq {
                    tx.execute_batch("ALTER TABLE sessions ADD COLUMN head_seq INTEGER NOT NULL DEFAULT 0;")?;
                }
                // Drop legacy block-store tables in FK-safe order (children before parents).
                tx.execute_batch("DROP TABLE IF EXISTS block_parts;
                    DROP TABLE IF EXISTS block_cache_access;
                    DROP TABLE IF EXISTS block_cache_tombstones;
                    DROP TABLE IF EXISTS block_cache_feeds;
                    DROP TABLE IF EXISTS block_changes;
                    DROP TABLE IF EXISTS block_chunks;
                    DROP TABLE IF EXISTS blocks;
                    DROP TABLE IF EXISTS block_usage;
                    DROP TABLE IF EXISTS block_metadata_usage;
                    DROP TABLE IF EXISTS block_limits;
                    DROP TABLE IF EXISTS block_state;")?;
                // Seed monotonic seq for any pre-v6 events so since_seq sync works immediately.
                let mut seq: u64 = tx.query_row("SELECT sequence FROM sync_state WHERE singleton=1", [], |r| r.get(0))?;
                let rows: Vec<(String, u64)> = tx.prepare("SELECT session_id,position FROM events WHERE seq=0 ORDER BY session_id,position")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?;
                {
                    let mut update_event = tx.prepare("UPDATE events SET seq=?3 WHERE session_id=?1 AND position=?2")?;
                    for (session_id, pos) in rows {
                        seq += 1;
                        update_event.execute(params![session_id, pos, seq])?;
                    }
                }
                tx.execute_batch("CREATE INDEX IF NOT EXISTS events_seq ON events(session_id,seq);")?;
                tx.execute(
                    "UPDATE sessions SET head_seq=MAX(head_seq, COALESCE((SELECT MAX(seq) FROM events WHERE events.session_id=sessions.id), 0))",
                    [],
                )?;
                tx.execute("UPDATE sync_state SET sequence=?1 WHERE singleton=1", [seq])?;
                tx.execute_batch("PRAGMA user_version=6;")?;
                tx.commit()?;
            }
            #[cfg(all(unix, not(test)))] if let Some(parent) = location.parent() { std::fs::File::open(parent)?.sync_all()?; }
            Ok(db)
        }).await??;
        let reader_path = path.clone();
        let readers = tokio::task::spawn_blocking(move || Readers::open(&reader_path)).await??;
        Ok(Self { connection: Arc::new(Mutex::new(connection)), readers: Arc::new(readers), path, #[cfg(test)] context_gate: Arc::new(std::sync::Mutex::new(None)) })
    }
    /// Read one committed snapshot without taking the writer's mutex.
    pub(crate) async fn read<T: Send + 'static>(&self, action: impl FnOnce(&Connection) -> Result<T> + Send + 'static) -> Result<T> {
        self.readers.read(action).await
    }
    pub(crate) async fn access<T: Send + 'static>(&self, action: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static) -> Result<T> {
        let mut timing = Timing::new("writer");
        let mut connection = self.connection.clone().lock_owned().await;
        timing.acquired();
        tokio::task::spawn_blocking(move || {
            timing.working();
            let result = action(&mut connection);
            timing.finished(result.is_ok());
            result
        }).await?
    }
    pub async fn lineage(&self) -> Result<String> {
        self.read(|db| Ok(db.query_row("SELECT lineage FROM sync_state WHERE singleton=1", [], |r| r.get(0))?)).await
    }
    pub async fn recover_after_restart(&self) -> Result<()> {
        self.access(|db| {
            let tx = db.transaction()?;
            let mut after = String::new();
            loop {
                let mut q = tx.prepare("SELECT id,data,queue FROM sessions WHERE id>?1 ORDER BY id LIMIT 32")?;
                let rows = q.query_map([&after], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                if rows.is_empty() { break; }
                for (id, raw, state) in rows {
                    after = id.clone();
                    let stored: StoredSession = serde_json::from_str(&raw)?;
                    let mut value: QueueState = serde_json::from_str(&state)?;
                    value.run_id = None;
                    if let Some(control) = &mut value.control && control.status == "waiting" {
                        control.status = "failed".into();
                        control.detail = Some("Interrupted by daemon restart".into());
                    }
                    let has_queued: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM queue WHERE session_id=?1)", [&id], |r| r.get(0))?;
                    if stored.needs_turn || has_queued { value.paused = true; }
                    let encoded = serde_json::to_string(&value)?;
                    if encoded != state {
                        let seq = next_seq(&tx)?;
                        tx.execute("UPDATE sessions SET queue=?2,head_seq=?3 WHERE id=?1", params![id, encoded, seq])?;
                    }
                }
            }
            tx.execute(
                "UPDATE receipts SET data=json_set(data,'$.finished',json('true'),'$.error',
                'Command interrupted by daemon restart; inspect effects before issuing a new operation') WHERE json_extract(data,'$.finished')=0",
                [],
            )?;
            tx.commit()?;
            Ok(())
        }).await
    }
    pub async fn sync_chat(&self, id: &str, since_seq: u64, limit: usize) -> Result<tau_net::sync::ChatSync> {
        let id = id.to_owned();
        let limit = limit.clamp(1, 512);
        self.read(move |db| {
            let lineage: String = db.query_row("SELECT lineage FROM sync_state WHERE singleton=1", [], |r| r.get(0))?;
            let (head_seq, queue_raw): (u64, String) = db.query_row("SELECT head_seq,queue FROM sessions WHERE id=?1", [&id], |r| Ok((r.get(0)?, r.get(1)?)))
                .context("Chat no longer exists")?;
            let mut queue: QueueState = serde_json::from_str(&queue_raw)?;
            let mut q = db.prepare("SELECT data FROM queue WHERE session_id=?1 ORDER BY position")?;
            queue.requests = q.query_map([&id], |r| r.get::<_, String>(0))?
                .map(|raw| Ok(serde_json::from_str(&raw?)?)).collect::<Result<_>>()?;
            let delta = if since_seq > 0 {
                let mut stmt = db.prepare("SELECT data FROM events WHERE session_id=?1 AND seq>?2 ORDER BY position ASC LIMIT ?3")?;
                let rows: Vec<String> = stmt.query_map(params![id, since_seq, (limit + 1) as i64], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
                (rows.len() <= limit).then_some(rows)
            } else {
                None
            };
            let (full, events, before_order) = if let Some(rows) = delta {
                let events = rows.into_iter().map(|s| Ok(serde_json::from_str::<Event>(&s)?.truncated_for_wire())).collect::<Result<Vec<_>>>()?;
                (false, events, None)
            } else {
                let mut stmt = db.prepare("SELECT position,data FROM events WHERE session_id=?1 ORDER BY position DESC LIMIT ?2")?;
                let mut rows: Vec<(u64, String)> = stmt.query_map(params![id, (limit + 1) as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?;
                let has_more = rows.len() > limit;
                if has_more { rows.truncate(limit); }
                rows.reverse();
                let before_order = has_more.then(|| rows.first().map(|(pos, _)| *pos)).flatten();
                let events = rows.into_iter().map(|(_, s)| Ok(serde_json::from_str::<Event>(&s)?.truncated_for_wire())).collect::<Result<Vec<_>>>()?;
                (true, events, before_order)
            };
            Ok(tau_net::sync::ChatSync { session_id: id, lineage, head_seq, full, events, queue, before_order })
        }).await
    }
    pub async fn history_page(&self, id: &str, before_order: u64, limit: usize) -> Result<(Vec<Event>, Option<u64>)> {
        let id = id.to_owned();
        let limit = limit.clamp(1, tau_net::sync::MAX_HISTORY_PAGE);
        self.read(move |db| {
            ensure!(db.query_row("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)", [&id], |r| r.get::<_, bool>(0))?, "Chat no longer exists");
            let mut stmt = db.prepare("SELECT position,data FROM events WHERE session_id=?1 AND position<?2 ORDER BY position DESC LIMIT ?3")?;
            let mut rows: Vec<(u64, String)> = stmt.query_map(params![id, before_order, (limit + 1) as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let has_more = rows.len() > limit;
            if has_more { rows.truncate(limit); }
            rows.reverse();
            let next_before = has_more.then(|| rows.first().map(|(pos, _)| *pos)).flatten();
            let events = rows.into_iter().map(|(_, s)| Ok(serde_json::from_str::<Event>(&s)?.truncated_for_wire())).collect::<Result<Vec<_>>>()?;
            Ok((events, next_before))
        }).await
    }
    pub async fn event_body(&self, id: &str, event_id: &str) -> Result<Option<String>> {
        let id = id.to_owned();
        let event_id = event_id.to_owned();
        self.read(move |db| {
            let raw: Option<String> = db.query_row("SELECT data FROM events WHERE session_id=?1 AND id=?2", params![id, event_id], |r| r.get(0)).optional()?;
            Ok(raw.map(|s| serde_json::from_str::<Event>(&s).map(|e| e.text)).transpose()?)
        }).await
    }
    pub async fn get(&self, id: &str) -> Result<Option<StoredSession>> {
        let id = id.to_owned();
        self.read(move |db| db.query_row("SELECT data FROM sessions WHERE id=?1", [&id], |row| row.get::<_,String>(0)).optional()?
            .map(|data| serde_json::from_str(&data).map_err(Into::into)).transpose()).await
    }
    #[cfg(test)]
    pub async fn list(&self) -> Result<Vec<(String, StoredSession)>> {
        self.read(|db| {
            let mut query = db.prepare("SELECT id,data FROM sessions ORDER BY activity DESC,id")?;
            query.query_map([], |row| Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?)))?
                .map(|row| { let (id,data) = row?; Ok((id,serde_json::from_str(&data)?)) }).collect()
        }).await
    }
    #[cfg(test)]
    pub async fn create(&self, model: SessionModel, thinking: String, project_id: String) -> Result<String> {
        self.create_requested(model, thinking, project_id, None, None, None).await
    }
    pub async fn create_requested(
        &self,
        model: SessionModel,
        thinking: String,
        project_id: String,
        title: Option<String>,
        cwd: Option<String>,
        requested_id: Option<String>,
    ) -> Result<String> {
        self.access(move |db| {
            let tx = db.transaction()?;
            if let Some(id) = &requested_id {
                uuid::Uuid::parse_str(id).context("Invalid create ID")?;
                if tx.query_row("SELECT id FROM sessions WHERE id=?1",[id],|row|row.get::<_,String>(0)).optional()?.is_some() {
                    bail!("Create request ID is already in use");
                }
            }
            let project_prompt: String = tx.query_row("SELECT prompt FROM projects WHERE id=?1", [&project_id], |r| r.get(0)).context("Unknown topic")?;
            let id = requested_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let now = activity(&tx)?;
            let title = match title.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(custom) => {
                    ensure!(
                        custom.chars().count() <= tau_net::MAX_TITLE_CHARS && !custom.contains(['\n', '\r']),
                        "Title must be a single line of at most {} characters",
                        tau_net::MAX_TITLE_CHARS
                    );
                    custom.to_owned()
                }
                None => "New chat".into(),
            };
            let mut session = StoredSession { title, project_id, project_prompt, cwd, parent_id:None, model:model.clone(), thinking:thinking.clone(),
                created_at_ms:now, updated_at_ms:now, tokens:None, context_window:None, needs_turn:false, head:None, next_order:0, revision:0 };
            let entry = json!({"id":uuid::Uuid::new_v4().to_string(),"type":"model_change","parentId":null,
                "timestamp":chrono::Utc::now().to_rfc3339(),"provider":model.provider,"modelId":model.model_id,"thinkingLevel":thinking});
            session.head = entry["id"].as_str().map(str::to_owned);
            let seq = next_seq(&tx)?;
            tx.execute("INSERT INTO sessions(id,starter,activity,data,queue,head_seq) VALUES(?1,0,?2,?3,?4,?5)",
                params![id,now,serde_json::to_string(&session)?,serde_json::to_string(&QueueState::native())?,seq])?;
            tx.execute("INSERT INTO entries(session_id,id,kind,data) VALUES(?1,?2,'model_change',?3)",params![id,entry["id"].as_str(),entry.to_string()])?;
            tx.commit()?; Ok(id)
        }).await
    }
    pub async fn queue(&self, id: &str) -> Result<QueueState> {
        let id = id.to_owned();
        self.read(move |db| {
            let raw: String = db.query_row("SELECT queue FROM sessions WHERE id=?1", [&id], |row| row.get(0))?;
            let mut queue: QueueState = serde_json::from_str(&raw)?;
            let mut query = db.prepare("SELECT data FROM queue WHERE session_id=?1 ORDER BY position")?;
            queue.requests = query.query_map([&id], |row| row.get::<_,String>(0))?.map(|raw| Ok(serde_json::from_str(&raw?)?)).collect::<Result<_>>()?;
            Ok(queue)
        }).await
    }
    pub async fn receipt(&self, id: &str, request: &str) -> Result<Option<Receipt>> {
        let id = id.to_owned(); let request = request.to_owned();
        self.read(move |db| db.query_row("SELECT data FROM receipts WHERE session_id=?1 AND request_id=?2", params![id,request], |row| row.get::<_,String>(0)).optional()?
            .map(|data| serde_json::from_str(&data).map_err(Into::into)).transpose()).await
    }
    // Commit before publishing any saved transcript/queue change. The revision is
    // a database CAS, not another transcript event sequence.
    pub async fn commit(&self, id: &str, revision: u64, entries: Vec<Value>, events: Vec<Event>, queue: Option<QueueState>, receipt: Option<Receipt>, bump: bool) -> Result<(StoredSession, u64, u64)> {
        let id = id.to_owned();
        self.access(move |db| {
            let tx = db.transaction()?;
            let (raw, prev_seq): (String, u64) = tx.query_row("SELECT data, head_seq FROM sessions WHERE id=?1", [&id], |row| Ok((row.get(0)?, row.get(1)?))).context("Unknown session")?;
            let mut session: StoredSession = serde_json::from_str(&raw)?;
            if session.revision != revision { bail!("Session changed in another writer; close and reopen it"); }
            let previous_thinking = session.thinking.clone();
            if let Some(receipt) = receipt {
                anyhow::ensure!(!tx.query_row("SELECT EXISTS(SELECT 1 FROM operations WHERE id=?1)",[&receipt.id],|r|r.get::<_,bool>(0))?,"Operation ID belongs to another control mutation");
                tx.execute("INSERT INTO receipts(session_id,request_id,data) VALUES(?1,?2,?3)",params![id,receipt.id,serde_json::to_string(&receipt)?])?;
            }
            let mut head_seq = next_seq(&tx)?;
            if let Some(mut queue) = queue {
                if queue.requests.len() > 256 || queue.requests.iter().map(|r| r.text.len()).sum::<usize>() > 4 * 1024 * 1024 { bail!("Pending queue exceeds its limit"); }
                let ids = queue.requests.iter().map(|r| &r.request_id).collect::<Vec<_>>();
                tx.execute("DELETE FROM queue WHERE session_id=?1 AND request_id NOT IN (SELECT value FROM json_each(?2))",params![id,serde_json::to_string(&ids)?])?;
                for (position, request) in queue.requests.drain(..).enumerate() {
                    tx.execute("INSERT INTO queue(session_id,request_id,position,data) VALUES(?1,?2,?3,?4)
                        ON CONFLICT(session_id,request_id) DO UPDATE SET position=excluded.position,data=excluded.data
                        WHERE position!=excluded.position OR data!=excluded.data",params![id,request.request_id,position,serde_json::to_string(&request)?])?;
                }
                tx.execute("UPDATE sessions SET queue=?2 WHERE id=?1",params![id,serde_json::to_string(&queue)?])?;
            }
            for entry in entries {
                if entry["parentId"].as_str() != session.head.as_deref() { bail!("History head changed"); }
                let entry_id = entry["id"].as_str().context("History entry has no ID")?;
                let kind = entry["type"].as_str().context("History entry has no type")?;
                apply_entry(&mut session,&entry)?;
                tx.execute("INSERT INTO entries(session_id,id,kind,data) VALUES(?1,?2,?3,?4)",params![id,entry_id,kind,entry.to_string()])?;
                session.head = Some(entry_id.into());
            }
            for event in events {
                head_seq = next_seq(&tx)?;
                session.next_order = session.next_order.max(event.order + 1);
                tx.execute("INSERT INTO events(session_id,position,id,entry_id,data,seq) VALUES(?1,?2,?3,?4,?5,?6)",
                    params![id,event.order,event.id,event.entry_id,serde_json::to_string(&event)?,head_seq])?;
            }
            if session.thinking != previous_thinking {
                tx.execute("UPDATE catalogue_clock SET revision=revision+1", [])?;
            }
            session.revision += 1;
            if bump { session.updated_at_ms = activity(&tx)?; }
            tx.execute("UPDATE sessions SET starter=0,activity=?2,data=?3,head_seq=?4 WHERE id=?1",params![id,session.updated_at_ms,serde_json::to_string(&session)?,head_seq])?;
            tx.commit()?; Ok((session, prev_seq, head_seq))
        }).await
    }
    pub async fn finish_command(&self, id: &str, mut receipt: Receipt, result: &Result<crate::manager::PromptOutcome>) -> Result<()> {
        receipt.finished = true;
        match result { Ok(outcome) => receipt.notice = outcome.notice.clone(), Err(error) => receipt.error = Some(error.to_string()) }
        let id = id.to_owned();
        self.access(move |db| {
            if db.execute("UPDATE receipts SET data=?3 WHERE session_id=?1 AND request_id=?2",params![id,receipt.id,serde_json::to_string(&receipt)?])? != 1 { bail!("Command receipt disappeared"); }
            Ok(())
        }).await
    }
    pub async fn rename(&self, id: &str, title: String, only_untitled: bool) -> Result<()> {
        let id = id.to_owned();
        self.access(move |db| {
            let tx = db.transaction()?;
            let data: String = tx.query_row("SELECT data FROM sessions WHERE id=?1",[&id],|row| row.get(0)).context("Unknown session")?;
            let mut session: StoredSession = serde_json::from_str(&data)?;
            if !only_untitled || session.title == "New chat" {
                session.title = title;
                // Background title generation must not move an active chat.
                if !only_untitled { session.updated_at_ms = activity(&tx)?; }
                tx.execute("UPDATE sessions SET starter=0,activity=?2,data=?3 WHERE id=?1",params![id,session.updated_at_ms,serde_json::to_string(&session)?])?;
            }
            tx.commit()?; Ok(())
        }).await
    }
    pub async fn entry(&self, id: &str, entry_id: &str) -> Result<Value> {
        let id = id.to_owned(); let entry_id = entry_id.to_owned();
        self.read(move |db| {
            let data: String = db.query_row("SELECT data FROM entries WHERE session_id=?1 AND id=?2",params![id,entry_id],|row| row.get(0)).context("History entry does not exist")?;
            Ok(serde_json::from_str(&data)?)
        }).await
    }

    // Only the latest applicable checkpoint and its retained suffix enter memory.
    // Display paging and attachment lookup never load provider history.
    pub(crate) async fn restore_review(&self,id:&str)->Result<bool> {
        let id=id.to_owned();self.read(move |db|Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM restore_guards WHERE session_id=?1)",[id],|r|r.get(0))?)).await
    }
    pub(crate) async fn review_restore(&self,id:&str)->Result<()> {
        let id=id.to_owned();self.access(move |db| {db.execute("DELETE FROM restore_guards WHERE session_id=?1",[id])?;Ok(())}).await
    }
    pub(crate) async fn require_execution(&self,id:&str)->Result<()> {
        anyhow::ensure!(!self.restore_review(id).await?,"Restored chat: effects after the snapshot may have happened. Inspect external/paid work, then choose Review restored history in the chat menu before explicitly resubmitting.");Ok(())
    }
    pub async fn context(&self, id:&str, selected:&SessionModel)->Result<Vec<Value>> {
        #[cfg(test)] {let gate=self.context_gate.lock().unwrap().clone();if let Some(gate)=gate {gate.notified().await;}}
        let id=id.to_owned();let selected=selected.clone();let scope=id.clone();
        let (mut after,end)=self.read(move |db| {
            let checkpoint: Option<String> = db.query_row("SELECT data FROM entries WHERE session_id=?1 AND kind='compaction'
                AND (coalesce(json_extract(data,'$.details.kind'),'')!='codex-native-compaction'
                    OR (json_extract(data,'$.details.model')=?2 AND json_extract(data,'$.details.provider')=?3)) ORDER BY position DESC LIMIT 1",
                params![scope,selected.model_id,selected.provider],|row| row.get(0)).optional()?;
            let start = if let Some(raw) = checkpoint {
                let entry: Value = serde_json::from_str(&raw)?;
                db.query_row("SELECT position FROM entries WHERE session_id=?1 AND id=?2",params![scope,entry["firstKeptEntryId"].as_str().context("Compaction has no boundary")?],|row| row.get::<_,i64>(0)).context("Compaction boundary is missing")?
            } else { 0 };
            let end=db.query_row("SELECT coalesce(max(position),0) FROM entries WHERE session_id=?1",[&scope],|r|r.get::<_,i64>(0))?;
            Ok((start-1,end))
        }).await?;
        let mut result=vec![];let mut total=0usize;
        while after<end {
            let scope=id.clone();
            let (next,bytes)=self.read(move |db| {
                let mut q=db.prepare("SELECT position,length(CAST(data AS BLOB)),data FROM entries WHERE session_id=?1 AND position>?2 AND position<=?3 ORDER BY position LIMIT 64")?;
                let mut rows=q.query(params![scope,after,end])?;let mut next=after;let mut bytes=vec![];let mut size=0usize;
                while let Some(row)=rows.next()? {
                    let len:usize=row.get(1)?;
                    anyhow::ensure!(len<=64*1024*1024,"A history entry exceeds the 64 MiB limit; export/fork a smaller conversation");
                    if size>0 && size+len>1024*1024 {break;}
                    bytes.push(row.get::<_,String>(2)?);size+=len;next=row.get(0)?;
                }
                Ok((next,bytes))
            }).await?;
            if next==after {break;}after=next;
            total+=bytes.iter().map(String::len).sum::<usize>();
            anyhow::ensure!(total<=128*1024*1024,"Provider context exceeds 128 MiB; export/fork a smaller conversation");
            result.extend(tokio::task::spawn_blocking(move ||bytes.into_iter().map(|s|serde_json::from_str::<Value>(&s).map_err(anyhow::Error::from)).collect::<Result<Vec<_>>>()).await??);
            anyhow::ensure!(result.len()<=10000,"Provider context exceeds 10000 entries; export/fork a smaller conversation");
            tokio::task::yield_now().await;
        }
        Ok(result)
    }
    pub async fn branch(&self, id: &str, entry_id: Option<&str>) -> Result<(String, Option<String>)> {
        let id = id.to_owned(); let entry_id = entry_id.map(str::to_owned);
        self.access(move |db| {
            let tx = db.transaction()?;
            let data: String = tx.query_row("SELECT data FROM sessions WHERE id=?1",[&id],|row| row.get(0))?;
            let mut session: StoredSession = serde_json::from_str(&data)?;
            let mut draft = None;
            let cut = if let Some(entry_id) = &entry_id {
                let (position,raw): (i64,String) = tx.query_row("SELECT position,data FROM entries WHERE session_id=?1 AND id=?2",params![id,entry_id],|row| Ok((row.get(0)?,row.get(1)?))).context("Fork entry does not exist")?;
                let entry: Value = serde_json::from_str(&raw)?;
                if entry["message"]["role"] == "user" { draft = entry["message"]["content"].as_str().map(str::to_owned); position-1 } else { position }
            } else { i64::MAX };
            let child = uuid::Uuid::new_v4().to_string();
            session.title = crate::manager::bounded(&format!("{}{}",if entry_id.is_some() {"Fork of "} else {"Copy of "},session.title),tau_net::MAX_TITLE_CHARS);
            session.parent_id = Some(id.clone()); session.revision = 0;
            session.created_at_ms = activity(&tx)?; session.updated_at_ms = session.created_at_ms;
            let seq = next_seq(&tx)?;
            tx.execute("INSERT INTO sessions(id,starter,activity,data,queue,head_seq) VALUES(?1,0,?2,?3,?4,?5)",params![child,session.updated_at_ms,serde_json::to_string(&session)?,serde_json::to_string(&QueueState::native())?,seq])?;
            tx.execute("INSERT INTO entries(session_id,id,kind,data) SELECT ?1,id,kind,data FROM entries WHERE session_id=?2 AND position<=?3 ORDER BY position",params![child,id,cut])?;
            // A fork may keep immutable upload paths from its parent's history.
            tx.execute("INSERT INTO file_owners SELECT id,?1 FROM file_owners WHERE session=?2",params![child,id])?;
            tx.execute("INSERT INTO restore_guards SELECT ?1,lineage FROM restore_guards WHERE session_id=?2",params![child,id])?;
            tx.execute("INSERT INTO events(session_id,position,id,entry_id,data,seq) SELECT ?1,position,id,entry_id,data,?3 FROM events WHERE session_id=?2
                AND entry_id IN (SELECT id FROM entries WHERE session_id=?1)",params![child,id,seq])?;
            // Only already-consumed user receipts belong to the copied history.
            tx.execute("INSERT INTO receipts(session_id,request_id,data) SELECT ?1,request_id,data FROM receipts WHERE session_id=?2
                AND request_id IN (SELECT json_extract(data,'$.origin.requestId') FROM entries WHERE session_id=?1 AND json_extract(data,'$.message.role')='user')",params![child,id])?;
            session.head = tx.query_row("SELECT id FROM entries WHERE session_id=?1 ORDER BY position DESC LIMIT 1",[&child],|row| row.get(0)).optional()?;
            session.next_order = tx.query_row("SELECT coalesce(max(position)+1,0) FROM events WHERE session_id=?1",[&child],|row| row.get(0))?;
            let model: String = tx.query_row("SELECT data FROM entries WHERE session_id=?1 AND kind='model_change' ORDER BY position DESC LIMIT 1",[&child],|row| row.get(0))?;
            let model: Value = serde_json::from_str(&model)?;
            session.model = SessionModel { provider:model["provider"].as_str().context("No fork provider")?.into(),model_id:model["modelId"].as_str().context("No fork model")?.into() };
            let thinking: String = tx.query_row("SELECT json_extract(data,'$.thinkingLevel') FROM entries WHERE session_id=?1 AND kind IN ('model_change','thinking_level_change') ORDER BY position DESC LIMIT 1",[&child],|row| row.get(0))?;
            session.thinking = thinking; session.tokens = None; session.context_window = None;
            let message: Option<String> = tx.query_row("SELECT json_extract(data,'$.message') FROM entries WHERE session_id=?1 AND kind='message' ORDER BY position DESC LIMIT 1",[&child],|row| row.get(0)).optional()?;
            session.needs_turn = false;
            if let Some(raw) = message { apply_entry(&mut session,&json!({"type":"message","message":serde_json::from_str::<Value>(&raw)?}))?; }
            tx.execute("UPDATE sessions SET data=?2 WHERE id=?1",params![child,serde_json::to_string(&session)?])?;
            tx.commit()?; Ok((child,draft))
        }).await
    }
    pub async fn remove(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.access(move |db| {
            let tx = db.transaction()?;
            if tx.execute("DELETE FROM sessions WHERE id=?1",[&id])? != 1 { bail!("Unknown session"); }
            tx.execute("UPDATE sessions SET data=json_set(data,'$.parent_id',NULL) WHERE json_extract(data,'$.parent_id')=?1",[&id])?;
            tx.commit()?; Ok(())
        }).await
    }
    /// Portable conversation export, not a backup of pending jobs or receipts.
    pub async fn export_history(&self, id: &str, destination: &std::path::Path) -> Result<()> {
        let id=id.to_owned();let destination=destination.to_owned();let source=self.path.clone();
        self.access(move |db| {
            use std::io::Write;
            let canonical=source.canonicalize()?;
            anyhow::ensure!(destination.canonicalize().ok().as_ref()!=Some(&canonical),"Export destination is the source database");
            #[cfg(unix)] if let Ok(target)=std::fs::metadata(&destination) {use std::os::unix::fs::MetadataExt;let original=std::fs::metadata(&source)?;anyhow::ensure!((target.dev(),target.ino())!=(original.dev(),original.ino()),"Export destination is a link to the source database");}
            let parent=destination.parent().filter(|p|!p.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));std::fs::create_dir_all(parent)?;
            let mut temp=tempfile::NamedTempFile::new_in(parent)?;
            let tx=db.transaction()?;
            {
                let mut output=std::io::BufWriter::new(temp.as_file_mut());
                write!(output,"{{\"format\":\"tau-history\",\"version\":1,\"sessionId\":{},\"session\":",serde_json::to_string(&id)?)?;
                let row:i64=tx.query_row("SELECT rowid FROM sessions WHERE id=?1",[&id],|r|r.get(0)).context("Unknown session")?;
                // Canonical JSON is already owned by the store. Stream SQLite
                // blobs rather than parsing/duplicating an entire conversation.
                std::io::copy(&mut tx.blob_open("main","sessions","data",row,true)?,&mut output)?;
                output.write_all(b",\"entries\":[")?;
                let mut query=tx.prepare("SELECT rowid FROM entries WHERE session_id=?1 ORDER BY position")?;
                let mut first=true;
                for row in query.query_map([id],|r|r.get::<_,i64>(0))? {
                    if !first {output.write_all(b",")?;}first=false;
                    std::io::copy(&mut tx.blob_open("main","entries","data",row?,true)?,&mut output)?;
                }
                output.write_all(b"]}")?;output.flush()?;
            }
            tx.commit()?;temp.as_file().sync_all()?;temp.persist(&destination)?;
            #[cfg(unix)] std::fs::File::open(parent)?.sync_all()?;
            Ok(())
        }).await
    }

}

fn apply_entry(session: &mut StoredSession, entry: &Value) -> Result<()> {
    match entry["type"].as_str().context("History entry has no type")? {
        "model_change" => {
            session.model = SessionModel { provider:entry["provider"].as_str().context("No provider")?.into(), model_id:entry["modelId"].as_str().context("No model")?.into() };
            if let Some(level) = entry["thinkingLevel"].as_str() { session.thinking = level.into(); }
            session.tokens = None;
            session.context_window = None;
        }
        "thinking_level_change" => session.thinking = entry["thinkingLevel"].as_str().context("No thinking level")?.into(),
        "compaction" => session.tokens = None,
        "message" => {
            let message = &entry["message"];
            match message["role"].as_str() {
                Some("user" | "toolResult") => session.needs_turn = true,
                Some("assistant") => {
                    session.needs_turn = matches!(message["stopReason"].as_str(),Some("error" | "aborted" | "toolUse"))
                        || message["content"].as_array().is_some_and(|parts| parts.iter().any(|part| part["type"] == "toolCall"));
                    session.tokens = message["tauModelMessage"]["usage"]["total_tokens"].as_u64()
                        .or_else(|| message["tauContextTokens"].as_u64());
                    session.context_window = message["tauContextWindow"].as_u64().or(session.context_window);
                }
                _ => {},
            }
        }
        _ => {},
    }
    Ok(())
}

fn next_seq(db: &Connection) -> Result<u64> {
    Ok(db.query_row("UPDATE sync_state SET sequence=sequence+1 WHERE singleton=1 RETURNING sequence", [], |r| r.get(0))?)
}

fn activity(db: &Connection) -> Result<u64> {
    let last: Option<u64> = db.query_row("SELECT max(activity) FROM sessions",[],|row| row.get(0))?;
    Ok(crate::agent::now_ms().max(last.unwrap_or(0).saturating_add(1)))
}

const READERS: usize = 4;

struct Readers {
    idle: std::sync::Mutex<Vec<Connection>>,
    permits: Arc<Semaphore>,
}
impl Readers {
    pub fn open(path: &Path) -> Result<Self> {
        let mut idle = Vec::with_capacity(READERS);
        for _ in 0..READERS {
            let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
            db.busy_timeout(Duration::from_secs(5))?;
            db.execute_batch("PRAGMA query_only=ON;")?;
            idle.push(db);
        }
        Ok(Self { idle: std::sync::Mutex::new(idle), permits: Arc::new(Semaphore::new(READERS)) })
    }
    pub async fn read<T: Send + 'static>(self: &Arc<Self>, action: impl FnOnce(&Connection) -> Result<T> + Send + 'static) -> Result<T> {
        let mut timing=Timing::new("reader");
        let permit = self.permits.clone().acquire_owned().await?;
        timing.acquired();
        let db = self.idle.lock().unwrap().pop().expect("reader permit owns a connection");
        let mut lease = ReadLease { db: Some(db), pool: self.clone(), _permit: permit };
        tokio::task::spawn_blocking(move || {
            // Every multi-query read sees one committed version. A writer can
            // commit alongside this snapshot; the next read sees that commit.
            timing.working();
            let result=(|| {
                let tx = lease.db.as_mut().unwrap().transaction()?;
                let value = action(&tx)?;
                tx.commit()?;
                Ok(value)
            })();
            timing.finished(result.is_ok());result
        }).await?
    }
}
struct ReadLease {
    db: Option<Connection>,
    pool: Arc<Readers>,
    _permit: OwnedSemaphorePermit,
}
impl Drop for ReadLease {
    fn drop(&mut self) {
        // Return on success, error, panic, or cancellation of the async caller.
        // The permit stays owned until the blocking read actually finishes.
        self.pool.idle.lock().unwrap().push(self.db.take().unwrap());
    }
}

#[cfg(test)]
#[path = "../tests/unit/state_reads.rs"]
mod read_tests;


struct Clock { queued: Instant, acquired: Option<Instant>, working: Option<Instant> }
struct Timing { pool: &'static str, clock: Option<Clock>, outcome: &'static str }
impl Timing {
    pub fn new(pool: &'static str) -> Self {
        Self { pool, clock: tracing::enabled!(target:"taud::db",tracing::Level::DEBUG)
            .then(|| Clock { queued:Instant::now(),acquired:None,working:None }), outcome:"cancelled" }
    }
    pub fn acquired(&mut self) { if let Some(c)=&mut self.clock {c.acquired=Some(Instant::now());} }
    pub fn working(&mut self) {
        if let Some(c)=&mut self.clock {
            c.working=Some(Instant::now());
            tracing::debug!(target:"taud::db",pool=self.pool,phase="start","database work started");
        }
    }
    pub fn finished(&mut self, success: bool) { self.outcome=if success {"ok"} else {"error"}; }
}
impl Drop for Timing {
    fn drop(&mut self) {
        let Some(c)=&self.clock else {return;}; let now=Instant::now();
        let acquired=c.acquired.unwrap_or(now);let working=c.working.unwrap_or(now);
        tracing::debug!(target:"taud::db",pool=self.pool,phase="complete",outcome=self.outcome,
            wait_us=acquired.duration_since(c.queued).as_micros() as u64,
            dispatch_us=working.duration_since(acquired).as_micros() as u64,
            work_us=now.duration_since(working).as_micros() as u64,
            "database access timing");
    }
}

impl StateStore {
    pub(crate) async fn reserve_operation(&self,request:&ClientRequest)->Result<Option<ServerMessage>> {
        let id=request.id.clone();let payload=serde_json::to_string(&request.command)?;
        self.access(move |db| {
            let tx=db.transaction()?;
            if let Some((original,response))=tx.query_row("SELECT payload,response FROM operations WHERE id=?1",[&id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?))).optional()? {
                ensure!(original==payload,"Operation ID was already used for a different command");
                return Ok(Some(if let Some(response)=response {serde_json::from_str(&response)?} else {
                    let mut response=ServerMessage::failure(id,"Operation is already accepted; its outcome is not yet available");
                    if let ServerMessage::Response {uncertain,..}=&mut response {*uncertain=true;}response
                }));
            }
            ensure!(!tx.query_row("SELECT EXISTS(SELECT 1 FROM receipts WHERE request_id=?1)",[&id],|r|r.get::<_,bool>(0))?,"Operation ID was already used for a different intent");
            tx.execute("INSERT INTO operations(id,payload) VALUES(?1,?2)",params![id,payload])?;tx.commit()?;Ok(None)
        }).await
    }
    pub(crate) async fn finish_operation(&self,id:String,response:&ServerMessage)->Result<()> {
        let response=serde_json::to_string(response)?;
        self.access(move |db| {ensure!(db.execute("UPDATE operations SET response=?2 WHERE id=?1 AND response IS NULL",params![id,response])?==1,"Operation ownership changed");Ok(())}).await
    }
    pub(crate) async fn release_operation(&self,id:String)->Result<()> {
        self.access(move |db| {db.execute("DELETE FROM operations WHERE id=?1 AND response IS NULL",params![id])?;Ok(())}).await
    }
    pub(crate) async fn operation_outcome(&self,id:&str)->Result<ServerMessage> {
        ensure!(!id.is_empty() && id.len()<=128,"Invalid operation ID");let id=id.to_owned();
        self.read(move |db| {
            let row=db.query_row("SELECT response FROM operations WHERE id=?1",[&id],|r|r.get::<_,Option<String>>(0)).optional()?;
            let registered=row.is_some();let response=row.flatten().map(|s|serde_json::from_str(&s).map(Box::new)).transpose()?;
            Ok(ServerMessage::Operation {operation_id:id,registered,response})
        }).await
    }
    pub(crate) async fn operation_receipt(&self,id:&str)->Result<Option<tau_net::OperationReceipt>> {
        let id=id.to_owned();
        self.read(move |db| {
            let row=db.query_row("SELECT response FROM operations WHERE id=?1",[&id],|r|r.get::<_,Option<String>>(0)).optional()?;
            row.map(|response| {
                let complete=response.is_some();
                let (error,notice)=if let Some(response)=response {
                    match serde_json::from_str::<ServerMessage>(&response)? {ServerMessage::Response {error,notice,..}=>(error,notice),_=>(None,None)}
                } else {(None,None)};
                Ok(tau_net::OperationReceipt {id,accepted:true,complete,error,notice})
            }).transpose()
        }).await
    }
    pub(crate) async fn recover_operations(&self)->Result<()> {
        self.access(|db| {
            let tx=db.transaction()?;
            let failed_creates=tx.prepare("SELECT id, payload, response FROM operations WHERE response IS NOT NULL")?.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            for (id, payload, response) in failed_creates {
                if matches!(serde_json::from_str::<tau_net::ClientCommand>(&payload), Ok(tau_net::ClientCommand::CreateSession { .. }))
                    && matches!(serde_json::from_str::<ServerMessage>(&response), Ok(ServerMessage::Response { ok: false, uncertain: false, .. }))
                {
                    tx.execute("DELETE FROM operations WHERE id=?1", params![id])?;
                }
            }
            let ids=tx.prepare("SELECT id FROM operations WHERE response IS NULL")?.query_map([],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            for id in ids {
                let mut response=ServerMessage::failure(id.clone(),"Operation interrupted by daemon restart; reconcile its effects before issuing another ID");
                if let ServerMessage::Response {uncertain,..}=&mut response {*uncertain=true;}
                tx.execute("UPDATE operations SET response=?2 WHERE id=?1",params![id,serde_json::to_string(&response)?])?;
            }
            tx.commit()?;Ok(())
        }).await
    }
}

#[cfg(test)]
#[path = "../tests/unit/operations.rs"]
mod operation_tests;

/// Preserve uncertainty when a nested creation resumes an interrupted journal.
#[derive(Debug)]
pub(crate) struct UncertainOutcome(pub String);
impl std::fmt::Display for UncertainOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { self.0.fmt(f) }
}
impl std::error::Error for UncertainOutcome {}
