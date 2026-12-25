//! What the app's viewer owner asks of a shell: the windows that show its sessions.
//!
//! The owner decides when a session window is wanted and when it is over; the shell draws
//! it. Each intent names a window by a number of the owner's own, the same for every
//! attempt of one request, so a session that the owner joins again after its connection
//! was lost comes back to the window it had. No intent carries a host's name, an address
//! or anything a host said: what a session window shows comes from its own core session.

use zeroize::Zeroizing;

/// The windows of the app's sessions, as a shell keeps them: the macOS shell in Swift and
/// the Windows shell in Rust. The owner calls these on a thread of its own, one at a time
/// and in order, never with a lock of its own held and never from inside a core callback.
#[cfg_attr(feature = "bindings", uniffi::export(foreign))]
pub trait SessionWindows: Send + Sync {
    /// A host admitted a session for `window`: open a session window for it, or, where it
    /// is open, show the next attempt in it. The shell then calls
    /// [`crate::owner::AppOwner::attach`] with its window's events.
    fn open_session(&self, window: u64);

    /// The session of `window` ended before it was the window's to keep: a terminal
    /// managed it (`rdx join --listen`, Enter in `rdx tui`) or it was never handed over.
    /// The terminal keeps the words, and the window closes.
    fn close_session(&self, window: u64);

    /// A launch without arguments reached the app that runs: raise the home window. The
    /// owner never calls it; the single-instance hand-over does.
    fn raise_home(&self);
}

/// What a shell does with a guest link that a later launch handed to the running app (the
/// Windows shell, whose URL scheme starts the app with the link): read it with the core, ask
/// where the core says so, and open its window. Called on the instance's thread, with no lock
/// of the instance held: the shell hands the link to its UI thread and returns. The macOS
/// shell has none, since the system hands it its links itself.
pub trait GuestLinks: Send + Sync {
    /// Whether the link reached the UI thread, which then calls
    /// [`crate::instance::Instance::guest_taken`] once it has opened it; a link that did not is
    /// wiped, and the launch is refused.
    fn open_guest_link(&self, link: Zeroizing<String>) -> bool;
}

/// What the headed agent asks of the shell of a window it may drive
/// (`docs/superpowers/specs/2026-10-17-agent-mcp-design.md`, "Headed mode"). The shell gives
/// it to [`crate::owner::AppOwner::agent_window`] once its window took its session.
#[cfg(feature = "agent-mcp")]
#[cfg_attr(feature = "bindings", uniffi::export(foreign))]
pub trait AgentWindow: Send + Sync {
    /// The next picture the window presents, within `timeout_ms`; None where none came in
    /// time or the window cannot grab one now. Called on a thread of its own that may wait,
    /// one call at a time per window, and never on the window's own thread.
    fn grab(&self, timeout_ms: u32) -> Option<AgentFrame>;

    /// The agent of the window attached, was paused or resumed, or let go: the shell asks
    /// [`crate::owner::AppOwner::agent`] again, for its pill and its focus. Called on any
    /// thread, the window's own included, so it must return at once.
    fn agent_changed(&self);
}

/// One picture a window presented, as NV12 planes packed row after row: `height` rows of
/// `width` luma bytes, then `(height + 1) / 2` rows of `(width + 1) / 2` Cb and Cr pairs.
#[cfg(feature = "agent-mcp")]
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentFrame {
    /// The presenter's number of the picture.
    pub frame_id: u64,
    pub width: u32,
    pub height: u32,
    /// The presenter's `RDX_PRESENTER_MATRIX_*` number.
    pub matrix: u32,
    pub full_range: bool,
    pub y: Vec<u8>,
    pub uv: Vec<u8>,
}
