//! One application's window in place of the desktop (the app-stream design,
//! docs/superpowers/specs/2026-10-17-app-stream-design.md): what the loop of a session that
//! settled `app-window` does with the viewer's APP_OPEN and APP_WINDOW_SIZE, and when it tells
//! the viewer APP_WINDOW_STATE. Pure: the host's platform opens and sizes the window and reads
//! its state, and the clock is any monotonic one the caller keeps from the session's start.

use rdx_input::app_window::{self, Icon, Phase, Size, SizeRequests, State};
use std::{collections::VecDeque, time::Duration};

/// How long a session waits for the viewer's APP_OPEN before it ends.
pub const OPEN_WAIT: Duration = Duration::from_secs(10);
/// How long a session whose window ended waits for that state to go out before it ends anyway.
pub const END_WAIT: Duration = Duration::from_secs(1);

/// What the machine asks of the host. Every method answers at once.
pub trait AppWindowPlatform {
    /// Opens the application of bundle identifier `app` and shows only its window. Called once.
    /// `reads_icon`: the viewer reads APP_ICON, so the host makes the application's icon once
    /// the window shows.
    fn open(&self, app: &str, reads_icon: bool);
    /// Asks for the window to be `size` points; a later call replaces an earlier one.
    fn resize(&self, size: Size);
    /// The window's state as the host read it since the last call; None when nothing is new.
    fn take_state(&self) -> Option<State>;
    /// The application's icon once the host made it, given once; None before, and after.
    fn take_icon(&self) -> Option<Icon>;
}

/// The app window of one session: whether the viewer named its application, the sizes it asks
/// for, the newest state the viewer is owed, and the window's end.
#[derive(Debug, Default)]
pub struct AppWindow {
    is_opened: bool,
    sizes: SizeRequests,
    /// The newest state not yet in the lane, as its bytes, and whether it is the window's end.
    owed: Option<(Vec<u8>, bool)>,
    /// When the last state went into the lane.
    sent_at: Option<Duration>,
    /// When the window ended, as the host read it.
    ended_at: Option<Duration>,
    /// The state of the window's end went into the lane.
    is_end_sent: bool,
    /// The viewer's APP_OPEN said it reads APP_ICON.
    reads_icon: bool,
    /// The host's icon was taken, whether or not it could be carried.
    has_icon: bool,
    /// The newest state the host read shows the window.
    is_shown: bool,
    /// The icon's chunks that have not gone into the lane, in order.
    icon: VecDeque<Vec<u8>>,
}

const INVALID: &str = "app_window_invalid";

impl AppWindow {
    pub fn new() -> Self {
        Self::default()
    }

