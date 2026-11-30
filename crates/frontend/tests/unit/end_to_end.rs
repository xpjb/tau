#![cfg(unix)]
//! Production controller/transport/store against the real daemon and a
//! local native-provider fixture. No GPU, Pi subprocess, or live account.
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use crate::{
    controller::Controller,
    store::{Settings, Store},
};
use tau_net::*;

use crate::daemon_settings;

async fn until(c: &mut Controller, condition: impl Fn(&Controller) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        c.poll();
        if condition(c) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "Timed out: connection={}, notice={:?}, feed={:?}",
            c.connection,
            c.notice,
            c.selected().map(|chat| (
                &chat.feed.queue,
                &chat.local.pending,
                chat.feed
                    .events
                    .values()
                    .map(|e| (&e.kind, &e.text, &e.error_message))
                    .collect::<Vec<_>>()
            ))
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_native_daemon_chat_queue_upload_settings_fork_and_client_restart() {
    use axum::{Json, Router, extract::State, response::IntoResponse, routing::post};
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[derive(Clone)]
    struct Script {
        calls: Arc<AtomicUsize>,
        gate: Arc<tokio::sync::Notify>,
        requests: tokio::sync::mpsc::UnboundedSender<Value>,
    }
    async fn model(State(script): State<Script>, Json(body): Json<Value>) -> impl IntoResponse {
        let index = script.calls.fetch_add(1, Ordering::SeqCst);
        script.requests.send(body).unwrap();
        if index == 0 {
            script.gate.notified().await;
        }
        assert!(index < 4, "Unexpected extra provider execution");
        let delta = if index == 1 {
            json!({"tool_calls":[{"index":0,"id":"inspect","type":"function","function":{"name":"bash","arguments":"{\"command\":\"find uploads -type f -exec cat {} \\\\; > inspected.txt\"}"}}]})
        } else {
            json!({"content":if index == 0 {"Aborted response must not appear"} else {"Native reply café 😀"}})
        };
        let body = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"index":0,"delta":delta}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":if index == 1 {"tool_calls"} else {"stop"}}],"usage":{"total_tokens":300}})
        );
        ([("content-type", "text/event-stream")], body)
    }
    let server = tempfile::tempdir().unwrap();
    let root = server.path();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model_address = listener.local_addr().unwrap();
    let gate = Arc::new(tokio::sync::Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
    let script = Script {
        calls: calls.clone(),
        gate: gate.clone(),
        requests,
    };
    let provider = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .route("/{*path}", post(model))
                .with_state(script),
        )
        .await
        .unwrap()
    });
    let mut daemon_settings = tau_net::settings::Settings::default();
    daemon_settings.daemon.idle_timeout_seconds = 0;
    daemon_settings.agent.load_agents_files = false;
    let endpoint = daemon_settings.providers.get_mut("openai-codex").unwrap();
    endpoint.api = tau_net::settings::Api::ChatCompletions;
    endpoint.base_url = format!("http://{model_address}");
    endpoint.web_search = false;
    std::fs::write(
        root.join("settings.json"),
        serde_json::to_vec(&daemon_settings).unwrap(),
    )
    .unwrap();
    std::fs::write(
        root.join("auth.json"),
        r#"{"openai-codex":{"type":"api_key","key":"local-fixture-only"}}"#,
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            root.join("auth.json"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    let port = std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let config = taud::Config {
        bind: port,
        bind_v6: None,
        settings_path: root.join("settings.json"), codex_auth_source:None, antigravity_bin:None, antigravity_home:None, antigravity_host_tools:false,
        cwd: root.into(),
        database_path: root.join("tau.sqlite3"),
        telemetry_path: root.join("crash.jsonl"),
        attachment_root: root.join("outbox"),
        upload_root: root.join("uploads"),
    };
    let task = tokio::spawn(taud::run(config));
    let local = tempfile::tempdir().unwrap();
    let store = Store::open(local.path().into()).unwrap();
    store
        .put(
            "",
            "settings",
            &Settings {
                server_url: format!("http://{port}"),
                },
        )
        .unwrap();
    let mut c = Controller::new(store, Arc::new(|| {})).unwrap();
    until(&mut c, |c| c.epoch.is_some()).await;
    c.new_chat().unwrap();
    let session = c.account.selected.clone().unwrap();
    assert_eq!(c.account.draft_chat.as_deref(), Some(session.as_str()));
    assert!(!c.selected().unwrap().feed.synchronized, "The new chat must appear before a server round-trip");
    c.choose_model(&session, "openai-codex/gpt-6-astra").unwrap();
    c.draft("hold".into()).unwrap();
    c.send_prompt().unwrap();
    assert_eq!(c.selected().unwrap().local.pending[0].status, crate::store::Delivery::Sending, "The first send is not gated on a standalone creation response");
    // A provider response is deliberately gated below. Confirmation, the user
    // entry, and release of the local pending send must not await that response.
    until(&mut c, |c| c.account.draft_chat.is_none()
        && c.selected().is_some_and(|chat| chat.feed.synchronized)
        && c.account.sessions.iter().any(|s| s.id == session && s.model.is_some())).await;
    until(&mut c, |c| {
        c.selected().unwrap().feed.queue.run_id.is_some()
            && c.selected().unwrap().local.pending.is_empty()
    })
    .await;
    tokio::time::timeout(Duration::from_secs(5), received.recv())
        .await
        .unwrap()
        .unwrap();
    c.draft("queued café 😀".repeat(4096)).unwrap();
    c.send_prompt().unwrap();
    let queued_request = c.selected().unwrap().local.pending.last().unwrap().request.id.clone();
    until(&mut c, |c| {
        let feed = &c.selected().unwrap().feed;
        feed.queue.requests.first().is_some_and(|q| q.request_id == queued_request)
            && !feed.incomplete.contains(&format!("queued:{queued_request}"))
    })
    .await;
    let queued = c.selected().unwrap().feed.queue.requests[0].clone();
    let generation = c.selected().unwrap().feed.generation.clone();
    c.control(ClientCommand::QueueControl {
        session_id: session.clone(),
        generation: generation.clone(),
        operation: QueueOperation::Edit {
            request_id: queued.request_id.clone(),
            revision: queued.revision,
            text: "edited queue".into(),
        },
    })
    .unwrap();
    until(&mut c, |c| {
        c.selected().unwrap().feed.queue.requests[0].text == "edited queue"
            && c.selected().unwrap().local.pending.iter().all(|p|!matches!(&p.request.command,
                ClientCommand::QueueControl { operation:QueueOperation::Edit {..},.. }))
    })
    .await;
    assert!(c.selected().unwrap().local.pending.iter().all(|p| !matches!(
        &p.request.command,
        ClientCommand::QueueControl { operation: QueueOperation::Edit { .. }, .. }
    )), "The durable edit receipt must settle before the gated model responds");
    let revision = c.selected().unwrap().feed.queue.requests[0].revision;
    c.control(ClientCommand::QueueControl {
        session_id: session.clone(),
        generation: generation.clone(),
        operation: QueueOperation::Delete {
            request_id: queued.request_id,
            revision,
        },
    })
    .unwrap();
    until(&mut c, |c| {
        c.selected().unwrap().feed.queue.requests.is_empty()
    })
    .await;
    c.new_chat().unwrap();
    let other = c.account.selected.clone().unwrap();
    assert_eq!(c.account.sessions[0].id, other, "new chats bump locally");
    assert_eq!(c.account.draft_chat.as_deref(), Some(other.as_str()), "no server create before first send");
    c.select(&session).unwrap();
    assert_eq!(c.account.sessions[0].id, other, "opening the running chat does not bump it");
    c.control(ClientCommand::Abort {
        session_id: session.clone(),
    })
    .unwrap();
    until(&mut c, |c| {
        c.selected().unwrap().feed.queue.run_id.is_none() && c.account.sessions[0].id == session
    })
    .await;
    gate.notify_one();
    let file = local.path().join("résumé.txt");
    std::fs::write(&file, "locally attached contents\n").unwrap();
    c.attach(&file, None).unwrap();
    c.draft("Read this file".into()).unwrap();
    let before_send = c.account.sessions.iter().find(|s| s.id == session).unwrap().updated_at_ms;
    c.send_prompt().unwrap();
    until(&mut c, |c| {
        c.selected().unwrap().feed.queue.requests.len() == 1
            && c.account.sessions.iter().any(|s| s.id == session && s.updated_at_ms > before_send)
    })
    .await;
    // A later local draft in another chat is overtaken only when this run settles.
    c.select(&other).unwrap();
    c.draft("unsent draft in the other chat".into()).unwrap();
    c.select(&session).unwrap();
    assert_eq!(c.account.sessions[0].id, other);
    c.control(ClientCommand::QueueControl {
        session_id: session.clone(),
        generation,
        operation: QueueOperation::Resume { run_id: None },
    })
    .unwrap();
    until(&mut c, |c| {
        c.selected()
            .unwrap()
            .feed
            .events
            .values()
            .any(|e| e.text == "Native reply café 😀" && e.phase == EventPhase::Saved)
            && c.account.sessions[0].id == session
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(root.join("inspected.txt")).unwrap(),
        "locally attached contents\n"
    );
    let request = received.recv().await.unwrap();
    assert!(request["messages"].as_array().unwrap().iter().any(|m| {
        m["role"] == "user"
            && m["content"]
                .as_str()
                .is_some_and(|t| t.contains("Attached files are available at:"))
    }));
    assert!(
        !c.selected()
            .unwrap()
            .feed
            .events
            .values()
            .any(|e| e.text.contains("Aborted response must not appear"))
    );
    c.request(ClientCommand::GetSettings).unwrap();
    until(&mut c, |c| c.daemon_settings.is_some()).await;
    let mut draft = daemon_settings::Draft::new(c.daemon_settings.as_ref().unwrap()).unwrap();
    assert_eq!(draft.revision, 0);
    assert_eq!(daemon_settings::SECTIONS[draft.section], "Prompts");
    assert_eq!(draft.definition().name, "Default system prompt");
    assert!(!draft.definition().help.is_empty());
    draft.apply("Default exact\n").unwrap();
    draft.field = 1;
    draft.apply("openai-codex/gpt-6-astra").unwrap();
    draft.field = 2;
    assert_eq!(draft.text().unwrap(), "Default exact\n");
    assert!(draft.inherit);
    draft.inherit = false;
    draft.apply("").unwrap();
    assert_eq!(draft.text().unwrap(), "");
    assert!(!draft.inherit);
    assert_eq!(draft.reset().unwrap(), "Default exact\n");
    draft.inherit = false;
    draft.apply("").unwrap();
    draft.section = 0;
    draft.field = 1;
    draft.apply("openai-codex/title-without-metadata").unwrap();
    draft.field = 2;
    draft.apply("\n  exact whitespace  \n").unwrap();
    let document = draft.document().unwrap();
    c.request(ClientCommand::SetSettings {
        revision: document.revision,
        settings: Box::new(document.clone()),
    })
    .unwrap();
    until(&mut c, |c| {
        c.daemon_settings
            .as_ref()
            .is_some_and(|s| s.revision == 1)
    })
    .await;
    let saved = c.daemon_settings.as_ref().unwrap();
    assert_eq!(saved.agent.system_prompt, "Default exact\n");
    assert_eq!(saved.agent.model_system_prompts["openai-codex/gpt-6-astra"], "");
    assert_eq!(saved.daemon.title_model.as_ref().unwrap().model_id, "title-without-metadata");
    assert_eq!(saved.daemon.title_prompt, "\n  exact whitespace  \n");
    c.notice = None;
    c.request(ClientCommand::SetSettings {
        revision: 0,
        settings: Box::new(document),
    })
    .unwrap();
    until(&mut c, |c| c.notice.is_some()).await;
    assert!(
        c.notice
            .as_ref()
            .unwrap()
            .to_lowercase()
            .contains("settings")
    );
    c.draft("durable unsent draft 🦀".into()).unwrap();
    drop(c);
    let mut c =
        Controller::new(Store::open(local.path().into()).unwrap(), Arc::new(|| {})).unwrap();
    assert_eq!(c.selected().unwrap().local.draft, "durable unsent draft 🦀");
    assert!(
        !c.selected().unwrap().feed.events.is_empty(),
        "Verified remote blocks must render from cache before the network reconnects"
    );
    until(&mut c, |c| {
        c.selected().unwrap().feed.synchronized && !c.selected().unwrap().feed.events.is_empty()
    })
    .await;
    let entry = c
        .selected()
        .unwrap()
        .feed
        .events
        .values()
        .find(|e| e.role == EventRole::User)
        .unwrap()
        .entry_id
        .clone();
    c.request(ClientCommand::ForkSession {
        session_id: session.clone(),
        entry_id: entry,
    })
    .unwrap();
    until(&mut c, |c| {
        c.account.selected.as_ref().is_some_and(|s| s != &session)
    })
    .await;
    let child = c.account.selected.clone().unwrap();
    for id in [&child, &session] {
        c.request(ClientCommand::DeleteSession {
            session_id: id.clone(),
        })
        .unwrap();
    }
    until(&mut c, |c| {
        !c.account
            .sessions
            .iter()
            .any(|s| s.id == session || s.id == child)
    })
    .await;
    c.new_chat().unwrap();
    let starter = c.account.selected.clone().unwrap();
    c.draft("Keep my draft".into()).unwrap();
    c.choose_model(&starter, "openai-codex/unlisted-exact-id").unwrap();
    c.send_prompt().unwrap();
    let waiting = c.chats[&starter].local.pending.iter().find(|p|p.text=="Keep my draft").unwrap();
    assert!(c.chats[&starter].local.pending.iter().all(|p| !p.text.starts_with("/model ")));
    assert!(matches!(&waiting.request.command, ClientCommand::Prompt { create: Some(create), .. } if create.model.model_id == "unlisted-exact-id"));
    assert_eq!(waiting.status,crate::store::Delivery::Sending);
    assert_eq!(waiting.text,"Keep my draft");
    until(&mut c, |c| c.account.draft_chat.is_none()
        && c.account.sessions.iter().any(|s| s.id == starter && s.model.as_ref().is_some_and(|m| m.model_id == "unlisted-exact-id"))).await;
    let previous = tokio::time::timeout(Duration::from_secs(5), received.recv()).await.unwrap().unwrap();
    assert_eq!(previous["model"],"gpt-6-astra");
    let payload = tokio::time::timeout(Duration::from_secs(5), received.recv()).await.unwrap().unwrap();
    assert_eq!(payload["model"],"unlisted-exact-id");
    // Control status can arrive before the separately streamed display state.
    until(&mut c, |c| c.account.sessions.iter().any(|s| s.id == starter && s.status == SessionStatus::Idle)
        && c.chats[&starter].local.pending.is_empty()).await;
    assert!(c.chats[&starter].local.pending.is_empty());
    c.request(ClientCommand::DeleteSession { session_id:starter.clone() }).unwrap();
    until(&mut c, |c| !c.account.sessions.iter().any(|s| s.id == starter)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    assert!(!root.join("state.json").exists() && !root.join("sessions").exists());
    drop(c);
    task.abort();
    let _ = task.await;
    provider.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_download_over_single_quic_connection_with_sha256_and_resume() {
    use sha2::Digest;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tau_net::{
        quic::Server,
        sync::{BlobHeader, BlobRequest, BlobTarget, ControlServer, StreamKind},
    };
    let root = tempfile::tempdir().unwrap();
    let bytes = (0..150_000).map(|n| (n % 251) as u8).collect::<Vec<_>>();
    let sha = format!("{:x}", sha2::Sha256::digest(&bytes));
    let server = Arc::new(Server::bind("127.0.0.1:0".parse().unwrap(), None, None).unwrap());
    let address = server.addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let blob_reads = Arc::new(AtomicUsize::new(0));
    let conn_count = connections.clone();
    let read_count = blob_reads.clone();
    let payload = Arc::new(bytes.clone());
    let expected_sha = Arc::new(sha);
    let srv_handle = server.clone();
    let task = tokio::spawn(async move {
        while let Some(pending) = srv_handle.accept().await {
            let conn_count = conn_count.clone();
            let read_count = read_count.clone();
            let payload = payload.clone();
            let expected_sha = expected_sha.clone();
            tokio::spawn(async move {
                let Ok(conn) = pending.finish().await else { return; };
                conn_count.fetch_add(1, Ordering::SeqCst);
                while let Ok((kind, mut stream)) = conn.accept().await {
                    match kind {
                        StreamKind::Control => {
                            let _ = stream.send_json(&ControlServer::Message(Box::new(ServerMessage::Hello {
                                protocol_version: PROTOCOL_VERSION,
                                daemon_version: "fixture".into(),
                                lineage: Some("fixture-lineage".into()),
                            }))).await;
                            tokio::spawn(async move { while let Ok(Some(_)) = stream.recv_json::<tau_net::sync::ControlClient>().await {} });
                        }
                        StreamKind::Blob => {
                            let read_count = read_count.clone();
                            let payload = payload.clone();
                            let expected_sha = expected_sha.clone();
                            tokio::spawn(async move {
                                let Ok(Some(req)) = stream.recv_json::<BlobRequest>().await else { return; };
                                let n = read_count.fetch_add(1, Ordering::SeqCst);
                                let BlobTarget::Attachment { .. } = req.target else { return; };
                                let _ = stream.send_json(&BlobHeader::Ok {
                                    total_bytes: payload.len() as u64,
                                    sha256: Some((*expected_sha).clone()),
                                    mime_type: None,
                                }).await;
                                let start = (req.offset as usize).min(payload.len());
                                // Truncate the very first blob stream mid-transfer to exercise resume-by-offset.
                                if n == 0 && start == 0 {
                                    let _ = stream.write_all(&payload[..32_768]).await;
                                    let _ = stream.finish();
                                    return;
                                }
                                let _ = stream.write_all(&payload[start..]).await;
                                let _ = stream.finish();
                            });
                        }
                        _ => {}
                    }
                }
            });
        }
    });
    let store = Store::open(root.path().join("local")).unwrap();
    store.put("", "settings", &Settings { server_url: format!("http://{address}") }).unwrap();
    let mut c = Controller::new(store, Arc::new(|| {})).unwrap();
    until(&mut c, |c| c.epoch.is_some() && c.content_authorized()).await;
    assert_eq!(blob_reads.load(Ordering::SeqCst), 0, "Connecting must not read any files");
    for entry in ["entry?escaped", "second"] {
        let target = c.download("chat/escaped", entry, 50_000_000).unwrap();
        let key = Controller::download_key("chat/escaped", entry);
        until(&mut c, |c| c.downloads.get(&key).is_some_and(|d| d.status.done)).await;
        assert!(c.downloads[&key].status.failure.is_none(), "{:?}", c.downloads[&key].status.failure);
        assert_eq!(std::fs::read(&target).unwrap(), bytes);
    }
    assert_eq!(connections.load(Ordering::SeqCst), 1, "Control and both blob streams share one QUIC connection");
    assert_eq!(blob_reads.load(Ordering::SeqCst), 3, "First file resumed after mid-stream truncation, second completed in one stream");
    drop(c);
    task.abort();
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn projects_sync_between_real_clients_preserve_drafts_and_recover_selection() {
    let server = tempfile::tempdir().unwrap();
    let root = server.path();
    let port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let config = taud::Config { bind:port, bind_v6:None, settings_path:root.join("settings.json"), codex_auth_source:None, antigravity_bin:None, antigravity_home:None, antigravity_host_tools:false, cwd:root.into(), database_path:root.join("tau.sqlite3"),
        telemetry_path:root.join("crashes.jsonl"), attachment_root:root.join("outbox"), upload_root:root.join("uploads") };
    let task = tokio::spawn(taud::run(config));
    let a_root = tempfile::tempdir().unwrap(); let b_root = tempfile::tempdir().unwrap();
    let connect = |path: &std::path::Path| {
        let store = Store::open(path.into()).unwrap();
        store.put("","settings",&Settings { server_url:format!("http://{port}"),}).unwrap();
        Controller::new(store,Arc::new(|| {})).unwrap()
    };
    let mut a = connect(a_root.path()); let mut b = connect(b_root.path());
    until(&mut a, |c| c.epoch.is_some()).await; until(&mut b, |c| c.epoch.is_some()).await;
    let model: SessionModel = "openai-codex/gpt-6-astra".parse().unwrap();
    let general = a.request(ClientCommand::CreateSession { project_id: general_project_id(), model: model.clone() }).unwrap();
    until(&mut a, |c| c.account.sessions.iter().any(|s| s.id == general)).await;
    a.select(&general).unwrap();
    until(&mut a, |c| c.selected().is_some_and(|chat| chat.feed.synchronized) && c.account.sessions.len() == 1).await;
    a.draft("Do not lose this unsent draft".into()).unwrap();
    let file = root.join("draft.txt"); std::fs::write(&file,"attachment").unwrap(); a.attach(&file,None).unwrap();
    let project = uuid::Uuid::new_v4().to_string();
    a.request(ClientCommand::CreateProject { project_id:project.clone(),name:"Build".into(),prompt:"Exact\n  project text\n".into() }).unwrap();
    until(&mut a, |c| c.account.selected_project == project && c.account.projects.iter().any(|p| p.id == project)).await;
    until(&mut b, |c| c.account.projects.iter().any(|p| p.id == project)).await;
    let work = a.request(ClientCommand::CreateSession { project_id: project.clone(), model }).unwrap();
    until(&mut a, |c| c.account.sessions.iter().any(|s| s.id == work)).await;
    a.select(&work).unwrap();
    until(&mut a, |c| c.selected().is_some_and(|chat| chat.feed.synchronized) && c.account.sessions.len() == 2).await;
    assert_ne!(general,work);
    assert_eq!(a.account.sessions.iter().find(|s| s.id == work).unwrap().project_id,project);
    a.request(ClientCommand::MoveSession { session_id:general.clone(),project_id:project.clone() }).unwrap();
    until(&mut a, |c| c.account.sessions.iter().filter(|s| s.project_id == project).count() == 2).await;
    assert_eq!(a.account.selected.as_deref(),Some(work.as_str()),"Moving a clicked chat must not retarget the selected chat");
    assert_eq!(a.chats[&general].local.draft,"Do not lose this unsent draft");
    assert_eq!(a.chats[&general].local.files.len(),1);
    a.request(ClientCommand::RenameSession { session_id:work.clone(),title:"Work started".into() }).unwrap();
    until(&mut b, |c| c.account.sessions.iter().any(|s| s.id == work && s.title == "Work started") && c.account.sessions.iter().all(|s| s.project_id == project)).await;
    assert!(b.project_unread(&project));
    b.select_project(&project, true).unwrap(); assert!(b.project_unread(&project),"Opening the tab does not mark its chats read");
    b.select(&general).unwrap(); b.select(&work).unwrap(); assert!(!b.project_unread(&project));
    b.request(ClientCommand::UpdateProject { project_id:project.clone(),revision:0,name:"Build renamed".into(),prompt:"Revised".into() }).unwrap();
    until(&mut a, |c| c.account.projects.iter().any(|p| p.id == project && p.revision == 1)).await;
    a.request(ClientCommand::UpdateProject { project_id:project.clone(),revision:0,name:"Stale".into(),prompt:"Wrong".into() }).unwrap();
    until(&mut a, |c| c.project_result.as_ref().is_some_and(|(_,ok)| !ok)).await;
    assert_eq!(a.account.projects.iter().find(|p| p.id == project).unwrap().prompt,"Revised");
    drop(b);
    let mut b = connect(b_root.path());
    assert_eq!(b.account.selected_project,project);
    until(&mut b, |c| c.epoch.is_some() && c.selected().is_some_and(|chat| chat.feed.synchronized)).await;
    a.request(ClientCommand::DeleteProject { project_id:project.clone(),revision:1,mode:DeleteProjectMode::MoveToGeneral }).unwrap();
    until(&mut b, |c| c.account.projects.len() == 1 && c.account.sessions.iter().all(|s| s.project_id == GENERAL_PROJECT_ID)).await;
    until(&mut a, |c| c.account.projects.len() == 1 && c.account.sessions.iter().all(|s| s.project_id == GENERAL_PROJECT_ID)).await;
    assert_eq!(b.account.selected_project,GENERAL_PROJECT_ID);
    assert_eq!(a.chats[&general].local.files.len(),1);
    a.request(ClientCommand::CreateProject { project_id:project.clone(),name:"Temporary".into(),prompt:String::new() }).unwrap();
    until(&mut a, |c| c.account.projects.len() == 2 && c.account.selected_project == project).await;
    a.request(ClientCommand::MoveSession { session_id:general.clone(),project_id:project.clone() }).unwrap();
    until(&mut a, |c| c.account.sessions.iter().any(|s| s.id == general && s.project_id == project)).await;
    until(&mut b, |c| c.account.sessions.iter().any(|s| s.id == general && s.project_id == project)).await;
    b.select(&general).unwrap();
    a.request(ClientCommand::DeleteProject { project_id:project.clone(),revision:0,mode:DeleteProjectMode::DeleteChats }).unwrap();
    until(&mut a, |c| c.account.projects.len() == 1 && c.project_result.as_ref().is_some_and(|(_,ok)| *ok) && !c.chats.contains_key(&general)).await;
    until(&mut b, |c| c.account.selected.is_none() && c.account.sessions.len() == 1).await;
    assert!(!a.store.load_chat(&a.identity,&general).unwrap().has_work());
    assert_eq!(b.account.sessions[0].id,work,"Unrelated General chats survive");
    drop(a); drop(b); task.abort(); let _ = task.await;
}
