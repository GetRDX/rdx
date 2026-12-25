use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

use super::bytes::Base64Bytes;
use super::features::Feature;
use super::limits::{MAX_ERROR_CODE_BYTES, MAX_ERROR_MESSAGE_BYTES, MAX_FRAME_BYTES};
use super::result::ResultFrame;
use super::text::clean_bounded_text;
use super::{ErrorCode, ProtocolError, PROTOCOL_NAME, PROTOCOL_VERSION};

/// The code an error frame carries when its own code is empty.
const FALLBACK_ERROR_CODE: &str = "tmux_helper_error";
/// The message an error frame carries when its own message is empty.
const FALLBACK_ERROR_MESSAGE: &str = "tmux helper error";

/// One server frame. `protocol` and `version` are written by `Serialize` and checked by
/// `Deserialize`; the variant is the frame's `type`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self", tag = "type", rename_all = "snake_case")]
pub enum Frame {
    Ready(ReadyFrame),
    Snapshot(SnapshotFrame),
    PaneReset(PaneResetFrame),
    PaneResetBegin(PaneResetBeginFrame),
    PaneResetChunk(PaneResetChunkFrame),
    PaneResetEnd(PaneResetEndFrame),
    PaneOutput(PaneOutputFrame),
    PaneSubscriptionEnded(PaneSubscriptionEndedFrame),
    Result(ResultFrame),
    Error(ErrorFrame),
    ServerEnded(ServerEndedFrame),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadyFrame {
    pub helper_version: String,
    pub tmux_version: String,
    pub features: Vec<Feature>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotFrame {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub server_epoch: String,
    pub revision: u64,
    pub workspaces: Vec<WorkspaceDescriptor>,
    /// Absent when every live binding is attributed to a pane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orphaned_bindings: Option<Vec<OrphanedBindingDescriptor>>,
}

/// A tmux session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceDescriptor {
    pub id: String,
    pub title: String,
    pub attached: bool,
    pub attached_client_count: u32,
    pub tabs: Vec<TabDescriptor>,
}

/// A tmux window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TabDescriptor {
    pub id: String,
    pub index: u32,
    pub title: String,
    pub active: bool,
    pub layout: String,
    pub zoomed: bool,
    pub synchronize_panes: bool,
    pub linked_workspace_ids: Vec<String>,
    pub panes: Vec<PaneDescriptor>,
}

/// A tmux pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaneDescriptor {
    pub id: String,
    pub index: u32,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub native_title: String,
    pub active: bool,
    pub columns: u32,
    pub rows: u32,
    pub x: u32,
    pub y: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tty: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_command: Option<String>,
    pub dead: bool,
    pub bindings: Vec<BindingDescriptor>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    Codex,
    Claude,
    Pi,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    Unknown,
    Working,
    Idle,
    NeedsInput,
    Ended,
}

/// An agent binding attributed to a pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindingDescriptor {
    pub binding_id: String,
    pub agent_kind: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub hook_confirmed: bool,
    pub state: AgentState,
    pub updated_at: String,
    pub pending_interactions: Vec<PendingInteraction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingInteraction {
    pub id: String,
    pub option_count: u32,
}

