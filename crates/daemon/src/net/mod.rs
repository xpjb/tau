//! Single-connection `quinn` QUIC daemon server: Stream 0 control/live push
//! plus independent concurrent streams for 1-RTT sync, blobs, uploads, and files.
use crate::{
    config::Config,
    manager::AgentManager,
    state::{StoredSession, UncertainOutcome},
};
use anyhow::{Result, ensure};
use rusqlite::params;
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tau_net::{
    ChatCreation, ClientCommand, ClientRequest, CrashReport, MAX_CRASH_BYTES, MAX_PROMPT_CHARS,
    PROTOCOL_VERSION, Project, ServerMessage, SessionStatus, SessionSummary,
    files::FileRequest,
    quic::{Connection, Server, Stream},
    sync::{
        BlobHeader, BlobRequest, BlobTarget, CHUNK_BYTES, ControlClient, ControlServer,
        StreamKind, SyncReply, SyncRequest, UploadSpec, UploadStatus,
    },
};
use tokio::{
    fs::OpenOptions,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::{Mutex, Semaphore, mpsc},
};
use tracing::{info, warn};

const MAX_CONCURRENT_REQUESTS: usize = 32;
const MAX_ADMISSIONS: usize = 128;

#[derive(Clone)]
struct ServerState {
    config: Config,
    manager: AgentManager,
    telemetry_gate: Arc<Mutex<()>>,
    requests: Arc<Semaphore>,
    admissions: Arc<Semaphore>,
}

pub async fn serve(config: Config, manager: AgentManager, server: Server) -> Result<()> {
    let state = ServerState {
        config: config.clone(),
        manager: manager.clone(),
        telemetry_gate: Arc::new(Mutex::new(())),
        requests: Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS)),
        admissions: Arc::new(Semaphore::new(MAX_ADMISSIONS)),
    };
    info!(address = %config.bind, "Tau QUIC daemon is listening");

    manager.maintain_uploads().await?;
    let maintenance = manager.clone();
    let mut maintenance_task = tokio::task::JoinSet::new();
    maintenance_task.spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(600)).await;
            if let Err(error) = maintenance.maintain_uploads().await {
                warn!(%error, "Upload maintenance requires attention");
            }
        }
    });

    let shutdown = async {
        #[cfg(unix)]
        {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut terminate) => {
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {}
                        _ = terminate.recv() => {}
                    }
                }
                Err(error) => {
                    warn!(%error, "failed to install Tau SIGTERM listener");
                    let _ = tokio::signal::ctrl_c().await;
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        info!("Tau shutdown requested");
    };
    tokio::pin!(shutdown);

    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            _ = connections.join_next(), if !connections.is_empty() => {}
            incoming = server.accept() => {
                let Some(pending) = incoming else { break };
                let state = state.clone();
                connections.spawn(async move {
                    if let Ok(conn) = pending.finish().await {
                        serve_connection(conn, state).await;
                    }
                });
            }
        }
    }

    maintenance_task.abort_all();
    server.shutdown().await;
    connections.abort_all();
    manager.shutdown().await;
    Ok(())
}

async fn serve_connection(conn: Connection, state: ServerState) {
    let mut streams = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _ = streams.join_next(), if !streams.is_empty() => {}
            accepted = conn.accept() => match accepted {
                Ok((kind, stream)) => {
                    let state = state.clone();
                    streams.spawn(async move {
                        let result = match kind {
                            StreamKind::Control => handle_control(stream, state).await,
                            StreamKind::Sync => handle_sync(stream, state).await,
                            StreamKind::Blob => handle_blob(stream, state).await,
                            StreamKind::Upload => handle_upload(stream, state).await,
                            StreamKind::Files => handle_files(stream, state).await,
                        };
                        if let Err(error) = result && !tau_net::quic::is_connection_error(&error) {
                            warn!(?kind, %error, "QUIC stream ended with error");
                        }
                    });
                }
                Err(_) => break,
            }
        }
    }
    streams.abort_all();
}

