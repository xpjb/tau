//! Disposable local domain cache and live overlay.
//! Stores committed `Event`s and `QueueState` directly in SQLite (no block tree).
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tau_net::{
    Event, EventKind, EventPhase, EventRole, QueueState, ToolState,
    sync::ChatSync,
};

const DB_BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const CACHE_SCHEMA: u32 = 3;

pub struct View {
    pub generation: String,
    pub sequence: u64,
    pub events: Vec<Event>,
    pub queue: QueueState,
    pub before: Option<u64>,
    pub states: HashMap<String, ToolState>,
    pub parents: HashMap<String, String>,
}

/// Resource interest set sent from controller to network worker.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncPlan {
    pub active: Option<(String, u64)>,
    pub background: Vec<(String, u64)>,
    pub bodies: Vec<(String, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeltaOutcome {
    Applied,
    Gap,
}

#[derive(Clone)]
struct CachedCommitted {
    lineage: String,
    head_seq: u64,
    queue: QueueState,
    before: Option<u64>,
    events: Vec<Event>,
}

#[derive(Default)]
struct LiveState {
    synced_seq: HashMap<String, u64>,
    events: HashMap<String, Vec<Event>>,
    committed: HashMap<String, CachedCommitted>,
    committed_gen: u64,
    dirty: HashSet<String>,
}

#[derive(Clone)]
pub struct Cache {
    db: Arc<Mutex<Connection>>,
    reader: Arc<Mutex<Connection>>,
    live: Arc<Mutex<LiveState>>,
}

impl Cache {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let db = open_conn(path, false)?;
        let version: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        let has_cache_meta = db
            .query_row("SELECT 1 FROM sqlite_master WHERE type='table' AND name='cache_meta'", [], |_| Ok(()))
            .optional()?
            .is_some();
        if version != CACHE_SCHEMA || !has_cache_meta {
            db.execute_batch(
                "DROP TABLE IF EXISTS block_parts; DROP TABLE IF EXISTS block_cache_access;
                 DROP TABLE IF EXISTS block_cache_tombstones; DROP TABLE IF EXISTS block_cache_feeds;
                 DROP TABLE IF EXISTS block_changes; DROP TABLE IF EXISTS block_chunks;
                 DROP TABLE IF EXISTS blocks; DROP TABLE IF EXISTS block_usage;
                 DROP TABLE IF EXISTS block_metadata_usage; DROP TABLE IF EXISTS block_limits;
                 DROP TABLE IF EXISTS block_state; DROP TABLE IF EXISTS replica_epoch;
                 DROP TABLE IF EXISTS cache_meta; DROP TABLE IF EXISTS cached_sessions; DROP TABLE IF EXISTS cached_events;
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
            live: Arc::new(Mutex::new(LiveState::default())),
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

    pub fn lineage(&self) -> Result<String> {
        self.read(|db| Ok(db.query_row("SELECT lineage FROM cache_meta WHERE singleton=1", [], |r| r.get(0)).optional()?.unwrap_or_default()))
    }

    fn wipe_tables(&self, lineage: Option<&str>) -> Result<()> {
        let mut db = self.writer();
        if let Some(lineage) = lineage {
            let current: Option<String> = db.query_row("SELECT lineage FROM cache_meta WHERE singleton=1", [], |r| r.get(0)).optional()?;
            if current.as_deref() == Some(lineage) { return Ok(()); }
        }
        let tx = db.transaction()?;
        tx.execute("DELETE FROM cached_events", [])?;
        tx.execute("DELETE FROM cached_sessions", [])?;
        if let Some(lineage) = lineage {
            tx.execute("INSERT INTO cache_meta(singleton,lineage) VALUES(1,?1) ON CONFLICT(singleton) DO UPDATE SET lineage=excluded.lineage", [lineage])?;
        }
        tx.commit()?;
        *self.live.lock().unwrap() = LiveState::default();
        Ok(())
    }

    pub fn configure(&self, lineage: &str) -> Result<()> { self.wipe_tables(Some(lineage)) }

    pub fn clear(&self) -> Result<()> { self.wipe_tables(None) }

    pub fn reset_connection(&self) {
        let mut live = self.live.lock().unwrap();
        live.synced_seq.clear();
        live.events.clear();
    }

    pub fn is_synced(&self, scope: &str) -> bool {
        self.live.lock().unwrap().synced_seq.contains_key(scope)
    }

    pub fn mark_unsynced(&self, scope: &str) {
        let mut live = self.live.lock().unwrap();
        live.synced_seq.remove(scope);
        live.events.remove(scope);
    }

    pub fn take_dirty(&self) -> Vec<String> {
        self.live.lock().unwrap().dirty.drain().collect()
    }

    pub fn head_seq(&self, scope: &str) -> u64 {
        let scope = scope.to_owned();
        self.read(move |db| Ok(db.query_row("SELECT head_seq FROM cached_sessions WHERE session_id=?1", [&scope], |r| r.get(0)).optional()?.unwrap_or(0))).unwrap_or(0)
    }

    pub fn has_snapshot(&self, scope: &str) -> Result<bool> {
        let scope = scope.to_owned();
        self.read(move |db| Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM cached_sessions WHERE session_id=?1)", [&scope], |r| r.get(0))?))
    }

    fn finish_commit(
        &self,
        scope: String,
        head_seq: u64,
        saved_ids: &HashSet<String>,
        removed: &[String],
        max_saved_order: Option<u64>,
        live_events: Vec<Event>,
        running: bool,
    ) {
        let mut live = self.live.lock().unwrap();
        live.committed.remove(&scope);
        live.committed_gen = live.committed_gen.wrapping_add(1);
        live.synced_seq.insert(scope.clone(), head_seq);
        let prune_live = live_events.is_empty() && !running;
        if let Some(entry) = if !live_events.is_empty() { Some(live.events.entry(scope.clone()).or_default()) } else { live.events.get_mut(&scope) } {
            entry.retain(|e| {
                !saved_ids.contains(&e.id)
                    && !removed.contains(&e.id)
                    && max_saved_order.is_none_or(|m| e.order > m)
                    && (!prune_live || e.phase != EventPhase::Live)
            });
            for incoming in live_events {
                if let Some(existing) = entry.iter_mut().find(|e| e.id == incoming.id) {
                    if incoming.text.len() >= existing.text.len() || incoming.phase != existing.phase {
                        *existing = incoming;
                    }
                } else {
                    entry.push(incoming);
                }
            }
            if entry.is_empty() { live.events.remove(&scope); }
        }
        live.dirty.insert(scope);
    }

    pub fn apply_sync(&self, sync: ChatSync) -> Result<()> {
        self.configure(&sync.lineage)?;
        let scope = sync.session_id;
        let mut db = self.writer();
        let tx = db.transaction()?;
        let existing_seq: Option<u64> = tx.query_row("SELECT head_seq FROM cached_sessions WHERE session_id=?1", [&scope], |r| r.get(0)).optional()?;
        if let Some(existing) = existing_seq && sync.head_seq < existing {
            drop(tx);
            drop(db);
            self.live.lock().unwrap().synced_seq.entry(scope).and_modify(|s| *s = (*s).max(existing)).or_insert(existing);
            return Ok(());
        }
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
        let (saved_ids, max_saved_order, live_events) = upsert_events(&tx, &scope, sync.events)?;
        tx.commit()?;
        drop(db);
        self.finish_commit(scope, sync.head_seq, &saved_ids, &[], max_saved_order, live_events, sync.queue.run_id.is_some());
        Ok(())
    }

    pub fn apply_delta(
        &self,
        scope: &str,
        prev_seq: u64,
        head_seq: u64,
        events: Vec<Event>,
        removed: Vec<String>,
        queue: QueueState,
    ) -> Result<DeltaOutcome> {
        let mut db = self.writer();
        let tx = db.transaction()?;
        let existing_seq: Option<u64> = tx.query_row("SELECT head_seq FROM cached_sessions WHERE session_id=?1", [scope], |r| r.get(0)).optional()?;
        if existing_seq.is_none_or(|existing| existing < prev_seq) {
            drop(tx);
            drop(db);
            self.mark_unsynced(scope);
            return Ok(DeltaOutcome::Gap);
        }
        if let Some(existing) = existing_seq && existing >= head_seq {
            drop(tx);
            drop(db);
            let saved_ids: HashSet<&str> = events.iter().map(|e| e.id.as_str()).collect();
            let mut live = self.live.lock().unwrap();
            live.synced_seq.entry(scope.to_owned()).and_modify(|s| *s = (*s).max(existing)).or_insert(existing);
            if let Some(entry) = live.events.get_mut(scope) {
                entry.retain(|e| !saved_ids.contains(e.id.as_str()) && !removed.contains(&e.id));
                if entry.is_empty() { live.events.remove(scope); }
            }
            return Ok(DeltaOutcome::Applied);
        }
        tx.execute("UPDATE cached_sessions SET head_seq=?2, queue=?3 WHERE session_id=?1", params![scope, head_seq, serde_json::to_string(&queue)?])?;
        let (saved_ids, max_saved_order, live_events) = upsert_events(&tx, scope, events)?;
        tx.commit()?;
        drop(db);
        self.finish_commit(scope.to_owned(), head_seq, &saved_ids, &removed, max_saved_order, live_events, queue.run_id.is_some());
        Ok(DeltaOutcome::Applied)
    }

    pub fn apply_history(&self, scope: &str, events: Vec<Event>, before_order: Option<u64>) -> Result<()> {
        let mut db = self.writer();
        let tx = db.transaction()?;
        upsert_events(&tx, scope, events)?;
        tx.execute("UPDATE cached_sessions SET before_order=?2 WHERE session_id=?1", params![scope, before_order])?;
        tx.commit()?;
        let mut live = self.live.lock().unwrap();
        live.committed.remove(scope);
        live.committed_gen = live.committed_gen.wrapping_add(1);
        live.dirty.insert(scope.to_owned());
        Ok(())
    }

    pub fn apply_live(&self, scope: &str, head_seq: u64, events: Vec<Event>, removed: Vec<String>) -> DeltaOutcome {
        let mut live = self.live.lock().unwrap();
        if live.synced_seq.get(scope).copied().is_none_or(|seq| seq < head_seq) {
            live.synced_seq.remove(scope);
            live.events.remove(scope);
            return DeltaOutcome::Gap;
        }
        let entry = live.events.entry(scope.to_owned()).or_default();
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
        if entry.is_empty() {
            live.events.remove(scope);
        }
        live.dirty.insert(scope.to_owned());
        DeltaOutcome::Applied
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
        let mut live = self.live.lock().unwrap();
        live.committed.remove(scope);
        live.committed_gen = live.committed_gen.wrapping_add(1);
        live.dirty.insert(scope.to_owned());
        Ok(())
    }

    pub fn snapshot(&self, scope: &str) -> Result<Option<View>> {
        let (cached, gen_before) = {
            let live = self.live.lock().unwrap();
            (live.committed.get(scope).cloned(), live.committed_gen)
        };
        let CachedCommitted { lineage, head_seq, queue, before, events: mut saved_events } = match cached {
            Some(cached) => cached,
            None => {
                let scope_owned = scope.to_owned();
                let (lineage, session, saved_events) = self.read(move |db| {
                    let lineage: String = db.query_row("SELECT lineage FROM cache_meta WHERE singleton=1", [], |r| r.get(0)).optional()?.unwrap_or_default();
                    let session: Option<(u64, String, Option<u64>)> = db
                        .query_row("SELECT head_seq,queue,before_order FROM cached_sessions WHERE session_id=?1", [&scope_owned], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                        .optional()?;
                    let Some(session) = session else { return Ok((lineage, None, vec![])) };
                    let mut stmt = db.prepare("SELECT data FROM cached_events WHERE session_id=?1 ORDER BY position ASC")?;
                    let raws: Vec<String> = stmt.query_map([&scope_owned], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
                    let events = raws.into_iter().map(|s| Ok(serde_json::from_str::<Event>(&s)?)).collect::<Result<Vec<_>>>()?;
                    Ok((lineage, Some(session), events))
                })?;
                let Some((head_seq, queue_raw, before)) = session else { return Ok(None); };
                let queue: QueueState = serde_json::from_str(&queue_raw)?;
                let fresh = CachedCommitted { lineage, head_seq, queue, before, events: saved_events };
                let mut live = self.live.lock().unwrap();
                if live.committed_gen == gen_before {
                    if live.committed.len() >= 8 && !live.committed.contains_key(scope) {
                        live.committed.clear();
                    }
                    live.committed.insert(scope.to_owned(), fresh.clone());
                }
                fresh
            }
        };
        let live_events = self.live.lock().unwrap().events.get(scope).cloned().unwrap_or_default();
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
        let mut parents = HashMap::new();
        let mut states = HashMap::new();
        let mut tool_calls: HashMap<String, String> = HashMap::new();
        for event in &saved_events {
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
        Ok(Some(View {
            generation: format!("{lineage}:{scope}"),
            sequence: head_seq,
            events: saved_events,
            queue,
            before,
            states,
            parents,
        }))
    }

    #[cfg(not(target_os = "android"))]
    pub(crate) fn seed_preview(&self, scope: &str, events: Vec<Event>, queue: QueueState, before: Option<u64>) -> Result<View> {
        use anyhow::Context;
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

fn upsert_events(tx: &Connection, scope: &str, events: Vec<Event>) -> Result<(HashSet<String>, Option<u64>, Vec<Event>)> {
    let mut saved_ids = HashSet::new();
    let mut max_saved_order: Option<u64> = None;
    let mut live_events = Vec::new();
    for event in events {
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
    Ok((saved_ids, max_saved_order, live_events))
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
