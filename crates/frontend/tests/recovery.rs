use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tau_frontend::{
    controller::Controller,
    store::{Delivery, Settings, Store},
    net::{Command, Event as NetworkEvent, Network},
};
use tau_net::{
    *,
    quic::{Connection, Server, Stream},
    sync::{ControlClient, ControlServer, StreamKind},
};

fn spawn_control_peer<F, Fut>(handler: F) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>)
where
    F: Fn(Connection, Stream) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let server = Arc::new(Server::bind("127.0.0.1:0".parse().unwrap(), None, None).unwrap());
    let address = server.addr().unwrap();
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        while let Some(pending) = server.accept().await {
            let handler = handler.clone();
            tokio::spawn(async move {
                let Ok(conn) = pending.finish().await else { return; };
                while let Ok((kind, stream)) = conn.accept().await {
                    if kind == StreamKind::Control {
                        let handler = handler.clone();
                        let conn = conn.clone();
                        tokio::spawn(async move { handler(conn, stream).await });
                    }
                }
            });
        }
    });
    (address, task)
}


fn chat_model(c: &Controller, id: &str) -> Option<SessionModel> {
    c.account.sessions.iter().find(|s| s.id == id).and_then(|s| s.model.clone())
}

#[test]
fn offline_draft_model_topic_and_send_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = Controller::new(Store::open(dir.path().into()).unwrap(), Arc::new(|| {})).unwrap();
    let topic = uuid::Uuid::new_v4().to_string();
    c.account.projects.push(Project { id: topic.clone(), name: "Work".into(), prompt: String::new(), revision: 0 });
    c.select_project(&topic, true).unwrap();
    c.new_chat().unwrap();
    let id = c.account.selected.clone().unwrap();
    assert_eq!(c.account.draft_chat.as_deref(), Some(id.as_str()));
    assert_eq!(c.account.sessions[0].title, "New chat");
    assert_eq!(c.account.sessions[0].project_id, topic);
    assert!(c.quick_start(&id));
    c.draft("Offline work message".into()).unwrap();
    for slug in ["openai-codex/first", "openrouter/exact/manual-id", "openai-codex/last"] {
        c.choose_model(&id, slug).unwrap();
        assert_eq!(chat_model(&c, &id), Some(slug.parse().unwrap()));
        assert!(c.selected().unwrap().local.pending.is_empty(), "Selection creates no RPC or outbox control");
        assert!(c.quick_start(&id));
    }
    drop(c);
    let mut c = Controller::new(Store::open(dir.path().into()).unwrap(), Arc::new(|| {})).unwrap();
    let chosen: SessionModel = "openai-codex/last".parse().unwrap();
    assert_eq!(c.account.draft_chat.as_deref(), Some(id.as_str()));
    assert_eq!(c.account.selected.as_deref(), Some(id.as_str()));
    assert_eq!(c.account.selected_project, topic);
    assert_eq!(chat_model(&c, &id), Some(chosen.clone()));
    assert_eq!(c.account.last_model.as_ref(), Some(&chosen));
    c.install_sessions(vec![]).unwrap();
    c.message(ServerMessage::ModelCatalog { catalog: ModelCatalog { revision: 1, models: vec![] } }).unwrap();
    assert_eq!(chat_model(&c, &id), Some(chosen.clone()));
    assert_eq!(c.selected().unwrap().local.draft, "Offline work message");
    c.send_prompt().unwrap();
    let prompt = c.selected().unwrap().local.pending[0].request.id.clone();
    assert_eq!(c.selected().unwrap().local.pending[0].status, Delivery::WaitingForConnection);
    assert!(matches!(&c.selected().unwrap().local.pending[0].request.command,
        ClientCommand::Prompt { create: Some(create), text, .. }
            if create.model == chosen && create.project_id == topic && text == "Offline work message"));
    assert!(!c.quick_start(&id));
    drop(c);
    let mut c = Controller::new(Store::open(dir.path().into()).unwrap(), Arc::new(|| {})).unwrap();
    assert_eq!(c.account.selected_project, topic);
    c.select_project(GENERAL_PROJECT_ID, true).unwrap();
    c.install_sessions(vec![SessionSummary {
        id: id.clone(), project_id: topic.clone(), title: "Work chat".into(),
        status: SessionStatus::Idle, detail: None, context_usage: None,
        model: Some(chosen.clone()), thinking_level: None, cwd: None,
        parent_id: None, created_at_ms: 1, updated_at_ms: 1, head_seq: 0,
    }]).unwrap();
    assert!(c.account.draft_chat.is_none());
    assert_eq!(c.account.selected_project, GENERAL_PROJECT_ID, "Server confirmation cannot switch the current topic");
    assert_eq!(c.account.last_chat_by_project.get(&topic).map(String::as_str), Some(id.as_str()));
    c.select_project(&topic, true).unwrap();
    assert_eq!(c.account.selected.as_deref(), Some(id.as_str()));
    assert_eq!(c.selected().unwrap().local.pending[0].request.id, prompt);
    assert_eq!(c.selected().unwrap().local.pending[0].status, Delivery::WaitingForConnection,
        "A saved prompt cannot be sent before the transport is ready");
    c.new_chat().unwrap();
    assert_eq!(chat_model(&c, c.account.selected.as_ref().unwrap()), Some(chosen), "New chats use the last local choice immediately");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_ack_survives_restart_without_replay_and_reconciles_by_id() {
    #[derive(Clone)]
    struct Peer {
        prompts: Arc<AtomicUsize>,
        id: Arc<Mutex<Option<String>>>,
        deliver: Arc<std::sync::atomic::AtomicBool>,
    }
    let peer = Peer {
        prompts: Arc::new(AtomicUsize::new(0)),
        id: Arc::new(Mutex::new(None)),
        deliver: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    let handler_peer = peer.clone();
    let (address, task) = spawn_control_peer(move |conn, mut stream| {
        let peer = handler_peer.clone();
        async move {
            let _ = stream.send_json(&ControlServer::Message(Box::new(ServerMessage::Hello {
                protocol_version: PROTOCOL_VERSION, daemon_version: "fixture".into(), lineage: Some("fixture".into()), default_cwd: None,
            }))).await;
            while let Ok(Some(frame)) = stream.recv_json::<ControlClient>().await {
                let ControlClient::Request(req) = frame else { continue; };
                match req.command {
                    ClientCommand::Prompt { .. } => {
                        peer.prompts.fetch_add(1, Ordering::SeqCst);
                        *peer.id.lock().unwrap() = Some(req.id);
                        conn.close("drop-ack");
                        return;
                    }
                    ClientCommand::GetSession { .. } => {
                        let _ = stream.send_json(&ControlServer::Message(Box::new(ServerMessage::success(req.id, Some("chat".into()), None)))).await;
                    }
                    ClientCommand::GetReceipts { .. } => {
                        if peer.deliver.load(Ordering::SeqCst) {
                            let id = peer.id.lock().unwrap().clone().unwrap();
                            let _ = stream.send_json(&ControlServer::Message(Box::new(ServerMessage::Receipts {
                                session_id: "chat".into(),
                                reports: vec![OperationReceipt { id, accepted: true, complete: true, error: None, notice: None }],
                            }))).await;
                        }
                    }
                    _ => {}
                }
            }
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().into()).unwrap();
    store
        .put(
            "",
            "settings",
            &Settings {
                server_url: format!("http://{address}"),
                },
        )
        .unwrap();
    let mut c = Controller::new(store, Arc::new(|| {})).unwrap();
    async fn wait(c: &mut Controller, f: impl Fn(&Controller) -> bool) {
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                c.poll();
                if f(c) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
    wait(&mut c, |c| c.epoch.is_some()).await;
    c.select("chat").unwrap();
    wait(&mut c, |c| c.epoch.is_some() && !c.selected().unwrap().feed.opening).await;
    c.draft("send exactly once, even if the ack is lost".into())
        .unwrap();
    c.send_prompt().unwrap();
    wait(&mut c, |c| {
        c.selected().unwrap().local.pending[0].status == Delivery::Checking
    })
    .await;
    let original = c.selected().unwrap().local.pending[0].request.id.clone();
    drop(c);
    let mut c = Controller::new(Store::open(dir.path().into()).unwrap(), Arc::new(|| {})).unwrap();
    assert_eq!(c.selected().unwrap().local.pending[0].request.id, original);
    peer.deliver.store(true, Ordering::SeqCst);
    wait(&mut c, |c| c.selected().unwrap().local.pending[0].status == Delivery::Accepted).await;
    assert_eq!(c.selected().unwrap().local.pending[0].text, "send exactly once, even if the ack is lost",
        "a receipt without a replicated body must retain the authored display copy");
    assert_eq!(peer.prompts.load(Ordering::SeqCst), 1);
    drop(c);
    task.abort();
}

#[tokio::test]
async fn protocol_mismatch_and_stale_socket_epoch_cannot_send() {
    let seen = Arc::new(AtomicUsize::new(0));
    let count = seen.clone();
    let (address, server) = spawn_control_peer(move |_conn, mut stream| {
        let count = count.clone();
        async move {
            let _ = stream.send_json(&ControlServer::Message(Box::new(ServerMessage::Hello {
                protocol_version: 999, daemon_version: "future".into(), lineage: None, default_cwd: None,
            }))).await;
            while let Ok(Some(_)) = stream.recv_json::<ControlClient>().await {
                count.fetch_add(1, Ordering::SeqCst);
            }
        }
    });
    let mut n = Network::start(Settings { server_url: format!("http://{address}") }, Arc::new(|| {}));
    n.send(Command::Request {
        epoch: 0,
        request: ClientRequest { id: "stale".into(), command: ClientCommand::DeleteSession { session_id: "never-delete".into() } },
    }).unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(e) = n.events.recv().await {
            if let NetworkEvent::Fatal(detail) = e { assert!(detail.contains("999")); break; }
        }
    }).await.unwrap();
    assert_eq!(seen.load(Ordering::SeqCst), 0);
    drop(n); server.abort();

    let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel();
    let (address, server) = spawn_control_peer(move |_conn, mut stream| {
        let done_tx = done_tx.clone();
        async move {
            let _ = stream.send_json(&ControlServer::Message(Box::new(ServerMessage::Hello {
                protocol_version: PROTOCOL_VERSION, daemon_version: "fixture".into(), lineage: Some("fixture".into()), default_cwd: None,
            }))).await;
            if let Ok(Some(ControlClient::Request(req))) = stream.recv_json::<ControlClient>().await {
                let _ = done_tx.send(req);
            }
        }
    });
    let mut n = Network::start(Settings { server_url: format!("http://{address}") }, Arc::new(|| {}));
    assert!(matches!(tokio::time::timeout(Duration::from_secs(3), n.events.recv()).await.unwrap(), Some(NetworkEvent::Connecting { attempt: 1, .. })));
    let NetworkEvent::Ready { epoch, .. } = tokio::time::timeout(Duration::from_secs(3), n.events.recv()).await.unwrap().unwrap() else { panic!("Expected hello") };
    for (epoch, id, command) in [
        (epoch - 1, "stale", ClientCommand::DeleteSession { session_id: "never-delete".into() }),
        (epoch, "current", ClientCommand::ListSessions),
    ] {
        n.send(Command::Request { epoch, request: ClientRequest { id: id.into(), command } }).unwrap();
    }
    assert!(matches!(tokio::time::timeout(Duration::from_secs(3), n.events.recv()).await.unwrap().unwrap(), NetworkEvent::NotSent(id, _) if id == "stale"));
    let req = tokio::time::timeout(Duration::from_secs(3), done_rx.recv()).await.unwrap().unwrap();
    assert!(matches!(req.command, ClientCommand::ListSessions));
    assert_eq!(req.id, "current");
    drop(n); server.abort();
}

#[test]
fn accepted_queue_edit_retains_optimistic_text_until_complete_replication_after_restart() {
    let root=tempfile::tempdir().unwrap();
    let mut c=Controller::new(Store::open(root.path().into()).unwrap(),Arc::new(||{})).unwrap();
    c.ensure_chat("chat").unwrap();c.account.selected=Some("chat".into());
    c.store.put(&c.identity,"account",&c.account).unwrap();
    let pending=tau_frontend::store::Pending {request:ClientRequest {id:"edit".into(),command:ClientCommand::QueueControl {session_id:"chat".into(),generation:"g".into(),operation:QueueOperation::Edit {request_id:"queued".into(),revision:0,text:"new complete text".into()}}},started_at_ms:None,text:"new complete text".into(),files:vec![],status:Delivery::Sending,detail:None};
    let chat=c.chats.get_mut("chat").unwrap();chat.local.pending.push(pending);chat.feed.queue=QueueState::native();
    chat.feed.queue.requests.push(QueuedRequest {request_id:"queued".into(),revision:0,text:"old text".into(),timestamp_ms:None});
    c.message(ServerMessage::success("edit".into(),Some("chat".into()),None)).unwrap();
    assert_eq!(c.chats["chat"].local.pending[0].status,Delivery::Accepted);
    drop(c);
    let mut c=Controller::new(Store::open(root.path().into()).unwrap(),Arc::new(||{})).unwrap();
    let chat=c.chats.get_mut("chat").unwrap();assert_eq!(chat.local.pending[0].status,Delivery::Accepted);
    chat.feed.queue=QueueState::native();chat.feed.queue.requests.push(QueuedRequest {request_id:"queued".into(),revision:1,text:"new".into(),timestamp_ms:None});
    chat.local.reconcile(&chat.feed.queue,&[]);assert_eq!(chat.local.pending.len(),1);
    chat.reconcile();
    let id=tau_frontend::feed::MessageId::Request("queued".into());
    assert_eq!(chat.feed.order, [id.clone()]);
    assert_eq!(chat.feed.messages[&id].text(&chat.feed,&chat.local),"new complete text");
    assert_eq!(chat.feed.messages[&id].intent.as_deref(),Some("edit"));
    chat.feed.queue.requests[0].text="new complete text".into();
    chat.local.reconcile(&chat.feed.queue,&[]);assert!(chat.local.pending.is_empty());
}

#[tokio::test(flavor="multi_thread",worker_threads=2)]
async fn generic_control_outbox_recovers_original_outcome_without_reexecuting_after_restart() {
    #[derive(Clone)]
    struct Peer {request:Arc<Mutex<Option<ClientRequest>>>,mutations:Arc<AtomicUsize>}
    let peer=Peer {request:Arc::new(Mutex::new(None)),mutations:Arc::new(AtomicUsize::new(0))};
    let counted=peer.clone();
    let (address,server)=spawn_control_peer(move |conn,mut stream| {
        let peer=peer.clone();
        async move {
            let _=stream.send_json(&ControlServer::Message(Box::new(ServerMessage::Hello {
                protocol_version:PROTOCOL_VERSION,daemon_version:"fixture".into(),lineage:Some("fixture".into()),default_cwd:None,
            }))).await;
            while let Ok(Some(frame))=stream.recv_json::<ControlClient>().await {
                let ControlClient::Request(request)=frame else {continue;};
                match &request.command {
                    ClientCommand::RenameSession {..}=>{
                        peer.mutations.fetch_add(1,Ordering::SeqCst);
                        *peer.request.lock().unwrap()=Some(request);
                        conn.close("drop-ack");
                        return;
                    }
                    ClientCommand::GetOperation {operation_id}=>{
                        let saved=peer.request.lock().unwrap().clone().unwrap();assert_eq!(&saved.id,operation_id);
                        let response=ServerMessage::Operation {operation_id:operation_id.clone(),registered:true,response:Some(Box::new(ServerMessage::success(saved.id,Some("chat".into()),None)))};
                        let _=stream.send_json(&ControlServer::Message(Box::new(response))).await;
                    }
                    _=>{},
                }
            }
        }
    });
    let root=tempfile::tempdir().unwrap();let store=Store::open(root.path().into()).unwrap();
    store.put("","settings",&Settings {server_url:format!("http://{address}"),}).unwrap();
    let mut c=Controller::new(store,Arc::new(||{})).unwrap();
    tokio::time::timeout(Duration::from_secs(5),async {loop {c.poll();if c.epoch.is_some() {break;}tokio::time::sleep(Duration::from_millis(10)).await;}}).await.unwrap();
    let id=c.request(ClientCommand::RenameSession {session_id:"chat".into(),title:"durable title".into()}).unwrap();
    assert_eq!(c.account.pending_controls[&id].request.id,id);
    tokio::time::timeout(Duration::from_secs(5),async {while counted.mutations.load(Ordering::SeqCst)==0 {tokio::time::sleep(Duration::from_millis(10)).await;}}).await.unwrap();
    drop(c);
    let mut c=Controller::new(Store::open(root.path().into()).unwrap(),Arc::new(||{})).unwrap();assert!(c.account.pending_controls.contains_key(&id));
    tokio::time::timeout(Duration::from_secs(5),async {loop {c.poll();if c.account.pending_controls.is_empty() {break;}tokio::time::sleep(Duration::from_millis(10)).await;}}).await.unwrap();
    assert_eq!(counted.mutations.load(Ordering::SeqCst),1,"Receipt reconciliation must not execute another mutation");
    drop(c);server.abort();
}

#[test]
fn failed_attachment_commit_is_clean_and_explicit_remove_frees_only_unreferenced_files() {
    let root=tempfile::tempdir().unwrap();let mut c=Controller::new(Store::open(root.path().join("local")).unwrap(),Arc::new(||{})).unwrap();c.select("chat").unwrap();
    let source=root.path().join("photo.png");std::fs::write(&source,b"owned bytes").unwrap();
    let db=rusqlite::Connection::open(root.path().join("local/client.sqlite3")).unwrap();db.execute_batch("CREATE TRIGGER fail_file BEFORE INSERT ON local WHEN NEW.key='chat:chat' BEGIN SELECT RAISE(ABORT,'full');END").unwrap();
    assert!(c.attach(&source,None).is_err());assert!(c.selected().unwrap().local.files.is_empty());assert!(c.store.load_chat(&c.identity,"chat").unwrap().files.is_empty());
    db.execute_batch("DROP TRIGGER fail_file").unwrap();c.attach(&source,None).unwrap();let file=c.selected().unwrap().local.files[0].clone();c.remove_file(&file.id).unwrap();assert!(!file.path.exists());assert!(source.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_receipt_retries_original_intent_in_order_after_restart_in_another_chat() {
    let attempts = Arc::new(Mutex::new(Vec::<ClientRequest>::new()));
    let seen = attempts.clone();
    let (address, server) = spawn_control_peer(move |conn, mut stream| {
        let seen = seen.clone();
        async move {
            let _ = stream.send_json(&ControlServer::Message(Box::new(ServerMessage::Hello {
                protocol_version: PROTOCOL_VERSION, daemon_version: "fixture".into(), lineage: Some("fixture".into()), default_cwd: None,
            }))).await;
            while let Ok(Some(frame)) = stream.recv_json::<ControlClient>().await {
                let ControlClient::Request(request) = frame else { continue; };
                let response = match request.command.clone() {
                    ClientCommand::Prompt { session_id, .. } => {
                        let first = { let mut seen = seen.lock().unwrap(); seen.push(request.clone()); seen.len() == 1 };
                        if first { conn.close("drop-first"); return; }
                        ServerMessage::Receipts { session_id, reports: vec![OperationReceipt {
                            id: request.id, accepted: true, complete: true, error: None, notice: None,
                        }] }
                    }
                    ClientCommand::GetReceipts { session_id, requests } => ServerMessage::Receipts {
                        session_id, reports: requests.into_iter().map(|id| OperationReceipt {
                            id, accepted: false, complete: false, error: None, notice: None,
                        }).collect(),
                    },
                    ClientCommand::GetSession { session_id } => ServerMessage::success(request.id, Some(session_id), None),
                    _ => continue,
                };
                if stream.send_json(&ControlServer::Message(Box::new(response))).await.is_err() { return; }
            }
        }
    });
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().into()).unwrap();
    store.put("", "settings", &Settings { server_url: format!("http://{address}"), }).unwrap();
    let mut c = Controller::new(store, Arc::new(|| {})).unwrap();
    async fn wait(c: &mut Controller, ready: impl Fn(&Controller) -> bool) {
        tokio::time::timeout(Duration::from_secs(8), async {
            loop { c.poll(); if ready(c) { break; } tokio::time::sleep(Duration::from_millis(10)).await; }
        }).await.unwrap();
    }
    wait(&mut c, |c| c.epoch.is_some()).await;
    c.select("chat").unwrap();
    c.draft("first".into()).unwrap(); c.send_prompt().unwrap();
    let original = c.selected().unwrap().local.pending[0].request.id.clone();
    c.draft("second".into()).unwrap(); c.send_prompt().unwrap();
    assert_eq!(c.selected().unwrap().local.pending[1].status, Delivery::WaitingForConnection);
    wait(&mut c, |c| c.epoch.is_none()).await;
    assert_eq!(c.selected().unwrap().local.pending[0].status, Delivery::Checking);
    c.select("elsewhere").unwrap();
    drop(c);
    let mut c = Controller::new(Store::open(root.path().into()).unwrap(), Arc::new(|| {})).unwrap();
    assert_eq!(c.account.selected.as_deref(), Some("elsewhere"));
    wait(&mut c, |c| c.chats.get("chat").is_some_and(|chat| chat.local.pending.iter().all(|p| p.status == Delivery::Accepted))).await;
    let seen = attempts.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0].id, original); assert_eq!(seen[1].id, original);
    assert_ne!(seen[2].id, original);
    let texts = seen.iter().map(|r| match &r.command { ClientCommand::Prompt { text, .. } => text.as_str(), _ => unreachable!() }).collect::<Vec<_>>();
    assert_eq!(texts, ["first", "first", "second"]);
    assert_eq!(c.account.selected.as_deref(), Some("elsewhere"), "delivery does not steal navigation");
    drop(seen); drop(c); server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_prompt_and_local_selection_do_not_wait_for_any_create_or_catalog_response() {
    let (sent, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let (address, server) = spawn_control_peer(move |_conn, mut stream| {
        let sent = sent.clone();
        async move {
            let _ = stream.send_json(&ControlServer::Message(Box::new(ServerMessage::Hello {
                protocol_version: PROTOCOL_VERSION, daemon_version: "gated-fixture".into(), lineage: Some("same-source".into()), default_cwd: None,
            }))).await;
            // Deliberately send no catalogue, create receipt, session list or
            // prompt response. Everything below must work on the local first frame.
            while let Ok(Some(frame)) = stream.recv_json::<ControlClient>().await {
                if let ControlClient::Request(req) = frame {
                    let _ = sent.send(req);
                }
            }
        }
    });
    let root = tempfile::tempdir().unwrap(); let store = Store::open(root.path().into()).unwrap();
    store.put("", "settings", &Settings { server_url: format!("http://{address}"), }).unwrap();
    let mut c = Controller::new(store, Arc::new(|| {})).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop { c.poll(); if c.epoch.is_some() { break; } tokio::time::sleep(Duration::from_millis(5)).await; }
    }).await.unwrap();
    c.new_chat().unwrap(); let id = c.account.selected.clone().unwrap();
    c.choose_model(&id, "fixture/first").unwrap();
    c.choose_model(&id, "fixture/exact-last-choice").unwrap();
    assert!(c.selected().unwrap().local.pending.is_empty());
    c.draft("Send before the server replies".into()).unwrap(); c.send_prompt().unwrap();
    assert!(c.is_draft(&id));
    assert_eq!(c.selected().unwrap().local.pending[0].status, Delivery::Sending);
    let mut commands = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let request = seen.recv().await.unwrap();
            let prompt = matches!(request.command, ClientCommand::Prompt { .. });
            commands.push(request); if prompt { break; }
        }
    }).await.unwrap();
    assert_eq!(commands.iter().filter(|r| matches!(r.command, ClientCommand::GetModelCatalog)).count(), 1);
    assert!(commands.iter().all(|r| !matches!(r.command, ClientCommand::CreateSession { .. })), "No eager CreateSession before first send");
    let prompt = commands.last().unwrap();
    assert!(matches!(&prompt.command, ClientCommand::Prompt {session_id, text, create:Some(create)}
        if session_id == &id && text == "Send before the server replies" && create.model.model_id == "exact-last-choice" && create.project_id == "general"));
    assert_eq!(commands.iter().filter(|r| matches!(r.command, ClientCommand::Prompt { .. })).count(), 1, "No /model command or intermediate choice leaked onto the wire");
    assert!(c.notice.is_none());
    drop(c); server.abort();
}

