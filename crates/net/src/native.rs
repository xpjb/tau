//! One authenticated Iroh connection, many explicitly requested feeds/ranges.
//! Each stream has byte credit, cancellation and a hard frame/decompression bound.
//! Nothing about this protocol knows whether a block is a collapsed tool.
use anyhow::{Context, Result, bail, ensure};
use futures_util::future::BoxFuture;
use iroh::{Endpoint, NodeAddr, NodeId, RelayMode};
use iroh::endpoint::{Connection, RecvStream, SendStream, TransportConfig};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, net::{Ipv6Addr, SocketAddrV4, SocketAddrV6}, sync::{Arc, Mutex}, time::{Duration, Instant}};
use crate::{blocks::*, files::*};
use std::sync::atomic::{AtomicU64,Ordering};
use tokio::{sync::{Semaphore, watch}, task::JoinSet};

mod read;
pub use read::{Priority, Reader, Update};

const ALPN: &[u8] = b"tau/blocks/3";
const MAX_WIRE_HEADER: usize = MAX_BLOCK_HEADER_BYTES + 1024;
const LEASE: Duration = Duration::from_secs(3600);
const IO_TIMEOUT: Duration = Duration::from_secs(30);
// A scheduling quantum, not a response deadline. Finish the current bounded
// metadata round/content chunk before yielding, even on a slower link.
const WATCH_QUANTUM: Duration = Duration::from_secs(5);
const MAX_STREAMS: usize = 16;

/// Mark only socket/DNS/connect failures at their boundary. A generic IO error
/// can instead mean corrupt compressed data or a failed local cache write.
#[derive(Debug)]
struct ConnectionIssue;
impl std::fmt::Display for ConnectionIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("Content connection unavailable") }
}

/// Local classification for status presentation; peer/content/integrity errors
/// are deliberately NOT treated as connection loss or successful completion.
pub fn is_connection_error(error: &anyhow::Error) -> bool {
    error.is::<ConnectionIssue>() || error.is::<tokio::time::error::Elapsed>()
        || error.is::<iroh::endpoint::ConnectionError>()
        || error.is::<iroh::endpoint::ReadError>()
        || error.is::<iroh::endpoint::ReadExactError>()
        || error.is::<iroh::endpoint::WriteError>()
        || error.is::<iroh::endpoint::ClosedStream>()
}

/// Lifetime application counters plus current-connection QUIC counters. Frame
/// bytes include Tau framing/compression, not UDP/IP overhead or retransmission.
#[derive(Clone,Debug,Default,Serialize)]
pub struct Stats {
    pub connection_attempts:u64,pub connections:u64,pub streams:u64,pub active_streams:u64,
    pub frame_tx_bytes:u64,pub frame_rx_bytes:u64,pub content_tx_bytes:u64,pub content_rx_bytes:u64,
    pub resumed_bytes:u64,pub cancelled_streams:u64,pub integrity_failures:u64,
    pub metadata_slots:usize,pub foreground_slots:usize,pub bulk_slots:usize,pub descriptor_slots:usize,
    pub quic_tx_bytes:u64,pub quic_rx_bytes:u64,pub quic_lost_packets:u64,pub quic_rtt_ms:u64,
}
#[derive(Default)]
struct Counters {attempts:AtomicU64,connections:AtomicU64,streams:AtomicU64,active:AtomicU64,tx:AtomicU64,rx:AtomicU64,content_tx:AtomicU64,content_rx:AtomicU64,resumed:AtomicU64,cancelled:AtomicU64,integrity:AtomicU64}
impl Counters {
    fn opened(&self) {self.streams.fetch_add(1,Ordering::Relaxed);self.active.fetch_add(1,Ordering::Relaxed);}
}

pub trait Backend: Send + Sync + 'static {
    fn feed(&self, request: FeedRequest) -> BoxFuture<'static, Result<FeedPage>>;
    /// None means the requested identity is absent. Missing/corrupt bytes of an
    /// existing identity are errors, never successful absence.
    fn read(&self, request: BlockRequest) -> BoxFuture<'static, Result<Option<ContentRange>>>;
    /// Hints only: lag/coalescing cannot lose data, which is read by durable cursor.
    fn changes(&self) -> watch::Receiver<u64>;
    fn files(&self, _request: crate::files::FileRequest) -> BoxFuture<'static, Result<crate::files::FileReply>> {
        Box::pin(async { bail!("Remote files are not supported") })
    }
    fn upload_begin(&self, _spec: UploadSpec) -> BoxFuture<'static, Result<UploadStatus>> {
        Box::pin(async { bail!("Uploads are not supported") })
    }
    fn upload_write(&self, _spec: UploadSpec, _offset: u64, _bytes: Vec<u8>) -> BoxFuture<'static, Result<()>> {
        Box::pin(async { bail!("Uploads are not supported") })
    }
    fn upload_finish(&self, _spec: UploadSpec) -> BoxFuture<'static, Result<UploadStatus>> {
        Box::pin(async { bail!("Uploads are not supported") })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Codec { Raw, Zstd }

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]
enum Header {
    Browse { request: crate::files::FileRequest, credit: u32 },
    Browsed { length: u64, hash: String },
    Watch { request: BlockWatch, credit: u32, priority:i32 },
    Upload { spec: UploadSpec },
    Uploaded { status: UploadStatus },
    Credit { bytes: u32 },
    Record { watch:usize, record: BlockRecord },
    Page { watch:usize, reset: bool, cursor: FeedCursor, floor: u64, before: Option<FeedPosition>, more: bool },
    Block { block: BlockHeader },
    Data { version: u64, offset: u64, hash: String, length: u32, codec: Codec },
    Absent,
    End,
    /// A scheduled watch relinquishes its stream at a resumable checkpoint.
    /// Unlike End, this does not mean its requested interest is complete.
    Yield,
    Error { message: String },
}

