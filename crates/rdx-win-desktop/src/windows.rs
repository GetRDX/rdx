use crate::direct::{direct_acquire_gap, direct_frame_period, direct_frame_rate};
use crate::direct_encoder::DirectEncoder;
use crate::outputs::{self, OutputKey};
use crate::public_input::{CaptureBinding, PublicIdentity};
use crate::recovery::{Attempt, Next, Recovery};
use crate::timer::{FineTimer, SystemTimer};
use crate::{BgraFrame, DesktopError, Geometry};
use std::{
    ffi::c_void,
    ptr,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc, Arc, Condvar, Mutex, PoisonError,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

unsafe extern "C" {
    fn rdx_capture_open(
        handle: *mut *mut c_void,
        selected: *const OutputKey,
        width: *mut u32,
        height: *mut u32,
        left: *mut i32,
        top: *mut i32,
    ) -> i32;
    fn rdx_capture_next_direct(
        handle: *mut c_void,
        pixels: *mut u8,
        length: usize,
        timeout_ms: u32,
        encoder: *mut c_void,
        want_pixels: i32,
        draw_pointer: i32,
        pointer_interval_us: u32,
        copied: *mut i32,
    ) -> i32;
    fn rdx_capture_recover(
        handle: *mut c_void,
        selected: *const OutputKey,
        width: *mut u32,
        height: *mut u32,
        left: *mut i32,
        top: *mut i32,
    ) -> i32;
    fn rdx_capture_display_token(handle: *mut c_void) -> u64;
    fn rdx_capture_output(handle: *mut c_void, output: *mut OutputKey) -> i32;
    fn rdx_capture_refresh_hz(handle: *mut c_void) -> u32;
    fn rdx_capture_fed(handle: *mut c_void) -> i32;
    fn rdx_capture_copy_latest(handle: *mut c_void, pixels: *mut u8, length: usize) -> i32;
    fn rdx_capture_close(handle: *mut c_void);
    fn rdx_capture_identity(handle: *mut c_void, identity: *mut PublicIdentity) -> i32;
}

struct Slot {
    frame: Option<(BgraFrame, PublicIdentity)>,
    delivered: Option<(u64, Instant, PublicIdentity)>,
    ended: Option<DesktopError>,
}

impl Slot {
    fn take_frame(&mut self) -> Option<BgraFrame> {
        let (frame, identity) = self.frame.take()?;
        self.delivered = Some((frame.sequence, frame.captured_at, identity));
        Some(frame)
    }

    /// Makes `frame` the newest one. The buffer of the frame it replaces comes back for the next
    /// capture, but only when it has the size of the frames now captured: after a display change
    /// a frame of the old size may still be waiting, and reusing it would make the next native
    /// capture refuse its buffer.
    fn publish(
        &mut self,
        frame: BgraFrame,
        identity: PublicIdentity,
        frame_bytes: usize,
    ) -> Option<Vec<u8>> {
        let (old, _) = self.frame.replace((frame, identity))?;
        Some(old.pixels).filter(|pixels| pixels.len() == frame_bytes)
    }

    /// Drops the waiting frame: it shows a display that is no longer captured.
    fn display_changed(&mut self) {
        self.frame = None;
    }
}

fn blank_frame(length: usize) -> Result<Vec<u8>, DesktopError> {
    let mut pixels = Vec::new();
    pixels
        .try_reserve_exact(length)
        .map_err(|_| DesktopError::Unavailable)?;
    pixels.resize(length, 0);
    Ok(pixels)
}

const ACQUIRE_WAIT_MS: u32 = 100;

/// Bounded blocking wait for `AcquireNextFrame` while Direct media encodes on a decoupled D3D11
/// device: avoids 1 kHz polling while keeping stop/display-switch/pointer updates responsive.
const DIRECT_ACQUIRE_WAIT_MS: u32 = 16;

/// How often the worker asks for a frame with Direct media while none is new.
const DIRECT_POLL: Duration = Duration::from_millis(1);

/// When the capture worker next asks for a frame. WebRTC-only capture asks once its next
/// copy is due (`copy_due`) and waits inside the acquire, so a frame is copied as it
/// arrives; after an acquire without a new frame it asks again no sooner than
/// `webrtc_interval` after that acquire began, since GDI capture answers at once between its
/// probes. With Direct media the worker polls every [`DIRECT_POLL`] while no frame is new
/// and asks again `direct_gap` after a new frame, shortly before the next frame at Direct
/// media's rate ([`direct_acquire_gap`]). `now` is when the last acquire began: the frame it
/// got was presented by then while the encoder runs (acquires do not wait), and a CPU copy for
/// WebRTC must not push the next acquire later.
fn next_acquire(
    copy_due: Instant,
    now: Instant,
    new_frame: bool,
    direct_gap: Option<Duration>,
    webrtc_interval: Duration,
) -> Instant {
    match (direct_gap, new_frame) {
        (Some(gap), true) => now + gap,
        (Some(_), false) => now + DIRECT_POLL,
        (None, true) => copy_due,
        (None, false) => copy_due.max(now + webrtc_interval),
    }
}

/// How long one `AcquireNextFrame` may wait. When the encoder shares the capture device
/// (`!decoupled`), it never waits while encoding: a waiting acquire holds that
/// multithread-protected device's lock, blocking the encoder's conversion and transform.
/// Once the encoder runs on its own adapter-matched D3D11 device (`decoupled`), capture may
/// block for a bounded [`DIRECT_ACQUIRE_WAIT_MS`] (capped by `webrtc_wait_ms`) instead of
/// polling `AcquireNextFrame(0)` at 1 kHz. An attached encoder that is stopped does no GPU work,
/// so capture waits as usual.
fn acquire_timeout_ms(encoding: bool, decoupled: bool, webrtc_wait_ms: u32) -> u32 {
    if !encoding {
        webrtc_wait_ms
    } else if decoupled {
        DIRECT_ACQUIRE_WAIT_MS.min(webrtc_wait_ms)
    } else {
        0
    }
}

/// The captured display as it is now. Its geometry changes when a display mode change makes
/// the capture worker recreate duplication during a Direct session; `generation` counts those
/// changes, so a reader can tell that the picture it holds has another size.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Display {
    pub geometry: Geometry,
    pub generation: u64,
    /// When this generation began, on the host clock ([`crate::direct_encoder::host_time_us`]):
    /// every frame of an earlier one was captured before it, and every frame the encoder gets
    /// of this one carries a capture time at or after it. 0 for the first.
    pub since_us: i64,
}

impl Display {
    /// The display after duplication was recreated with `geometry`, by a recovery that began
    /// at `since_us`: a new generation only when the geometry or the monitor really changed
    /// (a recovery can move capture to another monitor of the same size).
    fn recreated_as(self, geometry: Geometry, is_other_monitor: bool, since_us: i64) -> Self {
        if geometry == self.geometry && !is_other_monitor {
            return self;
        }
        Self {
            geometry,
            generation: self.generation + 1,
            since_us,
        }
    }
}

/// The input binding of the duplication capture has now: the desktop identity of its first
/// frame, and the flag every [`CaptureBinding`] made from it checks. Each duplication, the
/// first and each one recreated, publishes one once it delivered a frame; a lost duplication
/// takes its binding back, which ends whatever input was bound to it.
struct Bound {
    serial: u64,
    identity: PublicIdentity,
    alive: Arc<AtomicBool>,
}

/// The display as capture shows it, with its input binding, under one lock: a reader never
/// sees the binding of one duplication beside the display of another.
struct Shown {
    display: Display,
    bound: Option<Bound>,
    /// How many bindings were published.
    serial: u64,
    /// The capture worker has ended.
    ended: bool,
}

impl Shown {
    fn new() -> Self {
        Self {
            display: Display {
                geometry: Geometry {
                    width: 0,
                    height: 0,
                    left: 0,
                    top: 0,
                },
                generation: 0,
                since_us: 0,
            },
            bound: None,
            serial: 0,
            ended: false,
        }
    }

    /// The duplication delivered its first frame, on the desktop `identity` names.
    fn bind(&mut self, identity: PublicIdentity) {
        self.unbind();
        if self.ended {
            return;
        }
        self.serial += 1;
        self.bound = Some(Bound {
            serial: self.serial,
            identity,
            alive: Arc::new(AtomicBool::new(true)),
        });
    }

    /// The duplication was lost: input bound to it ends at its next check.
    fn unbind(&mut self) {
        if let Some(bound) = self.bound.take() {
            bound.alive.store(false, Ordering::Release);
        }
    }

    /// Duplication was recreated on a display of `geometry` by a recovery that began at
    /// `since_us`; whether its generation changed.
    fn recreated_as(&mut self, geometry: Geometry, is_other_monitor: bool, since_us: i64) -> bool {
        let before = self.display.generation;
        self.display = self
            .display
            .recreated_as(geometry, is_other_monitor, since_us);
        self.display.generation != before
    }

    fn end(&mut self) {
        self.unbind();
        self.ended = true;
    }
}

/// What a running capture says of its display to whoever steers it for Direct media: the
/// display, the serial and the binding of its duplication now ([`DirectFeed::binding`]).
pub struct DisplayBinding {
    pub display: Display,
    /// Rises with every duplication that publishes a binding, also one recreated on the same
    /// display: input bound to an older one has ended.
    pub serial: u64,
    pub binding: CaptureBinding,
}

type ChangeWake = Arc<dyn Fn() + Send + Sync>;

/// How a request to show another output stands ([`DirectFeed::show`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Pointed {
    /// Duplication is being made on the output, or its first frame has not come.
    Pending,
    /// The output's duplication delivered its first frame, which went to the encoder, and
    /// published its input binding.
    Shown,
    /// The output could not be shown: capture shows what it showed before, or recovers it.
    Failed,
}

/// Which output capture shows, and the session's requests to show another (the display-switch
/// design, section 5, "Windows").
#[derive(Default)]
struct Pointing {
    /// Capture keeps the output it shows instead of following the primary, and recreates a
    /// lost duplication also while no encoder is attached: a session that switches displays.
    is_held: bool,
    /// The output a recovery opens again while it can be shown; None follows the primary.
    selection: Option<OutputKey>,
    /// The output capture shows now; None while it has no duplication.
    output: Option<OutputKey>,
    /// A request the worker has not taken, with its serial.
    asked: Option<(u64, OutputKey)>,
    /// The newest request's serial, and how it stands.
    newest: u64,
    state: Option<Pointed>,
}

