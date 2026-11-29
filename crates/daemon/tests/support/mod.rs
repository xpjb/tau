//! Real QUIC test client: Stream 0 control + independent 1-RTT sync and blob streams.
use std::{net::SocketAddr, time::Duration};
use serde_json::{Value, json};
use tau_net::{
    ClientRequest, PROTOCOL_VERSION,
    quic::{Client as QuicClient, Connection, Stream},
    sync::{
        BlobHeader, BlobRequest, BlobTarget, ControlClient, ControlServer, DEFAULT_TAIL_LIMIT,
        StreamKind, SyncReply, SyncRequest,
    },
};

#[allow(dead_code)]
pub struct Client {
    pub client: QuicClient,
    pub conn: Connection,
    pub ctrl: Stream,
    pub seen: Vec<Value>,
}

#[allow(dead_code)]
impl Client {
    pub async fn connect(addr: &str) -> Self {
        let addr: SocketAddr = addr.parse().expect("QUIC SocketAddr");
        let client = QuicClient::bind().unwrap();
        let conn = client.connect(addr).await.unwrap();
        let ctrl = conn.open(StreamKind::Control).await.unwrap();
        let mut this = Self { client, conn, ctrl, seen: vec![] };
        let hello = this.until(|m| m["type"] == "hello").await;
        assert_eq!(hello["protocolVersion"], PROTOCOL_VERSION);
        this.request(json!({"id":"initial-head","type":"list_sessions"})).await;
        this
    }

    pub async fn send_raw(&mut self, value: Value) {
        let req: ClientRequest = serde_json::from_value(value).unwrap();
        self.ctrl.send_json(&ControlClient::Request(req)).await.unwrap();
    }

    pub async fn until(&mut self, predicate: impl Fn(&Value) -> bool) -> Value {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match self.ctrl.recv_json::<ControlServer>().await.unwrap().expect("QUIC control stream closed") {
                    ControlServer::Message(msg) => {
                        let mut value = serde_json::to_value(&*msg).unwrap();
                        if value["type"] == "resync_required" && value["sessionId"].is_null() {
                            self.send_raw(json!({"id":"head-sync","type":"list_sessions"})).await;
                        }
                        if value["type"] == "session_page" {
                            assert!(value["next"].is_null(), "Use the paged frontend for large-catalogue scenarios");
                            value["type"] = json!("sessions");
                        }
                        if value["type"] == "project_page" {
                            assert!(value["next"].is_null());
                            value["type"] = json!("projects");
                        }
                        self.seen.push(value.clone());
                        if predicate(&value) { return value; }
                    }
                    ControlServer::Pong { .. } | ControlServer::CrashAck { .. } => {}
                }
            }
        }).await.expect("Expected daemon control event")
    }

    pub async fn request(&mut self, value: Value) -> Value {
        let id = value["id"].clone();
        self.send_raw(value).await;
        self.until(|m| m["type"] == "response" && m["requestId"] == id).await
    }

    pub async fn attachment_bytes(&self, session_id: &str, entry_id: &str) -> Vec<u8> {
        let mut stream = self.conn.open(StreamKind::Blob).await.unwrap();
        stream.send_json(&BlobRequest {
            target: BlobTarget::Attachment { session_id: session_id.into(), entry_id: entry_id.into() },
            offset: 0,
            limit: 0,
        }).await.unwrap();
        stream.finish().unwrap();
        let Some(BlobHeader::Ok { total_bytes, .. }) = stream.recv_json().await.unwrap() else {
            panic!("Expected BlobHeader::Ok");
        };
        let mut out = Vec::with_capacity(total_bytes as usize);
        let mut buf = [0u8; 16384];
        loop {
            let n = stream.read(&mut buf).await.unwrap();
            if n == 0 { break; }
            out.extend_from_slice(&buf[..n]);
        }
        assert_eq!(out.len() as u64, total_bytes);
        out
    }

    pub async fn page(&self, id: &str, before: Option<u64>) -> Value {
        let mut stream = self.conn.open(StreamKind::Sync).await.unwrap();
        let req = match before {
            None => SyncRequest::Chat { session_id: id.into(), since_seq: 0, limit: DEFAULT_TAIL_LIMIT },
            Some(before_order) => SyncRequest::History { session_id: id.into(), before_order, limit: tau_net::sync::MAX_HISTORY_PAGE },
        };
        stream.send_json(&req).await.unwrap();
        stream.finish().unwrap();
        match stream.recv_json::<SyncReply>().await.unwrap().unwrap() {
            SyncReply::Chat(chat) => json!({
                "generation": format!("{}:{id}", chat.lineage),
                "sequence": chat.head_seq,
                "events": chat.events,
                "queue": chat.queue,
                "before": chat.before_order,
                "delivered": []
            }),
            SyncReply::History { events, before_order, .. } => json!({
                "events": events,
                "before": before_order,
            }),
            other => panic!("Unexpected sync reply: {other:?}"),
        }
    }

    pub async fn open(&mut self, id: &str) -> Value {
        assert_eq!(self.request(json!({"id":format!("open-{}", uuid::Uuid::new_v4()),"type":"get_session","sessionId":id})).await["ok"], true);
        self.page(id, None).await
    }

    pub async fn close(self) {
        self.conn.close("test-close");
        self.client.shutdown().await;
    }
}
