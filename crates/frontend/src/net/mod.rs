//! Single-connection `quinn` QUIC network worker: Stream 0 control/live push,
//! independent 1-RTT chat sync, blob reads, uploads, and remote code-viewer files.
use crate::{
    replica::{Cache, DeltaOutcome, SyncPlan},
    store::{LocalFile, Settings},
};
use anyhow::{Context, Result, bail};
use health::{CONNECT_TIMEOUT, HEARTBEAT_INTERVAL, HEARTBEAT_TIMEOUT, MIN_CONNECT_INTERVAL};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tau_net::{
    ClientRequest, PROTOCOL_VERSION, ServerMessage,
    quic::{Client, Connection},
    sync::{
        BlobHeader, BlobRequest, BlobTarget, CHUNK_BYTES, ChatCursor, ControlClient, ControlServer,
        DEFAULT_TAIL_LIMIT, MAX_HISTORY_PAGE, StreamKind, SyncReply, SyncRequest,
    },
};
use tokio::sync::{mpsc, watch};

pub mod files;
pub mod health;
mod mailbox;
mod transfers;

pub use mailbox::EventReceiver;
use mailbox::EventSender;

#[derive(Debug)]
pub struct ConnectionUnavailable;
impl std::fmt::Display for ConnectionUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Waiting for connection")
    }
}
impl std::error::Error for ConnectionUnavailable {}

#[derive(Debug)]
pub enum ReplicaNotice {
    Failed { scope: String, error: anyhow::Error },
}

pub type Wake = Arc<dyn Fn() + Send + Sync>;

pub enum Command {
    Request { epoch: u64, request: ClientRequest },
    Upload { epoch: u64, id: String, session: String, text: String, files: Vec<LocalFile> },
    Download { key: String, session: String, entry: String, target: PathBuf, limit: u64 },
    CancelDownload(String),
}

pub enum Event {
    Connecting { attempt: u64, at: Instant },
    RetryScheduled { at: Instant },
    Ready { epoch: u64, lineage: String, at: Instant },
    HeartbeatSent { epoch: u64, at: Instant },
    HeartbeatReply { epoch: u64, at: Instant, rtt: Duration },
    Message(u64, Box<ServerMessage>),
    Metrics(tau_net::quic::Stats),
    Disconnected(String),
    Fatal(String),
    NotSent(String, String),
    ContentFailed { detail: String, connection: bool },
    Prepared { epoch: u64, id: String, result: Result<String, String>, retryable: bool },
    Download { key: String, status: tau_net::TransferStatus, path: PathBuf },
}

enum SyncCmd {
    Reset,
    RefreshChat { scope: String },
    History { scope: String, before_order: u64 },
    FetchBody { scope: String, event_id: String },
}

pub struct Network {
    tx: mpsc::Sender<Command>,
    plan_tx: watch::Sender<SyncPlan>,
    sync_tx: mpsc::Sender<SyncCmd>,
    files_tx: watch::Sender<Option<files::FileInterest>>,
    index_tx: watch::Sender<Option<files::IndexInterest>>,
    pub events: EventReceiver,
    pub replicas: mpsc::Receiver<ReplicaNotice>,
    pub file_index: watch::Receiver<Option<Arc<files::IndexUpdate>>>,
    pub files: watch::Receiver<Option<Arc<files::FileUpdate>>>,
}

impl Network {
    pub fn start(settings: Settings, wake: Wake) -> Self {
        Self::start_inner(settings, wake, None, None)
    }

    pub fn start_cached(settings: Settings, wake: Wake, cache: Cache, crash_root: PathBuf) -> Self {
        Self::start_inner(settings, wake, Some(cache), Some(crash_root))
    }

    fn start_inner(settings: Settings, wake: Wake, cache: Option<Cache>, crash_root: Option<PathBuf>) -> Self {
        let (replica_tx, replicas) = mpsc::channel(64);
        let (file_updates, files) = watch::channel(None);
        let (index_updates, file_index) = watch::channel(None);
        let (tx, rx) = mpsc::channel(64);
        let (plan_tx, plan_rx) = watch::channel(SyncPlan::default());
        let (sync_tx, sync_rx) = mpsc::channel(32);
        let (files_tx, files_rx) = watch::channel(None);
        let (index_tx, index_rx) = watch::channel(None);
        let (sink, incoming) = mailbox::channel(wake);

        std::thread::Builder::new()
            .name("tau-network".into())
            .spawn(move || {
                match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt.block_on(run(
                        settings, rx, sink, cache, replica_tx, file_updates, index_updates,
                        plan_rx, sync_rx, files_rx, index_rx, crash_root,
                    )),
                    Err(_) => {
                        sink.send(Event::Fatal("Cannot start network runtime".into()));
                    }
                }
            })
            .expect("start network thread");

