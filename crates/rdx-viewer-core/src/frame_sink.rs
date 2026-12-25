//! The C frame interface (`include/rdx_frame_sink.h`): frames from a session's Direct
//! attempts, or from a guest session's host in H.264, to a presenter, and the presenter's
//! reports back.
//!
//! A presenter is attached in C, with `rdx_viewer_session_attach_frame_sink`, and that
//! function takes the session as an opaque `rdx_viewer_session *`. [`retain_session`] is the
//! one way to get that pointer for an owner's session: a shell holds its `Arc<ViewerSession>`,
//! takes a handle from it and passes the handle to the C side. A guest session gives its own
//! (`facade::GuestSession::presenter_port`, `crate::guest::Video`), which the same functions
//! take. The structs below mirror the header's, which a test compiles and compares.
//!
//! Threads. Every function of a sink is called with the sink's lock held: by the receive
//! thread of the attempt that runs, and by the session's own thread once it let go of that
//! attempt. So a sink is never in two calls at once, an attempt's calls come in order with
//! its frames, and detaching returns only when no call is running. The reports take another
//! lock, which no sink call is made under: a presenter may wait in `attempt_began` for a
//! report it is still making.

use crate::clock;
use crate::facade::ViewerSession;
use crate::guest::Video;
use rdx_direct_media::viewer::{DmFrame, ViewerEndpoint};
use rdx_direct_media::{CodecSet, VideoCodec};
use rdx_input::displays::is_at_or_after;
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};

pub const RDX_FRAME_SINK_ABI_VERSION: u32 = 2;
pub const RDX_FRAME_KEY: u32 = 1;
pub const RDX_FRAME_RECOVERY: u32 = 2;
/// The scaling filters `set_filter` takes. The core calls it before the next frame once the
/// session's filter differs from the one the presenter was last given, which for a sink just
/// attached is `auto`.
pub const RDX_FRAME_FILTER_AUTO: u32 = 0;
pub const RDX_FRAME_FILTER_BILINEAR: u32 = 1;
pub const RDX_FRAME_FILTER_SHARP: u32 = 2;
/// A frame's codec, by its id on the wire; `rdx_frame_sink.decoders` holds bit (id − 1) of
/// each codec a presenter decodes.
pub const RDX_FRAME_CODEC_H264: u32 = 1;
pub const RDX_FRAME_CODEC_HEVC: u32 = 2;
pub const RDX_FRAME_CODEC_AV1: u32 = 3;
pub const RDX_FRAME_CODEC_HEVC_444: u32 = 5;

/// `rdx_viewer_session` of the header: opaque, never made or read on the C side.
#[repr(C)]
pub struct RdxViewerSession {
    _opaque: [u8; 0],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HandleState {
    Retained,
    Attaching,
    Attached,
    Detaching,
    Detached,
}

/// What a retained handle names: an owner's session, whose frames are its Direct attempts', or
/// a guest session's video.
#[derive(Clone)]
enum Port {
    Session(Arc<ViewerSession>),
    Guest(Arc<Video>),
}

impl Port {
    /// Attaches `sink`. False when there is one already.
    fn attach(&self, sink: RdxFrameSink) -> bool {
        match self {
            Self::Session(session) => session.frame_path().attach(sink),
            Self::Guest(video) => video.attach(sink),
        }
    }

    fn detach(&self) {
        match self {
            Self::Session(session) => session.frame_path().detach(),
            Self::Guest(video) => video.detach(),
        }
    }
}

struct RetainedSession {
    port: Port,
    state: HandleState,
}

#[derive(Default)]
struct SessionHandles {
    last: usize,
    retained: HashMap<usize, RetainedSession>,
}

static SESSION_HANDLES: LazyLock<Mutex<SessionHandles>> = LazyLock::new(Mutex::default);
static HANDLES_CHANGED: Condvar = Condvar::new();

/// `rdx_frame` of the header.
#[repr(C)]
pub struct RdxFrame {
    pub struct_size: u32,
    pub frame_id: u32,
    pub flags: u32,
    pub layout_gen: u16,
    pub codec: u16,
    pub data: *const u8,
    pub length: usize,
    pub has_host_times: i32,
    pub clock_error_us: u32,
    pub capture_us: i64,
    pub encoded_us: i64,
    pub sent_first_us: i64,
    pub sent_last_us: i64,
    pub recv_first_us: i64,
    pub recv_last_us: i64,
    pub complete_us: i64,
}

/// `rdx_frame_reports` of the header.
#[repr(C)]
pub struct RdxFrameReports {
    pub struct_size: u32,
    pub context: *mut c_void,
    pub decoded: Option<unsafe extern "C" fn(*mut c_void, u32, i64, i32, u32, u32)>,
    pub presented: Option<unsafe extern "C" fn(*mut c_void, u32, i64, i64)>,
    pub decode_failed: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    pub decode_stalled: Option<unsafe extern "C" fn(*mut c_void)>,
    pub request_keyframe: Option<unsafe extern "C" fn(*mut c_void, u32, u32)>,
    /// Belongs to no attempt: see [`FramePath::display_refresh_hz`].
    pub display_refresh_hz: Option<unsafe extern "C" fn(*mut c_void, u32)>,
}

/// `rdx_frame_sink` of the header.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct RdxFrameSink {
    pub struct_size: u32,
    pub sink: *mut c_void,
    pub frame: Option<unsafe extern "C" fn(*mut c_void, *const RdxFrame)>,
    pub sample: Option<unsafe extern "C" fn(*mut c_void, u32, f64, f64, f64, f64, *mut f64) -> i32>,
    pub attached: Option<unsafe extern "C" fn(*mut c_void, *const RdxFrameReports)>,
    pub attempt_began: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    pub attempt_presenting: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    pub attempt_ended: Option<unsafe extern "C" fn(*mut c_void, u32, u32)>,
    pub set_filter: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    pub decoders: u32,
}