#[derive(Debug)]
struct Frame { pub header: Header, pub data: Vec<u8> }
impl Frame {
    pub fn metadata(header: Header) -> Self { Self { header, data:vec![] } }
    fn data(version: u64, offset: u64, hash: String, bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() <= MAX_BLOCK_RANGE_BYTES, "Content chunk exceeds range limit");
        let compressed = if bytes.len() >= 1024 { zstd::bulk::compress(bytes,1)? } else { vec![] };
        let (codec, data) = if !compressed.is_empty() && compressed.len()+16 < bytes.len() {
            (Codec::Zstd, compressed)
        } else { (Codec::Raw,bytes.to_vec()) };
        Ok(Self { header:Header::Data { version, offset, hash, length:bytes.len() as u32, codec }, data })
    }
    pub fn decoded(&self) -> Result<Vec<u8>> {
        let Header::Data { hash, length, codec, .. } = &self.header else { ensure!(self.data.is_empty(),"Metadata carried content"); return Ok(vec![]); };
        ensure!(*length as usize <= MAX_BLOCK_RANGE_BYTES && self.data.len() <= MAX_BLOCK_RANGE_BYTES,"Oversized content frame");
        let bytes = match codec {
            Codec::Raw => self.data.clone(),
            Codec::Zstd => zstd::bulk::decompress(&self.data,*length as usize).context("Invalid compressed block chunk")?,
        };
        ensure!(bytes.len() == *length as usize && blake3::hash(&bytes).to_hex().as_str() == hash,"Block content integrity check failed");
        Ok(bytes)
    }
}

fn encode(frame: &Frame) -> Result<Vec<u8>> {
    let head = serde_json::to_vec(&frame.header)?;
    ensure!(head.len() <= MAX_WIRE_HEADER && frame.data.len() <= MAX_BLOCK_RANGE_BYTES,"Frame exceeds byte budget");
    ensure!(matches!(frame.header,Header::Data { .. }) || frame.data.is_empty(),"Unexpected content payload");
    let mut bytes = Vec::with_capacity(8+head.len()+frame.data.len());
    bytes.extend_from_slice(&(head.len() as u32).to_be_bytes());
    bytes.extend_from_slice(&(frame.data.len() as u32).to_be_bytes());
    bytes.extend(head); bytes.extend_from_slice(&frame.data); Ok(bytes)
}

async fn receive(recv: &mut RecvStream) -> Result<(Frame,u32)> {
    let mut lengths = [0;8]; recv.read_exact(&mut lengths).await?;
    let h = u32::from_be_bytes(lengths[..4].try_into().unwrap()) as usize;
    let n = u32::from_be_bytes(lengths[4..].try_into().unwrap()) as usize;
    ensure!(h > 0 && h <= MAX_WIRE_HEADER && n <= MAX_BLOCK_RANGE_BYTES,"Peer exceeded frame budget");
    let mut head = vec![0;h]; recv.read_exact(&mut head).await?;
    let header: Header = serde_json::from_slice(&head)?;
    ensure!(matches!(header,Header::Data { .. }) || n == 0,"Metadata carried content bytes");
    let mut data = vec![0;n]; recv.read_exact(&mut data).await?;
    Ok((Frame { header,data },(8+h+n) as u32))
}

fn config(idle_timeout: Duration) -> TransportConfig {
    let mut c = TransportConfig::default();
    c.initial_mtu(1200).min_mtu(1200).mtu_discovery_config(None);
    // iroh-quinn-proto 0.13.0's multi-datagram pacing can over-account an
    // unfinished packet under loss (untracked_bytes > segment_size), poisoning
    // the connection and aborting during cleanup. Keep one datagram per batch
    // until upgrading to a version exercised by the shared weak-link test.
    c.enable_segmentation_offload(false);
    c.max_concurrent_bidi_streams((MAX_STREAMS as u32).into()).max_concurrent_uni_streams(0u32.into());
    // Packet liveness, not a body response deadline. Healthy peers ACK keep-alives
    // during slow reads. The server's shorter limit wins QUIC idle negotiation.
    c.max_idle_timeout(Some(idle_timeout.try_into().unwrap()));
    c.keep_alive_interval(Some(Duration::from_secs(2)));
    c
}

type Grants = Arc<Mutex<HashMap<NodeId,Instant>>>;
fn authorized(grants: &Grants, node: &NodeId) -> bool {
    grants.lock().unwrap().get(node).is_some_and(|deadline| *deadline > Instant::now())
}