        Self { tx, plan_tx, sync_tx, files_tx, index_tx, events: incoming, replicas, files, file_index }
    }

    pub fn send(&self, command: Command) -> Result<()> {
        self.tx.try_send(command).map_err(|_| ConnectionUnavailable.into())
    }

    pub fn sync_plan(&self, plan: SyncPlan) -> Result<()> {
        self.plan_tx.send(plan).map_err(|_| ConnectionUnavailable.into())
    }

    pub fn view_files(&self, interest: Option<files::FileInterest>) -> Result<()> {
        self.files_tx.send(interest).map_err(|_| ConnectionUnavailable.into())
    }

    pub fn index_files(&self, interest: Option<files::IndexInterest>) -> Result<()> {
        self.index_tx.send(interest).map_err(|_| ConnectionUnavailable.into())
    }

    pub fn reset_replica(&self) -> Result<()> {
        self.sync_tx.try_send(SyncCmd::Reset).map_err(|_| ConnectionUnavailable.into())
    }

    pub fn refresh_chat(&self, scope: String) -> Result<()> {
        self.sync_tx.try_send(SyncCmd::RefreshChat { scope }).map_err(|_| ConnectionUnavailable.into())
    }

    pub fn history(&self, scope: String, before_order: u64) -> Result<()> {
        self.sync_tx
            .try_send(SyncCmd::History { scope, before_order })
            .map_err(|_| anyhow::anyhow!("History queue is unavailable or busy; try again"))
    }

    pub fn fetch_body(&self, scope: String, event_id: String) -> Result<()> {
        self.sync_tx
            .try_send(SyncCmd::FetchBody { scope, event_id })
            .map_err(|_| ConnectionUnavailable.into())
    }
}

#[cfg(test)]
pub(crate) mod test_mailbox {
    use super::*;
    pub(crate) struct Mailbox {
        events: EventSender,
        _commands: mpsc::Receiver<Command>,
        _plan: watch::Receiver<SyncPlan>,
        _sync: mpsc::Receiver<SyncCmd>,
        _replicas: mpsc::Sender<ReplicaNotice>,
        _files: watch::Sender<Option<Arc<files::FileUpdate>>>,
        _index: watch::Sender<Option<Arc<files::IndexUpdate>>>,
        _files_rx: watch::Receiver<Option<files::FileInterest>>,
        _index_rx: watch::Receiver<Option<files::IndexInterest>>,
    }
    impl Mailbox {
        pub fn new(wake: Wake) -> (Network, Self) {
            let (events, incoming) = mailbox::channel(wake);
            let (tx, _commands) = mpsc::channel(64);
            let (plan_tx, _plan) = watch::channel(SyncPlan::default());
            let (sync_tx, _sync) = mpsc::channel(32);
            let (_replicas, replicas) = mpsc::channel(32);
            let (_files, files) = watch::channel(None);
            let (_index, file_index) = watch::channel(None);
            let (files_tx, _files_rx) = watch::channel(None);
            let (index_tx, _index_rx) = watch::channel(None);
            (
                Network { tx, plan_tx, sync_tx, files_tx, index_tx, events: incoming, replicas, files, file_index },
                Self { events, _commands, _plan, _sync, _replicas, _files, _index, _files_rx, _index_rx },
            )
        }
        pub fn send(&self, event: Event) -> bool { self.events.send(event) }
    }
}

#[derive(Debug)]
struct HeartbeatTimeout;
impl std::fmt::Display for HeartbeatTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("QUIC ping timed out")
    }
}
impl std::error::Error for HeartbeatTimeout {}

