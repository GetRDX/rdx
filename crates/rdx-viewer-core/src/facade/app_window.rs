//! One application's window (`docs/superpowers/specs/2026-10-17-app-stream-design.md`): a
//! session started with [`StartOptions::app`](super::StartOptions) shows that application's
//! window alone, which the host describes in points, and the shell may ask for another size
//! of it. The title is the window's own and may say what the person is working on: the core
//! keeps it in memory and writes it to no log.

#[cfg(feature = "media")]
use super::events::ClipboardDirection;
#[cfg(feature = "media")]
use super::session::ViewerSession;
#[cfg(feature = "media")]
use crate::shared::Ask;
use std::fmt;

/// Why the window's session ended, as the host said it.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppWindowEnd {
    /// The window was closed.
    WindowClosed,
    /// The application quit.
    AppQuit,
    /// The host could not open the application.
    OpenFailed,
    /// The application showed no window in time.
    NoWindow,
    /// The host could not capture the window.
    CaptureFailed,
    /// A reason this viewer does not know.
    Other,
}

/// Where the window stands.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppWindowPhase {
    /// The host is opening the application and has no window yet: the sizes are 0.
    Opening,
    /// The window is shown.
    Shown,
    /// The window is gone: the session ends with it.
    Ended { reason: AppWindowEnd },
}

/// The application's window as the host described it last.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Clone, PartialEq, Eq)]
pub struct AppWindow {
    pub phase: AppWindowPhase,
    /// The window's size in points, title bar included.
    pub width_pt: u16,
    pub height_pt: u16,
    /// Backing pixels per point in hundredths, 0 when unknown.
    pub scale_percent: u16,
    /// The height of the window's title bar in points, 0 when unknown.
    pub title_bar_pt: u16,
    /// The window's title, at most 255 bytes, without the characters that draw nothing or
    /// reorder the text around it; empty when it has none.
    pub title: String,
}

/// Everything but the title, which is the person's.
impl fmt::Debug for AppWindow {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            out,
            "AppWindow({:?}, {}x{} pt, scale {}, title bar {} pt)",
            self.phase, self.width_pt, self.height_pt, self.scale_percent, self.title_bar_pt
        )
    }
}

/// Why [`ViewerSession::request_app_window_size`] asked the host for nothing.
#[cfg_attr(feature = "bindings", derive(uniffi::Error))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppWindowError {
    /// The session was not started for an application.
    NotStreaming,
    /// An edge is 0 or more than 16384 points.
    InvalidSize,
}

/// A binding gives an error to the other language with its text.
impl fmt::Display for AppWindowError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::NotStreaming => "the session shows no application's window",
            Self::InvalidSize => "a window edge is 1 to 16384 points",
        })
    }
}

#[cfg(feature = "media")]
#[cfg_attr(feature = "bindings", uniffi::export)]
impl ViewerSession {
    /// The application's window as the host described it last. None for a session that was
    /// not started for an application, and until the host's first description.
    /// [`SessionEvents::on_app_window`](super::SessionEvents) gives each change.
    pub fn app_window(&self) -> Option<AppWindow> {
        self.guarded(None, |shared| shared.app_window())
    }

    /// Whether the session was started for one application's window, which the shell knows
    /// from the start, before the host's first description: through `StartOptions::app`, or
    /// through the owner's attach of an open that named one.
    pub fn is_app_stream(&self) -> bool {
        self.guarded(false, |shared| shared.is_app_stream())
    }

    /// The bundle identifier of the application the session was started for, as
    /// [`Self::is_app_stream`] knows it; None for a session of the desktop.
    pub fn app_stream_id(&self) -> Option<String> {
        self.guarded(None, |shared| shared.app_stream_id())
    }

    /// The application's icon as a PNG of RGBA pixels, square and at most 256 pixels on an
    /// edge, once the host sent one; None until then, and from a host that sends none. The
    /// core wrote the PNG from the pixels it read of the host's, so a shell's decoder reads
    /// only what the core made. Neither it nor its bytes go into a log.
    pub fn app_window_icon(&self) -> Option<Vec<u8>> {
        self.guarded(None, |shared| shared.app_window_icon())
    }

    /// Asks the host to make the window `width_pt` by `height_pt` points, title bar
    /// included. It returns at once. A size goes once it held still for 300 ms, at most one
    /// each 500 ms, the newest winning; the size asked for last is not asked again. The host
    /// fits it to its display and says the size it made in the window's next state.
    pub fn request_app_window_size(
        &self,
        width_pt: u16,
        height_pt: u16,
    ) -> Result<(), AppWindowError> {
        self.guarded(Err(AppWindowError::NotStreaming), |shared| {
            shared.request_app_window_size(width_pt, height_pt)
        })
    }

    /// Tells the session that the window the shell shows the application in gained or lost
    /// the person's focus; the shell calls it on every change. Where the clipboard is up,
    /// the text moves with the focus: on gaining it this computer's clipboard text goes to
    /// the host, so a paste in the application gets what was copied here, and on losing it
    /// the host's text comes to this computer's clipboard, so what was copied in the
    /// application pastes here. A text that is the same as the last one moved this way, and
    /// a host with no text, move nothing and leave the clipboards alone. A receive is also
    /// skipped while this computer's text is unsent, because a send failed and the host's
    /// older text must not be written over it. The shell gets no notice of a transfer and
    /// no [`ClipboardEvent`](super::ClipboardEvent) for it, except one "allow access" event
    /// per session when the first send finds that access is needed; any other failure goes
    /// to the log only. Of two changes in a row while a transfer runs, the
    /// newest is made once it ends. On a session that was not started for an application,
    /// or without the clipboard, this does nothing.
    pub fn app_window_focus_changed(&self, is_focused: bool) {
        self.guarded((), |shared| {
            if !shared.is_app_stream() {
                return;
            }
            let direction = if is_focused {
                ClipboardDirection::Send
            } else {
                ClipboardDirection::Receive
            };
            shared.ask(Ask::ClipboardAutomatic(direction));
        });
    }
}
