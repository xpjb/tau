use super::*;
use tau_net::sync::{CHUNK_BYTES, UploadSpec};

fn file_spec(id: &str, session: &str, bytes: &[u8]) -> UploadSpec {
    UploadSpec {
        id: id.into(),
        session_id: session.into(),
        file_name: "kept.bin".into(),
        length: bytes.len() as u64,
        hash: blake3::hash(bytes).to_hex().to_string(),
    }
}
async fn upload(manager: &AgentManager, spec: &UploadSpec, bytes: &[u8]) {
    manager.begin_upload(spec.clone()).await.unwrap();
    for (n, chunk) in bytes.chunks(CHUNK_BYTES).enumerate() {
        manager.write_upload(spec.clone(), (n * CHUNK_BYTES) as u64, chunk.to_vec()).await.unwrap();
    }
}

#[tokio::test]
async fn sqlite_full_cannot_accept_a_prompt_or_start_provider_work() {
    let mut model = ModelServer::start(vec![completion("done", vec![])]).await;
    let (_root, manager) = manager_fixture(&model, Api::ChatCompletions).await;
    let id = manager.create_session("general").await.unwrap();
    let before: u64 = manager.inner.state.read(|db| Ok(db.query_row("SELECT sequence FROM sync_state WHERE singleton=1", [], |r| r.get(0))?)).await.unwrap();
    manager.inner.state.access(|db| {
        let pages: u64 = db.query_row("PRAGMA page_count", [], |r| r.get(0))?;
        db.pragma_update(None, "max_page_count", pages)?;
        Ok(())
    }).await.unwrap();
    let text = "full database ".repeat(4000);
    let error = manager.prompt(&id, &text, "full-prompt").await.err().unwrap();
    assert!(format!("{error:#}").contains("full"));
    assert!(manager.inner.state.receipt(&id, "full-prompt").await.unwrap().is_none());
    assert!(manager.inner.state.queue(&id).await.unwrap().requests.is_empty());
    let after: u64 = manager.inner.state.read(|db| Ok(db.query_row("SELECT sequence FROM sync_state WHERE singleton=1", [], |r| r.get(0))?)).await.unwrap();
    assert_eq!(after, before);
    assert!(model.requests.try_recv().is_err());
    manager.inner.state.access(|db| { db.pragma_update(None, "max_page_count", 8192)?; Ok(()) }).await.unwrap();
    manager.prompt(&id, &text, "full-prompt").await.unwrap();
    model.request().await;
    manager.shutdown().await;
}

