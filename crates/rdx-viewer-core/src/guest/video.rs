//! A guest's H.264, HEVC and AV1 frames, handed to the presenter the shell attached to the session's
//! port through the C frame interface (`include/rdx_frame_sink.h`), as an owner's session hands
//! its Direct frames, and the presenter's reports turned into what the guest tells its host, as
//! the page's video does (`video.js`).
//!
//! The guest chooses a video codec only while a presenter is attached whose `decoders` holds
//! that codec's bit, H.264's included, and of those its host offered it chooses as
//! `rdx_guest::choose_codec` does: AV1, then HEVC, then H.264. A shell that attaches none stays on JPEG.
//! Every frame is given in order, none skipped or replaced, since a frame that is not a key
//! frame depends on every frame since the last.
//! Each run of frames from a key frame is one attempt of the sink's: begun before its first
//! frame, and ended when a JPEG picture comes after it, so that the presenter's layer does not
//! cover that picture, when the key frame after a failure begins the next attempt (which also
//! starts the presenter's own watch over its decodes again), or when the guest gives up on
//! video. The guest never says an attempt is presenting, so an attempt that ends hides its
//! layer at once; an attempt the session ends with stays shown under the shell's sentence until
//! the shell closes the presenter.
//!
//! A frame given to the presenter is done once the presenter presented it or a later frame,
//! decoded a later one (which is then the one shown), decoded it while its layer was hidden,
//! failed, or was detached. A presenter fails when it reports a decode error, a stream error
//! that asks for a key frame, or a decode that stalls. A presenter that fails is done with every
//! frame it held; the guest then drops the frames up to a key frame,
//! each done at once, and asks for one with a choice of the codec in use. The third failure in a
//! codec gives it up, as the page does: the guest chooses the next codec it chose from (HEVC
//! after AV1, H.264 after HEVC), or JPEG after the last, and every video frame after that is done at once. A frame
//! in a codec given up, still on its way when the next was chosen, is done at once too. A video
//! frame after a JPEG picture also waits for a key frame, which the guest asks for the same way,
//! since a new attempt starts from one.
//!
//! Threads. The connection's thread gives frames, begins and ends attempts, and takes every
//! time the watch reads, on the session runtime's clock. Sink calls are made under the sink's
//! lock, which the shell's attach and detach take too. Reports come from the presenter's
//! threads and take only the frames' lock, under which no sink function is called: a
//! presenter that waits in `attempt_began` for a report still running is not waited on back.

use super::diagnostics::FrameSample;
use super::ledger::Ledger;
use super::picture::Showing;
use crate::clock;
use crate::facade::QualityFilter;
use crate::frame_sink::{
    RdxFrame, RdxFrameReports, RdxFrameSink, RDX_FRAME_CODEC_AV1, RDX_FRAME_CODEC_H264,
    RDX_FRAME_CODEC_HEVC, RDX_FRAME_FILTER_AUTO, RDX_FRAME_FILTER_BILINEAR, RDX_FRAME_FILTER_SHARP,
    RDX_FRAME_KEY,
};
use rdx_guest::{choose_codec, Codec, VideoCodec};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

/// A presenter that fails this many times in a codec is given up on in it, and the guest goes on
/// with the next codec it can use, or back to JPEG, as the page does (`FAILURES_BEFORE_NEXT`):
/// one that keeps failing would show a key frame now and then and little else.
const FAILURES_BEFORE_NEXT: u32 = 3;
const DECODER_OUTPUT_WAIT: Duration = Duration::from_secs(1);

/// A presenter's sink as it was attached.
#[derive(Clone, Copy)]
struct Sink(RdxFrameSink);

// SAFETY: the header's contract makes the sink callable from the core's threads, one call at a
// time, which the slot's lock holds to.
unsafe impl Send for Sink {}

struct Handed(RdxFrameReports);

// SAFETY: function pointers and a pointer to the `Video` it was made for, only read through.
unsafe impl Send for Handed {}

#[derive(Default)]
struct Slot {
    sink: Option<Sink>,
    /// The reports struct handed to the sink. Its context is the `Video` it lives in.
    handed: Option<Box<Handed>>,
    /// The attempt the sink was told the beginning of and not the end.
    attempt: Option<u32>,
    last_attempt: u32,
    /// The filter last applied to `sink` (`RDX_FRAME_FILTER_*`).
    filter: u32,
}

