//! Android uses this same Store -> Controller path before its first frame.
//! Keep a real WAL writer alive until startup finishes: sleeps cannot hide the race.
use rusqlite::Connection;
use std::{path::Path, sync::{Arc, mpsc}, thread, time::{Duration, Instant}};
use tau_frontend::{replica::Cache, controller::Controller, store::{Settings, Store, hash}};
use tau_net::*;

fn while_writing<T: Send + 'static>(path: &Path, open: impl FnOnce() -> anyhow::Result<T> + Send + 'static) -> T {
    let writer = Connection::open(path).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (send, receive) = mpsc::channel();
    let worker = thread::spawn(move || {
        let started = Instant::now();
        let result = open();
        send.send((result, started.elapsed())).unwrap();
    });
    let result = receive.recv_timeout(Duration::from_secs(1));
    // Release before asserting, including on the old, blocking implementation.
    writer.execute_batch("ROLLBACK").unwrap();
    worker.join().unwrap();
    let (result, elapsed) = result.expect("startup waited for an unrelated SQLite writer");
    eprintln!("startup with WAL writer still held: {elapsed:?}");
    result.unwrap()
}

#[test]
fn current_authored_store_opens_without_waiting_for_a_writer() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().into()).unwrap();
    store.put("pair", "draft", &"keep authored bytes").unwrap();
    drop(store);
    let path = root.path().to_owned();
    let store = while_writing(&root.path().join("client.sqlite3"), move || Store::open(path));
    assert_eq!(store.get::<String>("pair", "draft").unwrap(), "keep authored bytes");
    store.put("pair", "after", &"still writable").unwrap();
}

#[test]
fn current_replica_opens_without_waiting_for_a_writer() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().into()).unwrap();
    let cache = store.block_cache("pair").unwrap();
    let path = root.path().join("blocks").join(format!("{}.sqlite3", hash("pair")));
    let reopen = path.clone();
    let second = while_writing(&path, move || Cache::open(&reopen));
    // Both leases remain live; neither opener may unlink/recreate the replica.
    cache.clear().unwrap();
    second.clear().unwrap();
}

#[test]
fn selected_cached_chat_and_draft_restore_without_waiting_for_a_writer() {
    let root = tempfile::tempdir().unwrap();
    let mut c = Controller::new(Store::open(root.path().into()).unwrap(), Arc::new(|| {})).unwrap();
    let identity = Settings::default().identity();
    c.select("chat").unwrap();
    c.draft("unsent local work".into()).unwrap();
    let event: Event = serde_json::from_value(serde_json::json!({
        "id":"saved", "entryId":"saved", "order":1, "role":"assistant", "phase":"saved", "kind":"text",
        "text":"verified offline body", "origin":{}, "isError":false
    })).unwrap();
    c.preview("chat", vec![event], QueueState::default(), None).unwrap();
    let replica = root.path().join("blocks").join(format!("{}.sqlite3", hash(&identity)));
    let source: String = Connection::open(&replica).unwrap()
        .query_row("SELECT lineage FROM cache_meta WHERE singleton=1", [], |r| r.get(0)).unwrap();
    c.store.bind_source(&identity, &source).unwrap();
    drop(c);
    let path = root.path().to_owned();
    let c = while_writing(&replica, move || Controller::new(Store::open(path)?, Arc::new(|| {})));
    assert_eq!(c.account.selected.as_deref(), Some("chat"));
    let chat = c.selected().unwrap();
    assert_eq!(chat.local.draft, "unsent local work");
    assert_eq!(chat.feed.events[&1].text, "verified offline body");
    assert!(c.epoch.is_none());
}

#[test]
fn authored_migration_preserves_work_and_rejects_a_future_version() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().into()).unwrap();
    store.put("pair", "draft", &"keep this through migration").unwrap();
    drop(store);
    let db = Connection::open(root.path().join("client.sqlite3")).unwrap();
    db.execute_batch("PRAGMA user_version=1").unwrap();
    let store = Store::open(root.path().into()).unwrap();
    assert_eq!(store.get::<String>("pair", "draft").unwrap(), "keep this through migration");
    assert_eq!(db.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0)).unwrap(), 2);
    drop(store);
    db.execute_batch("PRAGMA user_version=999").unwrap();
    assert!(Store::open(root.path().into()).is_err());
    assert_eq!(db.query_row("SELECT value FROM local WHERE key='draft'", [], |r| r.get::<_, String>(0)).unwrap(), "\"keep this through migration\"");
    assert_eq!(db.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0)).unwrap(), 999);
}


#[test]
fn pre_quic_v2_block_cache_migrates_cleanly_to_domain_cache() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("legacy.sqlite3");
    {
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE block_state(singleton INTEGER PRIMARY KEY CHECK(singleton=1), lineage TEXT NOT NULL);
             CREATE TABLE blocks(scope TEXT NOT NULL, id TEXT NOT NULL, PRIMARY KEY(scope, id));
             CREATE TABLE block_chunks(hash TEXT PRIMARY KEY, data BLOB NOT NULL);
             CREATE TABLE block_parts(
                 scope TEXT NOT NULL, id TEXT NOT NULL, hash TEXT NOT NULL REFERENCES block_chunks(hash),
                 FOREIGN KEY(scope, id) REFERENCES blocks(scope, id) ON DELETE CASCADE
             );
             CREATE TABLE block_cache_access(
                 scope TEXT NOT NULL, id TEXT NOT NULL,
                 FOREIGN KEY(scope, id) REFERENCES blocks(scope, id) ON DELETE CASCADE
             );
             CREATE TABLE replica_epoch(singleton INTEGER PRIMARY KEY, epoch INTEGER NOT NULL);
             INSERT INTO blocks VALUES('chat', 'b1');
             INSERT INTO block_chunks VALUES('h1', X'01');
             INSERT INTO block_parts VALUES('chat', 'b1', 'h1');
             INSERT INTO block_cache_access VALUES('chat', 'b1');
             PRAGMA user_version = 2;",
        ).unwrap();
    }
    let cache = Cache::open(&path).unwrap();
    cache.configure("lin-1").unwrap();
    let db = Connection::open(&path).unwrap();
    assert_eq!(db.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0)).unwrap(), 3);
    assert_eq!(db.query_row("SELECT lineage FROM cache_meta WHERE singleton=1", [], |r| r.get::<_, String>(0)).unwrap(), "lin-1");
}