#[allow(clippy::too_many_arguments)]
async fn run(
    settings: Settings,
    mut commands: mpsc::Receiver<Command>,
    events: EventSender,
    cache: Option<Cache>,
    replica_tx: mpsc::Sender<ReplicaNotice>,
    file_updates: watch::Sender<Option<Arc<files::FileUpdate>>>,
    index_updates: watch::Sender<Option<Arc<files::IndexUpdate>>>,
    plan_rx: watch::Receiver<SyncPlan>,
    sync_rx: mpsc::Receiver<SyncCmd>,
    files_rx: watch::Receiver<Option<files::FileInterest>>,
    index_rx: watch::Receiver<Option<files::IndexInterest>>,
    crash_root: Option<PathBuf>,
) {
    let (host, port) = match settings.host_port() {
        Ok(hp) => hp,
        Err(_) => {
            events.send(Event::Fatal("Invalid connection settings".into()));
            return;
        }
    };
    let client = match Client::bind() {
        Ok(c) => c,
        Err(err) => {
            events.send(Event::Fatal(format!("Cannot bind QUIC client: {err}")));
            return;
        }
    };

    let (ready_tx, ready_rx) = watch::channel::<Option<files::ActivePeer>>(None);
    let gaps = Arc::new((std::sync::Mutex::new(HashMap::<String, u64>::new()), tokio::sync::Notify::new()));

    let mut bg = tokio::task::JoinSet::new();
    bg.spawn(files::watch_files(ready_rx.clone(), file_updates, events.wake.clone(), files_rx));
    bg.spawn(files::watch_index(ready_rx.clone(), index_updates, events.wake.clone(), index_rx));
    if let Some(cache) = cache.clone() {
        bg.spawn(run_sync_worker(cache, ready_rx.clone(), plan_rx, sync_rx, gaps.clone(), replica_tx.clone(), events.wake.clone()));
    }

    let mut epoch = 0u64;
    let mut attempt = 0u64;
    let mut jobs = tokio::task::JoinSet::new();
    let mut downloads = HashMap::<String, watch::Sender<bool>>::new();
    let mut crash_sent = false;

    loop {
        attempt += 1;
        let attempt_at = Instant::now();
        if !events.send(Event::Connecting { attempt, at: attempt_at }) { break; }

        let connect_fut = tokio::time::timeout(CONNECT_TIMEOUT, async {
            let conn = client.connect_host(&host, port).await.context("Cannot reach Tau")?;
            let ctrl = conn.open(StreamKind::Control).await.context("Open QUIC control stream")?;
            let (send, mut recv) = ctrl.split();
            let first = recv.recv_json::<ControlServer>().await?.context("No hello from daemon")?;
            let ControlServer::Message(msg) = first else { bail!("Expected Tau hello"); };
            let ServerMessage::Hello { protocol_version, lineage, .. } = *msg else { bail!("Expected Tau hello"); };
            Ok::<_, anyhow::Error>((conn, send, recv, protocol_version, lineage))
        });
        tokio::pin!(connect_fut);

        let connected = loop {
            tokio::select! {
                res = &mut connect_fut => break res,
                cmd = commands.recv() => match cmd {
                    None => { client.shutdown().await; return; }
                    Some(Command::CancelDownload(key)) => { if let Some(cancel) = downloads.remove(&key) { cancel.send_replace(true); } }
                    Some(Command::Download { key, session, entry, target, limit }) => {
                        let (cancel_tx, cancel_rx) = watch::channel(false);
                        downloads.insert(key.clone(), cancel_tx);
                        jobs.spawn(transfers::run_download(ready_rx.clone(), events.clone(), key, session, entry, target, limit, cancel_rx));
                    }
                    Some(cmd) => reject_offline(cmd, &events),
                },
                _ = jobs.join_next(), if !jobs.is_empty() => {},
            }
        };

        let outcome: Result<()> = async {
            let (conn, mut send, mut recv, protocol_version, lineage) = connected.context("Connection timed out")??;
            if protocol_version != PROTOCOL_VERSION {
                events.send(Event::Fatal(format!("Protocol {protocol_version} requires a matching client (this client uses {PROTOCOL_VERSION})")));
                commands.close();
                conn.close("protocol-mismatch");
                return Ok(());
            }
            let lineage = lineage.context("Missing source lineage")?;
            if let Some(cache) = &cache {
                cache.configure(&lineage)?;
                cache.reset_connection();
            }
            gaps.0.lock().unwrap().clear();
            let (out_tx, mut out_rx) = mpsc::channel::<ControlClient>(64);
            let (pri_tx, mut pri_rx) = mpsc::channel::<ControlClient>(16);
            let mut writer_task = tokio::task::JoinSet::new();
            writer_task.spawn(async move {
                loop {
                    let frame = tokio::select! {
                        biased;
                        f = pri_rx.recv() => f,
                        f = out_rx.recv() => f,
                    };
                    let Some(frame) = frame else { return Ok::<_, anyhow::Error>(()); };
                    tokio::time::timeout(Duration::from_secs(5), send.send_json(&frame)).await??;
                }
            });

            epoch += 1;
            let connected_at = Instant::now();
            ready_tx.send_replace(Some(files::ActivePeer { conn: conn.clone(), lineage: lineage.clone() }));
            if !events.send(Event::Ready { epoch, lineage, at: connected_at }) { return Ok(()); }

            if !crash_sent && let Some(root) = &crash_root {
                crash_sent = true;
                if let Some((report, original)) = crate::crash::read_pending(root).await {
                    let _ = out_tx.try_send(ControlClient::CrashReport(Box::new(report)));
                    let root = root.clone();
                    jobs.spawn(async move {
                        let _ = crate::crash::clear_pending_if_matching(&root, &original).await;
                    });
                }
            }

            let mut next_ping = connected_at + HEARTBEAT_INTERVAL;
            let mut ping_seq = 0u64;
            let mut waiting: Option<(u64, Instant)> = None;
            let mut metrics = tokio::time::interval_at(tokio::time::Instant::now() + Duration::from_secs(5), Duration::from_secs(5));

            loop {
                let deadline = waiting.map(|(_, at)| tokio::time::Instant::from_std(at + HEARTBEAT_TIMEOUT));
                tokio::select! {
                    res = writer_task.join_next() => { res.context("Control writer stopped")???; bail!("Control writer stopped"); }
                    _ = async {
                        if let Some(d) = deadline { tokio::time::sleep_until(d).await; }
                        else { std::future::pending::<()>().await; }
                    } => return Err(HeartbeatTimeout.into()),
                    _ = metrics.tick() => {
                        if !events.send(Event::Metrics(conn.stats())) { return Ok(()); }
                    }
                    _ = tokio::time::sleep_until(tokio::time::Instant::from_std(next_ping)), if waiting.is_none() => {
                        ping_seq += 1;
                        let now = Instant::now();
                        if pri_tx.try_send(ControlClient::Ping { seq: ping_seq }).is_ok() {
                            waiting = Some((ping_seq, now));
                            next_ping = now + HEARTBEAT_INTERVAL;
                            if !events.send(Event::HeartbeatSent { epoch, at: now }) { return Ok(()); }
                        }
                    }
                    cmd = commands.recv() => match cmd {
                        None => { conn.close("client-stop"); return Ok(()); }
                        Some(Command::Request { epoch: req_epoch, request }) => {
                            if req_epoch != epoch {
                                events.send(Event::NotSent(request.id, "Connection changed; not sent".into()));
                                continue;
                            }
                            if out_tx.try_send(ControlClient::Request(request.clone())).is_err() {
                                events.send(Event::NotSent(request.id, "Control writer is full; intent was not sent".into()));
                            }
                        }
                        Some(Command::Upload { epoch: req_epoch, id, session, text, files }) => {
                            if req_epoch != epoch {
                                events.send(Event::NotSent(id, "Connection changed before upload".into()));
                                continue;
                            }
                            let ready = ready_rx.clone();
                            let events = events.clone();
                            jobs.spawn(async move {
                                let res = transfers::run_upload(ready, session, text, files).await;
                                let (result, retryable) = match res {
                                    Ok(text) => (Ok(text), false),
                                    Err(err) => {
                                        let retryable = !err.chain().any(|c| c.is::<transfers::InvalidAttachment>());
                                        (Err(err.to_string()), retryable)
                                    }
                                };
                                events.send(Event::Prepared { epoch: req_epoch, id, result, retryable });
                            });
                        }
                        Some(Command::Download { key, session, entry, target, limit }) => {
                            let (cancel_tx, cancel_rx) = watch::channel(false);
                            downloads.insert(key.clone(), cancel_tx);
                            jobs.spawn(transfers::run_download(ready_rx.clone(), events.clone(), key, session, entry, target, limit, cancel_rx));
                        }
                        Some(Command::CancelDownload(key)) => {
                            if let Some(cancel) = downloads.remove(&key) { cancel.send_replace(true); }
                        }
                    },
                    frame = recv.recv_json::<ControlServer>() => match frame? {
                        None => bail!("Connection closed by daemon"),
                        Some(ControlServer::Pong { seq }) => {
                            if let Some((expected, sent_at)) = waiting && expected == seq {
                                waiting = None;
                                let now = Instant::now();
                                if !events.send(Event::HeartbeatReply { epoch, at: now, rtt: now.saturating_duration_since(sent_at) }) {
                                    return Ok(());
                                }
                            }
                        }
                        Some(ControlServer::CrashAck { .. }) => {}
                        Some(ControlServer::Message(msg)) => match *msg {
                            ServerMessage::LiveUpdate { session_id, head_seq, events: live_events, removed } => {
                                if let Some(cache) = &cache {
                                    match cache.apply_live(&session_id, head_seq, live_events, removed) {
                                        DeltaOutcome::Applied => (events.wake)(),
                                        DeltaOutcome::Gap => {
                                            gaps.0.lock().unwrap().entry(session_id).and_modify(|s| *s = (*s).max(head_seq)).or_insert(head_seq);
                                            gaps.1.notify_one();
                                        }
                                    }
                                }
                            }
                            ServerMessage::ChatDelta { session_id, prev_seq, head_seq, events: delta_events, removed, queue } => {
                                if let Some(cache) = &cache {
                                    let c = cache.clone();
                                    let sid = session_id.clone();
                                    match tokio::task::spawn_blocking(move || c.apply_delta(&sid, prev_seq, head_seq, delta_events, removed, queue)).await {
                                        Ok(Ok(DeltaOutcome::Applied)) => (events.wake)(),
                                        Ok(Ok(DeltaOutcome::Gap)) => {
                                            gaps.0.lock().unwrap().entry(session_id).and_modify(|s| *s = (*s).max(head_seq)).or_insert(head_seq);
                                            gaps.1.notify_one();
                                        }
                                        Ok(Err(error)) => {
                                            let _ = replica_tx.try_send(ReplicaNotice::Failed { scope: session_id, error });
                                            (events.wake)();
                                        }
                                        Err(error) => {
                                            let _ = replica_tx.try_send(ReplicaNotice::Failed { scope: session_id, error: error.into() });
                                            (events.wake)();
                                        }
                                    }
                                }
                            }
                            other => {
                                if !events.send(Event::Message(epoch, Box::new(other))) { return Ok(()); }
                            }
                        }
                    },
                    _ = jobs.join_next(), if !jobs.is_empty() => {},
                }
            }
        }.await;

        ready_tx.send_replace(None);
        match outcome {
            Ok(()) => break,
            Err(err) => {
                let reason = format!("{err:#}");
                if !events.send(Event::Disconnected(reason)) { break; }
                let delay = (attempt_at + MIN_CONNECT_INTERVAL).saturating_duration_since(Instant::now());
                let retry_at = Instant::now() + delay;
                if !events.send(Event::RetryScheduled { at: retry_at }) { break; }
                if !delay.is_zero() {
                    let sleep = tokio::time::sleep(delay);
                    tokio::pin!(sleep);
                    loop {
                        tokio::select! {
                            _ = &mut sleep => break,
                            cmd = commands.recv() => match cmd {
                                None => { client.shutdown().await; return; }
                                Some(Command::CancelDownload(key)) => { if let Some(cancel) = downloads.remove(&key) { cancel.send_replace(true); } }
                                Some(cmd) => reject_offline(cmd, &events),
                            },
                        }
                    }
                }
            }
        }
    }
    bg.abort_all();
    jobs.abort_all();
    client.shutdown().await;
}

