//! The session thread's part of one application's window
//! (`docs/superpowers/specs/2026-10-17-app-stream-design.md`): the APP_OPEN that names the
//! application, the sizes the shell asks for, and what an APP_WINDOW_STATE does.
//!
//! Nothing goes out on a session whose settled list lacks `app-window`, and a session started
//! for an application never gets that far (`run`): it fails before anything of the desktop is
//! shown. APP_OPEN goes once, as the session's first message of the feature, and no size goes
//! before it. A state of a window that ended ends the session with the host's reason.

use super::display_lane::complete;
use super::{Running, BROKEN, RECEIPT_POLL};
use crate::app_window::{icon_png, told, window_of, word};
use crate::facade::{AppWindowPhase, EndedReason, LogCategory, LogLevel, SessionState};
use crate::shared::Told;
use rdx_input::app_window::{decode_icon, decode_state, encode_open, encode_size, IconAssembly};
use rdx_session::{Error, SendReceipt};
use std::sync::Arc;
use std::time::Duration;

/// The application's window as the session's thread holds it.
pub(super) struct AppWindowLane {
    /// The session settled `app-window`.
    is_settled: bool,
    /// `StartOptions::app`, until its APP_OPEN was given to the control lane.
    app: Option<String>,
    open_receipt: Option<SendReceipt>,
    size_receipt: Option<SendReceipt>,
    /// The sentence of the host's end of the window, for the session's end.
    pub(super) ended: Option<&'static str>,
    /// The application's icon, as its chunks arrive.
    icon: IconAssembly,
}

impl AppWindowLane {
    pub(super) fn new(is_settled: bool, app: Option<String>) -> Self {
        Self {
            is_settled,
            app: app.filter(|_| is_settled),
            open_receipt: None,
            size_receipt: None,
            ended: None,
            icon: IconAssembly::default(),
        }
    }

    /// A message is being written.
    pub(super) fn is_writing(&self) -> bool {
        self.open_receipt.is_some() || self.size_receipt.is_some()
    }
}

impl Running {
    /// An APP_WINDOW_STATE from the host: the newest state is the one that counts. `Some`
    /// when it ends the session.
    pub(super) fn on_app_window_state(
        &mut self,
        message: &[u8],
        now: Duration,
        is_within_bound: bool,
    ) -> Option<SessionState> {
        // The session lets one through only where both ends settled `app-window`.
        if !self.app_window.is_settled {
            return Some(BROKEN);
        }
        let Ok(state) = decode_state(message) else {
            let line = "the host sent a window state this viewer cannot read";
            self.shared.log.error(LogCategory::Session, line.to_owned());
            return Some(BROKEN);
        };
        if !is_within_bound {
            let line = "window states arrived faster than they are read";
            self.shared
                .log
                .repeating(LogLevel::Notice, LogCategory::Session, line, now);
        }
        let window = window_of(state);
        let phase = window.phase;
        let is_new = self.shared.with_app_window(|cell| {
            let is_new = cell.window.as_ref() != Some(&window);
            cell.window = Some(window.clone());
            is_new
        });
        if is_new {
            self.shared.tell(Told::AppWindow(window));
        }
        let AppWindowPhase::Ended { reason } = phase else {
            return None;
        };
        let line = format!("app window ended, reason {}", word(reason));
        self.shared.log.notice(LogCategory::Session, line);
        self.app_window.ended = Some(told(reason));
        Some(SessionState::Ended {
            reason: EndedReason::HostEnded,
        })
    }

