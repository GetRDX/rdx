//! Where the core reports, and what the cursor, clipboard, input and path events carry.
//!
//! `on_cursor`, `on_clipboard`, `on_input`, `on_path`, `on_quality`, `on_notice`, `on_audio`,
//! `on_displays`, `on_display_switched` and `on_app_window` are given in the order the core
//! made them, one at a time, by whichever of the core's threads is at hand: the session's own, or the thread of
//! a facade call that caused one, which may then return after the event was given. No lock of
//! the core is held while one is given, so an implementation may call the session back from
//! inside it.

use super::app_window::AppWindow;
use super::audio::AudioState;
use super::displays::{DisplayList, DisplaySwitch};
use super::mic::MicUiState;
use super::quality::{QualityNotice, QualityStatus};
use super::session::{SessionState, SessionStats};
use std::fmt;

/// Where the core reports, written once for the two shapes it takes: with the display
/// callbacks and their default bodies, and under `bindings` without them.
macro_rules! session_events {
    ($(#[$attribute:meta])* { $($displays:tt)* }) => {
        /// Where the core reports. Called on the core's threads; an implementation hands off
        /// and returns.
        $(#[$attribute])*
        pub trait SessionEvents: Send + Sync {
            /// Every change of state. `Connecting` is also given again when what the session says
            /// of it changed: a join failed and is tried again, for another reason than before, or
            /// the host has now answered ([`ViewerSession::retrying`](super::ViewerSession::retrying),
            /// [`ViewerSession::told`](super::ViewerSession::told)).
            fn on_state(&self, state: SessionState);
            fn on_stats(&self, stats: SessionStats);
            /// The host's cursor, for a session that settled the `cursor` feature: the shell sets
            /// the system cursor from it. A session without the feature gives none, and the host
            /// then draws its cursor into the video.
            fn on_cursor(&self, event: CursorEvent);
            /// Where a clipboard action stands. It never carries the text.
            fn on_clipboard(&self, event: ClipboardEvent);
            /// Whether what is typed and clicked goes to the host, for the pill's hint: once when
            /// the host answered, and then at each change. None is given before the host answered.
            fn on_input(&self, state: InputState);
            /// What the pill says of the path media takes: when an attempt first has a path, and
            /// whenever what is said of it changed. While no attempt runs the last one stands.
            fn on_path(&self, path: PathInfo);
            /// Where quality stands ([`ViewerSession::quality`](super::ViewerSession::quality)): when
            /// the host answered, at each QUALITY_STATE that changed it and at each change asked
            /// for. Unit q7 gives it; until then it is never given.
            fn on_quality(&self, status: QualityStatus);
            /// The poor-connection notice to show, or None to withdraw the one shown. Units q7 and
            /// q8 give it; until then it is never given.
            fn on_notice(&self, notice: Option<QualityNotice>);
            /// Each change of where the session's sound stands
            /// ([`ViewerSession::audio_state`](super::ViewerSession::audio_state)), from the session's
            /// own thread. A session without sound is never given one.
            fn on_audio(&self, state: AudioState);
            $($displays)*
        }
    };
}

// UniFFI takes no default body in a callback trait, and a `cfg` on one method is not seen by
// its macro: the generated Swift's trait is the one without the two display callbacks (nor the
// application window's, which the macOS app reads through `ViewerSession::app_window`), which
// keep their defaults for every Rust shell. The macOS app reads `ViewerSession::displays`
// until its bridge implements them, and the trait under `bindings` then gains them as required
// methods (the display-switch design, section 6).
#[cfg(feature = "bindings")]
session_events!(
    #[uniffi::export(foreign)]
    {}
);
#[cfg(not(feature = "bindings"))]
session_events!({
    /// The host's displays changed: its list, the display shown, or whether a switch is under
    /// way ([`ViewerSession::displays`](super::ViewerSession::displays)). Given once when the
    /// host answered, whether or not it settled `displays`. The default does nothing.
    fn on_displays(&self, list: DisplayList) {
        let _ = list;
    }
    /// A switch ended: the first frame of the new picture was shown, or the host refused
    /// the display asked for. Also given for the session's first picture, as `Start`. The
    /// default does nothing.
    fn on_display_switched(&self, switch: DisplaySwitch) {
        let _ = switch;
    }
    /// The application's window changed
    /// ([`ViewerSession::app_window`](super::ViewerSession::app_window)): each state the host
    /// sends of it, in a session started for an application. The default does nothing.
    fn on_app_window(&self, window: AppWindow) {
        let _ = window;
    }
    /// Each change of where the session's microphone forwarding stands
    /// ([`ViewerSession::mic_state`](super::ViewerSession::mic_state)). The default does nothing.
    fn on_mic(&self, state: MicUiState) {
        let _ = state;
    }
});

/// Gives the shell the host's displays, where the trait has the callback.
pub(crate) fn give_displays(events: &dyn SessionEvents, list: DisplayList) {
    #[cfg(not(feature = "bindings"))]
    events.on_displays(list);
    #[cfg(feature = "bindings")]
    let _ = (events, list);
}

/// Gives the shell the end of a switch, where the trait has the callback.
pub(crate) fn give_display_switch(events: &dyn SessionEvents, switch: DisplaySwitch) {
    #[cfg(not(feature = "bindings"))]
    events.on_display_switched(switch);
    #[cfg(feature = "bindings")]
    let _ = (events, switch);
}

/// Gives the shell the application's window, where the trait has the callback.
pub(crate) fn give_app_window(events: &dyn SessionEvents, window: AppWindow) {
    #[cfg(not(feature = "bindings"))]
    events.on_app_window(window);
    #[cfg(feature = "bindings")]
    let _ = (events, window);
}

/// Gives the shell the microphone state, where the trait has the callback.
pub(crate) fn give_mic(events: &dyn SessionEvents, state: MicUiState) {
    #[cfg(not(feature = "bindings"))]
    events.on_mic(state);
    #[cfg(feature = "bindings")]
    let _ = (events, state);
}

/// A cursor shape as pixels: `width` by `height` of RGBA, four bytes a pixel with the alpha
/// not multiplied in, rows from the top, at most 256 on either edge. The hotspot is measured
/// from the top-left pixel, and `scale` is pixels per point.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Clone, PartialEq, Eq)]
pub struct CursorShape {
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub scale: u8,
    pub rgba: Vec<u8>,
}

/// The size and the scale, never the pixels.
impl fmt::Debug for CursorShape {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            out,
            "CursorShape({}x{}@{})",
            self.width, self.height, self.scale
        )
    }
}

