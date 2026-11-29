use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ToolState { Writing, Running, Completed, Failed, Interrupted }

impl ToolState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Writing => "writing",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
        }
    }
    pub fn finished(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Interrupted)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatAttachment {
    #[serde(skip)]
    pub source_path: Option<PathBuf>,
    pub kind: AttachmentKind,
    pub file_name: String,
    pub caption: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    Image,
    File,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    pub id: String,
    pub order: u64,
    pub entry_id: String,
    pub phase: EventPhase,
    pub origin: Origin,
    pub role: EventRole,
    pub kind: EventKind,
    pub text: String,
    /// Set only when `text` is a preview truncated from a >64 KiB body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_bytes: Option<u64>,
    pub timestamp: Option<String>,
    pub timestamp_ms: Option<u64>,
    pub tool_call_id: Option<String>,
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_state: Option<ToolState>,
    pub stop_reason: Option<String>,
    pub error_message: Option<String>,
    pub is_error: bool,
    pub attachment: Option<ChatAttachment>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EventPhase {
    Saved,
    Live,
    Interrupted,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EventRole {
    User,
    Assistant,
    Tool,
    System,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Origin {
    pub request_id: Option<String>,
    pub request_revision: Option<u64>,
    pub stream_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Text,
    Thinking,
    Tool,
    Image,
    Hidden,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueRef {
    pub request_id: String,
    pub revision: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedRequest {
    pub request_id: String,
    pub revision: u64,
    pub text: String,
    pub timestamp_ms: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueControl {
    pub command_id: String,
    pub run_id: Option<String>,
    pub action: String,
    pub requests: Vec<QueueRef>,
    pub status: String,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueState {
    pub available: bool,
    pub requests: Vec<QueuedRequest>,
    pub run_id: Option<String>,
    pub paused: bool,
    pub control: Option<QueueControl>,
}

impl QueueState {
    pub fn native() -> Self {
        Self { available: true, ..Default::default() }
    }
}

impl Event {
    pub fn source_key(&self) -> String {
        if let Some(id) = &self.origin.stream_id {
            format!("stream:{id}")
        } else if let Some(id) = &self.origin.request_id
            && self.role == EventRole::User
        {
            format!("request:{id}")
        } else {
            format!("entry:{}", self.entry_id)
        }
    }

    pub fn truncated_for_wire(mut self) -> Self {
        let len = self.text.len();
        if len > crate::sync::MAX_INLINE_BODY_BYTES {
            let mut cut = crate::sync::INLINE_PREVIEW_BYTES.min(len);
            while !self.text.is_char_boundary(cut) {
                cut -= 1;
            }
            self.text.truncate(cut);
            self.body_bytes = Some(len as u64);
        } else {
            self.body_bytes = None;
        }
        self
    }
}
