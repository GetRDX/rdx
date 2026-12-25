//! A Windows host's displays (the display-switch design, section 5, "Windows"): the platform
//! the session's loop turns its switch machine with, over a mailbox the input pump serves, and
//! the pump's turn, which reads the outputs, hands capture the loop's newest request once the
//! lease it ended was revoked, and follows that request. Capture, the encoder and input stay
//! one pipeline, re-pointed: the capture worker makes duplication anew on the output asked for,
//! through the recovery path, which begins a new display generation, so the pump's display
//! change closes the positional gate and the input worker is bound anew. Output keys stay in
//! memory; logs carry numbers and fixed words only.

use super::{Bell, Input, LeaseCause};
use crate::direct_media::DirectCapture;
use rdx_host::display_switch::{
    DisplayKey, DisplayPlatform, Displays, PlatformDisplay, Repoint, Showing,
};
use rdx_win_desktop::{DirectFeed, Output, OutputKey, Pointed};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How often the pump reads the outputs again when capture reported no change: a mode change
/// or an output added on another display loses no duplication of the one shown.
const READ_INTERVAL: Duration = Duration::from_secs(1);

/// What the pump asks of capture about outputs.
pub(super) trait OutputCapture {
    /// The outputs attached to the desktop now, with the one capture shows; None when they
    /// could not be read.
    fn read(&self) -> Option<Displays>;
    /// Rises whenever capture's display, its binding or a request changes.
    fn revision(&self) -> u64;
    /// Whether the desktop can be captured now: false on the lock screen and the secure
    /// desktop, as of the newest reading. It does not change while capture itself makes a
    /// duplication anew, so a switch's own recovery never stops the switch machine's bounds.
    fn can_capture(&self) -> bool;
    /// Asks capture to show `display`, of the newest reading; None when that reading does not
    /// list it. Returns the request's serial.
    fn show(&self, display: &DisplayKey) -> Option<u64>;
    /// How request `serial` stands.
    fn shown(&self, serial: u64) -> Repoint;
}

/// What the session's loop and the pump hand each other about displays.
#[derive(Default)]
struct Mailbox {
    /// A reading the pump made that the loop has not taken.
    listed: Option<Displays>,
    /// The display the loop asked capture to show, until the pump hands it on.
    request: Option<DisplayKey>,
    /// How the newest re-point stands; None before the first.
    repoint: Option<Repoint>,
}

/// The displays of a session that settled `displays`.
pub(super) struct WindowsDisplays<C> {
    capture: C,
    direct: Arc<DirectCapture>,
    input: Option<Arc<Input>>,
    bell: Arc<Bell>,
    mailbox: Mutex<Mailbox>,
}

impl<C: OutputCapture> WindowsDisplays<C> {
    pub(super) fn new(
        capture: C,
        direct: Arc<DirectCapture>,
        input: Option<Arc<Input>>,
        bell: Arc<Bell>,
    ) -> Self {
        Self {
            capture,
            direct,
            input,
            bell,
            mailbox: Mutex::default(),
        }
    }

    fn mailbox(&self) -> MutexGuard<'_, Mailbox> {
        self.mailbox.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Settles the newest re-point as `repoint`, unless the loop asked for another since.
    fn settle(&self, repoint: Repoint) {
        let mut mailbox = self.mailbox();
        if mailbox.request.is_none() {
            mailbox.repoint = Some(repoint);
        }
    }
}

impl<C: OutputCapture> DisplayPlatform for WindowsDisplays<C> {
    fn take_displays(&self) -> Option<Displays> {
        self.mailbox().listed.take()
    }

    fn can_capture(&self) -> bool {
        self.capture.can_capture()
    }

    fn close_feed(&self) {
        self.direct.close_feed();
    }

    /// The lease ends as at an attempt's end, while the attempt goes on; the pump revokes it,
    /// releasing what it held on the output shown, before it hands capture the switch.
    fn end_lease(&self) {
        if let Some(input) = &self.input {
            input.end_lease(LeaseCause::IdentityChanged);
        }
        self.bell.ring();
    }

    fn repoint(&self, display: &DisplayKey) {
        let mut mailbox = self.mailbox();
        mailbox.request = Some(display.clone());
        mailbox.repoint = Some(Repoint::Pending);
        drop(mailbox);
        self.bell.ring();
    }

    fn repoint_state(&self) -> Repoint {
        self.mailbox().repoint.unwrap_or(Repoint::Failed)
    }

    fn open_feed(&self) {
        self.direct.open_feed();
    }

    fn showing(&self, showing: Showing) {
        crate::direct_media::log_note(&showing.lifecycle_line());
    }
}

/// What the pump knows of the outputs between turns.
#[derive(Default)]
pub(super) struct OutputWatch {
    /// Capture's revision at the last reading, and when it was made.
    read: Option<(u64, Instant)>,
    /// The last reading handed to the loop.
    published: Option<Displays>,
    /// The serial of the request handed to capture, until it settles.
    forwarded: Option<u64>,
}

impl OutputWatch {
    /// How the request handed to capture stands, read before the pump follows the display:
    /// capture begins the new display generation before it shows the output, so a re-point
    /// read as shown here has its display followed in the same turn.
    pub(super) fn look<C: OutputCapture>(&self, displays: &WindowsDisplays<C>) -> Option<Repoint> {
        self.forwarded.map(|serial| displays.capture.shown(serial))
    }