#[tokio::test]
async fn upload_ownership_survives_fork_parent_delete_and_rejects_changed_publications() {
    let model = ModelServer::start(vec![]).await;
    let (_root, manager) = manager_fixture(&model, Api::ChatCompletions).await;
    let id = manager.create_session("general").await.unwrap();
    let bytes = vec![42; CHUNK_BYTES * 2];
    let spec = file_spec("owned", &id, &bytes);
    upload(&manager, &spec, &bytes).await;
    let (a, b) = tokio::join!(manager.finish_upload(spec.clone()), manager.finish_upload(spec.clone()));
    let path = a.unwrap().file.unwrap().path;
    assert_eq!(path, b.unwrap().file.unwrap().path);
    let child = manager.clone_session(&id).await.unwrap();
    let grandchild = manager.clone_session(&child).await.unwrap();
    manager.delete_session(&id).await.unwrap();
    manager.delete_session(&child).await.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    let other = manager.create_session("general").await.unwrap();
    let changed = file_spec("owned", &other, b"different");
    assert!(manager.begin_upload(changed).await.unwrap_err().to_string().contains("bound"));
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    manager.delete_session(&grandchild).await.unwrap();
    assert!(!std::path::Path::new(&path).exists());
    let late = file_spec("late", &other, b"abcd");
    manager.begin_upload(late.clone()).await.unwrap();
    manager.delete_session(&other).await.unwrap();
    assert!(manager.write_upload(late.clone(), 0, b"abcd".to_vec()).await.is_err());
    assert!(manager.finish_upload(late).await.is_err());
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_after_file_rename_keeps_finalization_owned_until_sqlite_seals() {
    let model = ModelServer::start(vec![]).await;
    let (_root, manager) = manager_fixture(&model, Api::ChatCompletions).await;
    let id = manager.create_session("general").await.unwrap();
    let bytes = vec![13; CHUNK_BYTES * 2];
    let spec = file_spec("cancel-publication", &id, &bytes);
    upload(&manager, &spec, &bytes).await;
    let publication = manager.inner.upload_publication.lock().await;
    let task = tokio::spawn({ let manager = manager.clone(); let spec = spec.clone(); async move { manager.finish_upload(spec).await } });
    let dir = manager.inner.config.upload_root.join(&id);
    let end = std::time::Instant::now() + Duration::from_secs(5);
    let target = dir.join(format!("{}-kept.bin", blake3::hash(&serde_json::to_vec(&spec).unwrap()).to_hex()));
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    // Wait until finish_upload has registered the unsealed file_publications row and reached upload_publication lock.
    while manager.inner.state.read(|db| Ok(db.query_row("SELECT count(*) FROM file_publications WHERE id='cancel-publication'", [], |r| r.get::<_, u64>(0))?)).await.unwrap() == 0 {
        assert!(std::time::Instant::now() < end);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let gate = tokio::spawn({ let state = manager.inner.state.clone(); async move { state.access(move |_| { let _ = entered.send(()); blocked.recv()?; Ok(()) }).await } });
    waiting.await.unwrap();
    drop(publication);
    while !target.exists() {
        assert!(std::time::Instant::now() < end);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(manager.inner.block_imports.clone().try_acquire_many_owned(2).is_err(), "Cancelled caller released a still-running finalizer's capacity");
    release.send(()).unwrap();
    gate.await.unwrap().unwrap();
    loop {
        if manager.begin_upload(spec.clone()).await.unwrap().sealed { break; }
        assert!(std::time::Instant::now() < end);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(std::fs::read(&target).unwrap(), bytes);
    std::fs::write(&target, vec![14; bytes.len()]).unwrap();
    assert!(manager.begin_upload(spec).await.is_err());
    manager.shutdown().await;
}

#[tokio::test]
async fn catalogue_pages_reset_on_membership_change_and_delete_many_cold_chats() {
    let model = ModelServer::start(vec![]).await;
    let (_root, manager) = manager_fixture(&model, Api::ChatCompletions).await;
    let topic = uuid::Uuid::new_v4().to_string();
    manager.create_project(topic.clone(), "Many".into(), "context".repeat(9000)).await.unwrap();
    let first = manager.create_session(&topic).await.unwrap();
    manager.close_session(&first).await.unwrap();
    manager.inner.state.access({
        let first = first.clone();
        move |db| {
            let raw: String = db.query_row("SELECT data FROM sessions WHERE id=?1", [first], |r| r.get(0))?;
            let tx = db.transaction()?;
            for n in 0..140 {
                let id = format!("cold-{n:03}");
                tx.execute("INSERT INTO sessions(id,data,queue,activity,starter,head_seq) VALUES(?1,?2,?3,0,0,0)",
                    rusqlite::params![id, raw, serde_json::to_string(&tau_net::QueueState::native())?])?;
            }
            tx.commit()?;
            Ok(())
        }
    }).await.unwrap();
    let count = manager.inner.runtimes.lock().await.len();
    let tau_net::ServerMessage::SessionPage { revision, next, sessions, .. } = manager.list_page("catalog".into(), false, None, 0).await.unwrap() else { panic!() };
    assert_eq!(sessions.len(), 64);
    assert!(next.is_some());
    let tau_net::ServerMessage::SessionPage { sessions: second, after, .. } = manager.list_page("catalog".into(), false, next.clone(), revision).await.unwrap() else { panic!() };
    assert_eq!(after, next);
    assert_eq!(second.len(), 64);
    assert!(sessions.iter().all(|a| second.iter().all(|b| a.id != b.id)));
    assert_eq!(manager.inner.runtimes.lock().await.len(), count);
    manager.inner.state.rename(&first, "Changed".into(), false).await.unwrap();
    let tau_net::ServerMessage::SessionPage { revision: new, after, .. } = manager.list_page("catalog".into(), false, next, revision).await.unwrap() else { panic!() };
    assert_ne!(new, revision);
    assert!(after.is_none());
    for n in 0..10 { manager.create_project(uuid::Uuid::new_v4().to_string(), format!("Other {n}"), String::new()).await.unwrap(); }
    let tau_net::ServerMessage::ProjectPage { projects, next, .. } = manager.list_page("catalog".into(), true, None, 0).await.unwrap() else { panic!() };
    assert_eq!(projects.len(), 8);
    assert!(next.is_some());
    manager.delete_project(topic, 0, tau_net::DeleteProjectMode::DeleteChats).await.unwrap();
    assert!(manager.inner.state.list().await.unwrap().is_empty());
    manager.shutdown().await;
}

#[tokio::test]
async fn restored_execution_requires_review_and_review_does_not_run_or_replay() {
    let model = ModelServer::start(vec![]).await;
    let (root, manager) = manager_fixture(&model, Api::ChatCompletions).await;
    let id = manager.create_session("general").await.unwrap();
    let generation = manager.runtime(&id).await.unwrap().content.lock().await.transcript.as_ref().unwrap().generation.clone();
    manager.queue_control(&id, &generation, "hold", tau_net::QueueOperation::Pause { run_id: None, boundary: "turn".into() }).await.unwrap();
    manager.prompt(&id, "Held work", "held").await.unwrap();
    let config = manager.inner.config.clone();
    manager.shutdown().await;
    drop(manager);
    crate::maintenance::rotate_lineage(&root.path().join("tau.sqlite3")).await.unwrap();
    let manager = AgentManager::new(config, StateStore::load(root.path().join("tau.sqlite3")).await.unwrap()).await.unwrap();
    assert!(manager.prompt(&id, "not yet", "guarded").await.err().unwrap().to_string().contains("Restored"));
    let child = manager.clone_session(&id).await.unwrap();
    assert!(manager.inner.state.restore_review(&child).await.unwrap());
    let generation = format!("{}:{id}", manager.inner.state.lineage().await.unwrap());
    assert!(manager.queue_control(&id, &generation, "resume-restored", tau_net::QueueOperation::Resume { run_id: None }).await.is_err());
    let error = manager.queue_control(&id, &generation, "prefix-restored", tau_net::QueueOperation::Prefix {
        run_id: None,
        boundary: "turn".into(),
        requests: vec![tau_net::QueueRef { request_id: "held".into(), revision: 0 }],
    }).await.unwrap_err();
    assert!(error.to_string().contains("Restored"), "Run-through must obey the same restore-review guard as Play");
    assert!(manager.inner.state.receipt(&id, "prefix-restored").await.unwrap().is_none());
    manager.inner.state.review_restore(&id).await.unwrap();
    assert!(!manager.inner.state.restore_review(&id).await.unwrap());
    assert!(manager.inner.state.receipt(&id, "guarded").await.unwrap().is_none());
    assert_eq!(manager.inner.state.queue(&id).await.unwrap().requests.len(), 1);
    assert_eq!(manager.runtime(&id).await.unwrap().snapshot().status, tau_net::SessionStatus::Idle);
    manager.shutdown().await;
}

#[tokio::test]
async fn export_keeps_source_safe_and_rejects_future_schema_version() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("source.sqlite3");
    let state = StateStore::load(path.clone()).await.unwrap();
    let parent = state.create(Settings::default().agent.model, "medium".into(), "general".into()).await.unwrap();
    assert!(state.export_history(&parent, &path).await.is_err());
    let export = root.path().join("history.json");
    state.export_history(&parent, &export).await.unwrap();
    let value: Value = serde_json::from_slice(&std::fs::read(export).unwrap()).unwrap();
    assert_eq!(value["sessionId"], parent);
    assert_eq!(value["format"], "tau-history");
    state.access(|db| { db.execute_batch("PRAGMA user_version=999")?; Ok(()) }).await.unwrap();
    assert!(StateStore::load(path).await.is_err());
    assert!(state.get(&parent).await.unwrap().is_some());
}