/// The session as the C frame interface names it.
///
/// The handle holds a reference of its own, so it stays good whatever becomes of the
/// caller's `Arc`: a shell whose holder is collected at no known time cannot leave a
/// presenter with a dangling session. Every handle is given back once, with
/// [`release_session`], after the presenter was detached.
pub fn retain_session(session: &Arc<ViewerSession>) -> *mut RdxViewerSession {
    retain(Port::Session(Arc::clone(session)))
}

/// A guest session's handle, which holds its video as [`retain_session`] holds a session.
pub(crate) fn retain_guest(video: &Arc<Video>) -> *mut RdxViewerSession {
    retain(Port::Guest(Arc::clone(video)))
}

fn retain(port: Port) -> *mut RdxViewerSession {
    let mut handles = locked(&SESSION_HANDLES);
    let Some(handle) = handles.last.checked_add(1) else {
        return std::ptr::null_mut();
    };
    handles.last = handle;
    handles.retained.insert(
        handle,
        RetainedSession {
            port,
            state: HandleState::Retained,
        },
    );
    // Tokens are never dereferenced or reused, so a stale port cannot name a later session.
    handle as *mut RdxViewerSession
}

/// Gives back a handle from [`retain_session`]. The session ends when this was its last
/// reference. A handle not detached, null or already released is refused and does nothing.
///
/// # Safety
///
/// No pointer is dereferenced. Kept unsafe for the Rust shell's existing interface.
pub unsafe fn release_session(handle: *mut RdxViewerSession) {
    let _ = rdx_viewer_session_release_presenter_port(handle);
}

/// The clock a presenter stamps with (`rdx_viewer_now_us`), for a Rust shell that fills a
/// presenter's callbacks itself.
pub fn now_us() -> i64 {
    clock::now_us()
}

/// A presenter's sink as it was attached.
#[derive(Clone, Copy)]
struct Sink(RdxFrameSink);

// SAFETY: the header's contract makes the sink callable from the core's threads, one call
// at a time, which the slot's lock holds to.
unsafe impl Send for Sink {}

/// The attempt a sink was told of and has not been told the end of.
#[derive(Clone, Copy)]
struct Told {
    attempt: u32,
    is_presenting: bool,
}

#[derive(Default)]
struct Slot {
    sink: Option<Sink>,
    told: Option<Told>,
    /// The reports struct handed to the sink. Its context is the `FramePath` it lives in.
    handed: Option<Box<Handed>>,
    /// The filter the sink was last given; a sink keeps `auto` until it is given one.
    filter: u32,
}

struct Handed(RdxFrameReports);

// SAFETY: the struct holds function pointers and a pointer to the `FramePath` it lives in,
// which is only read through.
unsafe impl Send for Handed {}

/// How many of the newest frames keep their times for the reports' stage times.
const FRAME_TIMES: usize = 64;
/// A frame the presenter decoded and has not reported presented counts as shown this long
/// after its decode (the display-switch design, section 4, step 3).
const DECODED_SHOWN_US: i64 = 50_000;
/// How many picture-delay samples wait for the next statistics sample: 250 ms of frames at
/// 240 fps is 60, so this holds the samples of a stalled session thread without growing.
const DELAY_SAMPLES: usize = 512;

/// What the core keeps of a frame it gave the sink, for the reports measured from it.
struct FrameTime {
    frame_id: u32,
    /// The Direct `layout_gen` the frame carried.
    layout_gen: u16,
    complete_us: i64,
    /// When the presenter reported it decoded, for its time from decoded to presented.
    decoded_us: Option<i64>,
    /// (capture time on the viewer clock, the bound on that clock's error), when the host
    /// stamped the frame.
    capture: Option<(i64, u32)>,
}

/// One presented frame's time from capture to display, on the viewer clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DelaySample {
    pub delay_us: u32,
    pub clock_error_us: u32,
}

/// What a presenter's reports reach.
#[derive(Default)]
struct Reports {
    /// The attempt that runs and its endpoint, which the session's thread alone puts here
    /// and takes away: once it took one away, no report holds it or can come to.
    running: Option<(u32, Arc<ViewerEndpoint>)>,
    /// The attempt the sink was last told the beginning of. A report reaches the running
    /// endpoint only while it is that attempt's, and is dropped otherwise: a presenter
    /// still reporting on the attempt before must not move this one.
    told: Option<u32>,
    /// The newest frames given to the sink.
    times: VecDeque<FrameTime>,
    /// Delays of frames presented since the statistics were last sampled.
    delays: Vec<DelaySample>,
    /// Since the last QUALITY_REQUEST report: each visible frame's time from complete to
    /// decoded, and each presented frame's from decoded to presented, in microseconds.
    stages: Stages,
    picture: Picture,
    /// The newest pictures shown, across the session's attempts.
    shown: Shown,
}

/// The newest `layout_gen`s the presenter showed, for the host's display switch: kept across
/// attempts, since a switch can outlast the attempt it began in.
#[derive(Clone, Copy, Default)]
struct Shown {
    /// The newest one of a frame presented, or of one that has nowhere to be seen: decoded
    /// while the presenter's layer is hidden, or given no presenter at all.
    presented: Option<u16>,
    /// The newest one decoded, and when the first of its frames was, on the core's clock.
    decoded: Option<(u16, i64)>,
}