/// A frame given to the presenter and not done yet.
struct Held {
    frame: u32,
    given_at: Instant,
    given_us: i64,
}

/// Live rolling 1-second video decode/presentation metrics for guest stats and diagnostics.
#[derive(Default)]
struct Metrics {
    bytes_in_window: u64,
    decoded_in_window: u32,
    presented_in_window: u32,
    decode_us_sum: u64,
    decode_samples: u32,
    last_width: Option<u32>,
    last_height: Option<u32>,
    last_codec: Option<Codec>,
}

struct Frames {
    /// Oldest first.
    held: VecDeque<Held>,
    /// No frame goes to the presenter until a key frame.
    is_waiting_for_key: bool,
    /// The presenter failed since its attempt began: the next key frame begins another.
    is_restarting: bool,
    /// The video codecs the guest chose from and has not given up, the one in use first.
    codecs: VecDeque<VideoCodec>,
    offered: Option<u8>,
    failures: [u32; 3],
    rejects_video: bool,
    /// A choice the connection is to send the host.
    owed: Option<Codec>,
    has_presented: bool,
    metrics: Metrics,
}

impl Frames {
    /// The presenter failed: it is done with every frame it held, and the guest asks for a key
    /// frame in the codec in use, or, at the third failure in it, for the next codec or JPEG.
    /// The frames it held are returned.
    fn fail(&mut self) -> Vec<u32> {
        if let Some(codec) = self.codecs.front() {
            let failures = &mut self.failures[codec_index(*codec)];
            *failures += 1;
            if *failures >= FAILURES_BEFORE_NEXT {
                self.codecs.pop_front();
            }
        }
        self.rejects_video = self.codecs.is_empty();
        self.is_waiting_for_key = !self.rejects_video;
        self.is_restarting = true;
        self.owed = Some(self.in_use());
        self.held.drain(..).map(|held| held.frame).collect()
    }

    fn choose(&mut self, offered: u8, mut decoders: u8) -> Codec {
        self.offered = Some(offered);
        self.codecs.clear();
        while let Some(codec) = choose_codec(offered, decoders).video() {
            if self.failures[codec_index(codec)] < FAILURES_BEFORE_NEXT {
                self.codecs.push_back(codec);
            }
            decoders &= !codec.bit();
        }
        self.rejects_video = self.codecs.is_empty();
        self.in_use()
    }

    /// The codec the guest asks its host for now.
    fn in_use(&self) -> Codec {
        self.codecs
            .front()
            .map_or(Codec::Jpeg, |codec| codec.codec())
    }

    fn stall_deadline(&self) -> Option<Instant> {
        if self.rejects_video {
            return None;
        }
        Some(self.held.front()?.given_at + DECODER_OUTPUT_WAIT)
    }
}

