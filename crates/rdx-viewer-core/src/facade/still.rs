//! A session's calls for stills: lossless PNG pictures that the host takes with its own
//! capture, at the target's own pixels, and sends over the session's signaling connection
//! (`docs/superpowers/specs/2026-11-03-native-screenshot-design.md`, "The viewer core").
//!
//! For Rust only: the bindings carry none of it, and a session asks the host for `stills` only
//! when its caller asked for it at start ([`ViewerSession::start_with_extras`]). The RDX app
//! and the phone never do. A still shows only what its session could show by itself, and
//! settling `stills` lets nobody in.

use super::session::ViewerSession;
use crate::shared::Ask;
use crate::still::StillCall;
use std::num::NonZeroU64;
use std::sync::Arc;

pub use rdx_session::still::{Still, StillReason, StillTarget};

/// Why a still came to nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StillError {
    /// The host took none, and says why.
    Host(StillReason),
    /// This session did not settle `stills`: it was not asked for at start, the host does not
    /// offer it, or the host has not answered yet.
    NotSettled,
    /// Another still of this session is under way, or is being cancelled.
    Busy,
    /// A display id of 0.
    InvalidTarget,
    /// This computer could not ask: it had no random bytes for the still's name.
    Unavailable,
    /// [`ViewerSession::still_cancel_for`] cancelled it.
    Cancelled,
    /// The host did not end it within [`STILL_DEADLINE`] of the call.
    TimedOut,
    /// The host broke the still's rules, and the session failed for it.
    Protocol,
    /// The session ended, or lost its connection to the host, before the still did.
    SessionEnded,
}

/// How long a still may take, from the call to the host's last byte.
pub const STILL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

/// Where a still's outcome goes: exactly one call for each [`ViewerSession::still_for`].
pub trait StillSink: Send + Sync {
    /// The stills, each image's bytes exactly as the host sent them, or why there are none.
    /// Called on a thread of its own, never the session's: the core waits for nothing an
    /// implementation does.
    fn outcome(&self, outcome: Result<Vec<Still>, StillError>);
}

/// What a Rust caller may ask of a session beyond [`StartOptions`](super::StartOptions), which
/// the bindings carry. Not in the bindings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StartExtras {
    /// Ask the host for `stills`, for [`ViewerSession::still_for`].
    pub stills: bool,
}

/// What the bindings do not carry.
impl ViewerSession {
    /// Asks the host for a still of `target`, and returns at once. `sink` hears exactly one
    /// outcome, also where the session ends first or this call cannot be served. One still is
    /// under way at a time: another call meanwhile hears [`StillError::Busy`] and the one under
    /// way goes on. The core keeps the bytes until the host's last one and checks them (each
    /// image whole, a PNG whose header gives the size the host declared) before `sink` hears of
    /// them.
    pub fn still_for(&self, operation: NonZeroU64, target: StillTarget, sink: Arc<dyn StillSink>) {
        // Made before anything that can fail: a call that is let go of unanswered, a panic
        // included, says that the session ended.
        let call = StillCall::new(operation, sink);
        self.guarded((), move |shared| {
            shared.ask(Ask::Still(target, call));
        });
    }

    /// Cancels the still of `operation` while it is under way: its sink hears
    /// [`StillError::Cancelled`] and the host is told. Any other still goes on, and a still
    /// that already ended is not changed. The calls are taken in the order they were made.
    pub fn still_cancel_for(&self, operation: NonZeroU64) {
        self.guarded((), |shared| shared.ask(Ask::StillCancel(operation)));
    }

    /// Whether this session settled `stills`. False until the host answered.
    pub fn has_stills(&self) -> bool {
        self.guarded(false, |shared| {
            let is_stills = |name: &String| name == rdx_session::FEATURE_STILLS;
            shared.features().iter().any(is_stills)
        })
    }
}
