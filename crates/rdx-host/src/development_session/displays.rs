//! The macOS host's displays (the display-switch design, section 5, "macOS"): the platform the
//! session's loop turns its switch machine with, over a mailbox the main thread serves, and the
//! main thread's turn, which reads the list, re-points capture and points input at the display
//! capture shows. Display keys stay in memory; logs carry numbers and fixed words only.

use super::{Result, Shared};
use crate::desktop_input::Geometry;
use rdx_host::display_switch::{
    DisplayKey, DisplayPlatform, Displays, PlatformDisplay, Repoint, Showing,
};
use std::{ffi::c_void, sync::atomic::Ordering, time::Duration};

/// What the session's loop and the main thread hand each other about displays.
#[derive(Default)]
pub(super) struct DisplayMailbox {
    /// A list the main thread read that the loop has not taken.
    listed: Option<Displays>,
    /// The display the loop asked capture to show, until the main thread takes it.
    request: Option<DisplayKey>,
    /// How the newest re-point stands; None before the first.
    repoint: Option<Repoint>,
    /// What the host shows now, for its window.
    showing: Option<Showing>,
}

impl Shared {
    fn display_mailbox(&self) -> std::sync::MutexGuard<'_, DisplayMailbox> {
        self.displays
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// The session settled `displays`: the main thread follows the host's displays and capture
    /// is re-pointed as the switch machine asks.
    pub(crate) fn follows_displays(&self) -> bool {
        self.follows_displays.load(Ordering::Acquire)
    }

    /// The display shown and how many there are, 1 being the first, for the host's window:
    /// None until the session's first picture, and a position of 0 while there is none to show.
    fn showing_now(&self) -> Option<(u32, u32)> {
        let showing = self.display_mailbox().showing?;
        Some((
            showing.position.map_or(0, u32::from),
            u32::from(showing.count),
        ))
    }
}

impl DisplayPlatform for Shared {
    fn take_displays(&self) -> Option<Displays> {
        self.display_mailbox().listed.take()
    }

    /// A Mac shows what ScreenCaptureKit gives, a locked screen too (section 8).
    fn can_capture(&self) -> bool {
        true
    }

    fn close_feed(&self) {
        self.direct.close_feed();
    }

    fn end_lease(&self) {
        self.end_lease();
    }

    fn repoint(&self, display: &DisplayKey) {
        let mut mailbox = self.display_mailbox();
        mailbox.request = Some(display.clone());
        mailbox.repoint = Some(Repoint::Pending);
        drop(mailbox);
        self.wake_input();
    }

    fn repoint_state(&self) -> Repoint {
        self.display_mailbox().repoint.unwrap_or(Repoint::Failed)
    }

    fn open_feed(&self) {
        self.direct.open_feed();
    }

    fn showing(&self, showing: Showing) {
        crate::lifecycle_log::log_lifecycle(&showing.lifecycle_line());
        self.display_mailbox().showing = Some(showing);
    }
}

/// `RDX_VIDEO_DISPLAY_*` in `video_session.h`.
const DISPLAY_MAIN: u32 = 1 << 0;
const DISPLAY_BUILT_IN: u32 = 1 << 1;
const DISPLAY_MIRRORED: u32 = 1 << 2;

/// The most displays one reading takes; a reading of more keeps the first of them.
const MAX_READ: usize = 32;

/// How often the main thread reads the displays again while capture's geometry check fails,
/// when the system reported no reconfiguration.
const FLOOR_INTERVAL: Duration = Duration::from_millis(250);

/// `rdx_video_display` (`video_session.h`): one active display that mirrors no other.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct NativeDisplay {
    pub(crate) display_id: u32,
    pub(crate) flags: u32,
    /// The display's UUID: the key, in memory only.
    pub(crate) key: [u8; 16],
    pub(crate) pixel_width: u32,
    pub(crate) pixel_height: u32,
    /// Points, the main display's top-left at 0, 0.
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) refresh_hz: u32,
    /// Degrees.
    pub(crate) rotation: u32,
}

/// How capture's newest re-point stands, as the main thread reads it.
pub(crate) enum NativeRepoint {
    Pending,
    /// The first sample of the display passed; capture's geometry is the display's, at a new
    /// revision.
    Shown(Geometry),
    Failed,
}

/// The main thread's capture and the system's displays, as the display turn reads them.
pub(crate) trait DisplayCapture {
    /// How many display reconfigurations the system reported so far.
    fn changes(&self) -> u64;
    /// The active displays that mirror no other, now.
    fn list(&self) -> Vec<NativeDisplay>;
    /// The display capture shows, once it runs.
    fn capturing(&self) -> Option<u32>;
    /// Whether capture's geometry is the display's as it is now.
    fn is_geometry_current(&self) -> bool;
    /// Asks capture to show `display`, sampled at `fps`; false when it cannot be asked.
    fn repoint(&self, display: u32, fps: u32) -> bool;
    /// How the newest re-point stands.
    fn repoint_state(&self) -> NativeRepoint;
    /// The rate capture samples `display` at.
    fn sampling_fps(&self, display: u32) -> u32;
}