/// One guest session's video, from its connection to the presenter attached to its port.
pub(crate) struct Video {
    slot: Mutex<Slot>,
    frames: Mutex<Frames>,
    ledger: Arc<Ledger>,
    showing: Showing,
    /// Requested presenter scaling filter (`RDX_FRAME_FILTER_*`).
    filter: AtomicU32,
    /// Display refresh rate last reported by the presenter (Hz), or 0 when unknown.
    display_refresh_hz: AtomicU32,
    /// Woken when a choice is owed.
    owed: Notify,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Video {
    pub(super) fn new(ledger: Arc<Ledger>, showing: Showing) -> Arc<Self> {
        Arc::new(Self {
            slot: Mutex::default(),
            frames: Mutex::new(Frames {
                held: VecDeque::new(),
                is_waiting_for_key: true,
                is_restarting: false,
                codecs: VecDeque::new(),
                offered: None,
                failures: [0; 3],
                rejects_video: true,
                owed: None,
                has_presented: false,
                metrics: Metrics::default(),
            }),
            ledger,
            showing,
            filter: AtomicU32::new(RDX_FRAME_FILTER_AUTO),
            display_refresh_hz: AtomicU32::new(0),
            owed: Notify::new(),
        })
    }

    /// The `rdx_guest::KNOWN_CODECS` bitmask of codecs the currently attached presenter decodes
    /// (`0` if no presenter is attached yet).
    pub(super) fn decoders_mask(&self) -> u8 {
        let slot = locked(&self.slot);
        slot.sink.map_or(0, |Sink(sink)| decoders(sink))
    }

    /// Applies the viewer's scaling filter to the attached presenter now (and on future frames /
    /// attaches).
    pub(super) fn set_filter(&self, filter: QualityFilter) {
        let raw = filter_code(filter);
        self.filter.store(raw, Ordering::Release);
        let mut slot = locked(&self.slot);
        if let Some(Sink(sink)) = slot.sink {
            if slot.filter != raw {
                slot.filter = raw;
                if let Some(set_filter) = sink.set_filter {
                    // SAFETY: the sink's own function and pointer.
                    unsafe { set_filter(sink.sink, raw) };
                }
            }
        }
    }

    /// Last display refresh rate reported by the presenter (Hz), or 0 when unknown.
    pub(super) fn display_refresh_hz(&self) -> u32 {
        self.display_refresh_hz.load(Ordering::Acquire)
    }

    /// Takes the rolling 1-second video frame metrics over `elapsed_secs`.
    pub(super) fn take_sample(&self, elapsed_secs: f64) -> FrameSample {
        let mut frames = locked(&self.frames);
        let m = &mut frames.metrics;
        let bytes = std::mem::take(&mut m.bytes_in_window);
        let decoded = std::mem::take(&mut m.decoded_in_window);
        let presented = std::mem::take(&mut m.presented_in_window);
        let decode_us_sum = std::mem::take(&mut m.decode_us_sum);
        let decode_samples = std::mem::take(&mut m.decode_samples);
        let count = if presented > 0 { presented } else { decoded };
        let fps = (elapsed_secs > 0.0 && (count > 0 || m.last_codec.is_some()))
            .then(|| f64::from(count) / elapsed_secs);
        let mbps = (elapsed_secs > 0.0 && (bytes > 0 || m.last_codec.is_some()))
            .then_some((bytes as f64 * 8.0) / (elapsed_secs * 1_000_000.0));
        let decode_ms = (decode_samples > 0)
            .then(|| (decode_us_sum as f64 / f64::from(decode_samples)) / 1000.0);
        FrameSample {
            fps,
            mbps,
            decode_ms,
            width: m.last_width,
            height: m.last_height,
            codec: m.last_codec,
        }
    }

    /// Attaches `sink`, for `rdx_viewer_session_attach_frame_sink`. False when there is one
    /// already.
    pub(crate) fn attach(self: &Arc<Self>, sink: RdxFrameSink) -> bool {
        let mut slot = locked(&self.slot);
        if slot.sink.is_some() {
            return false;
        }
        slot.sink = Some(Sink(sink));
        slot.attempt = None;
        slot.filter = RDX_FRAME_FILTER_AUTO;
        self.display_refresh_hz.store(0, Ordering::Release);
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
            // SAFETY: the sink's own function and pointer; the reports live in this `Video`
            // until the next attach replaces them.
            unsafe { attached(sink.sink, &reports.0) };
        }
        let wanted_filter = self.filter.load(Ordering::Acquire);
        if wanted_filter != slot.filter {
            slot.filter = wanted_filter;
            if let Some(set_filter) = sink.set_filter {
                // SAFETY: the sink's own function and pointer.
                unsafe { set_filter(sink.sink, wanted_filter) };
            }
        }
        let mut frames = locked(&self.frames);
        if let Some(offered) = frames.offered {
            frames.owed = Some(frames.choose(offered, decoders(sink)));
            frames.is_waiting_for_key = true;
            self.owed.notify_one();
        }
        true
    }

    /// Detaches the sink: when this returns no sink function runs and none is called again.
    /// The frames it held will never be shown, so they are done, and a presenter attached
    /// later starts from a key frame.
    pub(crate) fn detach(&self) {
        let mut slot = locked(&self.slot);
        slot.sink = None;
        slot.attempt = None;
        slot.filter = RDX_FRAME_FILTER_AUTO;
        self.display_refresh_hz.store(0, Ordering::Release);
        let lost: Vec<u32> = {
            let mut frames = locked(&self.frames);
            frames.is_waiting_for_key = true;
            frames.rejects_video = true;
            frames.owed = None;
            frames.held.drain(..).map(|held| held.frame).collect()
        };
        drop(slot);
        self.ledger.done(lost);
    }