impl Shown {
    fn presented(&mut self, layout_gen: u16) {
        if self
            .presented
            .is_none_or(|newest| is_at_or_after(layout_gen, newest))
        {
            self.presented = Some(layout_gen);
        }
    }

    fn decoded(&mut self, layout_gen: u16, at_us: i64) {
        let is_newer = self
            .decoded
            .is_none_or(|(newest, _)| layout_gen != newest && is_at_or_after(layout_gen, newest));
        if is_newer {
            self.decoded = Some((layout_gen, at_us));
        }
    }

    /// Whether a frame at or after `layout_gen` was shown by `now_us`: presented, or decoded
    /// at least [`DECODED_SHOWN_US`] before.
    fn has_shown(&self, layout_gen: u16, now_us: i64) -> bool {
        let is_presented = self
            .presented
            .is_some_and(|newest| is_at_or_after(newest, layout_gen));
        let is_decoded_long_enough = self.decoded.is_some_and(|(newest, at_us)| {
            is_at_or_after(newest, layout_gen) && now_us.saturating_sub(at_us) >= DECODED_SHOWN_US
        });
        is_presented || is_decoded_long_enough
    }
}

/// The stage times a QUALITY_REQUEST's receive report takes its percentiles of.
#[derive(Default)]
pub(crate) struct Stages {
    pub decode_us: Vec<u32>,
    pub present_us: Vec<u32>,
}

impl Stages {
    pub(crate) fn clear(&mut self) {
        self.decode_us.clear();
        self.present_us.clear();
    }
}

/// Keeps `value` in `samples` while they are fewer than [`DELAY_SAMPLES`].
fn bounded_push(samples: &mut Vec<u32>, value: Option<u32>) {
    if let Some(value) = value.filter(|_| samples.len() < DELAY_SAMPLES) {
        samples.push(value);
    }
}

/// What the reports say of the picture, for the session's stats.
#[derive(Clone, Copy, Default)]
pub(crate) struct Picture {
    pub width: u32,
    pub height: u32,
    pub receive_to_decode_us: Option<u32>,
    pub receive_to_present_us: Option<u32>,
    /// `decoded` reports since the session started, hidden frames excluded: a hidden frame
    /// is never meant to be presented, so it is not one that failed to be.
    pub decoded: u64,
}

/// One session's frame path: the attached sink, and where its reports go.
#[cfg_attr(not(feature = "development"), derive(Default))]
pub(crate) struct FramePath {
    slot: Mutex<Slot>,
    reports: Mutex<Reports>,
    /// `presented` reports since the session started.
    presented: AtomicU64,
    /// `decoded` reports of visible frames since the session started.
    decoded: AtomicU64,
    /// The refresh rate of the presenter's display in Hz, as the quality report carries it:
    /// 0 while no sink is attached or the presenter has not said. Not an attempt's: it
    /// holds across attempts, so it is not read through the reports' attempt check.
    display_refresh_hz: AtomicU8,
    /// The filter the session asks for, an `RDX_FRAME_FILTER_*`. It is given to the sink
    /// on its way to the next frame, under the sink's lock: a facade call that sets it never
    /// waits for a presenter.
    filter: AtomicU32,
    /// `rdx_frame_sink.decoders` of the attached sink, 0 while none is attached.
    decoders: AtomicU32,
    /// The frames given to the sink, with their stage times.
    #[cfg(feature = "development")]
    ledger: Arc<crate::ledger::Ledger>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

const ATTEMPT_RUNNING: u32 = 0;
const ATTEMPT_PRESENTING: u32 = 1;
const ATTEMPT_ENDED: u32 = 2;

impl FramePath {
    #[cfg(feature = "development")]
    pub(crate) fn with_ledger(ledger: Arc<crate::ledger::Ledger>) -> Self {
        Self {
            slot: Mutex::default(),
            reports: Mutex::default(),
            presented: AtomicU64::default(),
            decoded: AtomicU64::default(),
            display_refresh_hz: AtomicU8::default(),
            filter: AtomicU32::new(RDX_FRAME_FILTER_AUTO),
            decoders: AtomicU32::default(),
            ledger,
        }
    }

    /// Asks the presenter for the mean luma of `rect` (fractions of the picture) in frame
    /// `frame_id` of `attempt`, which must be the attempt the sink was last told of. None
    /// where the presenter has no `sample`, or cannot say.
    ///
    /// Like every sink function it runs under the sink's lock, so frame delivery and the end
    /// of an attempt wait for it: a presenter's `sample` has to be a mean over a buffer it
    /// keeps, not a readback, or the probe distorts the latency it measures.
    #[cfg(feature = "development")]
    pub(crate) fn sample(
        &self,
        attempt: u32,
        frame_id: u32,
        rect: (f64, f64, f64, f64),
    ) -> Option<f64> {
        let slot = locked(&self.slot);
        let Sink(sink) = slot.sink?;
        if slot.told.map(|told| told.attempt) != Some(attempt) {
            return None;
        }
        let sample = sink.sample?;
        let mut luma = 0.0;
        // SAFETY: the sink's own function and pointer, called under the sink's lock like
        // every other; `luma` lives for the call.
        let status = catch_unwind(AssertUnwindSafe(|| unsafe {
            sample(
                sink.sink, frame_id, rect.0, rect.1, rect.2, rect.3, &mut luma,
            )
        }));
        matches!(status, Ok(0)).then_some(luma)
    }

