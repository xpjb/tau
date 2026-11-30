//! Disposable local domain cache and live overlay.
//! Stores committed `Event`s and `QueueState` directly in SQLite (no block tree).
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::Path,
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}},
    time::Duration,
};
use tau_net::{
    Event, EventKind, EventPhase, EventRole, QueueState, ToolState,
    sync::ChatSync,
};

const DB_BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const CACHE_SCHEMA: u32 = 3;
const MAX_CLIPBOARD_BYTES: usize = 64 * 1024 * 1024;

pub struct View {
    pub partial: bool,
    pub generation: String,
    pub sequence: u64,
    pub events: Vec<Event>,
    pub queue: QueueState,
    pub before: Option<u64>,
    pub after: bool,
    pub delivered: Vec<String>,
    pub bodies: HashMap<String, Body>,
    pub incomplete: HashSet<String>,
    pub states: HashMap<String, ToolState>,
    pub parents: HashMap<String, String>,
}

/// Preview metadata for events whose body exceeded the 64 KiB inline threshold.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct Body {
    pub total_bytes: u64,
    pub resident: u64,
    pub limited: bool,
}

impl Body {
    pub fn length(&self) -> u64 { self.total_bytes }
    pub fn complete(&self) -> bool { self.resident >= self.total_bytes }
    pub fn missing(&self) -> bool { self.resident == 0 && !self.complete() }
}

/// Resource interest set sent from controller to network worker.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncPlan {
    pub active: Option<(String, u64, bool, bool)>, // (session_id, server_head_seq, is_running, needs_sync)
    pub background: Vec<(String, u64, bool)>,      // (session_id, server_head_seq, is_running)
    pub bodies: Vec<(String, String)>,             // (session_id, event_id) for copy/expand
}

#[derive(Clone)]
pub struct Cache {
    db: Arc<Mutex<Connection>>,
    reader: Arc<Mutex<Connection>>,
    live: Arc<Mutex<HashMap<String, Vec<Event>>>>,
    dirty: Arc<Mutex<HashSet<String>>>,
    bound: Arc<AtomicBool>,
    _lease: Arc<std::fs::File>,
}