    pub(super) fn choose(&self, offered: u8) -> Codec {
        let slot = locked(&self.slot);
        let decoders = slot.sink.map_or(0, |Sink(sink)| decoders(sink));
        locked(&self.frames).choose(offered, decoders)
    }

    pub(super) fn waiting_for_key(&self) -> bool {
        let frames = locked(&self.frames);
        frames.is_waiting_for_key && !frames.rejects_video
    }

    /// A video frame from a host this guest chose a video codec of, which the ledger was told
    /// of, arriving at `now`. One in a codec other than the one in use is done at once.
    pub(super) fn push(&self, video: &rdx_guest::Video, now: Instant) {
        let given_us = clock::now_us();
        let taken = {
            let mut frames = locked(&self.frames);
            let is_dropped = frames.rejects_video
                || frames.codecs.front() != Some(&video.codec)
                || (frames.is_waiting_for_key && !video.key);
            if is_dropped {
                None
            } else {
                frames.is_waiting_for_key = false;
                let is_restart = video.key && std::mem::take(&mut frames.is_restarting);
                frames.metrics.bytes_in_window = frames
                    .metrics
                    .bytes_in_window
                    .saturating_add(video.bytes.len() as u64);
                frames.metrics.last_codec = Some(video.codec.codec());
                if video.width > 0 && video.height > 0 {
                    frames.metrics.last_width = Some(u32::from(video.width));
                    frames.metrics.last_height = Some(u32::from(video.height));
                }
                frames.held.push_back(Held {
                    frame: video.frame,
                    given_at: now,
                    given_us,
                });
                Some(is_restart)
            }
        };
        if let Some(is_restart) = taken {
            if self.give(video, is_restart, given_us) {
                return;
            }
            locked(&self.frames)
                .held
                .retain(|held| held.frame != video.frame);
        }
        self.ledger.done([video.frame]);
    }

    /// Gives `video` to the presenter, ending the attempt that runs first when `is_restart`
    /// says so and beginning one if none is open. False when no presenter is attached.
    fn give(&self, video: &rdx_guest::Video, is_restart: bool, now_us: i64) -> bool {
        let mut slot = locked(&self.slot);
        let Some(Sink(sink)) = slot.sink else {
            return false;
        };
        if is_restart {
            if let (Some(attempt), Some(ended)) = (slot.attempt.take(), sink.attempt_ended) {
                // SAFETY: the sink's own function and pointer.
                unsafe { ended(sink.sink, attempt, 0) };
            }
        }
        if slot.attempt.is_none() {
            let Some(attempt) = slot.last_attempt.checked_add(1) else {
                return false;
            };
            slot.last_attempt = attempt;
            slot.attempt = Some(attempt);
            if let Some(began) = sink.attempt_began {
                // SAFETY: the sink's own function and pointer.
                unsafe { began(sink.sink, attempt) };
            }
        }
        let wanted_filter = self.filter.load(Ordering::Acquire);
        if wanted_filter != slot.filter {
            slot.filter = wanted_filter;
            if let Some(set_filter) = sink.set_filter {
                // SAFETY: the sink's own function and pointer.
                unsafe { set_filter(sink.sink, wanted_filter) };
            }
        }
        let frame = RdxFrame {
            struct_size: size_of::<RdxFrame>() as u32,
            frame_id: video.frame,
            flags: if video.key { RDX_FRAME_KEY } else { 0 },
            layout_gen: 0,
            codec: frame_codec(video.codec) as u16,
            data: video.bytes.as_ptr(),
            length: video.bytes.len(),
            has_host_times: 0,
            clock_error_us: 0,
            capture_us: 0,
            encoded_us: 0,
            sent_first_us: 0,
            sent_last_us: 0,
            recv_first_us: now_us,
            recv_last_us: now_us,
            complete_us: now_us,
        };
        if let Some(deliver) = sink.frame {
            // SAFETY: the sink's own function and pointer; the frame and its bytes live for
            // the call, as the header promises.
            unsafe { deliver(sink.sink, &frame) };
        }
        true
    }