#[test]
fn cache_deltas_and_live_updates_preserve_strict_order_and_gate_gaps() {
    use tau_frontend::replica::{Cache, DeltaOutcome};
    use tau_net::{Event, EventKind, EventPhase, EventRole, QueueState, sync::ChatSync};

    let root = tempfile::tempdir().unwrap();
    let cache = Cache::open(&root.path().join("cache.sqlite3")).unwrap();
    let event = |id: &str, order: u64, role: EventRole, phase: EventPhase, text: &str| Event {
        id: id.into(),
        entry_id: id.into(),
        order,
        timestamp: Some("2026-12-01T00:00:00Z".into()),
        timestamp_ms: Some(1),
        role,
        kind: EventKind::Text,
        phase,
        text: text.into(),
        body_bytes: None,
        tool_name: None,
        tool_call_id: None,
        tool_state: None,
        is_error: false,
        stop_reason: None,
        error_message: None,
        attachment: None,
        origin: Default::default(),
    };

    cache.apply_sync(ChatSync {
        session_id: "chat".into(),
        lineage: "lin".into(),
        head_seq: 1,
        full: true,
        events: vec![event("u0", 0, EventRole::User, EventPhase::Saved, "first")],
        queue: QueueState::native(),
        before_order: None,
    }).unwrap();
    assert!(cache.is_synced("chat"));
    assert_eq!(cache.take_dirty(), vec!["chat".to_owned()]);

    // LiveUpdate from a newer head_seq must NOT overlay ahead of missing commits.
    assert_eq!(
        cache.apply_live("chat", 2, vec![event("a1", 2, EventRole::Assistant, EventPhase::Live, "reply")], vec![]),
        DeltaOutcome::Gap
    );
    let snap = cache.snapshot("chat").unwrap().unwrap();
    assert_eq!(snap.events.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), vec!["u0"]);

    // Contiguous ChatDelta commits the user message; subsequent LiveUpdate applies strictly after it.
    let mut running_queue = QueueState::native();
    running_queue.run_id = Some("run-1".into());
    assert_eq!(
        cache.apply_delta("chat", 1, 2, vec![event("u1", 1, EventRole::User, EventPhase::Saved, "second")], vec![], running_queue.clone()).unwrap(),
        DeltaOutcome::Applied
    );
    assert_eq!(
        cache.apply_live("chat", 2, vec![event("a1", 2, EventRole::Assistant, EventPhase::Live, "reply")], vec![]),
        DeltaOutcome::Applied
    );
    let snap = cache.snapshot("chat").unwrap().unwrap();
    assert_eq!(snap.events.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), vec!["u0", "u1", "a1"]);

    // A stale ChatSync reply must not clobber newer ChatDelta or live state.
    cache.apply_sync(ChatSync {
        session_id: "chat".into(),
        lineage: "lin".into(),
        head_seq: 1,
        full: false,
        events: vec![],
        queue: QueueState::native(),
        before_order: None,
    }).unwrap();
    let snap = cache.snapshot("chat").unwrap().unwrap();
    assert_eq!(snap.sequence, 2);
    assert_eq!(snap.events.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), vec!["u0", "u1", "a1"]);

    // A non-contiguous ChatDelta signals a gap and drops stale live overlay rather than creating a hole.
    assert_eq!(
        cache.apply_delta("chat", 3, 4, vec![event("a2", 3, EventRole::Assistant, EventPhase::Saved, "skipped")], vec![], QueueState::native()).unwrap(),
        DeltaOutcome::Gap
    );
    let snap = cache.snapshot("chat").unwrap().unwrap();
    assert_eq!(snap.sequence, 2);
    assert_eq!(snap.events.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), vec!["u0", "u1"]);

    // Reconnect clears verified synced state so live updates wait for catch-up sync.
    cache.reset_connection();
    assert!(!cache.is_synced("chat"));
    assert_eq!(
        cache.apply_live("chat", 2, vec![event("a1", 2, EventRole::Assistant, EventPhase::Live, "reply")], vec![]),
        DeltaOutcome::Gap
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_zero_multi_packet_frames_survive_concurrent_commands_without_disconnect() {
    let payload = "x".repeat(64 * 1024);
    let server_payload = payload.clone();
    let (address, server) = spawn_control_peer(move |_conn, stream| {
        let payload = server_payload.clone();
        async move {
            let (mut send, mut recv) = stream.split();
            let _ = send.send_json(&ControlServer::Message(Box::new(ServerMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                daemon_version: "fixture".into(),
                lineage: Some("fixture".into()),
                default_cwd: None,
            }))).await;
            let writer = tokio::spawn(async move {
                for i in 0..40 {
                    let msg = ServerMessage::success(format!("srv-{i}"), None, Some(payload.clone()));
                    if send.send_json(&ControlServer::Message(Box::new(msg))).await.is_err() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            });
            let mut seen = 0;
            while let Ok(Some(ControlClient::Request(_))) = recv.recv_json::<ControlClient>().await {
                seen += 1;
                if seen == 40 { break; }
            }
            let _ = writer.await;
        }
    });

    let mut n = Network::start(Settings { server_url: format!("http://{address}") }, Arc::new(|| {}));
    let epoch = tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(e) = n.events.recv().await {
            if let NetworkEvent::Ready { epoch, .. } = e { return epoch; }
        }
        panic!("Never connected");
    }).await.unwrap();

    for i in 0..40 {
        n.send(Command::Request {
            epoch,
            request: ClientRequest { id: format!("cli-{i}"), command: ClientCommand::ListSessions },
        }).unwrap();
        tokio::task::yield_now().await;
    }

    let mut received = 0usize;
    tokio::time::timeout(Duration::from_secs(5), async {
        while received < 40 {
            match n.events.recv().await.expect("network stream ended early") {
                NetworkEvent::Disconnected(reason) => panic!("Unexpected QUIC disconnect: {reason}"),
                NetworkEvent::Message(_, msg) => {
                    if let ServerMessage::Response { request_id, draft, .. } = *msg {
                        assert_eq!(request_id, format!("srv-{received}"));
                        assert_eq!(draft.as_deref(), Some(payload.as_str()));
                        received += 1;
                    }
                }
                _ => {}
            }
        }
    }).await.unwrap();

    drop(n);
    server.abort();
}
