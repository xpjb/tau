//! Resource-addressed 1-RTT sync, blob range reads, and upload contracts.
use serde::{Deserialize, Serialize};
use crate::{ClientRequest, CrashReport, Event, QueueState, ServerMessage, UploadedFile};

pub const MAX_INLINE_BODY_BYTES: usize = 64 * 1024;
pub const INLINE_PREVIEW_BYTES: usize = 16 * 1024;
pub const DEFAULT_TAIL_LIMIT: usize = 128;
pub const MAX_HISTORY_PAGE: usize = 64;
pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
pub const CHUNK_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum StreamKind {
    Control = 1,
    Sync = 2,
    Blob = 3,
    Upload = 4,
    Files = 5,
}

impl StreamKind {
    pub fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Control),
            2 => Some(Self::Sync),
            3 => Some(Self::Blob),
            4 => Some(Self::Upload),
            5 => Some(Self::Files),
            _ => None,
        }
    }
}

/// Frames sent client -> daemon on Stream 0 (`Control`).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
pub enum ControlClient {
    Request(ClientRequest),
    Ping { seq: u64 },
    CrashReport(Box<CrashReport>),
}

/// Frames sent daemon -> client on Stream 0 (`Control`).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
pub enum ControlServer {
    Message(Box<ServerMessage>),
    Pong { seq: u64 },
    CrashAck { ok: bool, error: Option<String> },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ChatCursor {
    pub session_id: String,
    pub since_seq: u64,
    pub limit: usize,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum SyncRequest {
    Chat { session_id: String, since_seq: u64, limit: usize },
    History { session_id: String, before_order: u64, limit: usize },
    Batch { chats: Vec<ChatCursor> },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatSync {
    pub session_id: String,
    pub lineage: String,
    pub head_seq: u64,
    /// True when `events` is a full tail window; false when it is a `since_seq` delta.
    pub full: bool,
    pub events: Vec<Event>,
    pub queue: QueueState,
    pub before_order: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum SyncReply {
    Chat(ChatSync),
    History { session_id: String, events: Vec<Event>, before_order: Option<u64> },
    Batch { chats: Vec<ChatSync> },
    Error { message: String },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum BlobTarget {
    Attachment { session_id: String, entry_id: String },
    EventBody { session_id: String, event_id: String },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BlobRequest {
    pub target: BlobTarget,
    pub offset: u64,
    pub limit: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum BlobHeader {
    Ok {
        total_bytes: u64,
        sha256: Option<String>,
        mime_type: Option<String>,
    },
    Error { message: String },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UploadSpec {
    pub id: String,
    pub session_id: String,
    pub file_name: String,
    pub length: u64,
    pub hash: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadStatus {
    pub offset: u64,
    pub sealed: bool,
    pub file: Option<UploadedFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}