async fn accept_connection(conn: Connection, backend: Arc<dyn Backend>, allowed: Grants) {
let Ok(node) = conn.remote_node_id() else { return; };
if !authorized(&allowed,&node) { conn.close(1u32.into(),b"Block authorization required"); return; }
let mut streams = JoinSet::new();
loop {
    tokio::select! {
        stream = conn.accept_bi() => {
            let Ok((mut send,mut recv)) = stream else { break; };
            if streams.len() >= MAX_STREAMS { let _ = send.reset(1u32.into()); let _ = recv.stop(1u32.into()); continue; }
            let backend = backend.clone(); let allowed = allowed.clone();
            streams.spawn(async move {
                let result = serve_stream(&mut send,&mut recv,backend,&allowed,node).await;
                if let Err(error) = result {
                    // Bounded diagnostic; no body, credentials or source file paths.
                    let message = error.to_string().chars().take(240).collect();
                    if let Ok(bytes) = encode(&Frame::metadata(Header::Error { message })) {
                        let _ = tokio::time::timeout(Duration::from_secs(1),send.write_all(&bytes)).await;
                    }
                }
                let _ = send.finish();
            });
        }
        _ = streams.join_next(), if !streams.is_empty() => {}
        _ = tokio::time::sleep(Duration::from_secs(1)) => {
            if !authorized(&allowed,&node) { conn.close(1u32.into(),b"Block authorization expired"); break; }
        }
    }
}
streams.abort_all();
}

pub struct Server {
    endpoint: Endpoint,
    grants: Grants,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}
impl Server {
    pub async fn bind(address: SocketAddrV4, backend: Arc<dyn Backend>) -> Result<Self> {
        Self::bind_with_ipv6(address,None,backend).await
    }
    /// An explicit address keeps private deployments off public IPv6 interfaces.
    pub async fn bind_with_ipv6(address:SocketAddrV4, ipv6:Option<SocketAddrV6>, backend:Arc<dyn Backend>)->Result<Self> {
        let ipv6=ipv6.unwrap_or_else(||SocketAddrV6::new(if address.ip().is_loopback() {Ipv6Addr::LOCALHOST} else {Ipv6Addr::UNSPECIFIED},0,0,0));
        let endpoint = Endpoint::builder().bind_addr_v4(address)
            .bind_addr_v6(ipv6).relay_mode(RelayMode::Disabled)
            .alpns(vec![ALPN.to_vec()]).transport_config(config(Duration::from_secs(5))).bind().await?;
        if address.port() != 0 && endpoint.bound_sockets().0.port() != address.port() {
            endpoint.close().await; bail!("Tau block UDP port is already in use");
        }
        if ipv6.port()!=0 && endpoint.bound_sockets().1.is_none_or(|a|a.port()!=ipv6.port()) {
            endpoint.close().await;bail!("Tau block IPv6 UDP port is already in use");
        }
        let grants = Arc::new(Mutex::new(HashMap::new()));
        let acceptor = endpoint.clone(); let allowed = grants.clone();
        let task = tokio::spawn(async move {
            let mut jobs = JoinSet::new(); let permits = Arc::new(Semaphore::new(16));
            loop {
                tokio::select! {
                    incoming = acceptor.accept() => {
                        let Some(incoming) = incoming else { break; };
                        let Ok(permit) = permits.clone().try_acquire_owned() else { incoming.refuse(); continue; };
                        let allowed = allowed.clone(); let backend = backend.clone();
                        jobs.spawn(async move {
                            let _permit = permit;
                            let Ok(Ok(conn)) = tokio::time::timeout(Duration::from_secs(10),incoming).await else { return; };
                            accept_connection(conn,backend,allowed).await;
                        });
                    }
                    _ = jobs.join_next(), if !jobs.is_empty() => {}
                }
            }
            jobs.abort_all();
        });
        Ok(Self { endpoint,grants,task:Mutex::new(Some(task)) })
    }
    /// Called only from authenticated control. Renewal does not restart streams.
    pub fn authorize(&self, node: &str, lineage: String) -> Result<BulkOffer> {
        let node: NodeId = node.parse().context("Invalid block client identity")?;
        let mut grants = self.grants.lock().unwrap();
        grants.retain(|_,deadline| *deadline > Instant::now());
        ensure!(grants.len() < 128 || grants.contains_key(&node),"Too many block clients");
        grants.insert(node,Instant::now()+LEASE);
        Ok(BulkOffer { node_id:self.endpoint.node_id().to_string(),port:self.endpoint.bound_sockets().0.port(),port_v6:self.endpoint.bound_sockets().1.map(|a|a.port()),lineage })
    }
    pub fn revoke(&self, node: &str) {
        if let Ok(node) = node.parse::<NodeId>() { self.grants.lock().unwrap().remove(&node); }
    }
    pub async fn shutdown(&self) {
        if let Some(task) = self.task.lock().unwrap().take() { task.abort(); }
        let _ = tokio::time::timeout(Duration::from_millis(50), self.endpoint.close()).await;
    }
}
impl Drop for Server {
    fn drop(&mut self) { if let Some(task) = self.task.get_mut().unwrap().take() { task.abort(); } }
}