    /// A JPEG picture arrived. An attempt that runs ends, so that the picture is not covered,
    /// and the next video frame given must be a key frame. The codec the guest is to ask for one
    /// with, when it is to.
    pub(super) fn jpeg(&self) -> Option<Codec> {
        if !self.end_attempt() {
            return None;
        }
        let mut frames = locked(&self.frames);
        frames.is_waiting_for_key = true;
        (!frames.rejects_video).then(|| frames.in_use())
    }

    /// Ends the attempt that runs, if one does. Its frames will not be shown, so they are done.
    /// True when one ran.
    pub(super) fn end_attempt(&self) -> bool {
        {
            let mut slot = locked(&self.slot);
            let (Some(Sink(sink)), Some(attempt)) = (slot.sink, slot.attempt.take()) else {
                return false;
            };
            if let Some(ended) = sink.attempt_ended {
                // SAFETY: the sink's own function and pointer.
                unsafe { ended(sink.sink, attempt, 0) };
            }
        }
        let lost: Vec<u32> = locked(&self.frames)
            .held
            .drain(..)
            .map(|held| held.frame)
            .collect();
        self.ledger.done(lost);
        true
    }

    /// Wakes when a choice may be owed: [`Self::take_owed`] says which.
    pub(super) async fn owed(&self) {
        self.owed.notified().await;
    }

    pub(super) fn take_owed(&self) -> Option<Codec> {
        locked(&self.frames).owed.take()
    }

    /// When the wait the guest is in counts as a failure, or None while it waits for nothing.
    pub(super) fn stall_deadline(&self) -> Option<Instant> {
        locked(&self.frames).stall_deadline()
    }

    /// The wait the guest is in is a failure if it lasted until `now`.
    pub(super) fn stalled(&self, now: Instant) {
        let lost = {
            let mut frames = locked(&self.frames);
            if frames
                .stall_deadline()
                .is_none_or(|deadline| now < deadline)
            {
                return;
            }
            frames.fail()
        };
        self.ledger.done(lost);
        self.owed.notify_one();
    }

    fn presented(&self, frame: u32) {
        let (done, is_first) = {
            let mut frames = locked(&self.frames);
            let (done, _) = drain_held_through(&mut frames.held, frame);
            frames.metrics.presented_in_window =
                frames.metrics.presented_in_window.saturating_add(1);
            let is_first = !std::mem::replace(&mut frames.has_presented, true);
            (done, is_first)
        };
        self.ledger.drew(frame);
        self.ledger.done(done);
        if is_first {
            self.showing.video_shown();
        }
    }

    /// ACKs `Media::Shown` immediately once the presenter decoded `frame` (rather than waiting a
    /// full display vsync for `presented`), keeping the host's in-flight ack window moving smoothly.
    fn decoded(&self, frame: u32, _is_hidden: bool, decoded_us: i64, width: u32, height: u32) {
        let done = {
            let mut frames = locked(&self.frames);
            let (done, matched_given_us) = drain_held_through(&mut frames.held, frame);
            frames.metrics.decoded_in_window = frames.metrics.decoded_in_window.saturating_add(1);
            if let Some(given_us) = matched_given_us {
                if decoded_us >= given_us {
                    let delta = (decoded_us - given_us) as u64;
                    if delta < 5_000_000 {
                        frames.metrics.decode_us_sum =
                            frames.metrics.decode_us_sum.saturating_add(delta);
                        frames.metrics.decode_samples =
                            frames.metrics.decode_samples.saturating_add(1);
                    }
                }
            }
            if width > 0 && height > 0 {
                frames.metrics.last_width = Some(width);
                frames.metrics.last_height = Some(height);
            }
            done
        };
        self.ledger.done(done);
    }

    /// The presenter reported a failure. `frame` is the frame it failed on, or None for a
    /// decode that stalled: a failure counts only while the presenter holds that frame, or any
    /// for a stall, so that a report of frames already given up on asks for nothing more.
    fn failed(&self, frame: Option<u32>) {
        let lost = {
            let mut frames = locked(&self.frames);
            let is_held = match frame {
                Some(frame) => frames.held.iter().any(|held| held.frame == frame),
                None => !frames.held.is_empty(),
            };
            if !is_held || frames.rejects_video {
                return;
            }
            frames.fail()
        };
        self.ledger.done(lost);
        self.owed.notify_one();
    }
}