    /// Runs `call` on the endpoint the reports reach, while that attempt runs.
    #[cfg(feature = "development")]
    pub(crate) fn on_running(&self, call: impl FnOnce(&ViewerEndpoint)) {
        if let Some((_, endpoint)) = &locked(&self.reports).running {
            call(endpoint);
        }
    }

    pub(crate) fn presented(&self) -> u64 {
        self.presented.load(Ordering::Relaxed)
    }

    /// Whether the presenter has shown a frame whose `layout_gen` is at or after
    /// `layout_gen`, by `now_us` on the core's clock: at its `presented` report, 50 ms after
    /// its `decoded` report, or at a decode while its layer is hidden.
    pub(crate) fn has_shown(&self, layout_gen: u16, now_us: i64) -> bool {
        locked(&self.reports).shown.has_shown(layout_gen, now_us)
    }

    /// Clears the highest `layout_gen` recorded as shown, for a signaling rejoin whose new
    /// session restarts `layout_gen` from the beginning.
    pub(crate) fn reset_shown(&self) {
        locked(&self.reports).shown = Shown::default();
    }

    /// The refresh rate of the display the presenter shows on, 0 when unknown.
    pub(crate) fn display_refresh_hz(&self) -> u8 {
        self.display_refresh_hz.load(Ordering::Relaxed)
    }

    /// What the reports say of the picture. It changes nothing: the probe reads it too.
    pub(crate) fn picture(&self) -> Picture {
        Picture {
            decoded: self.decoded.load(Ordering::Relaxed),
            ..locked(&self.reports).picture
        }
    }

    /// Moves the delays of the frames presented since the last call to the end of `out`.
    /// Appending leaves the buffer's capacity here, so a report does not allocate after the
    /// first ones.
    pub(crate) fn drain_delays(&self, out: &mut Vec<DelaySample>) {
        out.append(&mut locked(&self.reports).delays);
    }

    /// Moves the stage times of the frames since the last call to the end of `out`'s.
    pub(crate) fn drain_stages(&self, out: &mut Stages) {
        let mut reports = locked(&self.reports);
        out.decode_us.append(&mut reports.stages.decode_us);
        out.present_us.append(&mut reports.stages.present_us);
    }

    /// What an attempt offers to decode (docs/direct.md §3.3): the codecs the attached sink
    /// says it decodes, and H.264 always, which every presenter decodes. Bits that name no
    /// codec are ignored.
    pub(crate) fn decoders(&self) -> CodecSet {
        let bits = self.decoders.load(Ordering::Acquire);
        VideoCodec::ALL
            .into_iter()
            .filter(|codec| bits & (1 << (codec.id() - 1)) != 0)
            .fold(CodecSet::H264_ONLY, CodecSet::with)
    }

    /// The presenter is to draw with `filter` (an `RDX_FRAME_FILTER_*`) from the next frame.
    pub(crate) fn set_filter(&self, filter: u32) {
        self.filter.store(filter, Ordering::Release);
    }

    /// Attaches `sink`. False when there is one already.
    fn attach(self: &Arc<Self>, sink: RdxFrameSink) -> bool {
        let mut slot = locked(&self.slot);
        if slot.sink.is_some() {
            return false;
        }
        slot.sink = Some(Sink(sink));
        slot.told = None;
        slot.filter = RDX_FRAME_FILTER_AUTO;
        self.decoders.store(sink.decoders, Ordering::Release);
        // Before the sink can say: the display of a sink that was attached here before is
        // not this one's.
        self.display_refresh_hz.store(0, Ordering::Relaxed);
        let reports = slot.handed.insert(Box::new(Handed(RdxFrameReports {
            struct_size: size_of::<RdxFrameReports>() as u32,
            context: Arc::as_ptr(self).cast_mut().cast(),
            decoded: Some(report_decoded),
            presented: Some(report_presented),
            decode_failed: Some(report_decode_failed),
            decode_stalled: Some(report_decode_stalled),
            request_keyframe: Some(report_request_keyframe),
            display_refresh_hz: Some(report_display_refresh_hz),
        })));
        if let Some(attached) = sink.attached {
            // SAFETY: the sink's own function with the sink's own pointer; the reports
            // live in this `FramePath` until the next attach replaces them.
            unsafe { attached(sink.sink, &reports.0) };
        }
        true
    }

    /// Detaches the sink. When this returns no sink function is running and none is called
    /// again, and reports reach nothing.
    fn detach(&self) {
        let mut slot = locked(&self.slot);
        slot.sink = None;
        slot.told = None;
        locked(&self.reports).told = None;
        self.decoders.store(0, Ordering::Release);
        // A presenter that is gone shows on no display the host should size for.
        self.display_refresh_hz.store(0, Ordering::Relaxed);
    }

