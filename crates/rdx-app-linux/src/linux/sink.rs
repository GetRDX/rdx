//! The session window's presenter as the core sees it: a frame sink (`rdx_frame_sink.h`) in
//! Rust, as `crates/rdx-agent/src/headless/picture.rs` makes one.
//!
//! The attempt's receive thread copies each access unit into the queue ([`crate::feed`]) and
//! returns; a decode thread of the window's own decodes and leaves the newest picture for the
//! window's thread, which draws it and reports it presented from GDK's frame clock. A picture
//! that a newer one replaced before it was drawn is decoded and not presented.
//!
//! Reports belong to the attempt the sink was last told of. They are made under the sink's
//! report lock, which `attempt_began` takes, so once it returns no report of the attempt
//! before can still be under way; no report waits for a sink call, so the core's sink lock held
//! around `attempt_began` cannot wait on a report that waits on it.
//!
//! A decode call that has not returned after 500 ms is reported `decode_stalled`, once an
//! attempt, by a watch thread beside the decode thread, as the macOS presenter does
//! (`DecodeStallWatch`); the header names the report and leaves its bound to the presenter.
//! Closing never waits for a stuck decoder longer than [`CLOSE_WAIT`]: the decode thread is
//! then let go of, and ends on its own whenever its call returns, reporting nothing.

use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use rdx_viewer_core::frame_sink::{
    now_us, RdxFrame, RdxFrameReports, RdxFrameSink, RDX_FRAME_CODEC_H264, RDX_FRAME_FILTER_AUTO,
    RDX_FRAME_KEY,
};

use crate::decode::{DecodeError, Picture, VideoDecoder};
use crate::feed::{Feed, Job, KeyRequest};
use crate::present_log::Presented;

/// How long closing waits for the decode thread to end before it lets the thread go.
pub const CLOSE_WAIT: Duration = Duration::from_secs(1);
/// A decode call this long is stalled (the macOS presenter's `kDecodeStallUs`).
const STALL_AFTER_US: i64 = 500_000;
/// How often the watch looks.
const STALL_CHECK: Duration = Duration::from_millis(100);

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

const fn codec_bit(codec: u16) -> u32 {
    if codec >= 1 && codec <= 32 {
        1u32 << (codec - 1)
    } else {
        0
    }
}

/// A decoded picture of an attempt's frame, waiting to be drawn.
pub struct Shown {
    pub attempt: u32,
    pub frame_id: u32,
    pub picture: Picture,
}

/// The report functions the core handed to `attached`.
#[derive(Clone, Copy)]
struct ReportCalls {
    context: *mut c_void,
    decoded: Option<unsafe extern "C" fn(*mut c_void, u32, i64, i32, u32, u32)>,
    presented: Option<unsafe extern "C" fn(*mut c_void, u32, i64, i64)>,
    decode_failed: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    decode_stalled: Option<unsafe extern "C" fn(*mut c_void)>,
    request_keyframe: Option<unsafe extern "C" fn(*mut c_void, u32, u32)>,
    display_refresh_hz: Option<unsafe extern "C" fn(*mut c_void, u32)>,
}

// SAFETY: the header makes every report callable from any thread; the context is only passed
// back to them.
unsafe impl Send for ReportCalls {}

#[derive(Default)]
struct ReportState {
    calls: Option<ReportCalls>,
    /// The attempt the sink was last told the beginning of, while it runs.
    attempt: Option<u32>,
    /// Set before the sink is detached: no report is made from then on.
    is_closed: bool,
    /// The display's refresh rate as last learnt, reported again to a sink attached later.
    refresh_hz: u32,
}

struct Shared {
    reports: Mutex<ReportState>,
    feed: Mutex<Feed>,
    fed: Condvar,
    newest: Mutex<Option<Shown>>,
    /// Tells the window's thread that a picture waits.
    wake: Box<dyn Fn() + Send + Sync>,
    /// Whether the window shows the picture: decodes while it does not are reported hidden.
    is_visible: AtomicBool,
    /// The longest edge the presenter draws, 0 until it says.
    largest: AtomicU32,
    /// Whether the presenter's EGL context supports zero-copy DMA-BUF texture import.
    dmabuf_supported: AtomicBool,
    /// Bitmask of codecs this sink's decoder handles (bit `codec_id - 1` for each codec).
    /// Updated dynamically if a hardware decoder falls back to H.264-only software decode.
    decoders_mask: AtomicU32,
    /// Set when `decoders_mask` changes so the window re-syncs `c_sink().decoders` with the core.
    decoders_changed: AtomicBool,
    filter: AtomicU32,
    /// The decode call under way: its attempt and when it began.
    decoding: Mutex<Option<(u32, i64)>>,
    /// An attempt's stall is reported once.
    is_stall_reported: AtomicBool,
    /// Set when the decode thread is done; closing waits for it, within its bound.
    is_done: Mutex<bool>,
    done: Condvar,
    /// Set at close: the watch ends.
    is_watch_stopped: Mutex<bool>,
    watch_stop: Condvar,
}