fn drain_held_through(held: &mut VecDeque<Held>, frame: u32) -> (Vec<u32>, Option<i64>) {
    let mut done = Vec::new();
    let mut matched_given_us = None;
    while let Some(front) = held.front() {
        if front.frame > frame {
            break;
        }
        if front.frame == frame {
            matched_given_us = Some(front.given_us);
        }
        done.push(front.frame);
        held.pop_front();
    }
    (done, matched_given_us)
}

fn filter_code(filter: QualityFilter) -> u32 {
    match filter {
        QualityFilter::Auto => RDX_FRAME_FILTER_AUTO,
        QualityFilter::Bilinear => RDX_FRAME_FILTER_BILINEAR,
        QualityFilter::Sharp => RDX_FRAME_FILTER_SHARP,
    }
}

fn codec_index(codec: VideoCodec) -> usize {
    match codec {
        VideoCodec::H264 => 0,
        VideoCodec::Hevc => 1,
        VideoCodec::Av1 => 2,
    }
}

fn decoders(sink: RdxFrameSink) -> u8 {
    VideoCodec::BEST_FIRST
        .into_iter()
        .filter(|codec| sink.decoders & (1 << (frame_codec(*codec) - 1)) != 0)
        .fold(0, |bits, codec| bits | codec.bit())
}

/// A guest video codec's id in the C frame interface, whose `decoders` holds bit (id - 1).
fn frame_codec(codec: VideoCodec) -> u32 {
    match codec {
        VideoCodec::H264 => RDX_FRAME_CODEC_H264,
        VideoCodec::Hevc => RDX_FRAME_CODEC_HEVC,
        VideoCodec::Av1 => RDX_FRAME_CODEC_AV1,
    }
}

/// The `Video` a report was made to.
///
/// # Safety
///
/// `context` is the context of a reports struct [`Video::attach`] handed out, and that `Video`
/// is alive: the header keeps a presenter from reporting once it was detached, and the port
/// that attached it holds the `Video` until it is released after the detach.
unsafe fn video_of<'a>(context: *mut c_void) -> Option<&'a Video> {
    // SAFETY: by the contract above.
    unsafe { context.cast::<Video>().cast_const().as_ref() }
}

/// Runs a report. A panic never crosses into C: it is caught, and the report is lost.
fn reported(context: *mut c_void, report: impl FnOnce(&Video)) {
    // SAFETY: `context` came with a report, so it is one `Video::attach` handed out.
    let Some(video) = (unsafe { video_of(context) }) else {
        return;
    };
    let _ = catch_unwind(AssertUnwindSafe(|| report(video)));
}

unsafe extern "C" fn report_decoded(
    context: *mut c_void,
    frame_id: u32,
    decoded_us: i64,
    hidden: i32,
    width: u32,
    height: u32,
) {
    reported(context, |video| {
        video.decoded(frame_id, hidden != 0, decoded_us, width, height)
    });
}

unsafe extern "C" fn report_presented(
    context: *mut c_void,
    frame_id: u32,
    _presented_us: i64,
    _glass_us: i64,
) {
    reported(context, |video| video.presented(frame_id));
}

unsafe extern "C" fn report_decode_failed(context: *mut c_void, frame_id: u32) {
    reported(context, |video| video.failed(Some(frame_id)));
}

unsafe extern "C" fn report_decode_stalled(context: *mut c_void) {
    reported(context, |video| video.failed(None));
}

unsafe extern "C" fn report_request_keyframe(context: *mut c_void, frame_id: u32, _reason: u32) {
    reported(context, |video| video.failed(Some(frame_id)));
}