    /// The pump's turn on the outputs, after its turn on the display and on input: the request
    /// handed on settles as `looked` said, the outputs are read when due, and the loop's newest
    /// request is handed to capture once every ended lease was revoked (`revoked` is the count
    /// the pump revoked). Returns whether the loop has something new.
    pub(super) fn turn<C: OutputCapture>(
        &mut self,
        displays: &WindowsDisplays<C>,
        looked: Option<Repoint>,
        revoked: u64,
        now: Instant,
    ) -> bool {
        let has_settled = self.settle(displays, looked);
        let has_read = self.read(displays, now);
        let has_failed = self.forward(displays, revoked);
        has_settled || has_read || has_failed
    }

    fn settle<C: OutputCapture>(
        &mut self,
        displays: &WindowsDisplays<C>,
        looked: Option<Repoint>,
    ) -> bool {
        let Some(repoint) = looked.filter(|repoint| *repoint != Repoint::Pending) else {
            return false;
        };
        self.forwarded = None;
        displays.settle(repoint);
        true
    }

    /// Reads the outputs when capture changed, and every [`READ_INTERVAL`]; hands the loop a
    /// reading that differs from the last.
    fn read<C: OutputCapture>(&mut self, displays: &WindowsDisplays<C>, now: Instant) -> bool {
        let revision = displays.capture.revision();
        let is_due = match self.read {
            None => true,
            Some((read, at)) => read != revision || now >= at + READ_INTERVAL,
        };
        if !is_due {
            return false;
        }
        self.read = Some((revision, now));
        let Some(reading) = displays.capture.read() else {
            return false;
        };
        if self.published.as_ref() == Some(&reading) {
            return false;
        }
        self.published = Some(reading.clone());
        displays.mailbox().listed = Some(reading);
        true
    }

    /// Hands capture the loop's newest request once nothing of a lease that ended can still
    /// be held on the output shown. One for a display the reading does not hold fails.
    ///
    /// The fence is read under the mailbox's lock: the loop ends the lease before it makes the
    /// request, so a request found there was made after its end, and is taken only while the
    /// pump revoked every end so far.
    fn forward<C: OutputCapture>(&mut self, displays: &WindowsDisplays<C>, revoked: u64) -> bool {
        let request = {
            let mut mailbox = displays.mailbox();
            let is_released = displays
                .input
                .as_ref()
                .is_none_or(|input| input.fence.ends() == revoked);
            if !is_released {
                return false;
            }
            mailbox.request.take()
        };
        let Some(request) = request else {
            return false;
        };
        self.forwarded = displays.capture.show(&request);
        if self.forwarded.is_some() {
            return false;
        }
        displays.settle(Repoint::Failed);
        true
    }
}

/// The capture of a session, as the pump reads its outputs.
pub(super) struct FeedOutputs {
    feed: DirectFeed,
    /// The keys of the newest reading.
    keys: Mutex<Vec<(DisplayKey, OutputKey)>>,
    /// Whether the shared desktop was shown at the newest reading; false before the first.
    is_shared: AtomicBool,
    /// The session shows one application's window, which stays on its own output: the viewer's
    /// switch to another is refused, as on a Mac (the app-stream design).
    holds_window: bool,
}

impl FeedOutputs {
    /// Capture holds the output it shows from here on, as a session that switches displays.
    pub(super) fn new(feed: DirectFeed, holds_window: bool) -> Self {
        feed.hold_output();
        Self {
            feed,
            keys: Mutex::default(),
            is_shared: AtomicBool::new(false),
            holds_window,
        }
    }

    fn keys(&self) -> MutexGuard<'_, Vec<(DisplayKey, OutputKey)>> {
        self.keys.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl OutputCapture for FeedOutputs {
    /// Also notes whether the shared desktop is shown: capture's revision rises as the lock
    /// screen takes duplication away and as it comes back, so the pump reads at both.
    fn read(&self) -> Option<Displays> {
        let is_shared = rdx_win_desktop::is_desktop_shared();
        self.is_shared.store(is_shared, Ordering::Release);
        let outputs = rdx_win_desktop::list_outputs()?;
        let keys: Vec<_> = outputs
            .iter()
            .map(|output| (DisplayKey::new(&output.key.to_bytes()), output.key))
            .collect();
        let shows = self.feed.output();
        let capturing = keys
            .iter()
            .find(|(_, key)| Some(*key) == shows)
            .map(|(display, _)| display.clone());
        let displays = outputs.iter().zip(&keys).map(platform_display).collect();
        *self.keys() = keys;
        Some(Displays {
            displays,
            capturing,
        })
    }

    fn revision(&self) -> u64 {
        self.feed.revision()
    }

    fn can_capture(&self) -> bool {
        self.is_shared.load(Ordering::Acquire)
    }

    fn show(&self, display: &DisplayKey) -> Option<u64> {
        if self.holds_window {
            return None;
        }
        let key = self
            .keys()
            .iter()
            .find(|(listed, _)| listed == display)
            .map(|(_, key)| *key)?;
        Some(self.feed.show(key))
    }

    fn shown(&self, serial: u64) -> Repoint {
        match self.feed.shown(serial) {
            Pointed::Pending => Repoint::Pending,
            Pointed::Shown => Repoint::Shown,
            Pointed::Failed => Repoint::Failed,
        }
    }
}

fn platform_display((output, (key, _)): (&Output, &(DisplayKey, OutputKey))) -> PlatformDisplay {
    PlatformDisplay {
        key: key.clone(),
        is_main: output.is_primary,
        is_built_in: output.is_built_in,
        is_mirrored: output.is_mirrored,
        is_selectable: output.is_selectable,
        pixel_width: output.pixel_width,
        pixel_height: output.pixel_height,
        scale_percent: output.scale_percent,
        x: output.x,
        y: output.y,
        width: output.width,
        height: output.height,
        refresh_hz: output.refresh_hz,
        rotation: output.rotation,
    }
}