/// What the main thread knows of the displays between turns.
#[derive(Default)]
pub(crate) struct DisplayWatch {
    /// The system's reconfiguration count at the last reading, and when it was made.
    read: Option<(u64, std::time::Instant)>,
    /// The last reading handed to the loop.
    published: Option<Vec<NativeDisplay>>,
    /// The display capture is being re-pointed at.
    repointing: Option<u32>,
}

fn platform_display(display: &NativeDisplay) -> Option<PlatformDisplay> {
    let edge = |value: u32| u16::try_from(value).ok().filter(|edge| *edge > 0);
    let scale = u64::from(display.pixel_width) * 100 / u64::from(display.width.max(1));
    Some(PlatformDisplay {
        key: DisplayKey::new(&display.key),
        is_main: display.flags & DISPLAY_MAIN != 0,
        is_built_in: display.flags & DISPLAY_BUILT_IN != 0,
        is_mirrored: display.flags & DISPLAY_MIRRORED != 0,
        // A display ScreenCaptureKit does not list fails its re-point, which the machine
        // answers as a capture failure.
        is_selectable: true,
        pixel_width: edge(display.pixel_width)?,
        pixel_height: edge(display.pixel_height)?,
        scale_percent: u16::try_from(scale).unwrap_or(0),
        x: display.x,
        y: display.y,
        width: edge(display.width)?,
        height: edge(display.height)?,
        refresh_hz: u16::try_from(display.refresh_hz).unwrap_or(0),
        rotation: u8::try_from(display.rotation / 90 % 4).unwrap_or(0),
    })
}

impl DisplayWatch {
    /// Reads the displays when the system reported a reconfiguration, and as a floor while
    /// capture's geometry check fails; hands the loop a reading that differs from the last.
    fn read(&mut self, shared: &Shared, capture: &dyn DisplayCapture) {
        let Some(capturing) = capture.capturing() else {
            return;
        };
        let changes = capture.changes();
        let now = std::time::Instant::now();
        let is_due = match self.read {
            None => true,
            Some((read, _)) if read != changes => true,
            Some((_, at)) => now >= at + FLOOR_INTERVAL && !capture.is_geometry_current(),
        };
        if !is_due {
            return;
        }
        self.read = Some((changes, now));
        let list = capture.list();
        if self.published.as_ref() == Some(&list) {
            return;
        }
        let key = |id: u32| list.iter().find(|display| display.display_id == id);
        let displays = Displays {
            displays: list.iter().filter_map(platform_display).collect(),
            capturing: key(capturing).map(|display| DisplayKey::new(&display.key)),
        };
        self.published = Some(list);
        shared.display_mailbox().listed = Some(displays);
        shared.wake_sender();
    }

    /// The system's number of the display `key` names, in the last reading.
    fn id_of(&self, key: &DisplayKey) -> Option<u32> {
        let listed = self.published.as_ref()?;
        listed
            .iter()
            .find(|display| DisplayKey::new(&display.key) == *key)
            .map(|display| display.display_id)
    }

    /// Takes the loop's newest request to capture.
    fn ask(&mut self, shared: &Shared, capture: &dyn DisplayCapture) {
        let Some(key) = shared.display_mailbox().request.take() else {
            return;
        };
        let asked = self
            .id_of(&key)
            .filter(|id| capture.repoint(*id, capture.sampling_fps(*id)));
        self.repointing = asked;
        if asked.is_none() {
            settle(shared, Repoint::Failed);
        }
    }

    /// Follows the re-point in progress: on the display's first sample, input is pointed at
    /// its geometry, the sampling rate and the capture plan follow it, and the loop is told.
    fn follow(
        &mut self,
        shared: &Shared,
        capture: &dyn DisplayCapture,
        rebind: &mut dyn FnMut(&Geometry) -> Result<()>,
    ) {
        let Some(display) = self.repointing else {
            return;
        };
        let geometry = match capture.repoint_state() {
            NativeRepoint::Pending => return,
            NativeRepoint::Failed => None,
            NativeRepoint::Shown(geometry) => Some(geometry),
        };
        // A newer request waits: what capture said is of the older one, and the next turn asks
        // for the newer. One that comes after this check finds `settle` refusing the outcome,
        // with input pointed at the display capture shows and held by the loop meanwhile.
        if shared.display_mailbox().request.is_some() {
            return;
        }
        self.repointing = None;
        let shown = geometry
            .filter(|geometry| geometry.display_id() == display)
            .filter(|geometry| rebind(geometry).is_ok());
        let Some(geometry) = shown else {
            settle(shared, Repoint::Failed);
            return;
        };
        if let Some(sampling) = shared.sampling_rate.get() {
            sampling.set(capture.sampling_fps(display));
        }
        let (width, height) = geometry.pixels();
        shared.note_display(width, height);
        settle(shared, Repoint::Shown);
    }
}

/// Tells the loop how the re-point it asked for went, unless it has asked for a newer one
/// meanwhile, which stays pending: the outcome is of the older request.
fn settle(shared: &Shared, repoint: Repoint) {
    let mut mailbox = shared.display_mailbox();
    if mailbox.request.is_some() {
        return;
    }
    mailbox.repoint = Some(repoint);
    drop(mailbox);
    shared.wake_sender();
}