    /// One frame of `attempt`, on its receive thread.
    fn frame(&self, attempt: &AttemptFrames, frame: &DmFrame<'_>) {
        let mut slot = locked(&self.slot);
        // The session let go of the attempt while this frame was on its way.
        if attempt.state.load(Ordering::Acquire) == ATTEMPT_ENDED {
            return;
        }
        let Some(Sink(sink)) = slot.sink else {
            // Without a presenter nothing is seen, so nothing waits to be.
            locked(&self.reports).shown.presented(frame.layout_gen);
            return;
        };
        self.tell_began(&mut slot, sink, attempt);
        let filter = self.filter.load(Ordering::Acquire);
        if filter != slot.filter {
            slot.filter = filter;
            if let Some(set_filter) = sink.set_filter {
                // SAFETY: the sink's own function and pointer.
                unsafe { set_filter(sink.sink, filter) };
            }
        }
        let host = frame.host_times;
        {
            let mut reports = locked(&self.reports);
            if reports.times.len() >= FRAME_TIMES {
                reports.times.pop_front();
            }
            reports.times.push_back(FrameTime {
                frame_id: frame.frame_id,
                layout_gen: frame.layout_gen,
                complete_us: frame.complete_us,
                decoded_us: None,
                capture: host.map(|host| (host.capture_us, host.clock_error_us)),
            });
        }
        let key = if frame.key { RDX_FRAME_KEY } else { 0 };
        let recovery = if frame.recovery {
            RDX_FRAME_RECOVERY
        } else {
            0
        };
        #[cfg(feature = "development")]
        self.ledger.delivered(attempt.id, frame, clock::now_us());
        let c_frame = RdxFrame {
            struct_size: size_of::<RdxFrame>() as u32,
            frame_id: frame.frame_id,
            flags: key | recovery,
            layout_gen: frame.layout_gen,
            codec: frame.codec.id().into(),
            data: frame.data.as_ptr(),
            length: frame.data.len(),
            has_host_times: i32::from(host.is_some()),
            clock_error_us: host.map_or(0, |host| host.clock_error_us),
            capture_us: host.map_or(0, |host| host.capture_us),
            encoded_us: host.map_or(0, |host| host.encoded_us),
            sent_first_us: host.map_or(0, |host| host.sent_first_us),
            sent_last_us: host.map_or(0, |host| host.sent_last_us),
            recv_first_us: frame.recv_first_us,
            recv_last_us: frame.recv_last_us,
            complete_us: frame.complete_us,
        };
        if let Some(deliver) = sink.frame {
            // SAFETY: the sink's own function and pointer; the frame and its bytes live
            // for the call, as the header promises.
            unsafe { deliver(sink.sink, &c_frame) };
        }
    }

    /// Tells the sink of `attempt` before its first frame, and of its presenting once the
    /// sink knows the attempt.
    fn tell_began(&self, slot: &mut Slot, sink: RdxFrameSink, attempt: &AttemptFrames) {
        if slot.told.map(|told| told.attempt) != Some(attempt.id) {
            // An attempt whose end was not told yet ends here, for a reason nobody gave.
            self.tell_ended(slot, sink, 0);
            if let Some(began) = sink.attempt_began {
                // SAFETY: the sink's own function and pointer.
                unsafe { began(sink.sink, attempt.id) };
            }
            // From here the presenter's reports are this attempt's, and so are the frame
            // times they are measured from: frame ids start over with each attempt.
            {
                let mut reports = locked(&self.reports);
                reports.told = Some(attempt.id);
                reports.times.clear();
                reports.delays.clear();
                reports.stages.clear();
            }
            attempt.was_begun.store(true, Ordering::Release);
            slot.told = Some(Told {
                attempt: attempt.id,
                is_presenting: false,
            });
        }
        let is_presenting = attempt.state.load(Ordering::Acquire) == ATTEMPT_PRESENTING;
        if let Some(told) = slot.told.as_mut().filter(|told| !told.is_presenting) {
            if is_presenting {
                told.is_presenting = true;
                if let Some(presenting) = sink.attempt_presenting {
                    // SAFETY: the sink's own function and pointer.
                    unsafe { presenting(sink.sink, attempt.id) };
                }
            }
        }
    }

    /// Tells the sink that the attempt it knows ended, if it knows one, and takes the
    /// reports away from that attempt.
    fn tell_ended(&self, slot: &mut Slot, sink: RdxFrameSink, reason: u32) {
        let Some(told) = slot.told.take() else {
            return;
        };
        locked(&self.reports).told = None;
        if let Some(ended) = sink.attempt_ended {
            // SAFETY: the sink's own function and pointer.
            unsafe { ended(sink.sink, told.attempt, reason) };
        }
    }