fn watch_window(request:&BlockWatch)->u32 {
    if matches!(request,BlockWatch::Block(_)) {BLOCK_BODY_WINDOW_BYTES} else {BLOCK_WINDOW_BYTES}
}

async fn send_credited(send: &mut SendStream, recv: &mut RecvStream, credit: &mut u32, window:u32, frame: Frame, counters:Option<&Counters>) -> Result<()> {
    let bytes = encode(&frame)?;
    while (*credit as usize) < bytes.len() {
        let (frame,n) = tokio::time::timeout(IO_TIMEOUT,receive(recv)).await.context("Block consumer stopped granting credit")??;
        if let Some(counters)=counters {counters.rx.fetch_add(n as u64,Ordering::Relaxed);}
        let Header::Credit { bytes } = frame.header else { bail!("Expected block byte credit"); };
        ensure!(bytes > 0 && bytes <= window && credit.saturating_add(bytes) <= window,"Invalid block credit");
        *credit += bytes;
    }
    tokio::time::timeout(IO_TIMEOUT,send.write_all(&bytes)).await.context("Block writer stalled")??;
    *credit -= bytes.len() as u32;
    Ok(())
}

async fn serve_stream(send: &mut SendStream, recv: &mut RecvStream, backend: Arc<dyn Backend>, grants: &Grants, node: NodeId) -> Result<()> {
    let (frame,_) = tokio::time::timeout(Duration::from_secs(10),receive(recv)).await??;
    if let Header::Browse { request, credit } = frame.header {
        return serve_files(send, recv, backend, grants, node, request, credit).await;
    }
    if let Header::Upload { spec } = frame.header {
        return serve_upload(send, recv, backend, grants, node, spec).await;
    }
    let Header::Watch { mut request, mut credit, priority } = frame.header else { bail!("Expected block watch or upload"); };
    let window=watch_window(&request);
    ensure!(credit==window,"Invalid initial block window");
    ensure!((-10..=10).contains(&priority),"Invalid stream priority");
    send.set_priority(priority)?;
    let mut changes = backend.changes();
    let mut sent_revision = None;
    let mut initial = true;
    let mut finite_done = std::collections::HashSet::new();
    let deadline = tokio::time::Instant::now() + WATCH_QUANTUM;
    loop {
        ensure!(authorized(grants,&node),"Block authorization expired");
        let more = match &mut request {
            feeds @ (BlockWatch::Feed(_) | BlockWatch::Feeds {..}) => {
                let requests=match feeds {BlockWatch::Feed(req)=>std::slice::from_mut(req),BlockWatch::Feeds {requests}=>requests.as_mut_slice(),_=>unreachable!()};
                ensure!(!requests.is_empty() && requests.len()<=16,"Invalid feed batch");
                let mut more=false;
                for (watch,req) in requests.iter_mut().enumerate() {
                    if finite_done.contains(&watch) {continue;}
                    let page=backend.feed(req.clone()).await?;
                    if initial || page.reset || !page.records.is_empty() {
                        for record in page.records {send_credited(send,recv,&mut credit,window,Frame::metadata(Header::Record {watch,record}),None).await?;}
                        send_credited(send,recv,&mut credit,window,Frame::metadata(Header::Page {watch,reset:page.reset,cursor:page.cursor.clone(),floor:page.floor,before:page.before,more:page.more}),None).await?;
                    }
                    if req.before.is_some() {finite_done.insert(watch);}
                    req.cursor=Some(page.cursor);req.floor=page.floor;more|=page.more;
                }
                initial=false;
                if finite_done.len()==requests.len() {break;}
                more
            }
            BlockWatch::Block(req) => {
                let range = tokio::select! {
                    _ = send.stopped() => return Ok(()),
                    range = backend.read(req.clone()) => range?,
                };
                let Some(range)=range else {return send_credited(send,recv,&mut credit,window,Frame::metadata(Header::Absent),None).await;};
                if sent_revision != Some(range.header.revision) {
                    send.set_priority(if matches!(range.header.kind,BlockKind::File | BlockKind::Image) { -10 } else { priority.min(5) })?;
                    send_credited(send,recv,&mut credit,window,Frame::metadata(Header::Block { block:range.header.clone() }),None).await?;
                    sent_revision = Some(range.header.revision);
                }
                if !range.bytes.is_empty() {
                    send_credited(send,recv,&mut credit,window,Frame::data(range.header.version,range.offset,range.hash.clone(),&range.bytes)?,None).await?;
                }
                req.version = range.header.version; req.offset = range.offset + range.bytes.len() as u64;
                let more = req.offset < range.header.length;
                if !more && (range.header.sealed || !req.follow) { break; }
                more
            }
        };
        // Stream order places this marker after a whole round of feed pages or
        // a complete content chunk. The client persists those frames before
        // seeing Yield, then re-enters the existing fair class semaphore queue.
        // Do not yield between feeds: a slow first page must not starve the
        // later members of a batched interest on every renewal.
        if tokio::time::Instant::now() >= deadline {
            return send_credited(send,recv,&mut credit,window,Frame::metadata(Header::Yield),None).await;
        }
        if more { continue; }
        // Subscribe before reading. Notifications are only wakeups; loss or
        // coalescing never determines the next sequence or byte offset.
        tokio::select! {
            _ = send.stopped() => return Ok(()),
            _ = tokio::time::sleep_until(deadline) => {
                return send_credited(send,recv,&mut credit,window,Frame::metadata(Header::Yield),None).await;
            }
            result = changes.changed() => {
                if result.is_err() { break; }
                // Metadata does not get to monopolize a weak link with a full
                // header for every token. Body tails have their own cadence.
                let delay=if matches!(request,BlockWatch::Block(_)) {50} else {100};
                tokio::time::sleep(Duration::from_millis(delay)).await;
                let _=changes.borrow_and_update();
            }
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
    }
    send_credited(send,recv,&mut credit,window,Frame::metadata(Header::End),None).await
}

async fn serve_upload(send: &mut SendStream, recv: &mut RecvStream, backend: Arc<dyn Backend>, grants: &Grants, node: NodeId, spec: UploadSpec) -> Result<()> {
    ensure!(authorized(grants,&node), "Block authorization expired");
    spec.validate()?;
    send.set_priority(-10)?;
    let status = backend.upload_begin(spec.clone()).await?;
    send.write_all(&encode(&Frame::metadata(Header::Uploaded { status:status.clone() }))?).await?;
    if status.sealed { return Ok(()); }
    loop {
        let (frame,n) = tokio::time::timeout(IO_TIMEOUT,receive(recv)).await.context("Upload stalled")??;
        ensure!(authorized(grants,&node), "Block authorization expired");
        match &frame.header {
            Header::Data {version:1,offset,..} => {
                let bytes = frame.decoded()?;
                tokio::select! {
                    _ = send.stopped() => return Ok(()),
                    result = backend.upload_write(spec.clone(),*offset,bytes) => result?,
                }
                // A returned byte credit certifies that the verified range is
                // durable, not merely queued for a database worker.
                tokio::time::timeout(IO_TIMEOUT,send.write_all(&encode(&Frame::metadata(Header::Credit {bytes:n}))?)).await??;
            }
            Header::End => {
                let status = tokio::select! {
                    _ = send.stopped() => return Ok(()),
                    result = backend.upload_finish(spec) => result?,
                };
                send.write_all(&encode(&Frame::metadata(Header::Uploaded {status}))?).await?;
                return Ok(());
            }
            _ => bail!("Unexpected upload frame"),
        }
    }
}

fn upload_status(frame: Frame) -> Result<UploadStatus> {
    match frame.header {
        Header::Uploaded {status} => Ok(status),
        Header::Error {message} => bail!("{message}"),
        _ => bail!("Expected durable upload checkpoint"),
    }
}

/// One stream on the shared connection, with a pipelined encoded-byte window.
/// Dropping it cancels only this stream; a retry discovers the durable prefix.
pub struct Uploader {
    send: SendStream, recv: RecvStream, pub status: UploadStatus, spec: UploadSpec, credit:u32,
    stats:Arc<Counters>,complete:bool,
    _permit:tokio::sync::OwnedSemaphorePermit, _bulk:tokio::sync::OwnedSemaphorePermit,
}
impl Uploader {
    /// Copy from the durable remote prefix. The caller may validate its local
    /// source once more before explicitly publishing with finish().
    pub async fn copy_from<R: tokio::io::AsyncRead + tokio::io::AsyncSeek + Unpin>(&mut self, source:&mut R) -> Result<()> {
        use tokio::io::{AsyncReadExt,AsyncSeekExt};
        source.seek(std::io::SeekFrom::Start(self.status.offset)).await?;
        let mut buffer=vec![0;BLOCK_CHUNK_BYTES];
        while self.status.offset<self.spec.length {
            let remaining=(self.spec.length-self.status.offset).min(buffer.len() as u64) as usize;
            let n=source.read(&mut buffer[..remaining]).await?;
            ensure!(n>0,"Upload source was truncated");self.write(&buffer[..n]).await?;
        }
        Ok(())
    }

    async fn write(&mut self, bytes:&[u8]) -> Result<()> {
        ensure!(!self.status.sealed && !bytes.is_empty() && bytes.len() <= BLOCK_CHUNK_BYTES && self.status.offset.saturating_add(bytes.len() as u64) <= self.spec.length, "Invalid upload write");
        let frame = Frame::data(1,self.status.offset,blake3::hash(bytes).to_hex().to_string(),bytes)?;
        let encoded=encode(&frame)?.len() as u64;
        send_credited(&mut self.send,&mut self.recv,&mut self.credit,BLOCK_WINDOW_BYTES,frame,Some(&self.stats)).await?;
        self.stats.tx.fetch_add(encoded,Ordering::Relaxed);self.stats.content_tx.fetch_add(bytes.len() as u64,Ordering::Relaxed);
        self.status.offset += bytes.len() as u64;
        Ok(())
    }
    pub async fn finish(&mut self) -> Result<UploadStatus> {
        if self.status.sealed {self.complete=true;return Ok(self.status.clone());}
        ensure!(self.status.offset == self.spec.length,"Upload is incomplete");
        let end=encode(&Frame::metadata(Header::End))?;self.send.write_all(&end).await?;self.stats.tx.fetch_add(end.len() as u64,Ordering::Relaxed);
        loop {
            let (frame,bytes) = tokio::time::timeout(IO_TIMEOUT,receive(&mut self.recv)).await??;self.stats.rx.fetch_add(bytes as u64,Ordering::Relaxed);
            if matches!(frame.header,Header::Credit {..}) {continue;}
            self.status = upload_status(frame)?;
            ensure!(self.status.sealed && self.status.offset == self.spec.length,"Upload was not committed");
            self.complete=true;return Ok(self.status.clone());
        }
    }
}
impl Drop for Uploader {
    fn drop(&mut self) {self.stats.active.fetch_sub(1,Ordering::Relaxed);if !self.complete {self.stats.cancelled.fetch_add(1,Ordering::Relaxed);}let _ = self.send.reset(0u32.into()); let _ = self.recv.stop(0u32.into());}
}

/// A bound endpoint and its shared admission/counter budgets. Data operations
/// require an authorized Peer, never a client plus a separate source string.
#[derive(Clone)]
pub struct Client { transport:Arc<Transport>, peer:Arc<Mutex<Option<Peer>>> }
struct Transport {
    stats:Arc<Counters>, endpoint:Endpoint,
    streams:Arc<Semaphore>, bulk:Arc<Semaphore>, metadata:Arc<Semaphore>, foreground:Arc<Semaphore>, descriptors:Arc<Semaphore>,
}
struct Source {
    lineage:String, address:Mutex<NodeAddr>, connection:tokio::sync::Mutex<Option<Connection>>,
    retired:watch::Sender<bool>,
}
/// One immutable source binding. Clones share a connection; grant renewal does
/// not replace it. A retired handle cannot reconnect to either the old or new peer.
#[derive(Clone)]
pub struct Peer { transport:Arc<Transport>, source:Arc<Source> }
impl PartialEq for Peer { fn eq(&self,other:&Self)->bool {Arc::ptr_eq(&self.source,&other.source)} }
impl Eq for Peer {}
impl std::fmt::Debug for Peer {fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {f.debug_struct("Peer").field("lineage",&self.lineage()).finish_non_exhaustive()}}
impl Client {
    pub async fn bind()->Result<Self> {
        // Initial discovery may retry after five seconds. Established peers
        // still negotiate the server's shorter idle timeout.
        let endpoint=Endpoint::builder().bind_addr_v6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED,0,0,0))
            .relay_mode(RelayMode::Disabled).transport_config(config(IO_TIMEOUT)).bind().await.context(ConnectionIssue)?;
        let transport=Arc::new(Transport {stats:Arc::new(Counters::default()),endpoint,
            streams:Arc::new(Semaphore::new(MAX_STREAMS-2)),bulk:Arc::new(Semaphore::new(6)),metadata:Arc::new(Semaphore::new(2)),foreground:Arc::new(Semaphore::new(4)),descriptors:Arc::new(Semaphore::new(2))});
        Ok(Self {transport,peer:Default::default()})
    }
    pub fn node_id(&self)->String {self.transport.endpoint.node_id().to_string()}
    pub async fn configure(&self,offer:&BulkOffer,host:&str)->Result<Peer> {
        let node:NodeId=offer.node_id.parse().context("Invalid block server identity")?;
        let host=host.trim_start_matches('[').trim_end_matches(']');
        let addresses=tokio::time::timeout(IO_TIMEOUT,tokio::net::lookup_host((host,offer.port))).await?.context(ConnectionIssue)?.filter_map(|mut address| {
            if address.is_ipv6() {address.set_port(offer.port_v6?);}Some(address)
        }).collect::<Vec<_>>();
        ensure!(!addresses.is_empty(),"Block server has no advertised address in the resolved IP family");
        let address=NodeAddr::from_parts(node,None,addresses);
        let mut current=self.peer.lock().unwrap();
        if let Some(peer)=current.as_ref() {
            let mut route=peer.source.address.lock().unwrap();
            if peer.lineage()==offer.lineage && route.node_id==node {*route=address;return Ok(peer.clone());}
        }
        if let Some(old)=current.take() {old.retire();}
        let peer=Peer {transport:self.transport.clone(),source:Arc::new(Source {
            lineage:offer.lineage.clone(),address:Mutex::new(address),connection:tokio::sync::Mutex::new(None),retired:watch::channel(false).0,
        })};
        *current=Some(peer.clone());Ok(peer)
    }
    pub fn stats(&self)->Stats {
        let c=&self.transport.stats;
        let mut stats=Stats {connection_attempts:c.attempts.load(Ordering::Relaxed),connections:c.connections.load(Ordering::Relaxed),streams:c.streams.load(Ordering::Relaxed),active_streams:c.active.load(Ordering::Relaxed),frame_tx_bytes:c.tx.load(Ordering::Relaxed),frame_rx_bytes:c.rx.load(Ordering::Relaxed),content_tx_bytes:c.content_tx.load(Ordering::Relaxed),content_rx_bytes:c.content_rx.load(Ordering::Relaxed),resumed_bytes:c.resumed.load(Ordering::Relaxed),cancelled_streams:c.cancelled.load(Ordering::Relaxed),integrity_failures:c.integrity.load(Ordering::Relaxed),metadata_slots:2-self.transport.metadata.available_permits(),foreground_slots:4-self.transport.foreground.available_permits(),bulk_slots:6-self.transport.bulk.available_permits(),descriptor_slots:2-self.transport.descriptors.available_permits(),..Default::default()};
        if let Ok(peer)=self.peer.try_lock() && let Some(peer)=peer.as_ref()
            && let Ok(connection)=peer.source.connection.try_lock() && let Some(connection)=connection.as_ref() {
            let q=connection.stats();stats.quic_tx_bytes=q.udp_tx.bytes;stats.quic_rx_bytes=q.udp_rx.bytes;stats.quic_lost_packets=q.path.lost_packets;stats.quic_rtt_ms=q.path.rtt.as_millis() as u64;
        }stats
    }
    pub async fn shutdown(&self) {
        if let Some(peer)=self.peer.lock().unwrap().take() {peer.retire();}
        let _ = tokio::time::timeout(Duration::from_millis(50), self.transport.endpoint.close()).await;
    }
}
impl Peer {
    pub fn lineage(&self)->&str {&self.source.lineage}
    fn current(&self)->Result<()> {
        if *self.source.retired.borrow() {return Err(anyhow::anyhow!("Content source was replaced").context(ConnectionIssue));}Ok(())
    }
    async fn during<T>(&self,operation:impl std::future::Future<Output=Result<T>>)->Result<T> {
        let mut retired=self.source.retired.subscribe();self.current()?;
        tokio::select! {
            _=retired.changed()=>Err(anyhow::anyhow!("Content source was replaced").context(ConnectionIssue)),
            result=operation=>result,
        }
    }
    fn retire(&self) {
        self.source.retired.send_replace(true);
        if let Ok(mut slot)=self.source.connection.try_lock() && let Some(connection)=slot.take() {connection.close(0u32.into(),b"Block peer changed");}
    }
    async fn connection(&self)->Result<Connection> {
        self.current()?;
        let mut slot=self.source.connection.lock().await;
        self.current()?;
        if let Some(connection)=slot.as_ref().filter(|c|c.close_reason().is_none()) {return Ok(connection.clone());}
        let address=self.source.address.lock().unwrap().clone();
        self.transport.stats.attempts.fetch_add(1,Ordering::Relaxed);
        let connection=tokio::time::timeout(IO_TIMEOUT,self.transport.endpoint.connect(address,ALPN)).await?.context(ConnectionIssue)?;
        self.transport.stats.connections.fetch_add(1,Ordering::Relaxed);
        *slot=Some(connection.clone());drop(slot);
        // Either retire() sees the installed connection or this check sees its
        // retirement. No connecting handle can escape that ownership handoff.
        if let Err(error)=self.current() {connection.close(0u32.into(),b"Block peer changed");return Err(error);}
        Ok(connection)
    }
    pub async fn uploader(&self, spec: UploadSpec) -> Result<Uploader> {
        self.during(async {
            spec.validate()?;
            let bulk = self.transport.bulk.clone().acquire_owned().await?;
            let permit = self.transport.streams.clone().acquire_owned().await?;
            let connection = self.connection().await?;
            let (mut send,mut recv) = connection.open_bi().await?;
            send.set_priority(-10)?;
            let bytes=encode(&Frame::metadata(Header::Upload {spec:spec.clone()}))?;send.write_all(&bytes).await?;self.transport.stats.tx.fetch_add(bytes.len() as u64,Ordering::Relaxed);
            let (frame,bytes) = tokio::time::timeout(IO_TIMEOUT,receive(&mut recv)).await??;
            self.transport.stats.rx.fetch_add(bytes as u64,Ordering::Relaxed);
            let status = upload_status(frame)?;
            ensure!(status.offset <= spec.length && (!status.sealed || status.offset == spec.length), "Invalid upload checkpoint");
            self.transport.stats.opened();self.transport.stats.resumed.fetch_add(status.offset,Ordering::Relaxed);
            Ok(Uploader { stats:self.transport.stats.clone(),complete:status.sealed,send,recv,status,spec,credit:BLOCK_WINDOW_BYTES,_permit:permit,_bulk:bulk })
        }).await
    }
}