impl Shared {
    /// Makes a report of `attempt`, unless the sink was told of another since, or closed.
    fn report(&self, attempt: u32, report: impl FnOnce(&ReportCalls)) {
        let state = locked(&self.reports);
        if state.is_closed || state.attempt != Some(attempt) {
            return;
        }
        if let Some(calls) = &state.calls {
            report(calls);
        }
    }

    fn decoded(&self, attempt: u32, frame_id: u32, width: u32, height: u32) {
        let hidden = i32::from(!self.is_visible.load(Ordering::Acquire));
        self.report(attempt, |calls| {
            if let Some(decoded) = calls.decoded {
                // SAFETY: the core's own report function and context, valid until the sink is
                // detached, which waits for `close` to stop every report first.
                unsafe { decoded(calls.context, frame_id, now_us(), hidden, width, height) };
            }
        });
    }

    fn decode_failed(&self, attempt: u32, frame_id: u32) {
        locked(&self.feed).decode_failed(attempt);
        self.report(attempt, |calls| {
            if let Some(failed) = calls.decode_failed {
                // SAFETY: as in `decoded`.
                unsafe { failed(calls.context, frame_id) };
            }
        });
    }

    fn request_key_frame(&self, request: KeyRequest) {
        self.report(request.attempt, |calls| {
            if let Some(ask) = calls.request_keyframe {
                // SAFETY: as in `decoded`.
                unsafe { ask(calls.context, request.frame_id, request.reason) };
            }
        });
    }

    fn presented(&self, presented: Presented) {
        self.report(presented.attempt, |calls| {
            if let Some(report) = calls.presented {
                // SAFETY: as in `decoded`.
                unsafe {
                    report(
                        calls.context,
                        presented.frame_id,
                        presented.presented_us,
                        presented.glass_us,
                    );
                }
            }
        });
    }

    fn refresh_hz(&self, hz: u32) {
        let mut state = locked(&self.reports);
        state.refresh_hz = hz;
        if state.is_closed {
            return;
        }
        if let Some(report) = state
            .calls
            .and_then(|calls| calls.display_refresh_hz.map(|f| (f, calls.context)))
        {
            // SAFETY: as in `decoded`; this report belongs to no attempt.
            unsafe { (report.0)(report.1, hz) };
        }
    }

    fn began(&self, attempt: u32) {
        // Taken first: a report of the attempt before that is under way ends before this
        // returns, and none follows.
        locked(&self.reports).attempt = Some(attempt);
        locked(&self.feed).began(attempt);
        // A call still held in the decoder is reported again, against this attempt.
        self.is_stall_reported.store(false, Ordering::Release);
        // The picture of the attempt before stays on screen, but is no longer reported.
    }

    fn ended(&self, attempt: u32) {
        {
            let mut reports = locked(&self.reports);
            if reports.attempt == Some(attempt) {
                reports.attempt = None;
            }
        }
        locked(&self.feed).ended(attempt);
    }

    /// The next access unit, or None once closed.
    fn next_job(&self) -> Option<Job> {
        let mut feed = locked(&self.feed);
        loop {
            if feed.is_closed() {
                return None;
            }
            if let Some(job) = feed.next() {
                return Some(job);
            }
            feed = self.fed.wait(feed).unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn close(&self) {
        locked(&self.reports).is_closed = true;
        locked(&self.feed).close();
        self.fed.notify_all();
        *locked(&self.is_watch_stopped) = true;
        self.watch_stop.notify_all();
    }

    /// Whether the presenter can draw `picture`.
    fn fits(&self, picture: &Picture) -> bool {
        let largest = self.largest.load(Ordering::Acquire);
        largest == 0 || picture.width().max(picture.height()) <= largest
    }

    /// Reports a decode call held past the bound, once an attempt.
    fn check_stall(&self) {
        let Some((attempt, since_us)) = *locked(&self.decoding) else {
            return;
        };
        if now_us() - since_us < STALL_AFTER_US
            || self.is_stall_reported.swap(true, Ordering::AcqRel)
        {
            return;
        }
        self.report(attempt, |calls| {
            if let Some(stalled) = calls.decode_stalled {
                // SAFETY: as in `decoded`.
                unsafe { stalled(calls.context) };
            }
        });
    }

    /// Waits for the decode thread to be done, at most `bound`. True when it is.
    fn wait_done(&self, bound: Duration) -> bool {
        let is_done = locked(&self.is_done);
        let (is_done, _) = self
            .done
            .wait_timeout_while(is_done, bound, |is_done| !*is_done)
            .unwrap_or_else(PoisonError::into_inner);
        *is_done
    }
}

/// Marks the decode thread done however it ends.
struct Done<'a>(&'a Shared);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        *locked(&self.0.is_done) = true;
        self.0.done.notify_all();
    }
}