    /// `attempt` entered PRESENTING, on its receive thread.
    fn presenting(&self, attempt: &AttemptFrames) {
        let _ = attempt.state.compare_exchange(
            ATTEMPT_RUNNING,
            ATTEMPT_PRESENTING,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        let mut slot = locked(&self.slot);
        let Some(Sink(sink)) = slot.sink else {
            return;
        };
        if slot.told.is_some_and(|told| told.attempt == attempt.id) {
            self.tell_began(&mut slot, sink, attempt);
        }
    }

    /// `attempt` ended with `reason` (a §3.7 code): on its receive thread, or on the
    /// session's thread once that thread is gone. An end the sink was told already is not
    /// told twice, and one of an attempt it never saw a frame of is not told at all.
    fn ended(&self, attempt: &AttemptFrames, reason: u32) {
        attempt.state.store(ATTEMPT_ENDED, Ordering::Release);
        #[cfg(feature = "development")]
        self.ledger.attempt_ended(attempt.id);
        // The lock is not asked for an attempt the sink never heard of: the receive thread
        // of an earlier attempt can hold it for as long as a presenter holds that thread
        // in a frame, and the session's thread must not wait for a presenter.
        if !attempt.was_begun.load(Ordering::Acquire) {
            return;
        }
        let mut slot = locked(&self.slot);
        if slot.told.is_none_or(|told| told.attempt != attempt.id) {
            return;
        }
        match slot.sink {
            Some(Sink(sink)) => self.tell_ended(&mut slot, sink, reason),
            None => slot.told = None,
        }
    }

    /// The session's thread made `endpoint` for attempt `attempt`: reports reach it once
    /// the sink was told that the attempt began.
    pub(crate) fn running(&self, attempt: u32, endpoint: Arc<ViewerEndpoint>) {
        let before = locked(&self.reports).running.replace((attempt, endpoint));
        // Never under the lock: see `stopped_running`.
        drop(before);
    }

    /// The session's thread takes the running endpoint away: when this returns no report
    /// holds it or can come to it. The reference is handed back and never let go of under
    /// the lock: an endpoint that is dropped joins its receive thread, which asks for this
    /// lock on its way out.
    pub(crate) fn stopped_running(&self) -> Option<Arc<ViewerEndpoint>> {
        let running = locked(&self.reports).running.take();
        running.map(|(_, endpoint)| endpoint)
    }

    /// Runs `report` on the endpoint the reports reach, under the reports' lock.
    fn report(&self, report: impl FnOnce(&ViewerEndpoint, &mut Reports)) {
        let mut reports = locked(&self.reports);
        let Some((attempt, endpoint)) = reports.running.clone() else {
            return;
        };
        if reports.told == Some(attempt) {
            report(&endpoint, &mut reports);
        }
    }
}

/// What an attempt's receive thread needs to deliver its frames: made before the endpoint
/// whose callbacks hold it.
pub(crate) struct AttemptFrames {
    pub id: u32,
    path: Arc<FramePath>,
    state: AtomicU32,
    /// The sink was told that the attempt began: set under the sink's lock, by the
    /// attempt's receive thread.
    was_begun: AtomicBool,
}

impl AttemptFrames {
    pub(crate) fn new(id: u32, path: Arc<FramePath>) -> Self {
        Self {
            id,
            path,
            state: AtomicU32::new(ATTEMPT_RUNNING),
            was_begun: AtomicBool::new(false),
        }
    }

    /// The endpoint's frame callback.
    pub(crate) fn frame(&self, frame: &DmFrame<'_>) {
        self.path.frame(self, frame);
    }

    /// The endpoint's event callback saw PRESENTING.
    pub(crate) fn presenting(&self) {
        self.path.presenting(self);
    }

    /// The attempt ended: see [`FramePath::ended`].
    pub(crate) fn ended(&self, reason: u32) {
        self.path.ended(self, reason);
    }