/// One display turn of the main thread, before its input: a new reading, the loop's newest
/// request and the re-point in progress. `rebind` points input at a display's geometry.
/// Returns the display shown and how many there are, for the window.
pub(crate) fn follow_displays(
    shared: &Shared,
    watch: &mut DisplayWatch,
    capture: &dyn DisplayCapture,
    rebind: &mut dyn FnMut(&Geometry) -> Result<()>,
) -> Option<(u32, u32)> {
    if !shared.follows_displays() || shared.stopping.load(Ordering::Acquire) {
        return None;
    }
    watch.read(shared, capture);
    watch.ask(shared, capture);
    watch.follow(shared, capture, rebind);
    shared.showing_now()
}

extern "C" {
    fn rdx_video_display_changes() -> u64;
    fn rdx_video_display_list(displays: *mut NativeDisplay, capacity: u32) -> u32;
    fn rdx_video_capture_fps(display_id: u32, library_max_fps: u32) -> u32;
    fn rdx_desktop_capture_display(capture: *mut c_void) -> u32;
    fn rdx_desktop_capture_get_geometry(capture: *mut c_void, geometry: *mut Geometry) -> u32;
    fn rdx_desktop_capture_follow_displays(capture: *mut c_void) -> u32;
    fn rdx_desktop_capture_repoint(capture: *mut c_void, display_id: u32, fps: u32) -> u32;
    fn rdx_desktop_capture_repoint_state(capture: *mut c_void, geometry: *mut Geometry) -> u32;
}

/// `RDX_DESKTOP_OK` in `desktop_capture.h`.
const DESKTOP_OK: u32 = 0;
/// `RDX_DESKTOP_REPOINT_*` in `desktop_capture.h`.
const REPOINT_PENDING: u32 = 1;
const REPOINT_SHOWN: u32 = 2;

/// The main thread's capture handle, borrowed for one turn; null before capture exists.
pub(crate) struct NativeCapture {
    capture: *mut c_void,
    library_max_fps: u32,
}

impl NativeCapture {
    /// A capture of a session that follows displays: a lost stream waits for a re-point
    /// instead of ending capture.
    pub(crate) fn new(capture: *mut c_void, library_max_fps: u32) -> Self {
        if !capture.is_null() {
            // SAFETY: the main thread passes a live capture handle for this turn.
            unsafe { rdx_desktop_capture_follow_displays(capture) };
        }
        Self {
            capture,
            library_max_fps,
        }
    }
}

impl DisplayCapture for NativeCapture {
    fn changes(&self) -> u64 {
        // SAFETY: a main-thread read of a counter.
        unsafe { rdx_video_display_changes() }
    }

    fn list(&self) -> Vec<NativeDisplay> {
        let mut displays = vec![NativeDisplay::default(); MAX_READ];
        // SAFETY: the buffer holds `MAX_READ` entries, and the call writes at most that many.
        let count = unsafe { rdx_video_display_list(displays.as_mut_ptr(), MAX_READ as u32) };
        displays.truncate(usize::try_from(count).unwrap_or(0).min(MAX_READ));
        displays
    }

    fn capturing(&self) -> Option<u32> {
        if self.capture.is_null() {
            return None;
        }
        // SAFETY: a live handle, on the main thread.
        let display = unsafe { rdx_desktop_capture_display(self.capture) };
        (display != 0).then_some(display)
    }

    fn is_geometry_current(&self) -> bool {
        if self.capture.is_null() {
            return false;
        }
        let mut geometry = std::mem::MaybeUninit::<Geometry>::uninit();
        // SAFETY: a live handle and a writable geometry, on the main thread.
        unsafe {
            rdx_desktop_capture_get_geometry(self.capture, geometry.as_mut_ptr()) == DESKTOP_OK
        }
    }

    fn repoint(&self, display: u32, fps: u32) -> bool {
        // SAFETY: a live handle, on the main thread.
        !self.capture.is_null()
            && unsafe { rdx_desktop_capture_repoint(self.capture, display, fps) } == DESKTOP_OK
    }

    fn repoint_state(&self) -> NativeRepoint {
        if self.capture.is_null() {
            return NativeRepoint::Failed;
        }
        let mut geometry = std::mem::MaybeUninit::<Geometry>::uninit();
        // SAFETY: a live handle and a writable geometry, on the main thread.
        match unsafe { rdx_desktop_capture_repoint_state(self.capture, geometry.as_mut_ptr()) } {
            REPOINT_PENDING => NativeRepoint::Pending,
            // SAFETY: the call wrote the geometry when it answered SHOWN.
            REPOINT_SHOWN => NativeRepoint::Shown(unsafe { geometry.assume_init() }),
            _ => NativeRepoint::Failed,
        }
    }

    fn sampling_fps(&self, display: u32) -> u32 {
        // SAFETY: reads the display's refresh and a user default, on the main thread.
        unsafe { rdx_video_capture_fps(display, self.library_max_fps) }
    }
}