/// The watch thread: looks at the decode call under way every [`STALL_CHECK`] until closed.
fn run_watch(shared: &Shared) {
    let mut is_stopped = locked(&shared.is_watch_stopped);
    while !*is_stopped {
        is_stopped = shared
            .watch_stop
            .wait_timeout(is_stopped, STALL_CHECK)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
        if *is_stopped {
            break;
        }
        drop(is_stopped);
        shared.check_stall();
        is_stopped = locked(&shared.is_watch_stopped);
    }
}

/// The decode thread: one decoder for the window, reset at each attempt, since each attempt
/// brings its own parameter sets and frame ids.
fn run_decoder(shared: &Shared, mut decoder: Box<dyn VideoDecoder>) {
    let _done = Done(shared);
    let mut attempt = None;
    let mut active_codec = None;
    let mut dmabuf_enabled = false;
    while let Some(job) = shared.next_job() {
        if attempt != Some(job.attempt) {
            decoder.reset();
            attempt = Some(job.attempt);
        }
        if active_codec != Some(job.codec) {
            if !decoder.set_codec(job.codec) {
                shared.decode_failed(job.attempt, job.frame_id);
                continue;
            }
            active_codec = Some(job.codec);
        }
        let want_dmabuf = shared.dmabuf_supported.load(Ordering::Acquire);
        if want_dmabuf != dmabuf_enabled {
            decoder.set_dmabuf_output(want_dmabuf);
            dmabuf_enabled = want_dmabuf;
        }
        *locked(&shared.decoding) = Some((job.attempt, now_us()));
        // A decoder's panic is a failed frame, never the end of the thread.
        let decoded = catch_unwind(AssertUnwindSafe(|| decoder.decode(&job.data)))
            .unwrap_or(Err(DecodeError::Failed));
        *locked(&shared.decoding) = None;
        let live_mask = decoder.supported_codecs();
        let effective = if live_mask == 0 {
            1u32 << (RDX_FRAME_CODEC_H264 - 1)
        } else {
            live_mask
        };
        if shared.decoders_mask.swap(effective, Ordering::AcqRel) != effective {
            active_codec = None;
            shared.decoders_changed.store(true, Ordering::Release);
            (shared.wake)();
        }
        match decoded {
            Ok(Some(picture)) if !shared.fits(&picture) => {
                shared.decode_failed(job.attempt, job.frame_id);
            }
            Ok(Some(picture)) => {
                shared.decoded(job.attempt, job.frame_id, picture.width(), picture.height());
                *locked(&shared.newest) = Some(Shown {
                    attempt: job.attempt,
                    frame_id: job.frame_id,
                    picture,
                });
                (shared.wake)();
            }
            Ok(None) => {}
            Err(DecodeError::NeedsKeyFrame) => {
                let request = locked(&shared.feed).stream_error(job.attempt, job.frame_id);
                if let Some(request) = request {
                    shared.request_key_frame(request);
                }
            }
            // The window's decoder ([`crate::decode::Fallback`]) turns a hardware decoder's
            // own errors into these two; any that still come are failed frames.
            Err(DecodeError::Failed | DecodeError::Unsupported | DecodeError::Device) => {
                shared.decode_failed(job.attempt, job.frame_id);
            }
        }
    }
}

/// The sink's own pointer, as the core passes it back.
///
/// # Safety
///
/// `sink` is the pointer [`FrameSink::c_sink`] gave, and the sink is alive: the core calls no
/// sink function once it was detached, and the sink is detached before it is dropped.
unsafe fn shared_of<'a>(sink: *mut c_void) -> Option<&'a Shared> {
    // SAFETY: by the contract above.
    unsafe { sink.cast::<Shared>().cast_const().as_ref() }
}