    /// An APP_ICON chunk from the host. A chunk that is malformed or does not follow the one
    /// before it fails the session; the icon it completes is given to the shell once the core
    /// read its picture, and one whose picture cannot be read is not, and the session goes on.
    /// The picture goes into no log.
    pub(super) fn on_app_icon(
        &mut self,
        message: &[u8],
        now: Duration,
        is_within_bound: bool,
    ) -> Option<SessionState> {
        if !self.app_window.is_settled {
            return Some(BROKEN);
        }
        let chunk = decode_icon(message).and_then(|chunk| self.app_window.icon.take(chunk));
        let Ok(icon) = chunk else {
            let line = "the host sent an application icon this viewer cannot read";
            self.shared.log.error(LogCategory::Session, line.to_owned());
            return Some(BROKEN);
        };
        if !is_within_bound {
            let line = "application icon chunks arrived faster than they are read";
            self.shared
                .log
                .repeating(LogLevel::Notice, LogCategory::Session, line, now);
        }
        // Not yet complete: nothing changes.
        let icon = icon?;
        // The first icon stays, and one past the rate bound is not decoded.
        if !is_within_bound || self.shared.with_app_window(|cell| cell.icon.is_some()) {
            return None;
        }
        match icon_png(&icon) {
            Some(png) => self.shared.with_app_window(|cell| cell.icon = Some(png)),
            None => {
                let line = "the application icon the host sent could not be shown";
                self.shared
                    .log
                    .notice(LogCategory::Session, line.to_owned());
            }
        }
        None
    }

    /// What of the application's window is due at `now`: the APP_OPEN, then the size asked
    /// for once it may go. `Err` when the connection ended under a write.
    pub(super) fn app_window_due(&mut self, now: Duration) -> Result<(), Error> {
        if !self.app_window.is_settled {
            return Ok(());
        }
        complete(&mut self.app_window.open_receipt)?;
        complete(&mut self.app_window.size_receipt)?;
        self.send_open()?;
        self.send_size(now)
    }

    /// Gives the control lane the APP_OPEN. The host shows nothing without it, so a lane that
    /// does not carry it is the session's end.
    fn send_open(&mut self) -> Result<(), Error> {
        let Some(app) = &self.app_window.app else {
            return Ok(());
        };
        // `ViewerSession::start` let in no name that is not a bundle identifier.
        let message = encode_open(app).map_err(|_| Error::InvalidProtocol)?;
        // A full lane takes nothing: it goes on a later turn.
        if let Some(receipt) = self.session.enqueue_control(&message)? {
            self.app_window.open_receipt = Some(receipt);
            self.app_window.app = None;
        }
        Ok(())
    }

    /// Gives the control lane the size that is due, one at a time and never before the
    /// APP_OPEN.
    fn send_size(&mut self, now: Duration) -> Result<(), Error> {
        let lane = &self.app_window;
        if lane.app.is_some() || lane.size_receipt.is_some() {
            return Ok(());
        }
        // Under the cell's lock, so that a size asked for meanwhile is not taken unsent.
        let shared = Arc::clone(&self.shared);
        let session = &mut self.session;
        let sent = shared.with_app_window(|cell| {
            let size = cell.sizes.due(now)?;
            // The cell lets in no size outside the wire's bounds.
            let sent = match encode_size(size) {
                Ok(message) => session.enqueue_control(&message),
                Err(_) => Err(Error::InvalidProtocol),
            };
            // A full lane leaves the size owed.
            if !matches!(sent, Ok(None)) {
                cell.sizes.take(now);
            }
            Some(sent)
        });
        match sent {
            Some(Ok(Some(receipt))) => self.app_window.size_receipt = Some(receipt),
            // A size the lane does not carry is not tried again.
            Some(Err(error)) => self.not_carried(error, "control")?,
            None | Some(Ok(None)) => {}
        }
        Ok(())
    }

    /// When something of the application's window is due next without a wake.
    pub(super) fn app_window_due_at(&self, now: Duration) -> Option<Duration> {
        let lane = &self.app_window;
        if !lane.is_settled {
            return None;
        }
        let poll = (lane.app.is_some() || lane.is_writing()).then_some(now + RECEIPT_POLL);
        let size = self
            .shared
            .with_app_window(|cell| cell.sizes.due_at())
            .filter(|_| lane.app.is_none() && lane.size_receipt.is_none());
        [poll, size].into_iter().flatten().min()
    }
}