fn reject_offline(command: Command, events: &EventSender) {
    match command {
        Command::Request { request, .. } => { events.send(Event::NotSent(request.id, "Offline; not sent".into())); }
        Command::Upload { id, .. } => { events.send(Event::NotSent(id, "Offline; upload not started".into())); }
        Command::Download { key, target, .. } => {
            events.send(Event::Download {
                key,
                path: target,
                status: tau_net::TransferStatus { transferred: 0, total: 0, network_bytes: 0, done: true, failure: Some("Offline".into()) },
            });
        }
        Command::CancelDownload(_) => {}
    }
}

async fn run_sync_worker(
    cache: Cache,
    mut ready: watch::Receiver<Option<files::ActivePeer>>,
    mut plan_rx: watch::Receiver<SyncPlan>,
    mut sync_rx: mpsc::Receiver<SyncCmd>,
    gaps: Arc<(std::sync::Mutex<HashMap<String, u64>>, tokio::sync::Notify)>,
    notices: mpsc::Sender<ReplicaNotice>,
    wake: Wake,
) {
    enum TaskDone {
        Chats(Vec<String>),
        Body(String, String),
        None,
    }
    let mut plan = SyncPlan::default();
    let mut active_tasks = tokio::task::JoinSet::<TaskDone>::new();
    let mut in_flight = std::collections::HashSet::<String>::new();
    let mut bodies_in_flight = std::collections::HashSet::<(String, String)>::new();
    let mut resync_needed = std::collections::HashSet::<String>::new();
    let mut synced_live = std::collections::HashSet::<String>::new();
    let mut latest_seq = HashMap::<String, u64>::new();

    let spawn_chat_sync = |tasks: &mut tokio::task::JoinSet<TaskDone>,
                           in_flight: &mut std::collections::HashSet<String>,
                           resync_needed: &mut std::collections::HashSet<String>,
                           conn: Connection,
                           cache: Cache,
                           scope: String,
                           notices: mpsc::Sender<ReplicaNotice>,
                           wake: Wake| {
        if !in_flight.insert(scope.clone()) {
            resync_needed.insert(scope);
            return;
        }
        tasks.spawn(async move {
            let since = cache.head_seq(&scope);
            let res = sync_one_chat(&conn, &cache, &scope, since).await;
            match res {
                Ok(()) => (wake)(),
                Err(error) => { let _ = notices.send(ReplicaNotice::Failed { scope: scope.clone(), error }).await; (wake)(); }
            }
            TaskDone::Chats(vec![scope])
        });
    };

    loop {
        let mut trigger_plan = false;
        let mut cmd: Option<SyncCmd> = None;
        let mut finished: Vec<String> = Vec::new();
        tokio::select! {
            r = ready.changed() => { if r.is_err() { break; } synced_live.clear(); in_flight.clear(); bodies_in_flight.clear(); resync_needed.clear(); latest_seq.clear(); active_tasks.abort_all(); trigger_plan = true; }
            r = plan_rx.changed() => { if r.is_err() { break; } plan = plan_rx.borrow_and_update().clone(); trigger_plan = true; }
            c = sync_rx.recv() => { match c { Some(c) => cmd = Some(c), None => break } }
            _ = gaps.1.notified() => {}
            res = active_tasks.join_next(), if !active_tasks.is_empty() => {
                if let Some(Ok(done)) = res {
                    match done {
                        TaskDone::Chats(scopes) => finished = scopes,
                        TaskDone::Body(scope, event_id) => { bodies_in_flight.remove(&(scope, event_id)); }
                        TaskDone::None => {}
                    }
                }
            }
        }

        for scope in &finished {
            in_flight.remove(scope);
        }

        let gap_batch: Vec<(String, u64)> = gaps.0.lock().unwrap().drain().collect();
        for (scope, head_seq) in &gap_batch {
            let entry = latest_seq.entry(scope.clone()).or_insert(0);
            *entry = (*entry).max(*head_seq);
        }

        let Some(peer) = ready.borrow().clone() else { continue; };

        for scope in finished {
            let needs_followup = resync_needed.remove(&scope)
                || latest_seq.get(&scope).is_some_and(|&seq| seq > cache.head_seq(&scope));
            let interested = plan.active.as_ref().is_some_and(|(id, _, _, _)| id == &scope)
                || plan.background.iter().any(|(id, _, _)| id == &scope);
            if needs_followup && interested {
                spawn_chat_sync(&mut active_tasks, &mut in_flight, &mut resync_needed, peer.conn.clone(), cache.clone(), scope, notices.clone(), wake.clone());
            }
        }

        for (scope, head_seq) in gap_batch {
            let interested = plan.active.as_ref().is_some_and(|(id, _, _, _)| id == &scope)
                || plan.background.iter().any(|(id, _, _)| id == &scope);
            if interested && (!cache.is_synced(&scope) || cache.head_seq(&scope) < head_seq) {
                spawn_chat_sync(&mut active_tasks, &mut in_flight, &mut resync_needed, peer.conn.clone(), cache.clone(), scope, notices.clone(), wake.clone());
            }
        }

        if let Some(c) = cmd {
            match c {
                SyncCmd::Reset => {
                    active_tasks.abort_all();
                    in_flight.clear();
                    bodies_in_flight.clear();
                    resync_needed.clear();
                    synced_live.clear();
                    trigger_plan = true;
                }
                SyncCmd::RefreshChat { scope } => {
                    spawn_chat_sync(&mut active_tasks, &mut in_flight, &mut resync_needed, peer.conn.clone(), cache.clone(), scope, notices.clone(), wake.clone());
                }
                SyncCmd::History { scope, before_order } => {
                    let conn = peer.conn.clone();
                    let cache = cache.clone();
                    let notices = notices.clone();
                    let wake = wake.clone();
                    active_tasks.spawn(async move {
                        let res = async {
                            let mut stream = conn.open(StreamKind::Sync).await?;
                            stream.send_json(&SyncRequest::History { session_id: scope.clone(), before_order, limit: MAX_HISTORY_PAGE }).await?;
                            stream.finish()?;
                            match stream.recv_json::<SyncReply>().await?.context("Empty history reply")? {
                                SyncReply::History { events, before_order, .. } => {
                                    let c = cache.clone();
                                    let s = scope.clone();
                                    tokio::task::spawn_blocking(move || c.apply_history(&s, events, before_order)).await??;
                                    Ok::<_, anyhow::Error>(())
                                }
                                SyncReply::Error { message } => bail!("{message}"),
                                _ => bail!("Unexpected history reply"),
                            }
                        }.await;
                        match res {
                            Ok(()) => (wake)(),
                            Err(error) => { let _ = notices.send(ReplicaNotice::Failed { scope, error }).await; (wake)(); }
                        }
                        TaskDone::None
                    });
                }
                SyncCmd::FetchBody { scope, event_id } => {
                    if bodies_in_flight.insert((scope.clone(), event_id.clone())) {
                        let conn = peer.conn.clone();
                        let cache = cache.clone();
                        let notices = notices.clone();
                        let wake = wake.clone();
                        active_tasks.spawn(async move {
                            let res = fetch_event_body(&conn, &cache, &scope, &event_id).await;
                            match res {
                                Ok(()) => (wake)(),
                                Err(error) => { let _ = notices.send(ReplicaNotice::Failed { scope: scope.clone(), error }).await; (wake)(); }
                            }
                            TaskDone::Body(scope, event_id)
                        });
                    }
                }
            }
        }

        if trigger_plan {
            synced_live.retain(|id| {
                plan.active.as_ref().is_some_and(|(a, _, live, _)| a == id && *live)
                    || plan.background.iter().any(|(b, _, live)| b == id && *live)
            });
            if let Some((active_id, server_seq, is_live, needs_sync)) = &plan.active {
                let want_seq = (*server_seq).max(latest_seq.get(active_id).copied().unwrap_or(0));
                let local_seq = cache.head_seq(active_id);
                if *needs_sync || !cache.is_synced(active_id) || local_seq == 0 || want_seq > local_seq || (*is_live && !synced_live.contains(active_id)) {
                    if *is_live { synced_live.insert(active_id.clone()); }
                    spawn_chat_sync(&mut active_tasks, &mut in_flight, &mut resync_needed, peer.conn.clone(), cache.clone(), active_id.clone(), notices.clone(), wake.clone());
                }
            }
            for (scope, event_id) in &plan.bodies {
                if !bodies_in_flight.insert((scope.clone(), event_id.clone())) {
                    continue;
                }
                let conn = peer.conn.clone();
                let cache = cache.clone();
                let scope = scope.clone();
                let event_id = event_id.clone();
                let wake = wake.clone();
                active_tasks.spawn(async move {
                    if fetch_event_body(&conn, &cache, &scope, &event_id).await.is_ok() {
                        (wake)();
                    }
                    TaskDone::Body(scope, event_id)
                });
            }
            let cursors: Vec<ChatCursor> = plan
                .background
                .iter()
                .filter(|(id, server_seq, is_live)| {
                    if plan.active.as_ref().is_some_and(|(a, _, _, _)| a == id) { return false; }
                    if in_flight.contains(id) { return false; }
                    let want_seq = (*server_seq).max(latest_seq.get(id).copied().unwrap_or(0));
                    let local_seq = cache.head_seq(id);
                    local_seq == 0 || want_seq > local_seq || (*is_live && !synced_live.contains(id))
                })
                .map(|(id, _, _)| ChatCursor {
                    session_id: id.clone(),
                    since_seq: cache.head_seq(id),
                    limit: DEFAULT_TAIL_LIMIT,
                })
                .collect();
            if !cursors.is_empty() {
                let batch_scopes: Vec<String> = cursors.iter().map(|c| c.session_id.clone()).collect();
                for cursor in &cursors {
                    in_flight.insert(cursor.session_id.clone());
                    if plan.background.iter().any(|(id, _, is_live)| id == &cursor.session_id && *is_live) {
                        synced_live.insert(cursor.session_id.clone());
                    }
                }
                let conn = peer.conn.clone();
                let cache = cache.clone();
                let notices = notices.clone();
                let wake = wake.clone();
                active_tasks.spawn(async move {
                    let res = async {
                        let mut stream = conn.open(StreamKind::Sync).await?;
                        stream.send_json(&SyncRequest::Batch { chats: cursors }).await?;
                        stream.finish()?;
                        if let Some(SyncReply::Batch { chats }) = stream.recv_json().await? {
                            for chat in chats {
                                let c = cache.clone();
                                tokio::task::spawn_blocking(move || c.apply_sync(chat)).await??;
                            }
                            (wake)();
                        }
                        Ok::<_, anyhow::Error>(())
                    }.await;
                    if let Err(error) = res {
                        let _ = notices.send(ReplicaNotice::Failed { scope: String::new(), error }).await;
                        (wake)();
                    }
                    TaskDone::Chats(batch_scopes)
                });
            }
        }
    }
    active_tasks.abort_all();
}