/// Runs a sink call. A panic never crosses into C.
fn called(sink: *mut c_void, call: impl FnOnce(&Shared)) {
    // SAFETY: the core passes back the sink pointer it was given.
    let Some(shared) = (unsafe { shared_of(sink) }) else {
        return;
    };
    let _ = catch_unwind(AssertUnwindSafe(|| call(shared)));
}

unsafe extern "C" fn sink_frame(sink: *mut c_void, frame: *const RdxFrame) {
    called(sink, |shared| {
        // SAFETY: the header gives a readable frame whose bytes live for the call.
        let Some(frame) = (unsafe { frame.as_ref() }) else {
            return;
        };
        if frame.data.is_null() || frame.length == 0 {
            return;
        }
        // SAFETY: as above: `length` bytes at `data`.
        let data = unsafe { std::slice::from_raw_parts(frame.data, frame.length) };
        let is_key = frame.flags & RDX_FRAME_KEY != 0;
        let is_supported =
            (shared.decoders_mask.load(Ordering::Acquire) & codec_bit(frame.codec)) != 0;
        if !is_supported {
            // After VA-API -> OpenH264 fallback, an attempt that still negotiated HEVC/AV1
            // before re-sync must hear `decode_failed` so the core gives up that codec
            // instead of spinning on silent `NoVideo` loops.
            let attempt = locked(&shared.reports).attempt;
            if let Some(attempt) = attempt {
                shared.decode_failed(attempt, frame.frame_id);
            }
            return;
        }
        let mut feed = locked(&shared.feed);
        let request = feed.frame(frame.frame_id, frame.codec, is_key, data, now_us());
        drop(feed);
        shared.fed.notify_one();
        if let Some(request) = request {
            shared.request_key_frame(request);
        }
    });
}

unsafe extern "C" fn sink_attached(sink: *mut c_void, reports: *const RdxFrameReports) {
    called(sink, |shared| {
        // SAFETY: the core's reports struct, readable for as long as the sink is attached.
        let Some(reports) = (unsafe { reports.as_ref() }) else {
            return;
        };
        if (reports.struct_size as usize) < size_of::<RdxFrameReports>() {
            return;
        }
        let hz = {
            let mut state = locked(&shared.reports);
            state.calls = Some(ReportCalls {
                context: reports.context,
                decoded: reports.decoded,
                presented: reports.presented,
                decode_failed: reports.decode_failed,
                decode_stalled: reports.decode_stalled,
                request_keyframe: reports.request_keyframe,
                display_refresh_hz: reports.display_refresh_hz,
            });
            state.refresh_hz
        };
        // The core keeps it in an atomic: a report from inside `attached` waits for nothing.
        if hz != 0 {
            shared.refresh_hz(hz);
        }
    });
}

unsafe extern "C" fn sink_attempt_began(sink: *mut c_void, attempt: u32) {
    called(sink, |shared| shared.began(attempt));
}

unsafe extern "C" fn sink_attempt_ended(sink: *mut c_void, attempt: u32, _reason: u32) {
    called(sink, |shared| shared.ended(attempt));
}

unsafe extern "C" fn sink_set_filter(sink: *mut c_void, filter: u32) {
    called(sink, |shared| {
        if shared.filter.swap(filter, Ordering::AcqRel) != filter {
            (shared.wake)();
        }
    });
}

/// The sink and its decode thread. The core may call into it from the attach until the
/// detach returns, so it is dropped only after that.
pub struct FrameSink {
    shared: Arc<Shared>,
    decoder: Option<JoinHandle<()>>,
    watch: Option<JoinHandle<()>>,
}