unsafe extern "C" fn report_display_refresh_hz(context: *mut c_void, hz: u32) {
    reported(context, |video| {
        video.display_refresh_hz.store(hz, Ordering::Release);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facade::{GuestEvents, GuestPicture, GuestState};
    use crate::guest::picture::Painter;

    const RDX_FRAME_CODEC_H264_BIT: u32 = 1 << (RDX_FRAME_CODEC_H264 - 1);
    const RDX_FRAME_CODEC_HEVC_BIT: u32 = 1 << (RDX_FRAME_CODEC_HEVC - 1);
    const RDX_FRAME_CODEC_AV1_BIT: u32 = 1 << (RDX_FRAME_CODEC_AV1 - 1);

    struct Silent;

    impl GuestEvents for Silent {
        fn on_guest_quality(&self, _status: crate::facade::QualityStatus) {}

        fn on_guest_state(&self, _state: GuestState) {}
        fn on_guest_picture(&self, _picture: GuestPicture) {}
    }

    /// A host that offers H.264, HEVC and AV1.
    const OFFERS_ALL: u8 = 0x07;

    /// A presenter that decodes the codecs of `decoders` (frame-sink bits) and shows nothing:
    /// only what the guest holds for it matters here.
    fn presenter(decoders: u32) -> RdxFrameSink {
        RdxFrameSink {
            struct_size: size_of::<RdxFrameSink>() as u32,
            sink: std::ptr::null_mut(),
            frame: None,
            sample: None,
            attached: None,
            attempt_began: None,
            attempt_presenting: None,
            attempt_ended: None,
            set_filter: None,
            decoders,
        }
    }

    fn frame(number: u32, key: bool, codec: VideoCodec) -> rdx_guest::Video {
        rdx_guest::Video {
            width: 16,
            height: 8,
            frame: number,
            key,
            codec,
            bytes: vec![0],
        }
    }

    /// A video with a presenter of `decoders` attached, having chosen of a host that offers
    /// every codec, and the painter whose thread it needs.
    fn attached_decoding(decoders: u32) -> (Arc<Video>, Painter) {
        let (ledger, _done) = Ledger::new();
        let painter = Painter::start(Arc::new(Silent), Arc::clone(&ledger)).unwrap();
        let video = Video::new(ledger, painter.showing());
        assert!(video.attach(presenter(decoders)));
        video.choose(OFFERS_ALL);
        (video, painter)
    }

    /// A video whose presenter decodes H.264 alone.
    fn attached() -> (Arc<Video>, Painter) {
        attached_decoding(RDX_FRAME_CODEC_H264_BIT)
    }

    #[test]
    fn a_frame_held_with_nothing_reported_is_a_failure_exactly_when_the_wait_is_over() {
        let (video, _painter) = attached();
        let t0 = Instant::now();
        video.push(&frame(1, true, VideoCodec::H264), t0);
        assert_eq!(video.stall_deadline(), Some(t0 + DECODER_OUTPUT_WAIT));

        video.stalled(t0 + DECODER_OUTPUT_WAIT - Duration::from_millis(1));
        assert_eq!(video.take_owed(), None);

        video.stalled(t0 + DECODER_OUTPUT_WAIT);
        assert_eq!(video.take_owed(), Some(Codec::H264));
        // Nothing is held and nothing asked yet: the next wait starts with the choice sent.
        assert_eq!(video.stall_deadline(), None);
    }

    /// Runs the chain `codecs` of video codecs the presenter decodes, each given up on at its
    /// third stalled key frame, and ends on JPEG.
    fn walks_the_chain(decoders: u32, codecs: &[VideoCodec]) {
        let (video, _painter) = attached_decoding(decoders);
        let mut now = Instant::now();
        let mut number = 0;
        for (position, codec) in codecs.iter().enumerate() {
            let next = codecs
                .get(position + 1)
                .map_or(Codec::Jpeg, |next| next.codec());
            for failure in 1..=FAILURES_BEFORE_NEXT {
                number += 1;
                video.push(&frame(number, true, *codec), now);
                video.stalled(now + DECODER_OUTPUT_WAIT);
                let expected = if failure < FAILURES_BEFORE_NEXT {
                    codec.codec()
                } else {
                    next
                };
                assert_eq!(
                    video.take_owed(),
                    Some(expected),
                    "failure {failure} in {codec:?}"
                );
                now += DECODER_OUTPUT_WAIT;
                if expected != Codec::Jpeg {
                    assert_eq!(video.stall_deadline(), None);
                    video.stalled(now + DECODER_OUTPUT_WAIT * 10);
                    assert_eq!(
                        video.take_owed(),
                        None,
                        "network waiting is not a decoder failure"
                    );
                }
            }
        }
        // Given up on video: nothing is watched any more, and no later wait fails again.
        assert_eq!(video.stall_deadline(), None);
        video.stalled(now + DECODER_OUTPUT_WAIT * 10);
        assert_eq!(video.take_owed(), None);
    }

    #[test]
    fn unknown_decoder_bits_never_become_a_guest_codec_choice() {
        let reserved = 1u32 << 3;
        for (bits, expected) in [
            (reserved, Codec::Jpeg),
            (reserved | RDX_FRAME_CODEC_H264_BIT, Codec::H264),
            (
                reserved | RDX_FRAME_CODEC_H264_BIT | RDX_FRAME_CODEC_HEVC_BIT,
                Codec::Hevc,
            ),
        ] {
            let (video, _painter) = attached_decoding(bits);
            assert_eq!(video.choose(OFFERS_ALL), expected);
        }
    }

    #[test]
    fn each_codec_is_given_up_at_its_third_complete_frame_decoder_failure() {
        walks_the_chain(
            RDX_FRAME_CODEC_H264_BIT | RDX_FRAME_CODEC_HEVC_BIT | RDX_FRAME_CODEC_AV1_BIT,
            &[VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
        );
        walks_the_chain(
            RDX_FRAME_CODEC_H264_BIT | RDX_FRAME_CODEC_AV1_BIT,
            &[VideoCodec::Av1, VideoCodec::H264],
        );
        walks_the_chain(
            RDX_FRAME_CODEC_H264_BIT | RDX_FRAME_CODEC_HEVC_BIT,
            &[VideoCodec::Hevc, VideoCodec::H264],
        );
        walks_the_chain(RDX_FRAME_CODEC_H264_BIT, &[VideoCodec::H264]);
    }

    #[test]
    fn a_presented_frame_clears_the_stall_watch() {
        let (video, _painter) = attached();
        let t0 = Instant::now();
        video.push(&frame(1, true, VideoCodec::H264), t0);
        assert!(video.stall_deadline().is_some());

        video.presented(1);
        assert_eq!(video.stall_deadline(), None);
        video.stalled(t0 + DECODER_OUTPUT_WAIT * 10);
        assert_eq!(video.take_owed(), None);
    }

    /// `set_filter` forwards `RDX_FRAME_FILTER_*` to the attached presenter, `decoders_mask`
    /// exposes its codec bits for Noise message 3, and `decoded` ACKs `Media::Shown` immediately
    /// without waiting for `presented`.
    #[test]
    fn set_filter_decoders_mask_and_decoded_ack_work_on_guest_video() {
        use std::sync::atomic::AtomicU32;

        unsafe extern "C" fn record_filter(sink: *mut c_void, filter: u32) {
            let slot = unsafe { &*(sink as *const AtomicU32) };
            slot.store(filter, Ordering::Release);
        }

        let applied = Box::new(AtomicU32::new(RDX_FRAME_FILTER_AUTO));
        let (ledger, mut done) = Ledger::new();
        let painter = Painter::start(Arc::new(Silent), Arc::clone(&ledger)).unwrap();
        let video = Video::new(Arc::clone(&ledger), painter.showing());
        let mut sink = presenter(RDX_FRAME_CODEC_H264_BIT | RDX_FRAME_CODEC_HEVC_BIT);
        sink.sink = (&*applied as *const AtomicU32).cast_mut().cast();
        sink.set_filter = Some(record_filter);
        assert!(video.attach(sink));
        assert_eq!(
            video.decoders_mask(),
            VideoCodec::H264.bit() | VideoCodec::Hevc.bit()
        );

        video.set_filter(QualityFilter::Sharp);
        assert_eq!(applied.load(Ordering::Acquire), RDX_FRAME_FILTER_SHARP);

        video.choose(OFFERS_ALL);
        ledger.received(1).unwrap();
        let t0 = Instant::now();
        video.push(&frame(1, true, VideoCodec::Hevc), t0);
        video.decoded(1, false, clock::now_us(), 1920, 1080);
        assert_eq!(*done.borrow_and_update(), 1);
        assert_eq!(video.stall_deadline(), None);
    }
}