impl Cache {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut lease_opts = std::fs::OpenOptions::new();
        lease_opts.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            lease_opts.mode(0o600);
        }
        let lease = lease_opts.open(path.with_extension("cache.lock"))?;
        let db = open_conn(path, false)?;
        let version: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        let has_cache_meta: bool = db
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='cache_meta'",
                [],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if version != CACHE_SCHEMA || !has_cache_meta {
            // Disposable cache: drop any pre-QUIC block-store tables in FK-safe order.
            db.execute_batch(
                "DROP TABLE IF EXISTS block_parts;
                 DROP TABLE IF EXISTS block_cache_access;
                 DROP TABLE IF EXISTS block_cache_tombstones;
                 DROP TABLE IF EXISTS block_cache_feeds;
                 DROP TABLE IF EXISTS block_changes;
                 DROP TABLE IF EXISTS block_chunks;
                 DROP TABLE IF EXISTS blocks;
                 DROP TABLE IF EXISTS block_usage;
                 DROP TABLE IF EXISTS block_metadata_usage;
                 DROP TABLE IF EXISTS block_limits;
                 DROP TABLE IF EXISTS block_state;
                 DROP TABLE IF EXISTS replica_epoch;
                 DROP TABLE IF EXISTS cache_meta;
                 DROP TABLE IF EXISTS cached_sessions;
                 DROP TABLE IF EXISTS cached_events;
                 CREATE TABLE cache_meta(singleton INTEGER PRIMARY KEY CHECK(singleton=1), lineage TEXT NOT NULL);
                 CREATE TABLE cached_sessions(session_id TEXT PRIMARY KEY, head_seq INTEGER NOT NULL, queue TEXT NOT NULL, before_order INTEGER);
                 CREATE TABLE cached_events(session_id TEXT NOT NULL, position INTEGER NOT NULL, id TEXT NOT NULL, data TEXT NOT NULL, PRIMARY KEY(session_id, position));
                 CREATE INDEX cached_events_id ON cached_events(session_id, id);
                 PRAGMA user_version = 3;",
            )?;
        }
        let reader = open_conn(path, true)?;
        Ok(Self {
            db: Arc::new(Mutex::new(db)),
            reader: Arc::new(Mutex::new(reader)),
            live: Arc::new(Mutex::new(HashMap::new())),
            dirty: Arc::new(Mutex::new(HashSet::new())),
            bound: Arc::new(AtomicBool::new(false)),
            _lease: Arc::new(lease),
        })
    }

    fn writer(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read<T>(&self, action: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let started = crate::render::trace::cache_lock_timer();
        let mut db = self.reader.lock().unwrap_or_else(|e| e.into_inner());
        crate::render::trace::cache_lock_wait(started);
        let tx = db.transaction()?;
        let val = action(&tx)?;
        tx.commit()?;
        Ok(val)
    }

    pub fn authorized(&self) -> bool { self.bound.load(Ordering::Acquire) }

    pub fn lineage(&self) -> Result<String> {
        self.read(|db| {
            Ok(db.query_row("SELECT lineage FROM cache_meta WHERE singleton=1", [], |r| r.get(0))
                .optional()?
                .unwrap_or_default())
        })
    }

    pub(crate) fn previous_source(&self) -> Result<Option<String>> {
        self.read(|db| {
            Ok(db.query_row("SELECT lineage FROM cache_meta WHERE singleton=1", [], |r| r.get::<_, String>(0))
                .optional()?
                .filter(|s| !s.is_empty()))
        })
    }

    pub fn configure(&self, lineage: &str) -> Result<()> {
        let mut db = self.writer();
        let current: Option<String> = db
            .query_row("SELECT lineage FROM cache_meta WHERE singleton=1", [], |r| r.get(0))
            .optional()?;
        if current.as_deref() != Some(lineage) {
            let tx = db.transaction()?;
            tx.execute("DELETE FROM cached_events", [])?;
            tx.execute("DELETE FROM cached_sessions", [])?;
            tx.execute(
                "INSERT INTO cache_meta(singleton,lineage) VALUES(1,?1) ON CONFLICT(singleton) DO UPDATE SET lineage=excluded.lineage",
                [lineage],
            )?;
            tx.commit()?;
            self.live.lock().unwrap().clear();
            self.dirty.lock().unwrap().clear();
        }
        self.bound.store(true, Ordering::Release);
        Ok(())
    }

    pub fn clear(&self) -> Result<()> {
        let mut db = self.writer();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM cached_events", [])?;
        tx.execute("DELETE FROM cached_sessions", [])?;
        tx.commit()?;
        self.live.lock().unwrap().clear();
        self.dirty.lock().unwrap().clear();
        Ok(())
    }

    pub fn head_seq(&self, scope: &str) -> u64 {
        let scope = scope.to_owned();
        self.read(move |db| {
            Ok(db.query_row("SELECT head_seq FROM cached_sessions WHERE session_id=?1", [&scope], |r| r.get(0))
                .optional()?
                .unwrap_or(0))
        }).unwrap_or(0)
    }

    pub fn has_snapshot(&self, scope: &str) -> Result<bool> {
        let scope = scope.to_owned();
        self.read(move |db| {
            Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM cached_sessions WHERE session_id=?1)", [&scope], |r| r.get(0))?)
        })
    }

    pub fn apply_sync(&self, sync: ChatSync) -> Result<()> {
        self.configure(&sync.lineage)?;
        let scope = sync.session_id.clone();
        let mut db = self.writer();
        let tx = db.transaction()?;
        let existing_seq: u64 = tx
            .query_row("SELECT head_seq FROM cached_sessions WHERE session_id=?1", [&scope], |r| r.get(0))
            .optional()?
            .unwrap_or(0);
        let mut live_events = Vec::new();
        let mut saved_ids = HashSet::new();
        let mut max_saved_order: Option<u64> = None;
        if sync.head_seq >= existing_seq {
            if sync.full {
                tx.execute("DELETE FROM cached_events WHERE session_id=?1", [&scope])?;
                tx.execute(
                    "INSERT INTO cached_sessions(session_id,head_seq,queue,before_order) VALUES(?1,?2,?3,?4)
                     ON CONFLICT(session_id) DO UPDATE SET head_seq=excluded.head_seq,queue=excluded.queue,before_order=excluded.before_order",
                    params![scope, sync.head_seq, serde_json::to_string(&sync.queue)?, sync.before_order],
                )?;
            } else {
                tx.execute(
                    "INSERT INTO cached_sessions(session_id,head_seq,queue,before_order) VALUES(?1,?2,?3,NULL)
                     ON CONFLICT(session_id) DO UPDATE SET head_seq=max(head_seq,excluded.head_seq),queue=excluded.queue",
                    params![scope, sync.head_seq, serde_json::to_string(&sync.queue)?],
                )?;
            }
            for event in sync.events {
                if event.phase != EventPhase::Saved {
                    live_events.push(event);
                    continue;
                }
                saved_ids.insert(event.id.clone());
                max_saved_order = Some(max_saved_order.map_or(event.order, |m| m.max(event.order)));
                tx.execute(
                    "INSERT INTO cached_events(session_id,position,id,data) VALUES(?1,?2,?3,?4)
                     ON CONFLICT(session_id,position) DO UPDATE SET id=excluded.id,data=excluded.data",
                    params![scope, event.order, event.id, serde_json::to_string(&event)?],
                )?;
            }
        } else {
            for event in sync.events {
                if event.phase != EventPhase::Saved {
                    live_events.push(event);
                }
            }
        }
        tx.commit()?;
        drop(db);

        let mut live = self.live.lock().unwrap();
        if live_events.is_empty() && sync.queue.run_id.is_none() {
            live.remove(&scope);
        } else {
            let entry = live.entry(scope.clone()).or_default();
            if !saved_ids.is_empty() {
                entry.retain(|e| {
                    !saved_ids.contains(&e.id)
                        && max_saved_order.is_none_or(|max| e.order > max)
                });
            }
            for incoming in live_events {
                if let Some(existing) = entry.iter_mut().find(|e| e.id == incoming.id) {
                    if incoming.text.len() >= existing.text.len() || incoming.phase != existing.phase {
                        *existing = incoming;
                    }
                } else {
                    entry.push(incoming);
                }
            }
            if entry.is_empty() {
                live.remove(&scope);
            }
        }
        self.dirty.lock().unwrap().insert(scope);
        Ok(())
    }

    pub fn apply_history(&self, scope: &str, events: Vec<Event>, before_order: Option<u64>) -> Result<()> {
        let mut db = self.writer();
        let tx = db.transaction()?;
        for event in events {
            tx.execute(
                "INSERT INTO cached_events(session_id,position,id,data) VALUES(?1,?2,?3,?4)
                 ON CONFLICT(session_id,position) DO UPDATE SET id=excluded.id,data=excluded.data",
                params![scope, event.order, event.id, serde_json::to_string(&event)?],
            )?;
        }
        tx.execute("UPDATE cached_sessions SET before_order=?2 WHERE session_id=?1", params![scope, before_order])?;
        tx.commit()?;
        self.dirty.lock().unwrap().insert(scope.to_owned());
        Ok(())
    }

    pub fn apply_live(&self, scope: &str, events: Vec<Event>, removed: Vec<String>) {
        let mut live = self.live.lock().unwrap();
        let entry = live.entry(scope.to_owned()).or_default();
        if !removed.is_empty() {
            entry.retain(|e| !removed.contains(&e.id));
        }
        for incoming in events {
            if let Some(existing) = entry.iter_mut().find(|e| e.id == incoming.id) {
                *existing = incoming;
            } else {
                entry.push(incoming);
            }
        }
        self.dirty.lock().unwrap().insert(scope.to_owned());
    }

    pub fn store_full_body(&self, scope: &str, event_id: &str, text: String) -> Result<()> {
        let mut db = self.writer();
        let tx = db.transaction()?;
        let row: Option<(u64, String)> = tx
            .query_row("SELECT position,data FROM cached_events WHERE session_id=?1 AND id=?2", params![scope, event_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((pos, raw)) = row {
            let mut event: Event = serde_json::from_str(&raw)?;
            event.text = text;
            event.body_bytes = None;
            tx.execute("UPDATE cached_events SET data=?3 WHERE session_id=?1 AND position=?2", params![scope, pos, serde_json::to_string(&event)?])?;
        }
        tx.commit()?;
        self.dirty.lock().unwrap().insert(scope.to_owned());
        Ok(())
    }

    pub fn mark_dirty(&self, scope: &str) {
        self.dirty.lock().unwrap().insert(scope.to_owned());
    }

    pub fn changes(&self, scope: &str, force: bool) -> Result<Option<View>> {
        let was_dirty = self.dirty.lock().unwrap().remove(scope);
        if !force && !was_dirty {
            return Ok(None);
        }
        self.snapshot(scope)
    }

    pub fn snapshot(&self, scope: &str) -> Result<Option<View>> {
        let scope_owned = scope.to_owned();
        let (lineage, session, mut saved_events) = self.read(move |db| {
            let lineage: String = db.query_row("SELECT lineage FROM cache_meta WHERE singleton=1", [], |r| r.get(0))
                .optional()?
                .unwrap_or_default();
            let session: Option<(u64, String, Option<u64>)> = db
                .query_row("SELECT head_seq,queue,before_order FROM cached_sessions WHERE session_id=?1", [&scope_owned], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .optional()?;
            let Some(session) = session else { return Ok((lineage, None, vec![])) };
            let mut stmt = db.prepare("SELECT data FROM cached_events WHERE session_id=?1 ORDER BY position ASC")?;
            let raws: Vec<String> = stmt.query_map([&scope_owned], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            let events = raws.into_iter().map(|s| Ok(serde_json::from_str::<Event>(&s)?)).collect::<Result<Vec<_>>>()?;
            Ok((lineage, Some(session), events))
        })?;

        let Some((head_seq, queue_raw, before)) = session else { return Ok(None); };
        let queue: QueueState = serde_json::from_str(&queue_raw)?;

        // Merge in-memory live overlay without duplicating already-saved events.
        let live_events = self.live.lock().unwrap().get(scope).cloned().unwrap_or_default();
        if !live_events.is_empty() {
            let mut by_order: BTreeMap<u64, Event> = saved_events.into_iter().map(|e| (e.order, e)).collect();
            let saved_ids: HashSet<String> = by_order.values().map(|e| e.id.clone()).collect();
            for live in live_events {
                if !saved_ids.contains(&live.id) && !by_order.contains_key(&live.order) {
                    by_order.insert(live.order, live);
                }
            }
            saved_events = by_order.into_values().collect();
        }

        Ok(Some(build_view(scope, &lineage, head_seq, saved_events, queue, before)))
    }

    pub fn copy_ready(&self, scope: &str, ids: &[String]) -> Result<std::result::Result<String, Vec<String>>> {
        ensure!(ids.len() <= 4096, "Copy fewer than 4097 sections at a time");
        let mut seen = BTreeSet::new();
        let ids: Vec<String> = ids.iter().filter(|id| seen.insert((*id).clone())).cloned().collect();
        let Some(view) = self.snapshot(scope)? else { return Ok(Err(ids)); };
        let mut results: HashMap<&str, Vec<&Event>> = HashMap::new();
        for e in &view.events {
            if e.role == EventRole::Tool && let Some(parent) = view.parents.get(&e.id) {
                results.entry(parent).or_default().push(e);
            }
        }
        let mut missing = Vec::new();
        for id in &ids {
            let Some(e) = view.events.iter().find(|e| &e.id == id) else { continue; };
            if e.body_bytes.is_some() {
                missing.push(e.id.clone());
            }
            if let Some(children) = results.get(e.id.as_str()) {
                for child in children {
                    if child.body_bytes.is_some() {
                        missing.push(child.id.clone());
                    }
                }
            }
        }
        if !missing.is_empty() {
            return Ok(Err(missing));
        }
        let mut parts = Vec::new();
        for id in &ids {
            let Some(e) = view.events.iter().find(|e| &e.id == id) else { continue; };
            if e.kind == EventKind::Text && e.role != EventRole::Tool {
                parts.push(crate::feed::message_text(e));
                continue;
            }
            if e.kind == EventKind::Thinking && e.role != EventRole::Tool {
                if !e.text.is_empty() {
                    parts.push(format!("Thinking\n{}", e.text));
                }
                continue;
            }
            let mut tool = format!("Tool · {}", e.tool_name.as_deref().unwrap_or("tool"));
            if e.role != EventRole::Tool && !e.text.is_empty() {
                tool.push_str(&format!("\nInput\n{}", e.text));
            }
            let orphan = [e];
            let children = results.get(e.id.as_str()).map(Vec::as_slice).unwrap_or_else(|| {
                if e.role == EventRole::Tool { &orphan } else { &[] }
            });
            for result in children {
                if result.kind == EventKind::Text && !result.text.is_empty() {
                    tool.push_str(&format!(
                        "\n{}\n{}",
                        if result.is_error { "Error" } else { "Output" },
                        result.text
                    ));
                }
            }
            parts.push(tool);
        }
        let text = parts.join("\n\n");
        ensure!(text.len() <= MAX_CLIPBOARD_BYTES, "Clipboard output exceeds 64 MiB; copy fewer sections");
        Ok(Ok(text))
    }

    pub(crate) fn seed_preview(&self, scope: &str, events: Vec<Event>, queue: QueueState, before: Option<u64>) -> Result<View> {
        let lineage = "preview";
        self.configure(lineage)?;
        self.apply_sync(ChatSync {
            session_id: scope.into(),
            lineage: lineage.into(),
            head_seq: 1,
            full: true,
            events,
            queue,
            before_order: before,
        })?;
        self.snapshot(scope)?.context("Preview snapshot missing")
    }
}

fn build_view(scope: &str, lineage: &str, sequence: u64, events: Vec<Event>, queue: QueueState, before: Option<u64>) -> View {
    let mut parents = HashMap::new();
    let mut states = HashMap::new();
    let mut bodies = HashMap::new();
    let mut incomplete = HashSet::new();
    let mut delivered = Vec::new();
    let mut tool_calls: HashMap<String, String> = HashMap::new();

    for event in &events {
        if event.role == EventRole::User && event.phase == EventPhase::Saved
            && let Some(req_id) = &event.origin.request_id
        {
            delivered.push(req_id.clone());
        }
        if let Some(total) = event.body_bytes {
            bodies.insert(event.id.clone(), Body { total_bytes: total, resident: event.text.len() as u64, limited: true });
            incomplete.insert(event.id.clone());
        }
        if event.kind == EventKind::Tool {
            let state = event.tool_state.unwrap_or(match event.phase {
                EventPhase::Live => ToolState::Writing,
                EventPhase::Interrupted => ToolState::Interrupted,
                EventPhase::Saved => ToolState::Running,
            });
            states.insert(event.id.clone(), state);
            if let Some(call_id) = &event.tool_call_id {
                tool_calls.insert(call_id.clone(), event.id.clone());
            }
        } else if event.role == EventRole::Tool && event.attachment.is_none()
            && let Some(call_id) = &event.tool_call_id
            && let Some(parent_id) = tool_calls.get(call_id)
        {
            parents.insert(event.id.clone(), parent_id.clone());
            states.insert(parent_id.clone(), if event.is_error { ToolState::Failed } else { ToolState::Completed });
        }
    }

    View {
        partial: false,
        generation: format!("{lineage}:{scope}"),
        sequence,
        events,
        queue,
        before,
        after: false,
        delivered,
        bodies,
        incomplete,
        states,
        parents,
    }
}

fn open_conn(path: &Path, read_only: bool) -> Result<Connection> {
    let flags = if read_only {
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
    } else {
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
            | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
    };
    let db = Connection::open_with_flags(path, flags)?;
    db.busy_timeout(DB_BUSY_TIMEOUT)?;
    if read_only {
        db.execute_batch("PRAGMA query_only=ON;")?;
    } else {
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
    }
    Ok(db)
}