/// A live binding that no pane of the current default server can be credited with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrphanedBindingDescriptor {
    pub binding_id: String,
    pub agent_kind: AgentKind,
    pub cwd: String,
    pub hook_confirmed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaneResetFrame {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub server_epoch: String,
    pub revision: u64,
    pub topology_revision: u64,
    pub subscription_id: String,
    pub pane_id: String,
    pub output_seq: u64,
    pub columns: u32,
    pub rows: u32,
    pub data: Base64Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaneResetBeginFrame {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub server_epoch: String,
    pub revision: u64,
    pub topology_revision: u64,
    pub reset_id: String,
    pub subscription_id: String,
    pub pane_id: String,
    pub output_seq: u64,
    pub columns: u32,
    pub rows: u32,
    pub total_bytes: u64,
    pub chunk_count: u32,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaneResetChunkFrame {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub server_epoch: String,
    pub revision: u64,
    pub topology_revision: u64,
    pub reset_id: String,
    pub subscription_id: String,
    pub pane_id: String,
    pub output_seq: u64,
    pub chunk_index: u32,
    pub byte_offset: u64,
    pub data: Base64Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaneResetEndFrame {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub server_epoch: String,
    pub revision: u64,
    pub topology_revision: u64,
    pub reset_id: String,
    pub subscription_id: String,
    pub pane_id: String,
    pub output_seq: u64,
    pub total_bytes: u64,
    pub chunk_count: u32,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaneOutputFrame {
    pub server_epoch: String,
    pub revision: u64,
    pub topology_revision: u64,
    pub subscription_id: String,
    pub pane_id: String,
    pub output_seq: u64,
    pub data: Base64Bytes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionEndReason {
    Deselected,
    Superseded,
    PaneClosed,
    PaneMoved,
    PaneResized,
    ControlEnded,
    ServerChanged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaneSubscriptionEndedFrame {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub server_epoch: String,
    pub revision: u64,
    pub subscription_id: String,
    pub pane_id: String,
    pub reason: SubscriptionEndReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorFrame {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_epoch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    pub code: String,
    pub message: String,
    pub fatal: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerEndedFrame {
    pub server_epoch: String,
    pub revision: u64,
    pub reason: String,
}

/// The envelope every frame starts with, in the Node helper's key order.
#[derive(Serialize)]
struct Envelope<'a, T> {
    protocol: &'static str,
    version: u8,
    #[serde(flatten)]
    frame: &'a T,
}

/// A frame as read: its envelope, then the typed frame.
#[derive(Deserialize)]
struct EnvelopeIn {
    protocol: String,
    version: Value,
    #[serde(flatten)]
    frame: Map<String, Value>,
}

impl Serialize for Frame {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Envelope {
            protocol: PROTOCOL_NAME,
            version: PROTOCOL_VERSION,
            frame: &TaggedFrame(self),
        }
        .serialize(serializer)
    }
}

/// The derived, internally tagged form (`type` first), without the envelope.
struct TaggedFrame<'a>(&'a Frame);

impl Serialize for TaggedFrame<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Frame::serialize(self.0, serializer)
    }
}

impl<'de> Deserialize<'de> for Frame {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let envelope = EnvelopeIn::deserialize(deserializer)?;
        if envelope.protocol != PROTOCOL_NAME || envelope.version != PROTOCOL_VERSION {
            return Err(de::Error::custom("frame names another protocol or version"));
        }
        Frame::deserialize(Value::Object(envelope.frame)).map_err(de::Error::custom)
    }
}

/// Encodes one frame as a JSON object and a newline, refusing a frame whose JSON is larger
/// than `MAX_FRAME_BYTES`.
pub fn encode_frame(frame: &Frame) -> Result<Vec<u8>, ProtocolError> {
    let mut encoded = serde_json::to_vec(frame).map_err(|_| {
        ProtocolError::new(
            ErrorCode::FrameEncodingFailed,
            "Response frame could not be encoded",
        )
    })?;
    if encoded.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::new(
            ErrorCode::FrameTooLarge,
            "Response frame exceeds the size limit",
        ));
    }
    encoded.push(b'\n');
    Ok(encoded)
}

/// An error frame with its code and message bounded the way the Node helper's `errorFrame`
/// bounds them. `server` is the session's current epoch and revision, when there is a session.
pub fn error_frame(
    code: &str,
    message: &str,
    fatal: bool,
    request_id: Option<&str>,
    server: Option<(&str, u64)>,
) -> ErrorFrame {
    let code = clean_bounded_text(code, MAX_ERROR_CODE_BYTES);
    let message = clean_bounded_text(message, MAX_ERROR_MESSAGE_BYTES);
    ErrorFrame {
        request_id: request_id.map(str::to_owned),
        server_epoch: server.map(|(epoch, _)| epoch.to_owned()),
        revision: server.map(|(_, revision)| revision),
        code: non_empty_or(code, FALLBACK_ERROR_CODE),
        message: non_empty_or(message, FALLBACK_ERROR_MESSAGE),
        fatal,
    }
}

fn non_empty_or(text: String, fallback: &str) -> String {
    if text.is_empty() {
        fallback.to_owned()
    } else {
        text
    }
}