    /// The viewer's APP_OPEN, which a session takes once: the host opens the application it
    /// names. A malformed one, or a second, ends the session.
    pub fn open(
        &mut self,
        message: &[u8],
        platform: &dyn AppWindowPlatform,
    ) -> Result<(), &'static str> {
        let open = app_window::decode_open(message).map_err(|_| INVALID)?;
        if self.is_opened {
            return Err(INVALID);
        }
        self.is_opened = true;
        self.reads_icon = open.reads_icon;
        platform.open(&open.app, open.reads_icon);
        Ok(())
    }

    /// The viewer's APP_WINDOW_SIZE at `now`: the window takes the newest once it held still
    /// for [`app_window::SIZE_SETTLE`], at most once each [`app_window::SIZE_INTERVAL`]. A
    /// malformed one ends the session.
    pub fn size(&mut self, message: &[u8], now: Duration) -> Result<(), &'static str> {
        let size = app_window::decode_size(message).map_err(|_| INVALID)?;
        self.sizes.offer(size, now);
        Ok(())
    }

    /// One turn at `now`: a size that is due goes to the host once the application was named,
    /// and the state the host read becomes the one the viewer is owed. Nothing is sized or told
    /// once the window ended. A session whose viewer named no application by [`OPEN_WAIT`]
    /// ends.
    pub fn turn(
        &mut self,
        now: Duration,
        platform: &dyn AppWindowPlatform,
    ) -> Result<(), &'static str> {
        if !self.is_opened {
            return if now >= OPEN_WAIT {
                Err("app_open_timeout")
            } else {
                Ok(())
            };
        }
        if self.ended_at.is_some() {
            return Ok(());
        }
        if let Some(size) = self.sizes.take(now) {
            platform.resize(size);
        }
        self.take_icon(platform);
        // A state the layout cannot carry is not told; the host's next one is.
        let Some(state) = platform.take_state() else {
            return Ok(());
        };
        self.is_shown = state.phase == Phase::Shown;
        let Ok(bytes) = app_window::encode_state(&state) else {
            return Ok(());
        };
        let is_end = matches!(state.phase, Phase::Ended(_));
        if is_end {
            self.ended_at = Some(now);
        }
        self.owed = Some((bytes, is_end));
        Ok(())
    }

    /// The host's icon, once, for a viewer that reads it. One the layout cannot carry is not
    /// sent, and the viewer keeps the icon it has.
    fn take_icon(&mut self, platform: &dyn AppWindowPlatform) {
        if !self.reads_icon || self.has_icon {
            return;
        }
        let Some(icon) = platform.take_icon() else {
            return;
        };
        self.has_icon = true;
        self.icon = app_window::encode_icon(&icon)
            .map(VecDeque::from)
            .unwrap_or_default();
    }

    /// When the owed state may go: the window's end at once, any other once
    /// [`app_window::STATE_INTERVAL`] passed since the last.
    fn state_due_at(&self) -> Option<Duration> {
        let (_, is_end) = self.owed.as_ref()?;
        if *is_end {
            return self.ended_at;
        }
        Some(
            self.sent_at
                .map_or(Duration::ZERO, |at| at + app_window::STATE_INTERVAL),
        )
    }

    /// The APP_WINDOW_STATE owed at `now`, which stays owed until [`Self::state_sent`].
    pub fn state_due(&self, now: Duration) -> Option<Vec<u8>> {
        let due_at = self.state_due_at()?;
        let (bytes, _) = self.owed.as_ref()?;
        (now >= due_at).then(|| bytes.clone())
    }

    /// The state [`Self::state_due`] gave went into the lane at `now`.
    pub fn state_sent(&mut self, now: Duration) {
        if let Some((_, is_end)) = self.owed.take() {
            self.sent_at = Some(now);
            self.is_end_sent |= is_end;
        }
    }

    /// Whether the session is to end at `now`: its window ended, and that state went into the
    /// lane and is written (`is_written`: no write of a state is in flight), or [`END_WAIT`]
    /// passed since the end.
    pub fn is_ended(&self, now: Duration, is_written: bool) -> bool {
        let Some(ended_at) = self.ended_at else {
            return false;
        };
        (self.is_end_sent && is_written) || now >= ended_at + END_WAIT
    }

    /// Whether the window shows now, as the host last read it: what a still of the window needs.
    /// A window that ended shows no more: its end is the last state read.
    pub fn is_shown(&self) -> bool {
        self.is_shown
    }

    /// The APP_ICON chunk owed: the next chunk of the application's icon, in order, until the
    /// window ended. It stays owed until [`Self::icon_sent`].
    pub fn icon_due(&self) -> Option<Vec<u8>> {
        if self.ended_at.is_some() {
            return None;
        }
        self.icon.front().cloned()
    }

    /// The chunk [`Self::icon_due`] gave went into the lane.
    pub fn icon_sent(&mut self) {
        self.icon.pop_front();
    }

    /// When the machine next has something to do: the end of [`OPEN_WAIT`], a size or a state
    /// that waits, or the end of [`END_WAIT`]. None when it waits for nothing.
    pub fn due_at(&self) -> Option<Duration> {
        if !self.is_opened {
            return Some(OPEN_WAIT);
        }
        let sizes = self
            .ended_at
            .is_none()
            .then(|| self.sizes.due_at())
            .flatten();
        let ended = self.ended_at.map(|at| at + END_WAIT);
        [sizes, self.state_due_at(), ended]
            .into_iter()
            .flatten()
            .min()
    }
}

#[cfg(test)]
mod tests;