impl Pointing {
    fn ask(&mut self, output: OutputKey) -> u64 {
        self.is_held = true;
        self.newest += 1;
        self.asked = Some((self.newest, output));
        self.state = Some(Pointed::Pending);
        self.newest
    }

    /// How request `serial` stands; one a newer request replaced reads failed.
    fn stands(&self, serial: u64) -> Pointed {
        match self.state {
            Some(state) if serial == self.newest => state,
            _ => Pointed::Failed,
        }
    }

    /// Request `serial` ended as `state`, unless a newer one replaced it.
    fn settle(&mut self, serial: u64, state: Pointed) {
        if serial == self.newest {
            self.state = Some(state);
        }
    }

    /// Capture ended: a request still pending never shows.
    fn end(&mut self) {
        self.asked = None;
        if self.state == Some(Pointed::Pending) {
            self.state = Some(Pointed::Failed);
        }
    }
}

/// What the media thread asks of the capture worker while it runs.
struct Wanted {
    /// The Direct media encoder, which gets every duplication frame on the GPU.
    encoder: Mutex<Option<Arc<DirectEncoder>>>,
    /// WebRTC takes CPU frames; false while Direct media presents and WebRTC video is paused.
    pixels: AtomicBool,
    /// The host draws the pointer into the Direct picture, because the viewer does not.
    draw_pointer: AtomicBool,
    /// Development fault injection: the next acquire with an encoder attached is taken as
    /// ACCESS_LOST.
    access_lost: AtomicBool,
    shown: Mutex<Shown>,
    pointing: Mutex<Pointing>,
    /// Told of a new display generation, a new binding, a lost duplication, a request to show
    /// another output that settled, and the end.
    on_change: Mutex<Option<ChangeWake>>,
    /// Told of every new frame: one duplication delivered or GDI looked at, or one copied for
    /// WebRTC.
    on_frame: Mutex<Option<ChangeWake>>,
    /// Rises at each of those changes.
    revision: AtomicU64,
    /// The refresh of the output capture shows, Hz; 0 when unknown.
    refresh_hz: AtomicU32,
}

impl Wanted {
    fn new() -> Self {
        Self {
            encoder: Mutex::new(None),
            pixels: AtomicBool::new(true),
            draw_pointer: AtomicBool::new(false),
            access_lost: AtomicBool::new(false),
            shown: Mutex::new(Shown::new()),
            pointing: Mutex::new(Pointing::default()),
            on_change: Mutex::new(None),
            on_frame: Mutex::new(None),
            revision: AtomicU64::new(0),
            refresh_hz: AtomicU32::new(0),
        }
    }

    fn shown(&self) -> std::sync::MutexGuard<'_, Shown> {
        self.shown.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn pointing(&self) -> std::sync::MutexGuard<'_, Pointing> {
        self.pointing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The output capture shows now, and its refresh, as the worker read them from its capture.
    /// A new refresh wakes whoever follows the display, since Direct media's rate follows it.
    fn record_output(&self, handle: *mut c_void) {
        let mut output = OutputKey::default();
        // SAFETY: the handle is the worker's open capture, and the call writes only `output`.
        let has_output = unsafe { rdx_capture_output(handle, &mut output) } == 1;
        self.pointing().output = has_output.then_some(output);
        // SAFETY: as above; the call writes nothing.
        let refresh_hz = unsafe { rdx_capture_refresh_hz(handle) };
        if refresh_hz != 0 && self.refresh_hz.swap(refresh_hz, Ordering::AcqRel) != refresh_hz {
            self.changed();
        }
    }

    /// Direct media's capture rate for the output shown, under the encoder's cap `max_fps`.
    fn direct_rate(&self, max_fps: u32) -> u32 {
        direct_frame_rate(self.refresh_hz.load(Ordering::Acquire), max_fps)
    }

    /// Request `serial` ended as `state`.
    fn settle(&self, serial: u64, state: Pointed) {
        self.pointing().settle(serial, state);
        self.changed();
    }

    fn display(&self) -> Display {
        self.shown().display
    }

    /// Wakes whoever follows the display, with no lock of the capture's held.
    fn changed(&self) {
        self.revision.fetch_add(1, Ordering::AcqRel);
        let wake = self
            .on_change
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(wake) = wake {
            wake();
        }
    }

    /// Wakes whoever follows new frames, with no lock of the capture's held.
    fn framed(&self) {
        let wake = self
            .on_frame
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(wake) = wake {
            wake();
        }
    }

    fn display_opened_as(&self, geometry: Geometry) {
        self.shown().display = Display {
            geometry,
            generation: 0,
            since_us: 0,
        };
    }

    fn display_recreated_as(&self, geometry: Geometry, is_other_monitor: bool, since_us: i64) {
        let is_new = self
            .shown()
            .recreated_as(geometry, is_other_monitor, since_us);
        if is_new {
            self.changed();
        }
    }

    fn bind(&self, identity: PublicIdentity) {
        self.shown().bind(identity);
        self.changed();
    }

    fn unbind(&self) {
        self.shown().unbind();
        self.changed();
    }

    fn end(&self) {
        self.shown().end();
        self.pointing().end();
        self.changed();
    }
}

/// How often a worker that is waiting to recreate duplication looks at its stop request.
const STOP_POLL: Duration = Duration::from_millis(25);

/// Waits `wait`, unless the worker is asked to stop or to show another output meanwhile.
fn wait_unless_asked(wait: Duration, stop: &AtomicBool, wanted: &Wanted) {
    let end = Instant::now() + wait;
    while !stop.load(Ordering::Acquire) && wanted.pointing().asked.is_none() {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        thread::sleep(left.min(STOP_POLL));
    }
}

/// What one attempt to recreate duplication means for the worker.
#[derive(Debug, PartialEq)]
enum Recreated {
    /// Duplication is back, on a display of this geometry, which the worker takes; with a
    /// wait, it then waits that long before it asks the new duplication for a frame.
    Display(Geometry, Option<Duration>),
    /// Nothing was made: the worker waits before it tries again.
    Wait(Duration),
    End(DesktopError),
}

/// What the worker does after a recreation that ended as `attempt`, on a display of
/// `geometry` when it was made, and that the schedule answered with `next`. A duplication that
/// was made is taken also when the schedule asks for a wait (the one before it was lost
/// before a frame): it may have another size, which the worker's next acquire must ask for.
fn recreated(attempt: Attempt, geometry: Geometry, next: Next) -> Recreated {
    match next {
        Next::Resume => Recreated::Display(geometry, None),
        Next::RetryAfter(wait) if attempt == Attempt::Recreated => {
            Recreated::Display(geometry, Some(wait))
        }
        Next::RetryAfter(wait) => Recreated::Wait(wait),
        Next::End(error) => Recreated::End(error),
    }
}

/// The output a recovery opens for `selection`: the selection while the outputs listed now
/// can show it, else the primary (None). Outputs that cannot be read leave the selection to
/// capture's own checks.
fn recovered_output(selection: Option<OutputKey>) -> Option<OutputKey> {
    let selection = selection?;
    match outputs::list() {
        Some(listed) => outputs::chosen(&listed, Some(&selection)),
        None => Some(selection),
    }
}

/// Recreates duplication on `output`, or on the primary when it is None, and reads its
/// geometry; the native answer.
fn recover_on(handle: *mut c_void, output: Option<&OutputKey>, geometry: &mut Geometry) -> i32 {
    let (mut width, mut height, mut left, mut top) = (0, 0, 0, 0);
    let selected = output.map_or(ptr::null(), |output| output as *const OutputKey);
    // SAFETY: the handle is the worker's open capture, `selected` is null or a key that lives
    // for the call, and the call writes only these values.
    let code = unsafe {
        rdx_capture_recover(
            handle,
            selected,
            &mut width,
            &mut height,
            &mut left,
            &mut top,
        )
    };
    *geometry = Geometry {
        width,
        height,
        left,
        top,
    };
    code
}

/// Recreates duplication, which was lost or, with `has_missed`, missed a change while a Direct
/// encoder is attached, on the selected output while it can be shown, else on the primary.
fn recreate(
    handle: *mut c_void,
    recovery: &mut Recovery,
    now: Instant,
    has_missed: bool,
    selection: Option<OutputKey>,
) -> Recreated {
    let output = recovered_output(selection);
    let mut geometry = Geometry {
        width: 0,
        height: 0,
        left: 0,
        top: 0,
    };
    let code = recover_on(handle, output.as_ref(), &mut geometry);
    let attempt = if output.is_some() {
        Attempt::from_native_selected(code)
    } else {
        Attempt::from_native(code)
    };
    let next = if has_missed {
        recovery.after_missed_change(attempt, now)
    } else {
        recovery.after(attempt, now)
    };
    recreated(attempt, geometry, next)
}

/// The duplication the capture worker holds: its geometry, the size of a frame of it and the
/// token of the display it shows.
struct Held {
    geometry: Geometry,
    frame_bytes: usize,
    display_token: u64,
}

impl Held {
    /// Takes the duplication just recreated on a display of `recreated` by a recovery or a
    /// request that began at `since_us`: a new size gets a blank buffer and drops the frame
    /// that waits, and a new geometry or another output begins a new display generation.
    fn adopt(
        &mut self,
        handle: *mut c_void,
        wanted: &Wanted,
        slot: &(Mutex<Slot>, Condvar),
        pixels: &mut Vec<u8>,
        recreated: Geometry,
        since_us: i64,
    ) -> Result<(), DesktopError> {
        // SAFETY: the handle is the worker's open capture.
        let token = unsafe { rdx_capture_display_token(handle) };
        let is_other_monitor = token != self.display_token;
        self.display_token = token;
        wanted.record_output(handle);
        if recreated != self.geometry {
            *pixels = recreated.byte_len().and_then(blank_frame)?;
            self.frame_bytes = pixels.len();
            self.geometry = recreated;
            // A frame of the old display must not reach a reader.
            let (lock, _) = slot;
            lock.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .display_changed();
        }
        wanted.display_recreated_as(recreated, is_other_monitor, since_us);
        Ok(())
    }
}