    /// The session lets go of the attempt without waiting for its end to be delivered: no
    /// frame of it reaches the sink from here on. The sink is told with [`Self::ended`]
    /// once the attempt's receive thread is gone.
    pub(crate) fn let_go(&self) {
        self.state.store(ATTEMPT_ENDED, Ordering::Release);
    }
}

/// The `FramePath` a report was made to.
///
/// # Safety
///
/// `context` is the context of a reports struct this module handed out, and the session it
/// belongs to is alive: the header keeps a presenter from reporting once it was detached
/// and its session's handle released.
unsafe fn path_of<'a>(context: *mut c_void) -> Option<&'a FramePath> {
    // SAFETY: by the contract above.
    unsafe { context.cast::<FramePath>().cast_const().as_ref() }
}

/// Runs a report. A panic never crosses into C: it is caught, and the report is lost.
fn reported(context: *mut c_void, report: impl FnOnce(&FramePath)) {
    // SAFETY: `context` came with a report, so it is one this module handed out.
    let Some(path) = (unsafe { path_of(context) }) else {
        return;
    };
    let _ = catch_unwind(AssertUnwindSafe(|| report(path)));
}

/// How long after `frame_id` was complete `at_us` is. `at_us` is a presenter's word: a time
/// that no clock gave has no stage time, and never overflows.
fn stage_us(reports: &Reports, frame_id: u32, at_us: i64) -> Option<u32> {
    let complete_us = frame_time(reports, frame_id)?.complete_us;
    u32::try_from(at_us.checked_sub(complete_us)?).ok()
}

fn frame_time(reports: &Reports, frame_id: u32) -> Option<&FrameTime> {
    reports
        .times
        .iter()
        .rev()
        .find(|time| time.frame_id == frame_id)
}

/// How long after capture a frame was shown, on the viewer clock: the glass time when the
/// presenter knows it, the hand-over to the display otherwise.
///
/// `SessionStats::picture_delay_us` is unsigned, so a delay that comes out negative is
/// clamped to 0 when the clock's error bound allows that much (the frame was shown no
/// earlier than capture, to within what the clocks can tell), and is no sample at all when
/// it does not: it is a clock that is wrong by more than it said, and a 0 would hide that.
/// A delay beyond `u32` microseconds (71 minutes) is no sample either.
fn picture_delay(
    presented_us: i64,
    glass_us: i64,
    capture_us: i64,
    clock_error_us: u32,
) -> Option<u32> {
    let shown_us = if glass_us > 0 { glass_us } else { presented_us };
    let delay_us = shown_us.checked_sub(capture_us)?;
    if delay_us < 0 {
        return (delay_us.unsigned_abs() <= u64::from(clock_error_us)).then_some(0);
    }
    u32::try_from(delay_us).ok()
}

/// Keeps the delay of a presented frame for the next statistics sample, when the host
/// stamped the frame and the delay is one [`picture_delay`] accepts.
fn note_delay(reports: &mut Reports, frame_id: u32, presented_us: i64, glass_us: i64) {
    let Some((capture_us, clock_error_us)) =
        frame_time(reports, frame_id).and_then(|time| time.capture)
    else {
        return;
    };
    let Some(delay_us) = picture_delay(presented_us, glass_us, capture_us, clock_error_us) else {
        return;
    };
    if reports.delays.len() < DELAY_SAMPLES {
        reports.delays.push(DelaySample {
            delay_us,
            clock_error_us,
        });
    }
}

unsafe extern "C" fn report_decoded(
    context: *mut c_void,
    frame_id: u32,
    decoded_us: i64,
    hidden: i32,
    width: u32,
    height: u32,
) {
    reported(context, |path| {
        path.report(|endpoint, reports| {
            if endpoint.decoded(frame_id, decoded_us, hidden != 0).is_ok() {
                if hidden == 0 {
                    path.decoded.fetch_add(1, Ordering::Relaxed);
                }
                reports.picture.width = width;
                reports.picture.height = height;
                let decode_us = stage_us(reports, frame_id, decoded_us);
                reports.picture.receive_to_decode_us = decode_us;
                if hidden == 0 {
                    bounded_push(&mut reports.stages.decode_us, decode_us);
                }
                let time = reports
                    .times
                    .iter_mut()
                    .rev()
                    .find(|time| time.frame_id == frame_id);
                let layout_gen = time.map(|time| {
                    time.decoded_us = Some(decoded_us);
                    time.layout_gen
                });
                // Its own clock's time: a presenter's stamp is its word, not this clock's.
                match (layout_gen, hidden != 0) {
                    (Some(layout_gen), true) => reports.shown.presented(layout_gen),
                    (Some(layout_gen), false) => {
                        reports.shown.decoded(layout_gen, clock::now_us());
                    }
                    (None, _) => {}
                }
                #[cfg(feature = "development")]
                if let Some(attempt) = reports.told {
                    path.ledger
                        .decoded(attempt, frame_id, decoded_us, width, height);
                }
            }
        });
    });
}

unsafe extern "C" fn report_presented(
    context: *mut c_void,
    frame_id: u32,
    presented_us: i64,
    glass_us: i64,
) {
    reported(context, |path| {
        path.report(|endpoint, reports| {
            if endpoint.presented(frame_id, presented_us, glass_us).is_ok() {
                path.presented.fetch_add(1, Ordering::Relaxed);
                reports.picture.receive_to_present_us = stage_us(reports, frame_id, presented_us);
                let present_us = frame_time(reports, frame_id)
                    .and_then(|time| time.decoded_us)
                    .and_then(|decoded_us| presented_us.checked_sub(decoded_us))
                    .and_then(|stage| u32::try_from(stage).ok());
                bounded_push(&mut reports.stages.present_us, present_us);
                note_delay(reports, frame_id, presented_us, glass_us);
                if let Some(time) = frame_time(reports, frame_id) {
                    let layout_gen = time.layout_gen;
                    reports.shown.presented(layout_gen);
                }
                #[cfg(feature = "development")]
                if let Some(attempt) = reports.told {
                    path.ledger
                        .presented(attempt, frame_id, presented_us, glass_us);
                }
            }
        });
    });
}

unsafe extern "C" fn report_decode_failed(context: *mut c_void, frame_id: u32) {
    reported(context, |path| {
        path.report(|endpoint, reports| {
            let _ = endpoint.decode_failed(frame_id);
            #[cfg(feature = "development")]
            if let Some(attempt) = reports.told {
                path.ledger.failed(attempt, frame_id);
            }
            #[cfg(not(feature = "development"))]
            let _ = reports;
        });
    });
}

unsafe extern "C" fn report_decode_stalled(context: *mut c_void) {
    reported(context, |path| {
        path.report(|endpoint, _| {
            let _ = endpoint.decode_stalled();
        });
    });
}

unsafe extern "C" fn report_request_keyframe(context: *mut c_void, frame_id: u32, reason: u32) {
    reported(context, |path| {
        path.report(|endpoint, _| {
            let _ = endpoint.request_keyframe(frame_id, reason);
        });
    });
}

unsafe extern "C" fn report_display_refresh_hz(context: *mut c_void, hz: u32) {
    reported(context, |path| {
        let hz = u8::try_from(hz).unwrap_or(u8::MAX);
        path.display_refresh_hz.store(hz, Ordering::Relaxed);
    });
}

/// `rdx_viewer_session_attach_frame_sink` of the header.
///
/// # Safety
///
/// `sink` is null or points to a readable `rdx_frame_sink` of the size its `struct_size` gives
/// (an older, smaller one is refused unread past that field), whose functions and sink pointer
/// stay good until the sink is detached. Invalid or released session handles are refused.
#[no_mangle]
pub unsafe extern "C" fn rdx_viewer_session_attach_frame_sink(
    session: *mut RdxViewerSession,
    sink: *const RdxFrameSink,
) -> i32 {
    if sink.is_null() {
        return 1;
    }
    // An older caller's struct is smaller than this one, so nothing past `struct_size`, which
    // every version begins with, is read (and no reference to the whole struct is formed)
    // before it says the struct is whole.
    // SAFETY: by this function's contract the pointer is readable for at least `struct_size`.
    let struct_size = unsafe { std::ptr::addr_of!((*sink).struct_size).read_unaligned() };
    if (struct_size as usize) < size_of::<RdxFrameSink>() {
        return 1;
    }
    // SAFETY: by the contract, and `struct_size` says the caller's struct is this one or larger.
    let sink = unsafe { sink.read_unaligned() };
    if sink.frame.is_none() {
        return 1;
    }
    let handle = session as usize;
    let (port, previous) = {
        let mut handles = locked(&SESSION_HANDLES);
        let Some(retained) = handles.retained.get_mut(&handle) else {
            return 1;
        };
        match retained.state {
            HandleState::Retained | HandleState::Detached => {}
            HandleState::Attaching | HandleState::Attached | HandleState::Detaching => return 1,
        }
        let previous = retained.state;
        retained.state = HandleState::Attaching;
        (retained.port.clone(), previous)
    };
    let attached = catch_unwind(AssertUnwindSafe(|| port.attach(sink)));
    let is_attached = matches!(attached, Ok(true));
    let state = match &attached {
        Ok(true) | Err(_) => HandleState::Attached,
        Ok(false) => previous,
    };
    {
        let mut handles = locked(&SESSION_HANDLES);
        if let Some(retained) = handles.retained.get_mut(&handle) {
            retained.state = state;
        }
    }
    HANDLES_CHANGED.notify_all();
    i32::from(!is_attached)
}

/// `rdx_viewer_session_detach_frame_sink` of the header.
///
/// # Safety
///
/// Must not run inside a sink callback, since detach waits for callbacks to return. Invalid
/// or released session handles do nothing.
#[no_mangle]
pub unsafe extern "C" fn rdx_viewer_session_detach_frame_sink(session: *mut RdxViewerSession) {
    let handle = session as usize;
    let port = {
        let mut handles = locked(&SESSION_HANDLES);
        loop {
            let Some(retained) = handles.retained.get_mut(&handle) else {
                return;
            };
            match retained.state {
                HandleState::Detached => return,
                // A handle that attached no sink has none to detach. The session has one
                // sink for all its handles, so the one that is attached is another
                // handle's, and stays: this handle is only marked as done with.
                HandleState::Retained => {
                    retained.state = HandleState::Detached;
                    return;
                }
                HandleState::Attached => {
                    retained.state = HandleState::Detaching;
                    break retained.port.clone();
                }
                HandleState::Attaching | HandleState::Detaching => {
                    // The wait releases the registry lock, including while a sink is called.
                    handles = HANDLES_CHANGED
                        .wait(handles)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            }
        }
    };
    let detached = catch_unwind(AssertUnwindSafe(|| port.detach()));
    {
        let mut handles = locked(&SESSION_HANDLES);
        if let Some(retained) = handles.retained.get_mut(&handle) {
            retained.state = if detached.is_ok() {
                HandleState::Detached
            } else {
                HandleState::Attached
            };
        }
    }
    HANDLES_CHANGED.notify_all();
}

/// Gives back a detached presenter port once. Unknown, released and not-yet-detached
/// handles are refused. The owning reference is dropped after the registry is unlocked.
#[no_mangle]
pub extern "C" fn rdx_viewer_session_release_presenter_port(session: *mut RdxViewerSession) -> i32 {
    let released = catch_unwind(AssertUnwindSafe(|| {
        let retained = {
            let mut handles = locked(&SESSION_HANDLES);
            let handle = session as usize;
            let can_release = handles
                .retained
                .get(&handle)
                .is_some_and(|retained| retained.state == HandleState::Detached);
            if !can_release {
                return false;
            }
            handles.retained.remove(&handle)
        };
        drop(retained);
        true
    }));
    i32::from(!matches!(released, Ok(true)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Resetting `shown` on signaling rejoin clears stale `layout_gen` high-water marks so
    /// the next session does not report `DISPLAY_READY` before a frame of its own arrives.
    #[test]
    fn reset_shown_clears_presented_and_decoded_layout_gen() {
        #[cfg(feature = "development")]
        let path = FramePath::with_ledger(Arc::new(crate::ledger::Ledger::new(None)));
        #[cfg(not(feature = "development"))]
        let path = FramePath::default();
        {
            let mut reports = locked(&path.reports);
            reports.shown.presented(5);
            reports.shown.decoded(6, 0);
        }
        assert!(path.has_shown(2, DECODED_SHOWN_US));
        assert!(path.has_shown(6, DECODED_SHOWN_US));

        path.reset_shown();
        assert!(!path.has_shown(1, DECODED_SHOWN_US));
        assert!(!path.has_shown(2, DECODED_SHOWN_US));
    }

    /// The delay is shown time minus capture time; a negative one is 0 only within the
    /// clock's error, and glass time is preferred where the presenter has it.
    #[test]
    fn picture_delay_clamps_a_negative_delay_only_within_the_clock_error() {
        // (presented, glass, capture, clock error) -> delay
        let cases = [
            ((10_000, 0, 4_000, 500), Some(6_000)),
            // The glass time is the better end of the interval.
            ((10_000, 12_000, 4_000, 500), Some(8_000)),
            // Shown 300 us "before" it was captured, with 500 us of error: 0.
            ((3_700, 0, 4_000, 500), Some(0)),
            ((3_500, 0, 4_000, 500), Some(0)),
            // 600 us before with 500 us of error: the clock is wrong, no sample.
            ((3_400, 0, 4_000, 500), None),
            // Past what a u32 of microseconds holds, or past what an i64 can subtract.
            ((5_000_000_000, 0, 0, 0), None),
            ((i64::MAX, 0, i64::MIN, 0), None),
        ];
        for ((presented, glass, capture, error), expected) in cases {
            assert_eq!(
                picture_delay(presented, glass, capture, error),
                expected,
                "{presented} {glass} {capture} {error}"
            );
        }
    }
}
