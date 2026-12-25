//! A session's calls for clipboard text. They return at once: the session's own thread does
//! the work, the platform's clipboard is called on a thread that may block
//! ([`PlatformClipboard`](super::PlatformClipboard)), and what becomes of a call arrives as
//! [`SessionEvents::on_clipboard`](super::SessionEvents::on_clipboard).
//!
//! Text moves only on a session that settled the `clipboard` feature with input
//! ([`ViewerSession::features`]) and whose shell has a clipboard to offer, one action at a
//! time. While the session syncs ([`ViewerSession::set_clipboard_sync`], the saved setting
//! until then) the core keeps the two clipboards in step by itself and tells the shell
//! nothing of it, bar one "allow access" end per session where macOS needs access. The
//! explicit calls are for a caller beside the shell, such as the app's agent; on a session
//! without a clipboard a call ends at once as `Failed`. The focus of an application's window
//! ([`ViewerSession::app_window_focus_changed`]) moves text while the session syncs.
//!
//! Every call is answered by an event, with one exception each for an action and for a
//! request for access: a call made while one the shell was told of is still under way
//! (after its `Started` and before its `Ended`, or before a request's `Access`) is told
//! nothing, because the end that comes is that one's. A call that cannot be served for any
//! other reason ends at once as `Failed`, and no call ends the session.

use super::events::{ClipboardDirection, ClipboardSyncMode};
use super::services::PlatformClipboard;
use super::session::ViewerSession;
use crate::clipboard::Own;
use crate::shared::Ask;
use std::num::NonZeroU64;
use std::sync::Arc;

/// A block of its own, as an exported block is read whole.
#[cfg_attr(feature = "bindings", uniffi::export)]
impl ViewerSession {
    /// Sends this computer's clipboard text to the host: `Started`, then `Ended` with
    /// `Success` only after the host's own clipboard call succeeded. Nothing follows the
    /// clipboard on its own. While another action is under way this does nothing.
    ///
    /// It ends at once as `Failed` where it cannot start: the host has not yet said that
    /// it takes part (a moment after the session began), a call of the platform's
    /// clipboard is still out, or actions were started and cancelled faster than the host
    /// was told of them.
    pub fn clipboard_send(&self) {
        let ask = Ask::Clipboard(ClipboardDirection::Send, None);
        self.guarded((), |shared| shared.ask(ask));
    }

    /// Fetches the host's clipboard text to this computer: `Started`, then `Ended` with
    /// `Success` only after this computer's own clipboard call succeeded. The text is
    /// written once and never read back; a write of which it is not known whether it
    /// changed the clipboard ends as `Unknown`.
    pub fn clipboard_receive(&self) {
        let ask = Ask::Clipboard(ClipboardDirection::Receive, None);
        self.guarded((), |shared| shared.ask(ask));
    }

    /// Cancels the clipboard action under way, which then ends as `Cancelled`, or as
    /// `Unknown` where the destination was already writing. Without one this does nothing.
    pub fn clipboard_cancel(&self) {
        self.guarded((), |shared| shared.ask(Ask::ClipboardCancel));
    }

    /// Asks the platform for clipboard access, where a clipboard action ended as
    /// `SetupRequired` on this computer. The answer arrives as `Access`: `Failed` at once
    /// while an action is under way or the platform is still at a call for one.
    pub fn clipboard_request_access(&self) {
        self.guarded((), |shared| shared.ask(Ask::ClipboardAccess));
    }

    /// Turns bidirectional sync on (`Bidirectional`) or off (`Off`) for this session, as the
    /// desktop toggle does; the shell saves the setting for the next sessions. The input lane
    /// takes it at once, so the next paste is held (or not) before the session thread runs; a
    /// session without a clipboard lane holds none. Turned on, this computer's text goes to the
    /// host at once. The saved setting a session starts with is read by the core itself, so a
    /// desktop shell does not call this at start.
    pub fn set_clipboard_sync(&self, sync: bool) {
        self.set_clipboard_sync_mode(if sync {
            ClipboardSyncMode::Bidirectional
        } else {
            ClipboardSyncMode::Off
        });
    }

    /// Whether this session syncs its clipboard now (`ReceiveOnly` or `Bidirectional`).
    pub fn clipboard_sync(&self) -> bool {
        self.clipboard_sync_mode() != ClipboardSyncMode::Off
    }

    /// Sets how this session synchronizes clipboard text (`Off`, `ReceiveOnly`, or
    /// `Bidirectional`). In `ReceiveOnly`, host copies still arrive automatically while local
    /// reads happen only on an explicit [`Self::clipboard_send`].
    pub fn set_clipboard_sync_mode(&self, mode: ClipboardSyncMode) {
        self.guarded((), |shared| {
            shared.input_setting(|lane| lane.set_clipboard_sync_mode(mode));
            shared.ask(Ask::ClipboardSync(mode));
        });
    }

    /// How this session synchronizes clipboard text now.
    pub fn clipboard_sync_mode(&self) -> ClipboardSyncMode {
        self.guarded(ClipboardSyncMode::Off, |shared| {
            shared.input_setting(|lane| lane.clipboard_sync_mode())
        })
    }

    /// Whether this session has an active clipboard lane (input and `clipboard` settled, and a
    /// platform clipboard available). False until admission settles.
    pub fn has_clipboard(&self) -> bool {
        self.guarded(false, |shared| {
            shared.input_setting(|lane| lane.has_clipboard())
        })
    }
}

/// What the bindings do not carry: actions asked for by a caller beside the shell, such as
/// the app's agent, each with a clipboard of its own.
impl ViewerSession {
    /// As [`Self::clipboard_send`] or [`Self::clipboard_receive`], for an action whose calls
    /// of a clipboard go to `clipboard` alone: this computer's is neither read nor written for
    /// it, and no other action calls `clipboard`. Its events carry `operation`, which tells
    /// them from those of every action asked for without one (0). It ends at once as
    /// `Failed` where it cannot start, also while an action the shell was told of is under
    /// way (which goes on), so its caller is always told how its own came out. The shell is
    /// told of it as of any action, and its [`Self::clipboard_cancel`] cancels it as any
    /// action under way.
    pub fn clipboard_for(
        &self,
        direction: ClipboardDirection,
        operation: NonZeroU64,
        clipboard: Arc<dyn PlatformClipboard>,
    ) {
        let own = Own {
            operation,
            clipboard,
        };
        let ask = Ask::Clipboard(direction, Some(own));
        self.guarded((), |shared| shared.ask(ask));
    }

    /// Cancels the action `operation` while it is under way, as [`Self::clipboard_cancel`]
    /// does. Any other action goes on. The calls are taken in the order they were made, so
    /// an action asked for just before this is cancelled as it begins.
    pub fn clipboard_cancel_for(&self, operation: NonZeroU64) {
        let ask = Ask::ClipboardCancelFor(operation);
        self.guarded((), |shared| shared.ask(ask));
    }
}