/// Makes duplication anew on the output request `serial` asks for (the display-switch design,
/// section 5, "Windows", step 4): only an output the outputs listed now can show, and the
/// selection becomes it. Returns the request whose first frame is awaited; one that could not
/// be made is settled as failed, and capture then shows, or recovers, what it showed before.
fn show_requested(
    handle: *mut c_void,
    wanted: &Wanted,
    slot: &(Mutex<Slot>, Condvar),
    held: &mut Held,
    pixels: &mut Vec<u8>,
    is_bound: &mut bool,
    (serial, output): (u64, OutputKey),
) -> Result<Option<(u64, OutputKey)>, DesktopError> {
    let can_show = outputs::list()
        .is_some_and(|listed| outputs::chosen(&listed, Some(&output)) == Some(output));
    if !can_show {
        wanted.settle(serial, Pointed::Failed);
        return Ok(None);
    }
    // Input bound to the duplication shown so far ends with it.
    if std::mem::take(is_bound) {
        wanted.unbind();
    }
    // Taken before the recreation, which stamps every frame of its duplication at or after
    // its own start.
    let since_us = crate::direct_encoder::host_time_us();
    let mut recreated = held.geometry;
    if recover_on(handle, Some(&output), &mut recreated) != 0 {
        wanted.record_output(handle);
        wanted.settle(serial, Pointed::Failed);
        return Ok(None);
    }
    held.adopt(handle, wanted, slot, pixels, recreated, since_us)?;
    if wanted.pointing().output != Some(output) {
        wanted.settle(serial, Pointed::Failed);
        return Ok(None);
    }
    wanted.pointing().selection = Some(output);
    Ok(Some((serial, output)))
}

/// When the capture worker next copies pixels for WebRTC: at most `frames_per_second`, and a
/// frame skipped for that limit is copied from the newest texture once the limit allows, so
/// WebRTC never keeps a stale picture of a screen that stopped changing.
struct PixelPacing {
    interval: Duration,
    next: Instant,
    stale: bool,
    wanted: bool,
}

impl PixelPacing {
    fn new(frames_per_second: u8, now: Instant) -> Self {
        Self {
            interval: Duration::from_secs_f64(1.0 / f64::from(frames_per_second)),
            next: now,
            stale: false,
            wanted: true,
        }
    }

    /// Follows the media thread's wish. Resuming never replays a frame skipped while paused:
    /// the resume frame comes from the encoder's newest texture (§8.5).
    fn want(&mut self, wanted: bool) {
        if wanted && !self.wanted {
            self.stale = false;
        }
        self.wanted = wanted;
    }

    fn due(&self, now: Instant) -> bool {
        self.wanted && now >= self.next
    }

    /// When the next copy is allowed.
    fn next_copy(&self) -> Instant {
        self.next
    }

    /// A new frame arrived; `copied` says whether its pixels were taken.
    fn arrived(&mut self, copied: bool, now: Instant) {
        if copied {
            self.taken(now);
        } else {
            self.stale = true;
        }
    }

    /// Keeps copies on the schedule they follow, so the time an acquire and a copy take
    /// never pushes the next copy past the next capture tick; a copy after an idle stretch
    /// starts a new schedule, with the next copy at least half a period later.
    fn taken(&mut self, now: Instant) {
        self.stale = false;
        self.next = (self.next + self.interval).max(now + self.interval / 2);
    }

    /// Whether a skipped frame should be copied from the newest texture now.
    fn catch_up(&self, now: Instant) -> bool {
        self.stale && self.due(now)
    }

    /// How long the next acquire may block. Until a copy is due it returns by then, since a
    /// frame arriving inside that acquire is not copied; a skipped frame is then copied from
    /// the newest texture, and a later acquire copies what it gets.
    fn acquire_wait_ms(&self, now: Instant) -> u32 {
        if !self.wanted || (!self.stale && now >= self.next) {
            return ACQUIRE_WAIT_MS;
        }
        let left = self.next.saturating_duration_since(now).as_millis();
        u32::try_from(left)
            .unwrap_or(ACQUIRE_WAIT_MS)
            .min(ACQUIRE_WAIT_MS)
    }
}

/// Steers a running capture for Direct media from any thread (docs/direct.md §8.6).
#[derive(Clone)]
pub struct DirectFeed(Arc<Wanted>);

impl DirectFeed {
    /// Hands every later duplication frame to `encoder` on the GPU, sampling at the output's
    /// refresh under the encoder's frame-rate cap ([`direct_frame_rate`]), and the newest frame
    /// at once; `None` detaches it.
    pub fn attach_encoder(&self, encoder: Option<Arc<DirectEncoder>>) {
        *self
            .0
            .encoder
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = encoder;
    }

    /// Whether WebRTC takes CPU frames. While false no pixels are copied off the GPU.
    pub fn set_pixels_wanted(&self, wanted: bool) {
        self.0.pixels.store(wanted, Ordering::Release);
    }

    /// Whether the picture the encoder gets has the pointer drawn into it. Duplication frames
    /// carry no pointer, so a viewer that does not draw it itself needs this on. Switching it
    /// sends the encoder a new picture at once; while it is on, a pointer move on a still
    /// screen does too, at most once a frame at Direct media's rate.
    pub fn set_draw_pointer(&self, draw: bool) {
        self.0.draw_pointer.store(draw, Ordering::Release);
    }

    /// The rate Direct media captures the output shown at with no frame-rate cap: its refresh,
    /// within the highest `max_fps` ([`direct_frame_rate`]). A change of it, by a mode change
    /// or another output shown, wakes the `on_change` follower.
    pub fn sampling_fps(&self) -> u32 {
        self.0.direct_rate(0)
    }

    /// The captured display now. During a Direct session a mode change recreates duplication
    /// and the session goes on, so the geometry here can differ from the one capture started
    /// with; its `generation` then differs too.
    pub fn display(&self) -> Display {
        self.0.display()
    }

    /// The input binding of the duplication capture has now, with its display: published once
    /// the duplication delivered its first frame, and taken back when it is lost (a mode
    /// change, the lock screen, the secure desktop), so input bound to it ends. None while
    /// there is none, after capture ended, and when the desktop no longer matches it.
    pub fn binding(&self) -> Option<DisplayBinding> {
        let (display, serial, identity, alive) = {
            let shown = self.0.shown();
            let bound = shown.bound.as_ref()?;
            (
                shown.display,
                bound.serial,
                bound.identity,
                Arc::clone(&bound.alive),
            )
        };
        let binding =
            CaptureBinding::new(display.geometry, identity, Arc::downgrade(&alive)).ok()?;
        Some(DisplayBinding {
            display,
            serial,
            binding,
        })
    }

    /// Whether the capture worker has ended: nothing more is captured.
    pub fn has_ended(&self) -> bool {
        self.0.shown().ended
    }

    /// `wake` is called, from the capture worker and with nothing of the capture's locked,
    /// when the display's generation changes, a binding is published or taken back, and when
    /// capture ends. It must not block. Replaces the one before.
    pub fn on_change(&self, wake: Arc<dyn Fn() + Send + Sync>) {
        *self
            .0
            .on_change
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(wake);
    }

    /// `wake` is called, from the capture worker and with nothing of the capture's locked, after
    /// every new frame: one Desktop Duplication delivered or a GDI look took, whether or not its
    /// pixels were copied, and one copied for WebRTC from the newest texture. It must not block.
    /// Replaces the one before; None takes it back.
    pub fn on_frame(&self, wake: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self
            .0
            .on_frame
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = wake;
    }

    /// Development fault injection only (`access_lost`, the Windows Direct host design §9): the
    /// next acquire while an encoder is attached is taken as ACCESS_LOST, so duplication is
    /// recreated as after a mode change.
    pub fn inject_access_lost(&self) {
        self.0.access_lost.store(true, Ordering::Release);
    }

    /// Capture keeps the output it shows now, also when another monitor becomes the primary,
    /// until [`Self::show`] asks for another, and recreates a lost duplication also while no
    /// encoder is attached (a session that switches displays). A recovery falls back to the
    /// primary only while the output cannot be shown: unplugged, turned or on another adapter.
    pub fn hold_output(&self) {
        let mut pointing = self.0.pointing();
        pointing.is_held = true;
        pointing.selection = pointing.output;
    }

    /// The output capture shows now; None while it has no duplication.
    pub fn output(&self) -> Option<OutputKey> {
        self.0.pointing().output
    }

    /// Asks capture to show `output` instead, which also holds it ([`Self::hold_output`]): the
    /// worker makes duplication anew on it, through the recovery path, so it begins a new display
    /// generation with a new binding. A later request replaces one the worker has not taken.
    /// Returns the request's serial for [`Self::shown`]. The `on_change` wake is called when it
    /// settles.
    pub fn show(&self, output: OutputKey) -> u64 {
        self.0.pointing().ask(output)
    }

    /// How request `serial` stands; one a newer request replaced reads failed.
    pub fn shown(&self, serial: u64) -> Pointed {
        self.0.pointing().stands(serial)
    }

    /// Rises at every change the `on_change` wake is called for.
    pub fn revision(&self) -> u64 {
        self.0.revision.load(Ordering::Acquire)
    }
}

pub struct Capture {
    wanted: Arc<Wanted>,
    slot: Arc<(Mutex<Slot>, Condvar)>,
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    terminal: Option<Result<(), DesktopError>>,
}