impl FrameSink {
    /// Starts the decode thread with `decoder`. `wake` is called on that thread each time a
    /// picture waits for [`Self::take_newest`].
    pub fn new(
        decoder: Box<dyn VideoDecoder>,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let probed = decoder.supported_codecs();
        let decoders_mask = if probed == 0 {
            1u32 << (RDX_FRAME_CODEC_H264 - 1)
        } else {
            probed
        };
        let shared = Arc::new(Shared {
            reports: Mutex::default(),
            feed: Mutex::default(),
            fed: Condvar::new(),
            newest: Mutex::default(),
            wake: Box::new(wake),
            is_visible: AtomicBool::new(false),
            largest: AtomicU32::new(0),
            dmabuf_supported: AtomicBool::new(false),
            decoders_mask: AtomicU32::new(decoders_mask),
            decoders_changed: AtomicBool::new(false),
            filter: AtomicU32::new(RDX_FRAME_FILTER_AUTO),
            decoding: Mutex::default(),
            is_stall_reported: AtomicBool::new(false),
            is_done: Mutex::default(),
            done: Condvar::new(),
            is_watch_stopped: Mutex::default(),
            watch_stop: Condvar::new(),
        });
        let watching = Arc::clone(&shared);
        let watch = std::thread::Builder::new()
            .name("rdx-app-decode-watch".into())
            .spawn(move || run_watch(&watching))?;
        let mut sink = Self {
            shared: Arc::clone(&shared),
            decoder: None,
            watch: Some(watch),
        };
        let decoding = Arc::clone(&shared);
        // On failure the sink is dropped, which stops the watch.
        let thread = std::thread::Builder::new()
            .name("rdx-app-decode".into())
            .spawn(move || run_decoder(&decoding, decoder))?;
        sink.decoder = Some(thread);
        Ok(sink)
    }

    /// The codecs this sink's decoder supports as a bitmask (`RDX_FRAME_CODEC_*`).
    pub(crate) fn decoders(&self) -> u32 {
        self.shared.decoders_mask.load(Ordering::Acquire)
    }

    pub(crate) fn filter(&self) -> u32 {
        self.shared.filter.load(Ordering::Acquire)
    }

    /// Returns the updated decoder mask once after a fallback narrows supported codecs, so
    /// the window can re-sync `c_sink().decoders` with `rdx-viewer-core` and update chrome.
    pub(crate) fn take_decoders_changed(&self) -> Option<u32> {
        self.shared
            .decoders_changed
            .swap(false, Ordering::AcqRel)
            .then(|| self.decoders())
    }

    /// What `rdx_viewer_session_attach_frame_sink` takes. Its pointer is good while `self`
    /// lives.
    pub fn c_sink(&self) -> RdxFrameSink {
        RdxFrameSink {
            struct_size: size_of::<RdxFrameSink>() as u32,
            sink: Arc::as_ptr(&self.shared).cast_mut().cast(),
            frame: Some(sink_frame),
            sample: None,
            attached: Some(sink_attached),
            attempt_began: Some(sink_attempt_began),
            attempt_presenting: None,
            attempt_ended: Some(sink_attempt_ended),
            set_filter: Some(sink_set_filter),
            decoders: self.shared.decoders_mask.load(Ordering::Acquire),
        }
    }

    /// The newest decoded picture that was not taken yet.
    pub fn take_newest(&self) -> Option<Shown> {
        locked(&self.shared.newest).take()
    }

    pub fn presented(&self, presented: Presented) {
        self.shared.presented(presented);
    }

    /// The refresh rate of the display the window is on, in whole Hz, 0 when unknown.
    pub fn display_refresh_hz(&self, hz: u32) {
        self.shared.refresh_hz(hz);
    }

    /// The longest edge the presenter can draw; a larger picture is a failed decode.
    pub fn set_largest_picture(&self, edge: u32) {
        self.shared.largest.store(edge, Ordering::Release);
    }

    /// Tells the decode thread whether the presenter's EGL context supports DMA-BUF import.
    pub fn set_dmabuf_supported(&self, supported: bool) {
        self.shared
            .dmabuf_supported
            .store(supported, Ordering::Release);
    }

    pub fn set_visible(&self, is_visible: bool) {
        self.shared.is_visible.store(is_visible, Ordering::Release);
    }

    /// Stops every report and the decode thread. Called before the sink is detached, since
    /// the reports are good only until then; frames that still arrive are dropped. The
    /// decode thread ends after the frame it decodes, if any; one whose call does not return
    /// within [`CLOSE_WAIT`] is let go of, so the window's thread is never held by it.
    pub fn close(&mut self) {
        self.shared.close();
        if let Some(watch) = self.watch.take() {
            let _ = watch.join();
        }
        let Some(decoder) = self.decoder.take() else {
            return;
        };
        if self.shared.wait_done(CLOSE_WAIT) {
            let _ = decoder.join();
        } else {
            super::log_error("the decoder did not stop within 1 s of the close; it is left to end");
        }
    }
}

impl Drop for FrameSink {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    use rdx_viewer_core::frame_sink::{RdxFrame, RdxFrameReports, RDX_FRAME_KEY};

    use super::*;
    use crate::colour::Colour;

