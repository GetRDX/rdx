//! The "stdio-tmux" version 2 wire protocol: one JSON object per line in both directions.
//!
//! Requests are parsed by hand from a `serde_json::Value` so that every refusal carries the
//! same error code, and the same request id, as the Node helper's `parseTmuxV2Request`.
//! Frames are typed and serialize to exactly the keys the Swift decoder
//! (`TmuxHelperProtocol.swift`) accepts, omitting every absent optional field.

mod bytes;
mod features;
mod fields;
mod frames;
mod ids;
pub mod limits;
mod requests;
mod result;
mod text;

use std::fmt;

pub use bytes::Base64Bytes;
pub use features::Feature;
pub use frames::{
    encode_frame, error_frame, AgentKind, AgentState, BindingDescriptor, ErrorFrame, Frame,
    OrphanedBindingDescriptor, PaneDescriptor, PaneOutputFrame, PaneResetBeginFrame,
    PaneResetChunkFrame, PaneResetEndFrame, PaneResetFrame, PaneSubscriptionEndedFrame,
    PendingInteraction, ReadyFrame, ServerEndedFrame, SnapshotFrame, SubscriptionEndReason,
    TabDescriptor, WorkspaceDescriptor,
};
pub(crate) use ids::is_canonical_decimal;
pub use ids::{is_pane_id, is_tab_id, is_workspace_id};
pub use requests::{parse_request, Direction, Layout, Request, Split};
pub use result::{Action, ResultFrame, ResultPayload};
pub(crate) use text::{clean_bounded_text, has_control};

/// The protocol name every request and frame carries.
pub const PROTOCOL_NAME: &str = "stdio-tmux";
/// The protocol version every request and frame carries.
pub const PROTOCOL_VERSION: u8 = 2;

/// Why a request was refused or a frame could not be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    /// The request line is not JSON.
    InvalidJson,
    /// The request is JSON but breaks a rule of its type.
    InvalidRequest,
    /// The request names another protocol or version.
    UnsupportedProtocol,
    /// The request's type is not one this helper serves.
    UnsupportedRequest,
    /// The encoded frame is larger than the frame limit.
    FrameTooLarge,
    /// The frame could not be encoded as JSON.
    FrameEncodingFailed,
}

impl ErrorCode {
    /// The code as it is written in an error frame.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidJson => "invalid_json",
            Self::InvalidRequest => "invalid_request",
            Self::UnsupportedProtocol => "unsupported_protocol",
            Self::UnsupportedRequest => "unsupported_request",
            Self::FrameTooLarge => "frame_too_large",
            Self::FrameEncodingFailed => "frame_encoding_failed",
        }
    }
}

/// A refused request or an unwritable frame, with the request id when one was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolError {
    pub code: ErrorCode,
    pub message: String,
    pub request_id: Option<String>,
}

impl ProtocolError {
    pub(crate) fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            request_id: None,
        }
    }

    pub(crate) fn for_request(
        code: ErrorCode,
        message: impl Into<String>,
        request_id: Option<&str>,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            request_id: request_id.map(str::to_owned),
        }
    }
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for ProtocolError {}