/// What the host's cursor became. A shape the core could not read never arrives: the shell
/// is told `Default` instead, and the session goes on.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorEvent {
    /// A shape to keep under this id and to show now. It takes the place of a shape the
    /// shell holds under the same id.
    Shape { id: u32, shape: CursorShape },
    /// Show a shape given before. The core keeps the 32 it used last and tells the shell
    /// when it lets one go (`Forget`), so an id here is always one the shell still holds.
    Show { id: u32 },
    /// Show the platform's arrow.
    Default,
    /// The shape of this id will not be shown again: the shell may free it.
    Forget { id: u32 },
}

#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardDirection {
    /// This computer's text goes to the host.
    Send,
    /// The host's text comes to this computer.
    Receive,
}

/// How a session synchronizes clipboard text on its own.
///
/// `Off` moves text only on explicit calls (`clipboard_send` / `clipboard_receive`).
/// `ReceiveOnly` pulls the remote host's clipboard to this device automatically (by polling
/// and on remote copy/cut chords) without ever reading this device's clipboard automatically;
/// explicit `clipboard_send` still works at any time. `Bidirectional` keeps both clipboards in
/// step both ways.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ClipboardSyncMode {
    #[default]
    Off,
    ReceiveOnly,
    Bidirectional,
}

/// How a clipboard action ended, in the words of the session's clipboard engine.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardStatus {
    /// The destination's own clipboard call succeeded.
    Success,
    NoText,
    Denied,
    /// The destination must be given clipboard access first.
    SetupRequired,
    TooLarge,
    Expired,
    Cancelled,
    Failed,
    /// It is not known whether the destination's clipboard changed.
    Unknown,
    /// The clipboards already held the same text, and nothing was written.
    Unchanged,
}

/// What a failed paste says, never the clipboard's contents.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardNotice {
    /// A paste key was not sent on, because the clipboard did not move.
    PasteDropped,
    /// A picture stayed where it was. The sentence does not name a format.
    PictureStays,
}

/// Where a clipboard action stands: its direction, its size and its result, and never its
/// text.
///
/// `operation` says whose action it is: the number it was asked for with
/// ([`ViewerSession::clipboard_for`](super::ViewerSession::clipboard_for)), and 0 for every
/// action asked for without one (the shell's own calls, and those the core starts itself).
/// A shell is told of every action, so its clipboard progress shows an action asked for
/// with a number too, as one under way in its session.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardEvent {
    /// An action began; no other starts until it ended.
    Started {
        direction: ClipboardDirection,
        #[cfg_attr(feature = "bindings", uniffi(default = 0))]
        operation: u64,
    },
    /// The action is over. `bytes` is the size of the text that was moved, 0 when none was.
    /// An action that could not start is given as this alone, as `Failed`, with no `Started`
    /// before it: the session has no clipboard or is over, or the call could not be served
    /// now. An action under way when the session fails inside the core ends as `Unknown`.
    Ended {
        direction: ClipboardDirection,
        status: ClipboardStatus,
        bytes: u32,
        #[cfg_attr(feature = "bindings", uniffi(default = 0))]
        operation: u64,
    },
    /// What the platform answered a request for clipboard access
    /// ([`ViewerSession::clipboard_request_access`](super::ViewerSession::clipboard_request_access)):
    /// `Success` when access is there now.
    Access { status: ClipboardStatus },
    /// A paste was not sent on, or a picture stayed where it was.
    KeysNotice { notice: ClipboardNotice },
}

/// Whether what is typed and clicked in the session's view goes to the host.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputState {
    /// The host let this device in without input: it is the same device, or the host
    /// answered without `input`.
    ViewOnly,
    /// The view does not hold input: a click or Tab takes it. The shell said so
    /// ([`ViewerSession::focus`](super::ViewerSession::focus)), or the release chord was
    /// typed, after which the shell says `focus(true)` when the view takes input again.
    Released,
    /// The view holds input and a grant is held.
    Controlling,
    /// The view holds input and nothing is sent: no grant is held, as while the session is
    /// not presenting.
    Paused,
}

/// The one word the pill shows for the path.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathWord {
    Local,
    Tailscale,
    /// Media goes through a relay: the dot is amber.
    Relayed,
}

/// What the pill says of the path media takes: the word beside the dot and the full
/// sentence of its popover. Neither names a device or an address.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathInfo {
    pub word: PathWord,
    pub sentence: String,
}