    const KEY: bool = true;
    const DELTA: bool = false;
    /// Longer than anything here should take, so that a wait that runs out is a failure.
    const PATIENCE: Duration = Duration::from_secs(5);

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Report {
        Decoded(u32),
        Failed(u32),
        Stalled,
        KeyFrame(u32, u32),
        /// The window was told a picture waits ([`FrameSink::take_newest`]).
        Woken,
    }

    /// The core's side: the reports the sink made, in order.
    #[derive(Default)]
    struct Recorder {
        reports: Mutex<Vec<Report>>,
        changed: Condvar,
    }

    impl Recorder {
        fn push(&self, report: Report) {
            self.reports.lock().unwrap().push(report);
            self.changed.notify_all();
        }

        fn now(&self) -> Vec<Report> {
            self.reports.lock().unwrap().clone()
        }

        /// The reports once there are `count`.
        fn wait_for(&self, count: usize) -> Vec<Report> {
            let reports = self.reports.lock().unwrap();
            let (reports, _) = self
                .changed
                .wait_timeout_while(reports, PATIENCE, |reports| reports.len() < count)
                .unwrap();
            reports.clone()
        }
    }

    /// # Safety
    ///
    /// `context` is the harness's recorder, which outlives the sink.
    unsafe fn recorder<'a>(context: *mut c_void) -> &'a Recorder {
        // SAFETY: by the contract above.
        unsafe { &*context.cast::<Recorder>() }
    }

    unsafe extern "C" fn decoded(context: *mut c_void, id: u32, _: i64, _: i32, _: u32, _: u32) {
        // SAFETY: the recorder the harness attached.
        unsafe { recorder(context) }.push(Report::Decoded(id));
    }

    unsafe extern "C" fn failed(context: *mut c_void, id: u32) {
        // SAFETY: as above.
        unsafe { recorder(context) }.push(Report::Failed(id));
    }

    unsafe extern "C" fn stalled(context: *mut c_void) {
        // SAFETY: as above.
        unsafe { recorder(context) }.push(Report::Stalled);
    }

    unsafe extern "C" fn key_frame(context: *mut c_void, id: u32, reason: u32) {
        // SAFETY: as above.
        unsafe { recorder(context) }.push(Report::KeyFrame(id, reason));
    }

    /// The decoder's side: what it was given, its resets and its end, and a gate that holds a
    /// `b` unit until it opens.
    #[derive(Default)]
    struct Script {
        seen: Mutex<Vec<String>>,
        is_open: Mutex<bool>,
        opened: Condvar,
    }

    impl Script {
        fn note(&self, what: &str) {
            self.seen.lock().unwrap().push(what.to_owned());
            self.opened.notify_all();
        }

        fn seen(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }

        /// Waits until the decoder has been given `what`.
        fn wait_seen(&self, what: &str) {
            let seen = self.seen.lock().unwrap();
            let (seen, _) = self
                .opened
                .wait_timeout_while(seen, PATIENCE, |seen| !seen.iter().any(|it| it == what))
                .unwrap();
            assert!(seen.iter().any(|it| it == what), "{what} never came");
        }

        fn open(&self) {
            *self.is_open.lock().unwrap() = true;
            self.opened.notify_all();
        }
    }

    /// Answers each unit by its first byte: `p` a 2 by 2 picture, `w` one 5000 wide, `k` a
    /// missing reference, `f` a failed frame, `b` a picture once the gate opens.
    struct Scripted(Arc<Script>);

    impl VideoDecoder for Scripted {
        fn decode(&mut self, unit: &[u8]) -> Result<Option<Picture>, DecodeError> {
            self.0.note(&(unit[0] as char).to_string());
            let width = match unit[0] {
                b'k' => return Err(DecodeError::NeedsKeyFrame),
                b'f' => return Err(DecodeError::Failed),
                b'w' => 5000,
                b'b' => {
                    let open = self.0.is_open.lock().unwrap();
                    drop(self.0.opened.wait_while(open, |is_open| !*is_open).unwrap());
                    2
                }
                _ => 2,
            };
            Ok(Some(Picture::cpu(
                width,
                2,
                vec![0; width as usize * 3],
                Colour::from_stream(1, false),
            )))
        }

        fn reset(&mut self) {
            self.0.note("reset");
        }
    }

    impl Drop for Scripted {
        fn drop(&mut self) {
            self.0.note("dropped");
        }
    }