struct Watcher { stats:Arc<Counters>,complete:bool,window:u32,send: SendStream, recv: RecvStream, _permit:tokio::sync::OwnedSemaphorePermit, _class:tokio::sync::OwnedSemaphorePermit }
impl Watcher {
    pub async fn next(&mut self) -> Result<(Frame,u32)> {
        let (frame,bytes)=receive(&mut self.recv).await?;self.stats.rx.fetch_add(bytes as u64,Ordering::Relaxed);
        if matches!(frame.header,Header::End | Header::Yield | Header::Absent) {self.complete=true;}Ok((frame,bytes))
    }
    /// Return credit only after consuming/persisting the preceding bounded frame.
    pub async fn consumed(&mut self, bytes: u32) -> Result<()> {
        ensure!(bytes > 0 && bytes <= self.window,"Invalid consumed byte count");
        let credit=encode(&Frame::metadata(Header::Credit {bytes}))?;self.send.write_all(&credit).await?;self.stats.tx.fetch_add(credit.len() as u64,Ordering::Relaxed);
        Ok(())
    }
}
impl Drop for Watcher {
    fn drop(&mut self) {self.stats.active.fetch_sub(1,Ordering::Relaxed);if !self.complete {self.stats.cancelled.fetch_add(1,Ordering::Relaxed);}let _ = self.send.reset(0u32.into()); let _ = self.recv.stop(0u32.into()); }
}