async fn sync_one_chat(conn: &Connection, cache: &Cache, scope: &str, since_seq: u64) -> Result<()> {
    let mut stream = conn.open(StreamKind::Sync).await?;
    stream.send_json(&SyncRequest::Chat { session_id: scope.into(), since_seq, limit: DEFAULT_TAIL_LIMIT }).await?;
    stream.finish()?;
    match stream.recv_json::<SyncReply>().await?.context("Sync stream closed")? {
        SyncReply::Chat(chat) => {
            let cache = cache.clone();
            tokio::task::spawn_blocking(move || cache.apply_sync(chat)).await??;
            Ok(())
        }
        SyncReply::Error { message } => bail!("{message}"),
        _ => bail!("Unexpected sync reply"),
    }
}

async fn fetch_event_body(conn: &Connection, cache: &Cache, scope: &str, event_id: &str) -> Result<()> {
    let mut stream = conn.open(StreamKind::Blob).await?;
    stream.send_json(&BlobRequest {
        target: BlobTarget::EventBody { session_id: scope.into(), event_id: event_id.into() },
        offset: 0,
        limit: 0,
    }).await?;
    stream.finish()?;
    let total = match stream.recv_json::<BlobHeader>().await?.context("Empty blob header")? {
        BlobHeader::Ok { total_bytes, .. } => total_bytes,
        BlobHeader::Error { message } => bail!("{message}"),
    };
    let mut bytes = Vec::with_capacity(total.min(8 * 1024 * 1024) as usize);
    let mut buf = vec![0u8; CHUNK_BYTES];
    loop {
        let n = stream.read(&mut buf).await?;
        if n == 0 { break; }
        bytes.extend_from_slice(&buf[..n]);
    }
    let text = String::from_utf8(bytes).context("Event body is not valid UTF-8")?;
    let cache = cache.clone();
    let scope = scope.to_owned();
    let event_id = event_id.to_owned();
    tokio::task::spawn_blocking(move || cache.store_full_body(&scope, &event_id, text)).await??;
    Ok(())
}