    /// A sink attached to a recorder as the core attaches one. The sink goes first.
    struct Harness {
        sink: FrameSink,
        c_sink: RdxFrameSink,
        script: Arc<Script>,
        recorder: Box<Recorder>,
        /// The window's side: one [`Report::Woken`] for each wake.
        window: Arc<Recorder>,
    }

    /// A test that failed with the decoder held lets it go, so the sink's close ends.
    impl Drop for Harness {
        fn drop(&mut self) {
            self.script.open();
        }
    }

    impl Harness {
        fn new() -> Harness {
            let script = Arc::new(Script::default());
            let window = Arc::new(Recorder::default());
            let woken = Arc::clone(&window);
            let sink = FrameSink::new(Box::new(Scripted(Arc::clone(&script))), move || {
                woken.push(Report::Woken);
            })
            .unwrap();
            let recorder = Box::new(Recorder::default());
            let reports = RdxFrameReports {
                struct_size: size_of::<RdxFrameReports>() as u32,
                context: std::ptr::from_ref::<Recorder>(&recorder).cast_mut().cast(),
                decoded: Some(decoded),
                presented: None,
                decode_failed: Some(failed),
                decode_stalled: Some(stalled),
                request_keyframe: Some(key_frame),
                display_refresh_hz: None,
            };
            let c_sink = sink.c_sink();
            // SAFETY: the sink's own pointer and a reports struct that lives for the call.
            unsafe { (c_sink.attached.unwrap())(c_sink.sink, &reports) };
            Harness {
                sink,
                c_sink,
                script,
                recorder,
                window,
            }
        }

        fn began(&self, attempt: u32) {
            // SAFETY: the sink's own pointer, while it lives.
            unsafe { (self.c_sink.attempt_began.unwrap())(self.c_sink.sink, attempt) };
        }

        /// Hands the sink one frame as the receive thread does, and how long the call took.
        fn frame(&self, frame_id: u32, is_key: bool, unit: &[u8]) -> Duration {
            self.frame_with_codec(frame_id, RDX_FRAME_CODEC_H264 as u16, is_key, unit)
        }

        fn frame_with_codec(
            &self,
            frame_id: u32,
            codec: u16,
            is_key: bool,
            unit: &[u8],
        ) -> Duration {
            let frame = RdxFrame {
                struct_size: size_of::<RdxFrame>() as u32,
                frame_id,
                flags: if is_key { RDX_FRAME_KEY } else { 0 },
                layout_gen: 0,
                codec,
                data: unit.as_ptr(),
                length: unit.len(),
                has_host_times: 0,
                clock_error_us: 0,
                capture_us: 0,
                encoded_us: 0,
                sent_first_us: 0,
                sent_last_us: 0,
                recv_first_us: 0,
                recv_last_us: 0,
                complete_us: 0,
            };
            let started = Instant::now();
            // SAFETY: the sink's own pointer and a frame that lives for the call.
            unsafe { (self.c_sink.frame.unwrap())(self.c_sink.sink, &frame) };
            started.elapsed()
        }
    }

    /// Reports count for the attempt the sink was last told of: a picture of the attempt
    /// before that decodes after the next began is not reported. The decoder is reset between
    /// attempts. Once closed, the decode thread has ended and nothing is reported.
    #[test]
    fn reports_belong_to_the_attempt_last_begun_and_end_at_close() {
        let mut harness = Harness::new();
        harness.began(1);
        harness.frame(1, KEY, b"p");
        assert_eq!(harness.recorder.wait_for(1), [Report::Decoded(1)]);
        harness.frame(2, DELTA, b"b");
        harness.script.wait_seen("b");
        harness.began(2);
        harness.script.open();
        harness.frame(7, KEY, b"p");
        assert_eq!(
            harness.recorder.wait_for(2),
            [Report::Decoded(1), Report::Decoded(7)]
        );
        assert_eq!(harness.script.seen(), ["reset", "p", "b", "reset", "p"]);

        harness.sink.close();
        assert_eq!(harness.script.seen().last().unwrap(), "dropped");
        harness.frame(8, KEY, b"p");
        harness.began(3);
        harness.frame(9, KEY, b"p");
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(harness.recorder.now().len(), 2);
    }