#[cfg(test)]
#[path = "../tests/unit/native.rs"]
mod tests;


async fn serve_files(send: &mut SendStream, recv: &mut RecvStream, backend: Arc<dyn Backend>, grants: &Grants, node: NodeId, request: FileRequest, mut credit: u32) -> Result<()> {
    ensure!(credit == BLOCK_WINDOW_BYTES, "Invalid filesystem byte credit");
    ensure!(authorized(grants, &node), "Block authorization expired");
    ensure!(!request.session_id.is_empty() && request.session_id.len() <= 128, "Invalid chat identity");
    send.set_priority(if matches!(request.operation, FileOperation::Index {..}) { 1 } else { 3 })?;
    let reply = tokio::select! {
        _ = send.stopped() => return Ok(()),
        reply = backend.files(request) => reply?,
    };
    let bytes = serde_json::to_vec(&reply)?;
    ensure!(bytes.len() <= MAX_FILE_REPLY_BYTES, "Filesystem response exceeds limit");
    send_credited(send, recv, &mut credit, BLOCK_WINDOW_BYTES, Frame::metadata(Header::Browsed { length: bytes.len() as u64, hash: blake3::hash(&bytes).to_hex().to_string() }), None).await?;
    for (i, chunk) in bytes.chunks(BLOCK_CHUNK_BYTES).enumerate() {
        ensure!(authorized(grants, &node), "Block authorization expired");
        let frame = Frame::data(1,(i*BLOCK_CHUNK_BYTES) as u64,blake3::hash(chunk).to_hex().to_string(),chunk)?;
        send_credited(send, recv, &mut credit, BLOCK_WINDOW_BYTES, frame, None).await?;
    }
    send_credited(send, recv, &mut credit, BLOCK_WINDOW_BYTES, Frame::metadata(Header::End), None).await
}
impl Peer {
    /// Dropping this future resets only its own stream. It shares the foreground
    /// admission budget and authenticated endpoint, never opens another client.
    pub async fn files(&self, request: FileRequest) -> Result<FileReply> {
        self.during(async {
            let background = matches!(request.operation, FileOperation::Index {..});
            let class = if background { &self.transport.bulk } else { &self.transport.foreground }.clone().acquire_owned().await?;
            let permit = self.transport.streams.clone().acquire_owned().await?;
            let connection = self.connection().await?;
            let (mut send, recv) = connection.open_bi().await?;
            send.set_priority(if background { 1 } else { 3 })?;
            let bytes = encode(&Frame::metadata(Header::Browse { request, credit: BLOCK_WINDOW_BYTES }))?;
            send.write_all(&bytes).await?;
            self.transport.stats.tx.fetch_add(bytes.len() as u64, Ordering::Relaxed);
            self.transport.stats.opened();
            let mut stream = Watcher { stats: self.transport.stats.clone(), complete: false, window:BLOCK_WINDOW_BYTES, send, recv, _permit: permit, _class: class };
            let mut expected = None; let mut body = Vec::new();
            loop {
                let (frame, wire_bytes) = tokio::time::timeout(IO_TIMEOUT, stream.next()).await??;
                match &frame.header {
                    Header::Browsed { length, hash } => {
                        ensure!(expected.is_none() && *length <= MAX_FILE_REPLY_BYTES as u64 && hash.len() == 64, "Invalid filesystem response header");
                        expected = Some((*length, hash.clone()));
                    }
                    Header::Data { version, offset, .. } => {
                        let (length, _) = expected.as_ref().context("Filesystem data without header")?;
                        let bytes = read::decode(&frame,&self.transport.stats)?;
                        ensure!(*version == 1 && *offset == body.len() as u64 && body.len() as u64+bytes.len() as u64 <= *length, "Invalid filesystem range");
                        body.extend(bytes);
                    }
                    Header::End => {
                        let (length, hash) = expected.context("Filesystem response without header")?;
                        ensure!(length == body.len() as u64 && blake3::hash(&body).to_hex().as_str() == hash, "Filesystem response integrity failure");
                        return Ok(serde_json::from_slice(&body)?);
                    }
                    Header::Error { message } => bail!("{message}"),
                    _ => bail!("Unexpected filesystem response"),
                }
                let _ = stream.consumed(wire_bytes).await;
            }
        }).await
    }
}