impl Capture {
    pub fn start(frames_per_second: u8) -> Result<Self, DesktopError> {
        if !(1..=60).contains(&frames_per_second) {
            return Err(DesktopError::Dimensions);
        }
        let slot = Arc::new((
            Mutex::new(Slot {
                frame: None,
                delivered: None,
                ended: None,
            }),
            Condvar::new(),
        ));
        let stop = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let wanted = Arc::new(Wanted::new());
        let worker_wanted = Arc::clone(&wanted);
        let (ready, result) = mpsc::sync_channel::<Result<Geometry, DesktopError>>(1);
        let worker_slot = Arc::clone(&slot);
        let worker_stop = Arc::clone(&stop);
        let worker_alive = Arc::clone(&alive);
        let thread = thread::Builder::new()
            .name("rdx-win-capture".into())
            .spawn(move || {
                // Held until this worker returns or unwinds, so every exit ends the request.
                let _fine_timer = FineTimer::hold(SystemTimer);
                let mut handle = ptr::null_mut();
                let (mut width, mut height, mut left, mut top) = (0, 0, 0, 0);
                // Capture starts on the primary, as every session does.
                let opened = unsafe {
                    rdx_capture_open(
                        &mut handle,
                        ptr::null(),
                        &mut width,
                        &mut height,
                        &mut left,
                        &mut top,
                    )
                };
                let geometry = Geometry {
                    width,
                    height,
                    left,
                    top,
                };
                let init = match opened {
                    0 => geometry
                        .byte_len()
                        .map(|frame_bytes| (geometry, frame_bytes)),
                    4 => Err(DesktopError::Dimensions),
                    _ => Err(DesktopError::Unavailable),
                };
                let (geometry, frame_bytes) = match init {
                    Ok(validated) => validated,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        if !handle.is_null() {
                            unsafe { rdx_capture_close(handle) };
                        }
                        return;
                    }
                };
                let mut pixels = match blank_frame(frame_bytes) {
                    Ok(pixels) => pixels,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        unsafe { rdx_capture_close(handle) };
                        return;
                    }
                };
                worker_wanted.display_opened_as(geometry);
                worker_wanted.record_output(handle);
                let _ = ready.send(Ok(geometry));
                let mut recovery = Recovery::default();
                let mut held = Held {
                    geometry,
                    frame_bytes,
                    // SAFETY: the handle is the worker's open capture.
                    display_token: unsafe { rdx_capture_display_token(handle) },
                };
                // A request to show another output whose first frame has not come.
                let mut awaited: Option<(u64, OutputKey)> = None;
                let webrtc_interval = Duration::from_secs_f64(1.0 / f64::from(frames_per_second));
                let mut pacing = PixelPacing::new(frames_per_second, Instant::now());
                let mut sequence = 0u64;
                // Whether this duplication published its binding yet.
                let mut is_bound = false;
                let outcome = loop {
                    if worker_stop.load(Ordering::Acquire) {
                        break DesktopError::WorkerStopped;
                    }
                    let asked = worker_wanted.pointing().asked.take();
                    if let Some(request) = asked {
                        awaited = match show_requested(
                            handle,
                            &worker_wanted,
                            &worker_slot,
                            &mut held,
                            &mut pixels,
                            &mut is_bound,
                            request,
                        ) {
                            Ok(awaited) => awaited,
                            Err(error) => break error,
                        };
                    }
                    let encoder = worker_wanted
                        .encoder
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone();
                    pacing.want(worker_wanted.pixels.load(Ordering::Acquire));
                    let now = Instant::now();
                    let direct_rate = encoder
                        .as_ref()
                        .map(|encoder| worker_wanted.direct_rate(encoder.max_fps()));
                    let pointer_interval_us = direct_rate.map_or(0, |rate| {
                        u32::try_from(direct_frame_period(rate).as_micros()).unwrap_or(u32::MAX)
                    });
                    let mut copied = 0;
                    let is_lost_injected = encoder.is_some()
                        && worker_wanted.access_lost.swap(false, Ordering::AcqRel);
                    let result = if is_lost_injected {
                        2
                    } else {
                        unsafe {
                            rdx_capture_next_direct(
                                handle,
                                pixels.as_mut_ptr(),
                                pixels.len(),
                                acquire_timeout_ms(
                                    encoder.as_ref().is_some_and(|encoder| encoder.is_running()),
                                    encoder
                                        .as_ref()
                                        .is_some_and(|encoder| encoder.is_decoupled()),
                                    pacing.acquire_wait_ms(now),
                                ),
                                encoder
                                    .as_ref()
                                    .map_or(ptr::null_mut(), |encoder| encoder.raw()),
                                i32::from(pacing.due(now)),
                                i32::from(worker_wanted.draw_pointer.load(Ordering::Acquire)),
                                pointer_interval_us,
                                &mut copied,
                            )
                        }
                    };
                    if result == 0 {
                        recovery.frame_delivered();
                        if !is_bound {
                            let mut identity = PublicIdentity::default();
                            // SAFETY: the handle is the worker's open capture, and the call
                            // writes only `identity`.
                            if unsafe { rdx_capture_identity(handle, &mut identity) } == 1 {
                                worker_wanted.bind(identity);
                                is_bound = true;
                            }
                        }
                    }
                    if matches!(result, 0 | 1) && is_bound && awaited.is_some() {
                        // The requested output is shown once its first frame went to the
                        // encoder and input can be bound to it. Until then the encoder still
                        // holds the texture of the output it left and would make the opened
                        // feed's key frame of it. Capture feeds a new duplication's first GDI
                        // look too, since duplication can deliver nothing on a still screen.
                        // Checking on result == 1 as well lets a retried still-screen feed
                        // settle `awaited` after a transient `reset_ring()` commit race.
                        // SAFETY: the handle is the worker's open capture.
                        let is_fed = encoder.is_none() || unsafe { rdx_capture_fed(handle) } == 1;
                        if let Some((serial, output)) = awaited.filter(|_| is_fed) {
                            awaited = None;
                            let is_requested = worker_wanted.pointing().output == Some(output);
                            let shown = if is_requested {
                                Pointed::Shown
                            } else {
                                Pointed::Failed
                            };
                            worker_wanted.settle(serial, shown);
                        }
                    }
                    let is_held = worker_wanted.pointing().is_held;
                    let mut needs_recreate: Option<bool> = None;
                    let mut publish_identity: Option<PublicIdentity> = None;
                    match result {
                        0 => {
                            let publish = copied == 1 && pacing.due(now);
                            pacing.arrived(publish, Instant::now());
                            if publish {
                                let mut identity = PublicIdentity::default();
                                if unsafe { rdx_capture_identity(handle, &mut identity) } == 1 {
                                    publish_identity = Some(identity);
                                } else {
                                    needs_recreate = Some(false);
                                }
                            }
                        }
                        1 if pacing.catch_up(Instant::now()) => {
                            match unsafe {
                                rdx_capture_copy_latest(handle, pixels.as_mut_ptr(), pixels.len())
                            } {
                                0 => {
                                    pacing.taken(Instant::now());
                                    let mut identity = PublicIdentity::default();
                                    if unsafe { rdx_capture_identity(handle, &mut identity) } == 1 {
                                        publish_identity = Some(identity);
                                    } else {
                                        needs_recreate = Some(false);
                                    }
                                }
                                1 => {}
                                _ => break DesktopError::Unavailable,
                            }
                        }
                        1 => {}
                        // Duplication was lost, or missed a change (5), which GDI cannot
                        // give the encoder. A session that holds its output recovers it also
                        // while no encoder is attached.
                        2 | 5 => needs_recreate = Some(result == 5),
                        _ => break DesktopError::Unavailable,
                    }
                    if let Some(missed_change) = needs_recreate {
                        if encoder.is_some() || is_held {
                            if std::mem::take(&mut is_bound) {
                                worker_wanted.unbind();
                            }
                            // Taken before the recovery, which stamps every frame of the
                            // duplication it makes at or after its own start.
                            let since_us = crate::direct_encoder::host_time_us();
                            let selection = worker_wanted.pointing().selection;
                            let now = Instant::now();
                            match recreate(handle, &mut recovery, now, missed_change, selection) {
                                Recreated::Display(recreated, wait) => {
                                    if let Err(error) = held.adopt(
                                        handle,
                                        &worker_wanted,
                                        &worker_slot,
                                        &mut pixels,
                                        recreated,
                                        since_us,
                                    ) {
                                        break error;
                                    }
                                    if let Some(wait) = wait {
                                        wait_unless_asked(wait, &worker_stop, &worker_wanted);
                                    }
                                }
                                Recreated::Wait(wait) => {
                                    worker_wanted.record_output(handle);
                                    wait_unless_asked(wait, &worker_stop, &worker_wanted);
                                }
                                Recreated::End(error) => break error,
                            }
                        } else if missed_change {
                            break DesktopError::Unavailable;
                        } else {
                            break DesktopError::Invalidated;
                        }
                    }
                    let published = if let Some(identity) = publish_identity {
                        sequence = sequence.saturating_add(1);
                        let captured_at = Instant::now();
                        let frame = BgraFrame {
                            geometry: held.geometry,
                            sequence,
                            captured_at,
                            pixels: std::mem::take(&mut pixels),
                        };
                        let (lock, ready) = &*worker_slot;
                        let mut state = lock.lock().unwrap();
                        let replaced = state.publish(frame, identity, held.frame_bytes);
                        drop(state);
                        pixels = if let Some(old) = replaced {
                            old
                        } else if let Ok(next) = blank_frame(held.frame_bytes) {
                            next
                        } else {
                            break DesktopError::Unavailable;
                        };
                        ready.notify_one();
                        true
                    } else {
                        false
                    };
                    if (result == 0 && needs_recreate.is_none()) || published {
                        worker_wanted.framed();
                    }
                    let next_sample = next_acquire(
                        pacing.next_copy(),
                        now,
                        result == 0,
                        direct_rate.map(direct_acquire_gap),
                        webrtc_interval,
                    );
                    if let Some(rest) = next_sample.checked_duration_since(Instant::now()) {
                        thread::sleep(rest);
                    }
                };
                worker_alive.store(false, Ordering::Release);
                worker_wanted.end();
                unsafe { rdx_capture_close(handle) };
                let (lock, ready) = &*worker_slot;
                let mut state = lock.lock().unwrap();
                state.frame = None;
                state.ended = Some(outcome);
                ready.notify_all();
            })
            .map_err(|_| DesktopError::Unavailable)?;
        if let Err(error) = result.recv().unwrap_or(Err(DesktopError::WorkerStopped)) {
            thread.join().map_err(|_| DesktopError::CleanupUncertain)?;
            return Err(error);
        }
        Ok(Self {
            wanted,
            slot,
            stop,
            alive,
            thread: Some(thread),
            terminal: None,
        })
    }

    pub fn geometry(&self) -> Geometry {
        self.wanted.display().geometry
    }

    /// A handle through which the media thread steers what capture delivers.
    pub fn direct_feed(&self) -> DirectFeed {
        DirectFeed(Arc::clone(&self.wanted))
    }

    pub fn binding_after_frame(&self, frame: &BgraFrame) -> Result<CaptureBinding, DesktopError> {
        let geometry = self.geometry();
        if !self.alive.load(Ordering::Acquire) || frame.geometry != geometry || frame.sequence == 0
        {
            return Err(DesktopError::Invalidated);
        }
        let (lock, _) = &*self.slot;
        let mut state = lock.lock().unwrap();
        let Some((sequence, captured_at, identity)) = state.delivered.take() else {
            return Err(DesktopError::Invalidated);
        };
        if sequence != frame.sequence || captured_at != frame.captured_at || state.ended.is_some() {
            return Err(DesktopError::Invalidated);
        }
        CaptureBinding::new(geometry, identity, Arc::downgrade(&self.alive))
    }

    pub fn next(&self, timeout: Duration) -> Result<Option<BgraFrame>, DesktopError> {
        let (lock, ready) = &*self.slot;
        let state = lock.lock().unwrap();
        let (mut state, _) = ready
            .wait_timeout_while(state, timeout, |state| {
                state.frame.is_none() && state.ended.is_none()
            })
            .unwrap();
        if let Some(error) = state.ended {
            return Err(error);
        }
        Ok(state.take_frame())
    }

    pub fn stop(&mut self) -> Result<(), DesktopError> {
        self.stop.store(true, Ordering::Release);
        self.alive.store(false, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            self.terminal = Some(thread.join().map_err(|_| DesktopError::CleanupUncertain));
        }
        self.terminal.unwrap_or(Ok(()))
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn direct_capture_acquires_again_just_before_the_next_frame_at_its_rate() {
        let now = Instant::now();
        let copy_due = now + 30 * MS;
        let webrtc = 33 * MS;
        let gap = Some(direct_acquire_gap(144));
        assert_eq!(next_acquire(copy_due, now, true, None, webrtc), copy_due);
        assert_eq!(
            next_acquire(copy_due, now, false, None, webrtc),
            now + webrtc
        );
        assert_eq!(
            next_acquire(copy_due, now - webrtc, false, None, webrtc),
            copy_due
        );
        assert_eq!(
            next_acquire(copy_due, now, true, gap, webrtc),
            now + Duration::from_micros(6_250)
        );
        assert_eq!(next_acquire(copy_due, now, false, gap, webrtc), now + MS);
    }

    #[test]
    fn a_new_display_generation_means_the_geometry_really_changed() {
        let geometry = |width| Geometry {
            width,
            height: 1440,
            left: 0,
            top: 0,
        };
        let first = Display {
            geometry: geometry(2560),
            generation: 0,
            since_us: 0,
        };
        assert_eq!(
            first.recreated_as(geometry(2560), false, 10),
            first,
            "duplication recreated on the same display"
        );
        let second = first.recreated_as(geometry(1920), false, 20);
        assert_eq!(
            (second.geometry, second.generation, second.since_us),
            (geometry(1920), 1, 20),
            "a new generation begins with the recovery that made it"
        );
        assert_eq!(second.recreated_as(geometry(2560), false, 30).generation, 2);
    }

    #[test]
    fn another_monitor_of_the_same_size_is_a_new_generation() {
        let display = Display {
            geometry: Geometry {
                width: 2560,
                height: 1440,
                left: 0,
                top: 0,
            },
            generation: 4,
            since_us: 0,
        };
        let moved = display.recreated_as(display.geometry, true, 5);
        assert_eq!((moved.geometry, moved.generation), (display.geometry, 5));
    }

    fn identity() -> PublicIdentity {
        PublicIdentity::default()
    }

    /// The u3 review: a duplication that is lost takes its binding back at once, so input
    /// bound to it ends, and the next one publishes a binding of its own once it delivered a
    /// frame, also when it was recreated on the same display (the lock screen).
    #[test]
    fn a_lost_duplication_ends_the_input_bound_to_it_and_the_next_one_binds_anew() {
        let mut shown = Shown::new();
        shown.bind(identity());
        let first = Arc::clone(&shown.bound.as_ref().unwrap().alive);
        assert_eq!(shown.serial, 1);
        assert!(first.load(Ordering::Acquire));
        shown.unbind();
        assert!(!first.load(Ordering::Acquire), "input bound to it ends");
        assert!(shown.bound.is_none(), "nothing to bind to until a frame");
        let geometry = shown.display.geometry;
        assert!(!shown.recreated_as(geometry, false, 1), "the same display");
        shown.bind(identity());
        let second = shown.bound.as_ref().unwrap();
        assert_eq!(second.serial, 2, "a new binding all the same");
        assert!(second.alive.load(Ordering::Acquire));
        assert!(!first.load(Ordering::Acquire));
    }

    /// A binding published while an older one is still out ends the older one: two
    /// duplications never both admit input.
    #[test]
    fn a_new_binding_ends_the_one_before_it() {
        let mut shown = Shown::new();
        shown.bind(identity());
        let first = Arc::clone(&shown.bound.as_ref().unwrap().alive);
        shown.bind(identity());
        assert!(!first.load(Ordering::Acquire));
        assert_eq!(shown.bound.as_ref().unwrap().serial, 2);
    }

    #[test]
    fn an_ended_capture_takes_its_binding_back_and_publishes_none() {
        let mut shown = Shown::new();
        shown.bind(identity());
        let bound = Arc::clone(&shown.bound.as_ref().unwrap().alive);
        shown.end();
        assert!(!bound.load(Ordering::Acquire));
        shown.bind(identity());
        assert!(shown.bound.is_none());
        assert_eq!(shown.serial, 1);
    }

    /// A duplication lost again before it delivered a frame runs down the recovery deadline,
    /// but the next recreation that succeeds natively has still made a duplication, perhaps
    /// of another size after a mode change: the worker takes it before it waits, or its next
    /// acquire asks for a frame of the old size and capture ends. Only a recreation that made
    /// nothing leaves the duplication as it was.
    #[test]
    fn a_duplication_made_while_the_one_before_proved_nothing_is_taken_before_the_wait() {
        let start = Instant::now();
        let mut recovery = Recovery::default();
        let before = Geometry {
            width: 2560,
            height: 1440,
            left: 0,
            top: -1440,
        };
        let after = Geometry {
            width: 1920,
            height: 1080,
            left: 0,
            top: -1080,
        };
        let first = recovery.after(Attempt::Recreated, start);
        assert_eq!(
            recreated(Attempt::Recreated, before, first),
            Recreated::Display(before, None)
        );
        let again = recovery.after(Attempt::Recreated, start + Duration::from_millis(5));
        assert_eq!(
            recreated(Attempt::Recreated, after, again),
            Recreated::Display(after, Some(crate::recovery::RETRY)),
            "lost again before a frame: the new duplication is taken, then the worker waits"
        );
        let failed = recovery.after(Attempt::Failed, start + Duration::from_millis(255));
        assert_eq!(
            recreated(Attempt::Failed, after, failed),
            Recreated::Wait(crate::recovery::RETRY)
        );
    }

    /// The display-switch design, section 5: the switch machine waits for the newest request
    /// it made. One a newer request replaced before the worker took it is never made, and
    /// reads failed; one still pending when capture ends never shows.
    #[test]
    fn only_the_newest_request_to_show_an_output_can_show() {
        let mut pointing = Pointing::default();
        let first = pointing.ask(OutputKey::default());
        let newest = pointing.ask(OutputKey::default());
        assert!(pointing.is_held, "a request holds the output it asks for");
        assert_eq!(
            pointing.asked.take().map(|(serial, _)| serial),
            Some(newest)
        );
        assert_eq!(pointing.stands(newest), Pointed::Pending);
        pointing.settle(first, Pointed::Shown);
        assert_eq!(pointing.stands(first), Pointed::Failed);
        assert_eq!(pointing.stands(newest), Pointed::Pending);
        pointing.settle(newest, Pointed::Shown);
        assert_eq!(pointing.stands(newest), Pointed::Shown);
        let pending = pointing.ask(OutputKey::default());
        pointing.end();
        assert_eq!(pointing.stands(pending), Pointed::Failed);
        assert!(
            pointing.asked.is_none(),
            "an ended capture takes no request"
        );
    }

    /// A mode change is a new generation of the display beside the new binding.
    #[test]
    fn a_new_size_is_a_new_generation() {
        let mut shown = Shown::new();
        let geometry = Geometry {
            width: 1920,
            height: 1080,
            left: 0,
            top: 0,
        };
        assert!(shown.recreated_as(geometry, false, 1));
        assert_eq!(shown.display.generation, 1);
        assert!(!shown.recreated_as(geometry, false, 1));
    }

    fn waiting_frame(bytes: usize, sequence: u64) -> BgraFrame {
        BgraFrame {
            geometry: Geometry {
                width: 1,
                height: (bytes / 4) as u32,
                left: 0,
                top: 0,
            },
            sequence,
            captured_at: Instant::now(),
            pixels: vec![sequence as u8; bytes],
        }
    }

    fn empty_slot() -> Slot {
        Slot {
            frame: None,
            delivered: None,
            ended: None,
        }
    }

    #[test]
    fn a_replaced_frame_of_another_size_is_not_reused_for_the_next_capture() {
        let mut slot = empty_slot();
        assert!(slot
            .publish(waiting_frame(16, 1), PublicIdentity::default(), 16)
            .is_none());
        let reused = slot.publish(waiting_frame(16, 2), PublicIdentity::default(), 16);
        assert_eq!(reused.map(|pixels| pixels.len()), Some(16));
        // The display now captures 32-byte frames while a 16-byte one still waits.
        let reused = slot.publish(waiting_frame(32, 3), PublicIdentity::default(), 32);
        assert!(reused.is_none(), "the stale buffer has the old size");
    }

    #[test]
    fn a_display_change_drops_the_waiting_frame() {
        let mut slot = empty_slot();
        slot.publish(waiting_frame(16, 1), PublicIdentity::default(), 16);
        slot.display_changed();
        assert!(slot.take_frame().is_none());
    }

    #[test]
    fn capture_never_waits_inside_the_acquire_while_the_direct_encoder_runs() {
        assert_eq!(acquire_timeout_ms(true, false, ACQUIRE_WAIT_MS), 0);
        assert_eq!(
            acquire_timeout_ms(true, true, ACQUIRE_WAIT_MS),
            DIRECT_ACQUIRE_WAIT_MS
        );
        assert_eq!(acquire_timeout_ms(true, true, 5), 5);
        assert_eq!(
            acquire_timeout_ms(false, false, ACQUIRE_WAIT_MS),
            ACQUIRE_WAIT_MS
        );
        assert_eq!(
            acquire_timeout_ms(false, true, ACQUIRE_WAIT_MS),
            ACQUIRE_WAIT_MS
        );
        assert_eq!(acquire_timeout_ms(false, false, 13), 13);
    }

    #[test]
    fn pixels_are_copied_at_most_at_the_webrtc_rate() {
        let start = Instant::now();
        let mut pacing = PixelPacing::new(30, start);
        assert!(pacing.due(start));
        pacing.arrived(true, start);
        assert!(
            !pacing.due(start + 16 * MS),
            "a 60 fps frame in between is skipped"
        );
        pacing.arrived(false, start + 16 * MS);
        assert!(pacing.due(start + 34 * MS));
        assert!(
            pacing.catch_up(start + 34 * MS),
            "the skipped frame is copied later"
        );
        assert_eq!(pacing.acquire_wait_ms(start + 20 * MS), 13);
        pacing.taken(start + 34 * MS);
        assert!(!pacing.catch_up(start + 80 * MS));
        assert_eq!(pacing.acquire_wait_ms(start + 80 * MS), ACQUIRE_WAIT_MS);
    }

    #[test]
    #[ignore = "needs desktop capture and the hardware encoder (session 1)"]
    fn capture_feeds_the_encoder_on_the_gpu_while_webrtc_keeps_its_frames() {
        use crate::direct_encoder::{Backend, Codec, EncoderSettings, DEFAULT_RATE_CONTROL};
        let mut capture = Capture::start(30).expect("desktop capture");
        let first = capture
            .next(Duration::from_secs(2))
            .unwrap()
            .expect("the first frame");
        let geometry = capture.geometry();
        assert_eq!(first.pixels.len(), geometry.byte_len().unwrap());
        let (frames_in, frames) = mpsc::channel();
        let frames_in = Mutex::new(frames_in);
        let encoder = Arc::new(
            DirectEncoder::new(
                EncoderSettings {
                    bitrate_bps: 20_000_000,
                    expected_fps: 60,
                    max_qp: 36,
                    rate_control: DEFAULT_RATE_CONTROL,
                    codec: Codec::H264,
                    backend: Backend::Hardware,
                },
                Box::new(move |output| {
                    let _ = frames_in.lock().unwrap().send((
                        output.key,
                        output.width,
                        output.height,
                        output.capture_us,
                    ));
                }),
                Box::new(|_| {}),
                Box::new(|| true),
            )
            .unwrap(),
        );
        encoder.set_running(true);
        let feed = capture.direct_feed();
        feed.attach_encoder(Some(Arc::clone(&encoder)));
        let (key, width, height, capture_us) = frames
            .recv_timeout(Duration::from_secs(2))
            .expect("a key frame even from a still screen");
        assert!(key);
        assert_eq!((width, height), (geometry.width & !1, geometry.height & !1));
        let now = crate::direct_encoder::host_time_us();
        assert!(
            capture_us > 0 && capture_us <= now,
            "{capture_us} on the host clock ({now})"
        );
        feed.set_pixels_wanted(false);
        feed.attach_encoder(None);
        capture.stop().unwrap();
    }

    /// A running Direct encoder that counts what it encodes.
    fn counting_encoder() -> (Arc<DirectEncoder>, Arc<std::sync::atomic::AtomicU64>) {
        use crate::direct_encoder::{Backend, Codec, EncoderSettings, DEFAULT_RATE_CONTROL};
        use std::sync::atomic::AtomicU64;
        let encoded = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&encoded);
        let encoder = Arc::new(
            DirectEncoder::new(
                EncoderSettings {
                    bitrate_bps: 20_000_000,
                    expected_fps: 60,
                    max_qp: 36,
                    rate_control: DEFAULT_RATE_CONTROL,
                    codec: Codec::H264,
                    backend: Backend::Hardware,
                },
                Box::new(move |_| {
                    counted.fetch_add(1, Ordering::AcqRel);
                }),
                Box::new(|_| {}),
                Box::new(|| true),
            )
            .unwrap(),
        );
        encoder.set_running(true);
        (encoder, encoded)
    }

    /// The encoder's newest picture after `change` has been made and a later picture arrived.
    fn picture_after(
        encoder: &DirectEncoder,
        change: impl FnOnce(),
    ) -> crate::direct_encoder::NewestFrame {
        let before = encoder.submitted();
        change();
        let deadline = Instant::now() + Duration::from_secs(2);
        while encoder.submitted() <= before {
            assert!(Instant::now() < deadline, "no picture reached the encoder");
            thread::sleep(MS);
        }
        encoder.copy_newest().expect("a newest picture")
    }

    /// How many pixels of `region` (left, top, width, height) differ between two pictures.
    fn differing_pixels(
        a: &crate::direct_encoder::NewestFrame,
        b: &crate::direct_encoder::NewestFrame,
        region: (i64, i64, i64, i64),
    ) -> usize {
        assert_eq!((a.width, a.height), (b.width, b.height));
        let (left, top, width, height) = region;
        let mut differing = 0;
        for y in top.max(0)..(top + height).min(i64::from(a.height)) {
            for x in left.max(0)..(left + width).min(i64::from(a.width)) {
                let at = ((y as usize) * a.width as usize + x as usize) * 4;
                differing += usize::from(a.bgra[at..at + 4] != b.bgra[at..at + 4]);
            }
        }
        differing
    }

    #[test]
    #[ignore = "needs desktop capture and the hardware encoder (session 1), and the pointer left where it is"]
    fn the_pointer_is_in_the_encoders_picture_only_while_the_host_draws_it() {
        let mut capture = Capture::start(30).expect("desktop capture");
        let (encoder, _) = counting_encoder();
        let feed = capture.direct_feed();
        feed.set_pixels_wanted(false);
        let pointer = crate::cursor::pointer();
        let pointer = pointer
            .filter(|pointer| pointer.visible)
            .unwrap_or_else(|| panic!("a visible pointer on the console, got {pointer:?}"));
        let shape = crate::cursor::shape(pointer.handle).expect("the pointer's shape");
        let region = (
            i64::from(pointer.x) - i64::from(shape.hotspot_x),
            i64::from(pointer.y) - i64::from(shape.hotspot_y),
            i64::from(shape.width),
            i64::from(shape.height),
        );
        // Attaching gives the encoder the newest frame at once, without the pointer.
        let clean = picture_after(&encoder, || feed.attach_encoder(Some(Arc::clone(&encoder))));
        let drawn = picture_after(&encoder, || feed.set_draw_pointer(true));
        assert!(
            differing_pixels(&clean, &drawn, region) > 0,
            "the pointer appears in the picture once the host draws it"
        );
        let clean_again = picture_after(&encoder, || feed.set_draw_pointer(false));
        assert_eq!(
            differing_pixels(&clean, &clean_again, region),
            0,
            "and is gone again when it stops"
        );
        feed.attach_encoder(None);
        capture.stop().unwrap();
    }

    #[test]
    #[ignore = "needs desktop capture (session 1)"]
    fn recreating_duplication_by_hand_gives_frames_of_the_same_display_again() {
        let mut handle = ptr::null_mut();
        let (mut width, mut height, mut left, mut top) = (0, 0, 0, 0);
        // SAFETY: the out pointers are valid for the call.
        let opened = unsafe {
            rdx_capture_open(
                &mut handle,
                ptr::null(),
                &mut width,
                &mut height,
                &mut left,
                &mut top,
            )
        };
        assert_eq!(opened, 0, "desktop capture");
        let mut pixels = vec![0; width as usize * height as usize * 4];
        let mut next_frame = |draw_pointer: i32| {
            let mut copied = 0;
            for _ in 0..40 {
                // SAFETY: the handle is open and `pixels` has the display's size.
                let result = unsafe {
                    rdx_capture_next_direct(
                        handle,
                        pixels.as_mut_ptr(),
                        pixels.len(),
                        50,
                        ptr::null_mut(),
                        1,
                        draw_pointer,
                        0,
                        &mut copied,
                    )
                };
                if result == 0 {
                    return copied;
                }
                assert_eq!(result, 1, "waiting for a frame");
            }
            panic!("no frame within 2 s");
        };
        assert_eq!(next_frame(0), 1);
        let (mut recovered_width, mut recovered_height) = (0, 0);
        let (mut recovered_left, mut recovered_top) = (0, 0);
        // SAFETY: the handle is open and the out pointers are valid for the call.
        let recovered = unsafe {
            rdx_capture_recover(
                handle,
                ptr::null(),
                &mut recovered_width,
                &mut recovered_height,
                &mut recovered_left,
                &mut recovered_top,
            )
        };
        assert_eq!(recovered, 0);
        assert_eq!(
            (
                recovered_width,
                recovered_height,
                recovered_left,
                recovered_top
            ),
            (width, height, left, top)
        );
        assert_eq!(next_frame(1), 1, "a frame from the new duplication");
        let mut identity = PublicIdentity::default();
        // SAFETY: the handle is open and `identity` is the native layout.
        assert_eq!(unsafe { rdx_capture_identity(handle, &mut identity) }, 1);
        // SAFETY: the handle is open and not used again.
        unsafe { rdx_capture_close(handle) };
    }

    #[cfg(feature = "test-input")]
    unsafe extern "C" {
        fn rdx_fixture_open() -> *mut c_void;
        fn rdx_fixture_close(handle: *mut c_void);
        fn rdx_fixture_pump(milliseconds: u32);
        fn rdx_fixture_center(handle: *mut c_void, x: *mut i32, y: *mut i32) -> i32;
        fn rdx_fixture_flip(handle: *mut c_void);
        fn rdx_fixture_raise(handle: *mut c_void);
    }

    /// How long the primary display has to stay still before a change: long enough for
    /// capture to look at the still screen through GDI twice (from 500 ms on, every 250 ms).
    #[cfg(feature = "test-input")]
    const STILL: Duration = Duration::from_millis(1_200);

    #[cfg(feature = "test-input")]
    const RED: [u8; 4] = [0, 0, 255, 255];
    #[cfg(feature = "test-input")]
    const BLUE: [u8; 4] = [255, 0, 0, 255];

    /// Native capture with a Direct encoder attached, and the red or blue fixture window on
    /// the primary display.
    #[cfg(feature = "test-input")]
    struct EncodedWindow {
        handle: *mut c_void,
        window: *mut c_void,
        /// Where the window's centre is in a frame's bytes.
        at: usize,
        encoder: Arc<DirectEncoder>,
        pixels: Vec<u8>,
        /// The colour the window was last painted.
        painted: [u8; 4],
    }

    #[cfg(feature = "test-input")]
    impl EncodedWindow {
        fn open() -> Self {
            let mut handle = ptr::null_mut();
            let (mut width, mut height, mut left, mut top) = (0, 0, 0, 0);
            // SAFETY: the out pointers are valid for the call.
            let opened = unsafe {
                rdx_capture_open(
                    &mut handle,
                    ptr::null(),
                    &mut width,
                    &mut height,
                    &mut left,
                    &mut top,
                )
            };
            assert_eq!(opened, 0, "desktop capture");
            // SAFETY: the fixture's calls take the window they made.
            let window = unsafe { rdx_fixture_open() };
            assert!(!window.is_null(), "the fixture window");
            // SAFETY: the window is open; the pump paints it.
            unsafe {
                rdx_fixture_raise(window);
                rdx_fixture_pump(100);
            }
            let (mut x, mut y) = (0, 0);
            // SAFETY: the window is open and the out pointers are valid for the call.
            assert_eq!(unsafe { rdx_fixture_center(window, &mut x, &mut y) }, 1);
            Self {
                handle,
                window,
                at: ((y - top) as usize * width as usize + (x - left) as usize) * 4,
                encoder: counting_encoder().0,
                pixels: vec![0; width as usize * height as usize * 4],
                painted: RED,
            }
        }

        /// One turn of the capture worker while the encoder runs: the acquire does not wait,
        /// and duplication is neither lost nor left.
        fn turn(&mut self) {
            let mut copied = 0;
            // SAFETY: the handle is open, `pixels` has the display's size and the encoder lives.
            let result = unsafe {
                rdx_capture_next_direct(
                    self.handle,
                    self.pixels.as_mut_ptr(),
                    self.pixels.len(),
                    0,
                    self.encoder.raw(),
                    0,
                    0,
                    0,
                    &mut copied,
                )
            };
            assert!(result <= 1, "capture failed: {result}");
            // SAFETY: pumps this thread's messages, which paint the fixture.
            unsafe { rdx_fixture_pump(0) };
        }

        /// The colour at the window's centre in the encoder's newest picture.
        fn shown(&self) -> Option<[u8; 4]> {
            self.encoder
                .copy_newest()
                .map(|newest| <[u8; 4]>::try_from(&newest.bgra[self.at..self.at + 4]).unwrap())
        }

        /// Turns until the encoder got no frame for [`STILL`], then checks it shows the window.
        fn wait_still(&mut self, change: u32) {
            let deadline = Instant::now() + Duration::from_secs(15);
            let (mut submitted, mut still_since) = (self.encoder.submitted(), Instant::now());
            while still_since.elapsed() < STILL {
                assert!(
                    Instant::now() < deadline,
                    "the primary display never stayed still for {STILL:?}"
                );
                self.turn();
                if self.encoder.submitted() != submitted {
                    (submitted, still_since) = (self.encoder.submitted(), Instant::now());
                }
            }
            assert_eq!(
                self.shown(),
                Some(self.painted),
                "change {change}: the fixture is not shown on the primary display"
            );
        }

        /// Repaints the window in the other colour, without waiting for the compositor.
        fn flip(&mut self) {
            // SAFETY: the window is open.
            unsafe { rdx_fixture_flip(self.window) };
            self.painted = if self.painted == RED { BLUE } else { RED };
        }

        /// Turns for up to a second until the encoder shows the window as last painted.
        fn shows_painted(&mut self) -> Option<[u8; 4]> {
            let deadline = Instant::now() + Duration::from_secs(1);
            while self.shown() != Some(self.painted) && Instant::now() < deadline {
                self.turn();
            }
            self.shown()
        }
    }

    #[cfg(feature = "test-input")]
    impl Drop for EncodedWindow {
        fn drop(&mut self) {
            // SAFETY: the window and the handle are open and not used again.
            unsafe {
                rdx_fixture_close(self.window);
                rdx_capture_close(self.handle);
            }
        }
    }

    /// A change of a screen that was still reaches the Direct encoder, also one made just
    /// before capture next asks for a frame. Capture looks at a still screen through GDI
    /// every 250 ms, and such a look can see a change before Desktop Duplication reports it.
    /// That alone must not turn capture to GDI, which never feeds the encoder: the step 5
    /// A/B run's Direct picture stopped changing for good after 13-15 s on a still pattern,
    /// while frames went on being presented.
    #[test]
    #[cfg(feature = "test-input")]
    #[ignore = "needs desktop capture, the hardware encoder and a still primary display (session 1)"]
    fn a_change_after_a_still_stretch_reaches_the_encoder() {
        let mut capture = EncodedWindow::open();
        for change in 1..=3 {
            // Only frames that Desktop Duplication delivers reach the encoder.
            capture.wait_still(change);
            // Capture's next look through GDI is due by now.
            thread::sleep(Duration::from_millis(300));
            capture.flip();
            // At once, before the compositor shows the change to Desktop Duplication.
            capture.turn();
            assert_eq!(
                capture.shows_painted(),
                Some(capture.painted),
                "change {change}: the encoder still shows the picture from before the change"
            );
        }
    }

    /// While an encoder is attached, a duplication that missed a change is recreated instead
    /// of leaving it for GDI. That holds only if a new duplication's first frame reaches the
    /// encoder by itself on a still screen, showing the desktop as it is now.
    #[test]
    #[cfg(feature = "test-input")]
    #[ignore = "needs desktop capture, the hardware encoder and a still primary display (session 1)"]
    fn a_recreated_duplication_gives_the_encoder_the_screen_as_it_is_now() {
        let mut capture = EncodedWindow::open();
        for change in 1..=3 {
            capture.wait_still(change);
            capture.flip();
            // Painted and composed while capture does not look: the old duplication never
            // hands the change over.
            // SAFETY: pumps this thread's messages, which paint the fixture.
            unsafe { rdx_fixture_pump(200) };
            let (mut width, mut height, mut left, mut top) = (0, 0, 0, 0);
            // SAFETY: the handle is open and the out pointers are valid for the call.
            let recovered = unsafe {
                rdx_capture_recover(
                    capture.handle,
                    ptr::null(),
                    &mut width,
                    &mut height,
                    &mut left,
                    &mut top,
                )
            };
            assert_eq!(recovered, 0, "change {change}: duplication recreated");
            assert_eq!(
                capture.shows_painted(),
                Some(capture.painted),
                "change {change}: the new duplication's first frame did not reach the encoder"
            );
        }
    }

    /// A display switch counts as shown only once a frame of the duplication made for it went
    /// to the encoder, within the switch's 1.5 s bound. Desktop Duplication can deliver no
    /// frame at all for a screen that stays still (on the PC a probe of all three outputs got
    /// none in 3 s), so a duplication made anew on a still screen must feed the encoder its
    /// picture by itself: re-pointing to the shown output after a mode change failed for that.
    #[test]
    #[cfg(feature = "test-input")]
    #[ignore = "needs desktop capture, the hardware encoder and a still primary display (session 1)"]
    fn a_duplication_made_anew_on_a_still_screen_feeds_the_encoder_its_picture() {
        let mut capture = EncodedWindow::open();
        for change in 1..=3 {
            capture.flip();
            assert_eq!(capture.shows_painted(), Some(capture.painted));
            capture.wait_still(change);
            let since_us = crate::direct_encoder::host_time_us();
            let (mut width, mut height, mut left, mut top) = (0, 0, 0, 0);
            // SAFETY: the handle is open and the out pointers are valid for the call.
            let recovered = unsafe {
                rdx_capture_recover(
                    capture.handle,
                    ptr::null(),
                    &mut width,
                    &mut height,
                    &mut left,
                    &mut top,
                )
            };
            assert_eq!(recovered, 0, "change {change}: duplication recreated");
            let deadline = Instant::now() + Duration::from_millis(500);
            let mut is_fed = false;
            while !is_fed && Instant::now() < deadline {
                capture.turn();
                // SAFETY: the handle is open.
                is_fed = unsafe { rdx_capture_fed(capture.handle) } == 1;
            }
            assert!(
                is_fed,
                "change {change}: no frame of the new duplication reached the encoder"
            );
            let newest = capture
                .encoder
                .copy_newest()
                .expect("the encoder's picture");
            assert!(
                newest.capture_us >= since_us,
                "change {change}: the encoder holds a picture from before the new duplication"
            );
            assert_eq!(
                capture.shown(),
                Some(capture.painted),
                "change {change}: the new duplication's picture is not the screen"
            );
        }
    }

    /// Every change of the screen wakes the follower `on_frame` names, from the capture worker,
    /// so that a guest's session sends on new frames rather than on a tick; once taken back,
    /// nothing wakes it.
    #[test]
    #[cfg(feature = "test-input")]
    #[ignore = "needs desktop capture (session 1)"]
    fn every_new_frame_wakes_the_frame_follower() {
        use std::sync::atomic::AtomicUsize;
        crate::enable_per_monitor_dpi().expect("DPI awareness");
        let mut capture = Capture::start(30).expect("desktop capture");
        let feed = capture.direct_feed();
        let woken = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&woken);
        feed.on_frame(Some(Arc::new(move || {
            count.fetch_add(1, Ordering::AcqRel);
        })));
        // SAFETY: the fixture's calls take the window they made, which stays open until closed.
        let window = unsafe { rdx_fixture_open() };
        assert!(!window.is_null(), "the fixture window");
        // SAFETY: as above.
        unsafe {
            rdx_fixture_raise(window);
            rdx_fixture_pump(100);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut flips = 0;
        while woken.load(Ordering::Acquire) < 3 && Instant::now() < deadline {
            // SAFETY: as above.
            unsafe {
                rdx_fixture_flip(window);
                rdx_fixture_pump(50);
            }
            flips += 1;
        }
        let while_followed = woken.load(Ordering::Acquire);
        feed.on_frame(None);
        // A turn of the worker that read the follower before it was taken back may still wake it.
        thread::sleep(Duration::from_millis(100));
        let taken_back = woken.load(Ordering::Acquire);
        for _ in 0..3 {
            // SAFETY: as above.
            unsafe {
                rdx_fixture_flip(window);
                rdx_fixture_pump(50);
            }
        }
        let after = woken.load(Ordering::Acquire);
        // SAFETY: the window is open and not used again.
        unsafe { rdx_fixture_close(window) };
        capture.stop().expect("capture stop");
        assert!(
            while_followed >= 3,
            "{while_followed} wakes for {flips} changes"
        );
        assert_eq!(after, taken_back, "no wake once taken back");
    }

    #[test]
    #[ignore = "needs desktop capture and the hardware encoder (session 1)"]
    fn refreshes_encode_promptly_while_capture_waits_for_a_still_screen() {
        use crate::direct_encoder::{Backend, Codec, EncoderSettings, DEFAULT_RATE_CONTROL};
        let mut capture = Capture::start(30).expect("desktop capture");
        capture
            .next(Duration::from_secs(2))
            .unwrap()
            .expect("the first frame");
        let (outputs_in, outputs) = mpsc::channel();
        let outputs_in = Mutex::new(outputs_in);
        let encoder = Arc::new(
            DirectEncoder::new(
                EncoderSettings {
                    bitrate_bps: 20_000_000,
                    expected_fps: 60,
                    max_qp: 36,
                    rate_control: DEFAULT_RATE_CONTROL,
                    codec: Codec::H264,
                    backend: Backend::Hardware,
                },
                Box::new(move |_| {
                    let _ = outputs_in.lock().unwrap().send(Instant::now());
                }),
                Box::new(|_| {}),
                Box::new(|| true),
            )
            .unwrap(),
        );
        let feed = capture.direct_feed();
        feed.set_pixels_wanted(false);
        feed.attach_encoder(Some(Arc::clone(&encoder)));
        encoder.set_running(true);
        outputs
            .recv_timeout(Duration::from_secs(2))
            .expect("the key frame");
        // Captures that arrive meanwhile are encoded too; only the refreshes' own outputs count.
        let mut waits = Vec::new();
        for _ in 0..12 {
            thread::sleep(Duration::from_millis(50));
            while outputs.try_recv().is_ok() {}
            let asked = Instant::now();
            encoder.refresh(false);
            let output = outputs
                .recv_timeout(Duration::from_secs(1))
                .expect("a refresh output");
            waits.push(output.saturating_duration_since(asked));
        }
        waits.sort();
        feed.attach_encoder(None);
        capture.stop().unwrap();
        assert!(
            waits[waits.len() / 2] < 20 * MS,
            "refresh to output while capture waits: {waits:?}"
        );
    }

    #[test]
    fn nothing_is_copied_while_webrtc_video_is_paused_and_resuming_replays_nothing() {
        let start = Instant::now();
        let mut pacing = PixelPacing::new(30, start);
        pacing.want(false);
        assert!(!pacing.due(start));
        pacing.arrived(false, start);
        assert!(!pacing.catch_up(start + 100 * MS));
        assert_eq!(pacing.acquire_wait_ms(start), ACQUIRE_WAIT_MS);
        pacing.want(true);
        assert!(pacing.due(start + 100 * MS));
        assert!(
            !pacing.catch_up(start + 100 * MS),
            "the resume frame comes from the encoder"
        );
    }

    const SIMULATED_ACQUIRE: Duration = Duration::from_micros(200);
    const WAKE_LATE: Duration = Duration::from_micros(500);
    const SIMULATED_RUN: Duration = Duration::from_secs(10);

    /// A display that presents a new frame every `period` from `first` on, answering
    /// acquires the way `rdx_capture_next_direct` and `rdx_capture_copy_latest` do: an
    /// acquire takes [`SIMULATED_ACQUIRE`] and a CPU copy `copy_cost` more.
    struct ChangingScreen {
        first: Instant,
        period: Duration,
        copy_cost: Duration,
        next_frame: u32,
        newest_presented: Option<Instant>,
        /// Answers "no new frame" without waiting, as GDI capture does between its probes.
        misses_at_once: bool,
    }

    impl ChangingScreen {
        fn new(first: Instant, period: Duration, copy_cost: Duration) -> Self {
            Self {
                first,
                period,
                copy_cost,
                next_frame: 0,
                newest_presented: None,
                misses_at_once: false,
            }
        }

        fn presented_at(&self, frame: u32) -> Instant {
            self.first + self.period * frame
        }

        fn take(&mut self, frame: u32) {
            self.next_frame = frame + 1;
            self.newest_presented = Some(self.presented_at(frame));
        }

        /// Returns the call's result, whether pixels were copied, and when it returned.
        fn acquire(&mut self, at: Instant, wait_ms: u32, copy: bool) -> (i32, bool, Instant) {
            let cost = SIMULATED_ACQUIRE + if copy { self.copy_cost } else { Duration::ZERO };
            if at >= self.first {
                let latest = ((at - self.first).as_nanos() / self.period.as_nanos()) as u32;
                if latest >= self.next_frame {
                    self.take(latest);
                    return (0, copy, at + cost);
                }
            }
            let arrival = self.presented_at(self.next_frame);
            if self.misses_at_once {
                return (1, false, at + SIMULATED_ACQUIRE);
            }
            if arrival <= at + Duration::from_millis(wait_ms.into()) {
                self.take(self.next_frame);
                return (0, copy, arrival + cost);
            }
            (1, false, at + Duration::from_millis(wait_ms.into()))
        }
    }

    /// What a simulated capture delivered.
    struct Delivered {
        /// Calls to `rdx_capture_next_direct`.
        calls: u32,
        /// Frames acquired, each of which the Direct encoder would get.
        acquired: u32,
        /// When WebRTC got each frame.
        copies: Vec<Instant>,
        /// The longest time from a frame's presentation to its copy for WebRTC.
        worst_delay: Duration,
    }

    /// Runs the capture loop's pacing (the calls and timestamps of `Capture::start`'s worker)
    /// against `screen` from `start` for [`SIMULATED_RUN`]. `encoder` is `None` without an
    /// attached encoder and otherwise whether it runs.
    fn simulate(mut screen: ChangingScreen, encoder: Option<bool>, start: Instant) -> Delivered {
        let webrtc_interval = Duration::from_secs_f64(1.0 / 30.0);
        let mut pacing = PixelPacing::new(30, start);
        let mut clock = start;
        let mut delivered = Delivered {
            calls: 0,
            acquired: 0,
            copies: Vec::new(),
            worst_delay: Duration::ZERO,
        };
        while clock < start + SIMULATED_RUN {
            let now = clock;
            let wait = acquire_timeout_ms(
                encoder == Some(true),
                encoder == Some(true),
                pacing.acquire_wait_ms(now),
            );
            let (result, copied, returned) = screen.acquire(now, wait, pacing.due(now));
            clock = returned;
            delivered.calls += 1;
            delivered.acquired += u32::from(result == 0);
            let publish = if result == 0 {
                let publish = copied && pacing.due(now);
                pacing.arrived(publish, clock);
                publish
            } else if pacing.catch_up(clock) {
                clock += screen.copy_cost;
                pacing.taken(clock);
                true
            } else {
                false
            };
            if publish {
                let presented = screen.newest_presented.expect("a copied frame");
                delivered.worst_delay = delivered.worst_delay.max(clock - presented);
                delivered.copies.push(clock);
            }
            let next_sample = next_acquire(
                pacing.next_copy(),
                now,
                result == 0,
                encoder.map(|_| direct_acquire_gap(60)),
                webrtc_interval,
            );
            if next_sample > clock {
                clock = next_sample + WAKE_LATE;
            }
        }
        delivered
    }

    const ENCODER_STATES: [Option<bool>; 3] = [None, Some(false), Some(true)];
    const COPY_COSTS_US: [u64; 4] = [100, 500, 2_000, 5_000];

    #[test]
    fn webrtc_gets_30_fps_of_a_changing_screen_whatever_the_copy_costs() {
        for encoder in ENCODER_STATES {
            for copy_us in COPY_COSTS_US {
                let start = Instant::now();
                let copy_cost = Duration::from_micros(copy_us);
                let screen = ChangingScreen::new(start, Duration::from_micros(16_667), copy_cost);
                let delivered = simulate(screen, encoder, start);
                let copies = delivered.copies.len();
                assert!(
                    (290..=301).contains(&copies),
                    "encoder {encoder:?}, copy {copy_us} us: WebRTC got {copies} frames in 10 s"
                );
                if encoder.is_some() {
                    let acquired = delivered.acquired;
                    assert!(
                        (590..=601).contains(&acquired),
                        "encoder {encoder:?}, copy {copy_us} us: {acquired} frames in 10 s"
                    );
                }
            }
        }
    }

    #[test]
    fn webrtc_copies_each_occasional_change_as_it_is_presented() {
        for encoder in ENCODER_STATES {
            for copy_us in COPY_COSTS_US {
                for period_ms in [40, 50, 150] {
                    let start = Instant::now();
                    let copy_cost = Duration::from_micros(copy_us);
                    let period = Duration::from_millis(period_ms);
                    let screen = ChangingScreen::new(start, period, copy_cost);
                    let delivered = simulate(screen, encoder, start);
                    let changes = (SIMULATED_RUN.as_millis() / u128::from(period_ms)) as usize;
                    let copies = delivered.copies.len();
                    let case = format!("encoder {encoder:?}, copy {copy_us} us, {period_ms} ms");
                    assert!(
                        (changes..=changes + 1).contains(&copies),
                        "{case}: {copies} of {changes} changes reached WebRTC"
                    );
                    assert!(
                        delivered.worst_delay <= copy_cost + 2 * MS,
                        "{case}: a change waited {:?}",
                        delivered.worst_delay
                    );
                }
            }
        }
    }

    #[test]
    fn webrtc_only_capture_asks_at_most_at_its_rate_when_acquires_return_at_once() {
        let start = Instant::now();
        let mut screen = ChangingScreen::new(start, Duration::from_secs(3_600), 2 * MS);
        screen.misses_at_once = true;
        let calls = simulate(screen, None, start).calls;
        assert!(calls <= 305, "{calls} acquires in 10 s");
    }

    #[test]
    fn a_screen_that_starts_changing_after_an_idle_stretch_gets_at_most_one_extra_copy() {
        let period = Duration::from_micros(16_667);
        for encoder in ENCODER_STATES {
            let start = Instant::now();
            let screen = ChangingScreen::new(start + 500 * MS, period, 2 * MS);
            let copies = simulate(screen, encoder, start).copies;
            for pair in copies.windows(2) {
                assert!(
                    pair[1] - pair[0] >= period,
                    "encoder {encoder:?}: copies {:?} apart",
                    pair[1] - pair[0]
                );
            }
            for (index, first) in copies.iter().enumerate() {
                let within_second = copies[index..]
                    .iter()
                    .take_while(|copy| **copy - *first < Duration::from_secs(1))
                    .count();
                assert!(
                    within_second <= 31,
                    "encoder {encoder:?}: {within_second} in 1 s"
                );
            }
        }
    }

    #[test]
    fn delivered_frame_keeps_its_capture_identity_when_new_frame_arrives() {
        let geometry = Geometry {
            width: 1,
            height: 1,
            left: 0,
            top: 0,
        };
        let at = Instant::now();
        let frame = |sequence| BgraFrame {
            geometry,
            sequence,
            captured_at: at,
            pixels: vec![0; 4],
        };
        let mut first = PublicIdentity::default();
        first.session_id = 1;
        let mut second = first;
        second.session_id = 2;
        let mut slot = Slot {
            frame: Some((frame(1), first)),
            delivered: None,
            ended: None,
        };
        let taken = slot.take_frame().unwrap();
        slot.frame = Some((frame(2), second));
        assert_eq!(taken.sequence, 1);
        assert_eq!(slot.delivered.unwrap().2.session_id, 1);
        assert_eq!(slot.take_frame().unwrap().sequence, 2);
        assert_eq!(slot.delivered.unwrap().2.session_id, 2);
    }
}