    /// A missing reference asks the host for a key frame once, and nothing decodes until it;
    /// a failed frame asks nothing, since the endpoint asks when told `decode_failed`.
    #[test]
    fn a_stream_error_asks_for_a_key_frame_once_and_a_failed_frame_asks_nothing() {
        let harness = Harness::new();
        harness.began(1);
        harness.frame(1, KEY, b"k");
        assert_eq!(harness.recorder.wait_for(1), [Report::KeyFrame(1, 5)]);
        harness.frame(2, DELTA, b"p");
        harness.frame(3, KEY, b"f");
        harness.recorder.wait_for(2);
        harness.frame(4, DELTA, b"p");
        harness.frame(5, KEY, b"p");
        assert_eq!(
            harness.recorder.wait_for(3),
            [
                Report::KeyFrame(1, 5),
                Report::Failed(3),
                Report::Decoded(5)
            ]
        );
        assert_eq!(harness.script.seen(), ["reset", "k", "f", "p"]);
    }

    /// The receive thread only queues: behind a decoder that holds a frame, every call returns
    /// at once, the backlog asks for a key frame, and the held decode is reported stalled once.
    #[test]
    fn a_held_decoder_never_holds_the_receive_thread_and_is_reported_stalled_once() {
        let harness = Harness::new();
        harness.began(1);
        harness.frame(1, KEY, b"b");
        harness.script.wait_seen("b");
        for frame_id in 2..=40 {
            let took = harness.frame(frame_id, DELTA, b"p");
            assert!(
                took < Duration::from_millis(50),
                "frame {frame_id} took {took:?}"
            );
        }
        let reports = harness.recorder.wait_for(2);
        assert_eq!(reports, [Report::KeyFrame(19, 4), Report::Stalled]);
        std::thread::sleep(Duration::from_millis(700));
        assert_eq!(harness.recorder.now().len(), 2, "stalled once");
        harness.script.open();
    }

    /// Closing waits for a decoder that never lets go only for its bound, and nothing that
    /// decoder decodes afterwards is reported.
    #[test]
    fn close_gives_up_on_a_stuck_decoder_after_its_bound() {
        let mut harness = Harness::new();
        harness.began(1);
        harness.frame(1, KEY, b"b");
        harness.script.wait_seen("b");
        let started = Instant::now();
        harness.sink.close();
        let took = started.elapsed();
        assert!(
            took >= CLOSE_WAIT && took < CLOSE_WAIT + Duration::from_millis(500),
            "{took:?}"
        );
        harness.script.open();
        harness.script.wait_seen("dropped");
        assert_eq!(harness.recorder.now(), []);
    }

    /// A picture larger than the presenter can draw is a failed decode and is never handed
    /// to the window.
    #[test]
    fn a_picture_the_presenter_cannot_draw_is_a_failed_decode() {
        let harness = Harness::new();
        harness.sink.set_largest_picture(4096);
        harness.began(1);
        harness.frame(1, KEY, b"w");
        assert_eq!(harness.recorder.wait_for(1), [Report::Failed(1)]);
        harness.frame(2, KEY, b"p");
        assert_eq!(
            harness.recorder.wait_for(2),
            [Report::Failed(1), Report::Decoded(2)]
        );
        // The core hears of a picture before the window can take it (so a presented report
        // never comes before its decoded one), and the window is woken once it can.
        assert_eq!(harness.window.wait_for(1), [Report::Woken]);
        assert_eq!(
            harness.sink.take_newest().map(|shown| shown.frame_id),
            Some(2)
        );
    }

    /// An unsupported codec frame (for instance HEVC arriving after VA-API fell back to
    /// OpenH264) reports `decode_failed` instead of being silently dropped.
    #[test]
    fn an_unsupported_codec_frame_reports_decode_failed() {
        let harness = Harness::new();
        harness.began(1);
        harness.frame_with_codec(
            10,
            rdx_viewer_core::frame_sink::RDX_FRAME_CODEC_HEVC as u16,
            KEY,
            b"h",
        );
        assert_eq!(harness.recorder.wait_for(1), [Report::Failed(10)]);
    }

    #[test]
    fn set_filter_updates_filter_and_wakes_window() {
        let harness = Harness::new();
        let c_sink = harness.sink.c_sink();
        let set_filter = c_sink.set_filter.expect("set_filter callback");
        assert_eq!(
            harness.sink.filter(),
            rdx_viewer_core::frame_sink::RDX_FRAME_FILTER_AUTO
        );
        unsafe {
            set_filter(
                c_sink.sink,
                rdx_viewer_core::frame_sink::RDX_FRAME_FILTER_SHARP,
            )
        };
        assert_eq!(
            harness.sink.filter(),
            rdx_viewer_core::frame_sink::RDX_FRAME_FILTER_SHARP
        );
        assert_eq!(harness.window.wait_for(1), [Report::Woken]);
    }
}