async fn handle_control(stream: Stream, state: ServerState) -> Result<()> {
    let (mut send, mut recv) = stream.split();
    let (tx, mut outbound_rx) = mpsc::channel::<ControlServer>(64);
    let (priority_tx, mut priority_rx) = mpsc::channel::<ControlServer>(16);

    let writer = tokio::spawn(async move {
        loop {
            let frame = tokio::select! {
                biased;
                frame = priority_rx.recv() => match frame { Some(f) => f, None => break },
                frame = outbound_rx.recv() => match frame { Some(f) => f, None => break },
            };
            if send.send_json(&frame).await.is_err() {
                break;
            }
        }
    });

    let lineage = state.manager.inner.state.lineage().await?;
    let hello = ControlServer::Message(Box::new(ServerMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        daemon_version: env!("CARGO_PKG_VERSION").to_owned(),
        lineage: Some(lineage),
        default_cwd: Some(state.manager.inner.config.cwd.to_string_lossy().into_owned()),
    }));
    if tx.send(hello).await.is_err() {
        writer.abort();
        return Ok(());
    }

    let mut broadcast = state.manager.subscribe();
    let broadcast_tx = tx.clone();
    let forwarder = tokio::spawn(async move {
        loop {
            match broadcast.recv().await {
                Ok(message) => {
                    let ephemeral_live = matches!(
                        &message,
                        ServerMessage::LiveUpdate { events, .. }
                            if events.iter().all(|e| e.phase == tau_net::EventPhase::Live)
                    );
                    if ephemeral_live {
                        if broadcast_tx.capacity() > 16 {
                            let _ = broadcast_tx.try_send(ControlServer::Message(Box::new(message)));
                        }
                    } else if broadcast_tx.send(ControlServer::Message(Box::new(message))).await.is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    if broadcast_tx
                        .send(ControlServer::Message(Box::new(ServerMessage::ResyncRequired {
                            session_id: None,
                        })))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    let mut tasks = tokio::task::JoinSet::new();
    while let Some(frame) = recv.recv_json::<ControlClient>().await? {
        while tasks.try_join_next().is_some() {}
        match frame {
            ControlClient::Ping { seq } => {
                if priority_tx.send(ControlServer::Pong { seq }).await.is_err() {
                    break;
                }
            }
            ControlClient::CrashReport(report) => {
                let res = save_crash_report(&state, *report).await;
                let ack = match res {
                    Ok(()) => ControlServer::CrashAck { ok: true, error: None },
                    Err(err) => ControlServer::CrashAck { ok: false, error: Some(err.to_string()) },
                };
                if tx.send(ack).await.is_err() {
                    break;
                }
            }
            ControlClient::Request(request) => {
                let Ok(admission) = state.admissions.clone().try_acquire_owned() else {
                    let _ = tx
                        .send(ControlServer::Message(Box::new(ServerMessage::failure(
                            request.id,
                            "Daemon request queue is full; retry shortly",
                        ))))
                        .await;
                    continue;
                };
                let state = state.clone();
                let tx = tx.clone();
                tasks.spawn(async move {
                    let _admission = admission;
                    #[cfg(test)]
                    let deadline = Duration::from_millis(100);
                    #[cfg(not(test))]
                    let deadline = Duration::from_secs(2);
                    let Ok(Ok(permit)) = tokio::time::timeout(deadline, state.requests.clone().acquire_owned()).await else {
                        let _ = tx
                            .send(ControlServer::Message(Box::new(ServerMessage::failure(
                                request.id,
                                "Daemon is busy; retry shortly",
                            ))))
                            .await;
                        return;
                    };
                    let _permit = permit;
                    let request_id = request.id.clone();
                    let journalled = request.command.journalled_control()
                        && !matches!(request.command, ClientCommand::CreateSession { .. });
                    if journalled {
                        match state.manager.inner.state.reserve_operation(&request).await {
                            Ok(Some(existing)) => {
                                let _ = tx.send(ControlServer::Message(Box::new(existing))).await;
                                return;
                            }
                            Ok(None) => {
                                let _ = tx
                                    .send(ControlServer::Message(Box::new(ServerMessage::Accepted {
                                        request_id: request_id.clone(),
                                    })))
                                    .await;
                            }
                            Err(error) => {
                                let _ = tx
                                    .send(ControlServer::Message(Box::new(command_failure(request_id, error))))
                                    .await;
                                return;
                            }
                        }
                    }
                    let response = match dispatch(&state.manager, request, &tx).await {
                        Ok(response) => response,
                        Err(error) => Some(command_failure(request_id.clone(), error)),
                    };
                    if let Some(response) = response {
                        if journalled {
                            let _ = state.manager.inner.state.finish_operation(request_id, &response).await;
                        }
                        let _ = tx.send(ControlServer::Message(Box::new(response))).await;
                    }
                });
            }
        }
    }

    forwarder.abort();
    tasks.abort_all();
    drop(tx);
    drop(priority_tx);
    let _ = writer.await;
    Ok(())
}

async fn handle_sync(mut stream: Stream, state: ServerState) -> Result<()> {
    let Some(req) = stream.recv_json::<SyncRequest>().await? else { return Ok(()) };
    let reply = match req {
        SyncRequest::Chat { session_id, since_seq, limit } => {
            match state.manager.sync_chat(&session_id, since_seq, limit).await {
                Ok(chat) => SyncReply::Chat(chat),
                Err(error) => SyncReply::Error { message: error.to_string() },
            }
        }
        SyncRequest::History { session_id, before_order, limit } => {
            match state.manager.inner.state.history_page(&session_id, before_order, limit).await {
                Ok((events, before_order)) => SyncReply::History { session_id, events, before_order },
                Err(error) => SyncReply::Error { message: error.to_string() },
            }
        }
        SyncRequest::Batch { chats } => {
            let mut out = Vec::with_capacity(chats.len().min(32));
            for cursor in chats.into_iter().take(32) {
                if let Ok(chat) = state.manager.sync_chat(&cursor.session_id, cursor.since_seq, cursor.limit).await {
                    out.push(chat);
                }
            }
            SyncReply::Batch { chats: out }
        }
    };
    stream.send_json(&reply).await?;
    stream.finish()?;
    Ok(())
}

async fn handle_blob(mut stream: Stream, state: ServerState) -> Result<()> {
    let Some(req) = stream.recv_json::<BlobRequest>().await? else { return Ok(()) };
    match req.target {
        BlobTarget::Attachment { session_id, entry_id } => {
            match state.manager.resolve_attachment(&session_id, &entry_id).await {
                Ok(mut att) => {
                    if req.limit > 0 && att.size > req.limit {
                        stream.send_json(&BlobHeader::Error { message: "Attachment exceeds requested limit".into() }).await?;
                        stream.finish()?;
                        return Ok(());
                    }
                    stream.send_json(&BlobHeader::Ok {
                        total_bytes: att.size,
                        sha256: att.sha256,
                        mime_type: Some(att.mime_type.into()),
                    }).await?;
                    if req.offset < att.size {
                        att.file.seek(std::io::SeekFrom::Start(req.offset)).await?;
                        let mut buf = vec![0u8; CHUNK_BYTES];
                        loop {
                            let n = att.file.read(&mut buf).await?;
                            if n == 0 { break; }
                            stream.write_all(&buf[..n]).await?;
                        }
                    }
                    stream.finish()?;
                }
                Err(error) => {
                    stream.send_json(&BlobHeader::Error { message: error.to_string() }).await?;
                    stream.finish()?;
                }
            }
        }
        BlobTarget::EventBody { session_id, event_id } => {
            match state.manager.inner.state.event_body(&session_id, &event_id).await {
                Ok(Some(text)) => {
                    let bytes = text.as_bytes();
                    let total = bytes.len() as u64;
                    stream.send_json(&BlobHeader::Ok { total_bytes: total, sha256: None, mime_type: Some("text/plain".into()) }).await?;
                    let start = (req.offset as usize).min(bytes.len());
                    for chunk in bytes[start..].chunks(CHUNK_BYTES) {
                        stream.write_all(chunk).await?;
                    }
                    stream.finish()?;
                }
                Ok(None) => {
                    stream.send_json(&BlobHeader::Error { message: "Event body not found".into() }).await?;
                    stream.finish()?;
                }
                Err(error) => {
                    stream.send_json(&BlobHeader::Error { message: error.to_string() }).await?;
                    stream.finish()?;
                }
            }
        }
    }
    Ok(())
}

async fn handle_upload(mut stream: Stream, state: ServerState) -> Result<()> {
    let Some(spec) = stream.recv_json::<UploadSpec>().await? else { return Ok(()) };
    let status = match state.manager.begin_upload(spec.clone()).await {
        Ok(status) => status,
        Err(error) => {
            stream.send_json(&UploadStatus { offset: 0, sealed: false, file: None, error: Some(error.to_string()) }).await?;
            stream.finish()?;
            return Ok(());
        }
    };
    stream.send_json(&status).await?;
    if status.sealed {
        stream.finish()?;
        return Ok(());
    }
    let mut offset = status.offset;
    let mut buf = vec![0u8; CHUNK_BYTES];
    while offset < spec.length {
        let want = ((spec.length - offset) as usize).min(buf.len());
        let n = stream.read(&mut buf[..want]).await?;
        if n == 0 {
            stream.send_json(&UploadStatus { offset, sealed: false, file: None, error: Some("Upload stream ended early".into()) }).await?;
            stream.finish()?;
            return Ok(());
        }
        if let Err(error) = state.manager.write_upload(spec.clone(), offset, buf[..n].to_vec()).await {
            stream.send_json(&UploadStatus { offset, sealed: false, file: None, error: Some(error.to_string()) }).await?;
            stream.finish()?;
            return Ok(());
        }
        offset += n as u64;
    }
    let final_status = match state.manager.finish_upload(spec).await {
        Ok(status) => status,
        Err(error) => UploadStatus { offset, sealed: false, file: None, error: Some(error.to_string()) },
    };
    stream.send_json(&final_status).await?;
    stream.finish()?;
    Ok(())
}

async fn handle_files(mut stream: Stream, state: ServerState) -> Result<()> {
    let Some(mut req) = stream.recv_json::<FileRequest>().await? else { return Ok(()) };
    if let Some(path) = req.path.as_deref()
        && let Some(home) = std::env::var_os("HOME").and_then(|v| v.into_string().ok())
    {
        if path == "~" {
            req.path = Some(home);
        } else if let Some(rest) = path.strip_prefix("~/") {
            req.path = Some(format!("{}/{rest}", home.trim_end_matches('/')));
        }
    }
    let cwd = state.manager.session_cwd(&req.session_id).await;
    let reply = state.manager.inner.files.request(cwd, req).await;
    match reply {
        Ok(reply) => stream.send_json(&Ok::<_, String>(reply)).await?,
        Err(error) => stream.send_json(&Err::<tau_net::files::FileReply, _>(error.to_string())).await?,
    }
    stream.finish()?;
    Ok(())
}

async fn save_crash_report(state: &ServerState, report: CrashReport) -> Result<()> {
    let encoded = serde_json::to_vec(&report)?;
    ensure!(encoded.len() <= MAX_CRASH_BYTES, "Crash report exceeds {MAX_CRASH_BYTES} bytes");
    let valid_id = !report.report_id.is_empty()
        && report.report_id.len() <= 128
        && report.report_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    ensure!(valid_id && matches!(report.schema, 1 | 2) && !report.platform.is_empty() && !report.exception_class.is_empty(),
        "Invalid crash report");
    let mut line = serde_json::to_vec(&json!({
        "receivedAtMs": crate::agent::now_ms(),
        "report": report,
    }))?;
    line.push(b'\n');
    let _gate = state.telemetry_gate.lock().await;
    let path = &state.config.telemetry_path;
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path).await?;
    file.write_all(&line).await?;
    file.sync_data().await?;
    warn!(report_id = %report.report_id, platform = %report.platform, exception = %report.exception_class, "Tau client crash report received");
    Ok(())
}

impl AgentManager {
    pub(crate) async fn list_page(&self, catalog_id: String, projects: bool, after: Option<String>, revision: u64) -> Result<ServerMessage> {
        let (revision, after, rows) = self.inner.state.read(move |db| {
            let current: u64 = db.query_row("SELECT revision FROM catalogue_clock", [], |r| r.get(0))?;
            let after = if current == revision { after } else { None };
            let rows = if projects {
                db.prepare("SELECT id,json_object('id',id,'name',name,'prompt',prompt,'revision',revision),0 FROM projects WHERE ?1 IS NULL OR id>?1 ORDER BY id LIMIT 9")?
                    .query_map([&after], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, u64>(2)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            } else {
                db.prepare("SELECT id,json_remove(data,'$.project_prompt'),head_seq FROM sessions WHERE ?1 IS NULL OR id>?1 ORDER BY id LIMIT 65")?
                    .query_map(params![after], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, u64>(2)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            Ok((current, after, rows))
        }).await?;
        let limit = if projects { 8 } else { 64 };
        let next = (rows.len() > limit).then(|| rows[limit - 1].0.clone());
        if projects {
            let projects = rows.into_iter().take(limit).map(|(_, data, _)| serde_json::from_str::<Project>(&data)).collect::<serde_json::Result<_>>()?;
            Ok(ServerMessage::ProjectPage { catalog_id, revision, after, next, projects })
        } else {
            let settings = self.inner.settings.get();
            let runtimes = self.inner.runtimes.lock().await;
            let cold_revision = self.inner.state_clock.load(std::sync::atomic::Ordering::Acquire);
            let mut providers = std::collections::HashSet::new();
            let mut sessions = Vec::new();
            let mut states = std::collections::BTreeMap::new();
            for (id, data, head_seq) in rows.into_iter().take(limit) {
                let stored: StoredSession = serde_json::from_str(&data)?;
                if providers.contains(&stored.model.provider) || providers.len() < 8 {
                    providers.insert(stored.model.provider.clone());
                    self.schedule_catalog(&stored.model);
                }
                let state = runtimes.get(&id).map(|runtime| runtime.snapshot());
                states.insert(id.clone(), state.as_ref().map_or(cold_revision, |s| s.revision));
                let tokens = state.as_ref().filter(|s| s.status != SessionStatus::Sleeping).and_then(|s| s.context_usage).and_then(|u| u.tokens).or(stored.tokens);
                let window = state.as_ref().filter(|s| s.status != SessionStatus::Sleeping).and_then(|s| s.context_usage).and_then(|u| u.context_window).or(stored.context_window);
                sessions.push(SessionSummary {
                    id,
                    title: stored.title,
                    project_id: stored.project_id,
                    parent_id: stored.parent_id,
                    model: Some(stored.model.clone()),
                    thinking_level: Some(stored.thinking),
                    cwd: stored.cwd,
                    status: state.as_ref().map(|s| s.status).unwrap_or(SessionStatus::Sleeping),
                    detail: state.as_ref().and_then(|s| s.detail.clone()),
                    context_usage: self.context_usage(&settings, &stored.model, tokens, window),
                    created_at_ms: stored.created_at_ms,
                    updated_at_ms: stored.updated_at_ms,
                    head_seq,
                });
            }
            Ok(ServerMessage::SessionPage { catalog_id, revision, after, next, sessions, states })
        }
    }
}

fn command_failure(request_id: String, error: anyhow::Error) -> ServerMessage {
    let uncertain = error.is::<UncertainOutcome>();
    let mut response = ServerMessage::failure(request_id, error.to_string());
    if let ServerMessage::Response { uncertain: field, .. } = &mut response {
        *field = uncertain;
    }
    response
}

async fn send_msg(tx: &mpsc::Sender<ControlServer>, message: ServerMessage) -> bool {
    tx.send(ControlServer::Message(Box::new(message))).await.is_ok()
}

async fn dispatch(manager: &AgentManager, request: ClientRequest, tx: &mpsc::Sender<ControlServer>) -> Result<Option<ServerMessage>> {
    let ClientRequest { id: request_id, command } = request;
    let (mut session_id, mut draft, mut notice, mut outcome) = (None, None, None, None);
    match command {
        ClientCommand::GetSession { session_id: id } => {
            send_msg(tx, manager.session_state_message(&id).await?).await;
            session_id = Some(id);
        }
        ClientCommand::GetReceipts { session_id: id, requests } => {
            send_msg(tx, manager.receipt_message(&id, &requests).await?).await;
            session_id = Some(id);
        }
        ClientCommand::GetOperation { operation_id } => {
            send_msg(tx, manager.inner.state.operation_outcome(&operation_id).await?).await;
        }
        ClientCommand::ReviewRestore { session_id: id } => {
            manager.inner.state.review_restore(&id).await?;
            manager.broadcast_sessions().await;
            session_id = Some(id);
        }
        ClientCommand::ListSessions => {
            for projects in [false, true] {
                let page = manager.list_page(request_id.clone(), projects, None, 0).await?;
                if !send_msg(tx, page).await { return Ok(None); }
            }
        }
        ClientCommand::ListPage { catalog_id, projects, after, revision } => {
            let page = manager.list_page(catalog_id, projects, after, revision).await?;
            if !send_msg(tx, page).await { return Ok(None); }
        }
        command @ (ClientCommand::StartCodexLogin | ClientCommand::GetCodexLogin { .. } | ClientCommand::CancelCodexLogin { .. }) => {
            let login = match command {
                ClientCommand::StartCodexLogin => manager.inner.auth.start_login().await?,
                ClientCommand::GetCodexLogin { login_id } => manager.inner.auth.login_status(&login_id, false).await?,
                ClientCommand::CancelCodexLogin { login_id } => manager.inner.auth.login_status(&login_id, true).await?,
                _ => unreachable!(),
            };
            return Ok(Some(ServerMessage::CodexLogin { request_id, login }));
        }
        ClientCommand::GetModelCatalog => {
            manager.schedule_model_catalog();
            return Ok(Some(ServerMessage::ModelCatalog { catalog: manager.model_catalog() }));
        }
        ClientCommand::GetCodexUsage { force, provider } => {
            let result = manager.account_usage(provider.as_deref(), force).await;
            return Ok(Some(ServerMessage::CodexUsage { request_id, report: result.report, error: result.error }));
        }
        ClientCommand::RefreshModelCatalog { provider } => {
            notice = Some(manager.refresh_model_catalog(&provider).await?);
        }
        command @ (ClientCommand::GetSettings | ClientCommand::SetSettings { .. }) => {
            let settings = match command {
                ClientCommand::SetSettings { revision, settings } => manager.set_settings(revision, *settings).await?,
                _ => manager.inner.settings.get(),
            };
            send_msg(tx, ServerMessage::Settings { request_id: request_id.clone(), settings: Box::new(settings) }).await;
        }
        ClientCommand::CreateSession { project_id, model, title, cwd } => {
            session_id = Some(manager.create_session_operation(&request_id, &ChatCreation { project_id, model, title, cwd }).await?);
        }
        ClientCommand::CreateProject { project_id, name, prompt } => manager.create_project(project_id, name, prompt).await?,
        ClientCommand::UpdateProject { project_id, revision, name, prompt } => manager.update_project(project_id, revision, name, prompt).await?,
        ClientCommand::DeleteProject { project_id, revision, mode } => manager.delete_project(project_id, revision, mode).await?,
        ClientCommand::MoveSession { session_id: id, project_id } => {
            manager.move_session(&id, project_id).await?;
            session_id = Some(id);
        }
        ClientCommand::Prompt { session_id, text, create } => {
            ensure!(text.chars().count() <= MAX_PROMPT_CHARS, "message is too large");
            if let Some(create) = create {
                ensure!(uuid::Uuid::parse_str(&session_id).is_ok(), "Invalid named chat");
                let id = manager.create_session_operation(&session_id, &create).await?;
                ensure!(id == session_id, "Creation resolved to a different chat");
            }
            let result = manager.prompt(&session_id, &text, &request_id).await?;
            return Ok(Some(ServerMessage::prompt_success(request_id, session_id, result.disposition, result.notice)));
        }
        ClientCommand::QueueControl { session_id: id, generation, operation } => {
            outcome = Some(manager.queue_control(&id, &generation, &request_id, operation).await?);
            session_id = Some(id);
        }
        ClientCommand::Abort { session_id: id } => {
            manager.abort(&id, &request_id).await?;
            session_id = Some(id);
        }
        ClientCommand::CloseSession { session_id: id } => {
            manager.close_session(&id).await?;
            session_id = Some(id);
        }
        ClientCommand::DeleteSession { session_id: id } => {
            manager.delete_session(&id).await?;
            session_id = Some(id);
        }
        ClientCommand::RenameSession { session_id: id, title } => {
            manager.rename_session(&id, &title).await?;
            session_id = Some(id);
        }
        ClientCommand::ForkSession { session_id: id, entry_id } => {
            let (child, text) = manager.fork_session(&id, &entry_id).await?;
            session_id = Some(child);
            draft = text;
        }
        ClientCommand::CloneSession { session_id: id } => session_id = Some(manager.clone_session(&id).await?),
    }
    Ok(Some(ServerMessage::Response {
        request_id,
        ok: true,
        session_id,
        draft,
        disposition: None,
        uncertain: false,
        outcome,
        notice,
        error: None,
    }))
}
