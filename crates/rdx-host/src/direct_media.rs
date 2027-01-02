//! Direct media on a development host (docs/direct.md): the per-session host controller, the
//! Direct encoder fed from capture, and the timers the integration owns. Times here are
//! host-clock microseconds (`rdx_direct_media::now_us`).
//!
//! Shared by the macOS host, the Windows host (the Windows Direct host design, §3) and a Linux
//! host (docs/direct.md §23). What differs between them sits behind two seams, one module per
//! OS: the encoder that capture feeds, and the development preferences and host log.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
use windows as platform;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;

pub(crate) use platform::*;
#[cfg(all(test, target_os = "macos"))]
use rdx_direct_media::host::{EncodedFrame, FrameSink};
#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
use rdx_direct_media::{host::Capture, DmVersion, GrantError, PathEntry, PathsError};
use rdx_direct_media::{
    host::{HostAction, HostConfig, HostController, HostInputSink, HostStats},
    Reason, VideoCodec,
};
use rdx_host::media_primitives::{sender_wait::SenderWake, stage_latency::LatencySummary};
#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
use rdx_input::audio::HostAudioState;
use rdx_input::quality::SoundPoint;
use std::sync::{
    atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
    Arc, RwLock,
};
use std::time::Duration;

/// First re-encode of the newest buffer after a capture (docs/direct.md §8.3).
const REFRESH_FIRST_US: i64 = 100_000;
/// Later re-encodes, until `REFRESH_SPAN_US` after the last capture.
const REFRESH_INTERVAL_US: i64 = 200_000;
const REFRESH_SPAN_US: i64 = 5_000_000;
/// Minimum post-capture static refreshes before early convergence can stop the schedule.
const REFRESH_MIN_FRAMES: u32 = 2;
/// Stop after `REFRESH_MIN_FRAMES` once per-frame encoded bytes drop to skip-frame size.
const REFRESH_SKIP_BYTES: u64 = 4_096;
/// After this many refreshes, stop once per-frame encoded bytes drop to modest residual size.
const REFRESH_CONVERGED_FRAMES: u32 = 4;
const REFRESH_RESIDUAL_BYTES: u64 = 16_384;
/// Re-encode while presenting when no frame was accepted for this long.
const HEARTBEAT_INTERVAL_US: i64 = 1_000_000;
/// The encoder's frame-rate hint while capture's sampling rate is unknown, and when it is made
/// (docs/direct.md §8.1).
pub(crate) const START_EXPECTED_FPS: u32 = 60;
/// The encoder's frame-rate hint never exceeds this, the highest `max_fps` of the quality
/// controls, which is also the most a Direct session's capture samples (docs/direct.md §8.1).
pub(crate) const MAX_EXPECTED_FPS: u32 = rdx_input::quality::MAX_FPS as u32;
/// The encoder's counts reach the quality policy at least this often while capturing.
const ENCODER_LOAD_INTERVAL_US: i64 = 100_000;

/// Development fault injection (docs/direct.md §8.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FaultKind {
    /// The integration reports an encoder failure.
    EncoderFail,
    /// The encoder discards its outputs, so its watchdog fires.
    EncoderStall,
    /// The encoder's transform session asks for no input, so it is replaced once (the
    /// Windows Direct host design, §4.4).
    #[cfg(windows)]
    Starve,
    /// Capture takes its next acquire as ACCESS_LOST and recreates duplication (§9).
    #[cfg(windows)]
    AccessLost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Fault {
    pub kind: FaultKind,
    /// After the attempt started presenting.
    pub after_us: i64,
}

/// Parses the `RDXDirectMediaFault` preference, `<kind>:<after_ms>` with `after_ms` in
/// decimal digits. Anything else is None.
pub(crate) fn parse_fault(value: &str) -> Option<Fault> {
    let (kind, after) = value.split_once(':')?;
    let kind = match kind {
        "encoder_fail" => FaultKind::EncoderFail,
        "encoder_stall" => FaultKind::EncoderStall,
        #[cfg(windows)]
        "starve" => FaultKind::Starve,
        #[cfg(windows)]
        "access_lost" => FaultKind::AccessLost,
        _ => return None,
    };
    if after.is_empty() || !after.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let after_ms: u32 = after.parse().ok()?;
    Some(Fault {
        kind,
        after_us: i64::from(after_ms) * 1_000,
    })
}

/// Fires a fault once per attempt, its delay after the attempt started presenting.
pub(crate) struct FaultTimer {
    fault: Fault,
    due_us: Option<i64>,
    presenting: bool,
}

impl FaultTimer {
    pub fn new(fault: Fault) -> Self {
        Self {
            fault,
            due_us: None,
            presenting: false,
        }
    }

    /// Follows the controller's presenting state; returns the fault when it is due.
    pub fn poll(&mut self, now_us: i64, presenting: bool) -> Option<FaultKind> {
        if presenting && !self.presenting {
            self.due_us = Some(now_us.saturating_add(self.fault.after_us));
        } else if !presenting {
            self.due_us = None;
        }
        self.presenting = presenting;
        self.due_us.filter(|due| now_us >= *due)?;
        self.due_us = None;
        Some(self.fault.kind)
    }

    pub fn deadline(&self) -> Option<i64> {
        self.due_us
    }
}

/// Which re-encode of the newest buffer is due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refresh {
    /// The post-capture schedule, which sharpens a still screen.
    Schedule,
    /// Lets the viewer tell a stalled host from an idle desktop.
    Heartbeat,
}

/// The refresh schedule and heartbeat of docs/direct.md §8.3, driven through the
/// control's `poll_within`.
#[derive(Default)]
pub(crate) struct RefreshSchedule {
    next_us: Option<i64>,
    until_us: i64,
    /// Post-capture schedule refreshes emitted since the last capture.
    refreshes: u32,
    /// The newest accepted frame or heartbeat attempt.
    heartbeat_from_us: Option<i64>,
    heartbeat_retry_us: Option<i64>,
}

impl RefreshSchedule {
    /// A capture was submitted, or the constrained state ended: re-encode at +100 ms,
    /// then every 200 ms until converged or 5 s after this.
    pub fn captured(&mut self, now_us: i64) {
        self.next_us = Some(now_us + REFRESH_FIRST_US);
        self.until_us = now_us + REFRESH_SPAN_US;
        self.refreshes = 0;
    }

    /// Stops the post-capture refresh schedule early after 2–4 refreshes once per-frame
    /// encoded bytes drop below the skip-frame threshold, leaving the 1 s heartbeat intact.
    pub fn note_encoded_bytes(&mut self, bytes: u64) {
        if self.next_us.is_none() {
            return;
        }
        let converged = (self.refreshes >= REFRESH_MIN_FRAMES && bytes <= REFRESH_SKIP_BYTES)
            || (self.refreshes >= REFRESH_CONVERGED_FRAMES && bytes <= REFRESH_RESIDUAL_BYTES);
        if converged {
            self.next_us = None;
        }
    }

    /// The controller accepted a frame at `at_us`.
    pub fn accepted(&mut self, at_us: i64) {
        if self.heartbeat_from_us.is_none_or(|from| at_us > from) {
            self.heartbeat_from_us = Some(at_us);
            self.heartbeat_retry_us = None;
        }
    }

    /// A heartbeat found the encoder busy or the gate closed: retry at the next tick.
    pub fn heartbeat_busy(&mut self, now_us: i64) {
        self.heartbeat_retry_us = Some(now_us + REFRESH_INTERVAL_US);
    }

    /// Capture stopped: nothing is scheduled until the next capture.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    fn heartbeat_at(&self, presenting: bool) -> Option<i64> {
        let from = self.heartbeat_from_us.filter(|_| presenting)?;
        Some(
            self.heartbeat_retry_us
                .unwrap_or(from + HEARTBEAT_INTERVAL_US),
        )
    }

    pub fn next_deadline(&self, presenting: bool) -> Option<i64> {
        [self.next_us, self.heartbeat_at(presenting)]
            .into_iter()
            .flatten()
            .min()
    }

    /// The refresh due at `now_us`, if any, with the schedule advanced past it. A due
    /// schedule tick comes first; a heartbeat due at the same time follows on the next call.
    pub fn due(&mut self, now_us: i64, presenting: bool) -> Option<Refresh> {
        if let Some(next) = self.next_us.filter(|next| now_us >= *next) {
            let missed = (now_us - next) / REFRESH_INTERVAL_US + 1;
            let following = next + missed * REFRESH_INTERVAL_US;
            self.refreshes = self.refreshes.saturating_add(1);
            self.next_us = (following < self.until_us).then_some(following);
            return Some(Refresh::Schedule);
        }
        if self
            .heartbeat_at(presenting)
            .is_some_and(|due| now_us >= due)
        {
            self.heartbeat_from_us = Some(now_us);
            self.heartbeat_retry_us = None;
            return Some(Refresh::Heartbeat);
        }
        None
    }
}

/// Whether a new QP cap ends the constrained state (44 back to 36, docs/direct.md §7.7),
/// which re-arms the refresh schedule.
pub(crate) fn leaves_constrained(previous: Option<u8>, next: u8) -> bool {
    previous.is_some_and(|previous| previous > next)
}

/// The encoder's frame-rate hint: capture's sampling rate, at most `MAX_EXPECTED_FPS`, and
/// `START_EXPECTED_FPS` while unknown. The encoder holds it to the rate the H.264 level allows
/// the size it encodes.
pub(crate) fn expected_fps(sampling_fps: u32) -> u32 {
    match sampling_fps {
        0 => START_EXPECTED_FPS,
        fps => fps.min(MAX_EXPECTED_FPS),
    }
}

/// What the integration asks of the Direct encoder (docs/direct.md §13.3). The session
/// drives the platform's `DirectEncoder` through it; tests drive a fake.
pub(crate) trait Encoder: Send + Sync {
    /// Hands the encoder a capture buffer: kept as the newest while not running, encoded
    /// or made pending while running.
    ///
    /// # Safety
    /// `pixels` is a capture buffer of the platform, valid for the call: on macOS an
    /// IOSurface-backed BGRA `CVPixelBufferRef`. A Windows capture worker hands the encoder
    /// each texture itself, so a Windows encoder takes none here.
    #[cfg(target_os = "macos")]
    unsafe fn submit(&self, pixels: *mut std::ffi::c_void, capture_us: i64);
    /// Hands the encoder a picture, as `submit` does on macOS: a Linux host's pump scales
    /// each changed X11 capture to the size the session encodes and hands it over here.
    #[cfg(target_os = "linux")]
    fn submit_picture(&self, picture: Arc<Picture>);
    fn kick(&self);
    fn set_running(&self, running: bool);
    /// The codec of the encoding sessions it opens from now on; an open session of another
    /// codec closes before the next encode, which is then a key frame. False when the
    /// encoder has no such codec, which leaves its codec as it was.
    fn set_codec(&self, codec: VideoCodec) -> bool;
    /// Releases the newest buffer, so nothing of a display a switch left is encoded or
    /// resumed from (the display-switch design, section 5, switch step 1).
    #[cfg(target_os = "macos")]
    fn drop_newest(&self);
    /// Re-encodes the newest buffer; false when the encoder was busy or the gate closed.
    fn refresh(&self, force_key: bool) -> bool;
    /// Invalidates unacknowledged reference frames captured after `acked_capture_us` when the
    /// encoder supports Reference Picture Invalidation (RPI). Default no-op elsewhere.
    fn invalidate_after(&self, _acked_capture_us: i64) {}
    fn set_rate(&self, bitrate_bps: u32, expected_fps: u32, max_qp: u8);
    /// The frame-rate cap of the encoder's admission, 0 for none (quality controls, "Host
    /// actuators"): an early capture waits as the pending buffer, with no key frame.
    fn set_max_fps(&self, max_fps: u32);
    fn inject_stall(&self);
}

/// The Direct media state capture's pixel callback and the encoder's threads share with
/// the media worker.
#[derive(Default)]
pub(crate) struct DirectCapture {
    encoder: RwLock<Option<Arc<dyn Encoder>>>,
    has_encoder: AtomicBool,
    /// Between StartCapture and StopCapture.
    running: AtomicBool,
    /// A display switch closed the feed (the display-switch design, section 5): the encoder
    /// is kept from running, so nothing capture hands it is encoded, and the newest sample
    /// waits for [`Self::open_feed`], which encodes it as a key frame.
    feed_closed: AtomicBool,
    /// The newest sample submitted while running, host clock; 0 before the first.
    captured_us: AtomicI64,
    /// When the controller last accepted an encoded frame, host clock; 0 before the first.
    accepted_us: AtomicI64,
    accepted_frames: AtomicU64,
    accepted_bytes: AtomicU64,
    /// Whether this session's active encoder is configured for HEVC 4:4:4 (BGRA capture).
    #[cfg(target_os = "macos")]
    hevc_444: AtomicBool,
    /// The encoder reported a failure or a stall the worker has not handled yet.
    failed: AtomicBool,
    /// The Windows host's session state, which attaches the encoder to capture
    /// (`direct_media/windows.rs`).
    #[cfg(windows)]
    host: std::sync::OnceLock<std::sync::Weak<dyn EncoderHost>>,
}

impl DirectCapture {
    pub fn install(&self, encoder: Arc<dyn Encoder>) {
        *self
            .encoder
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Some(encoder);
        self.has_encoder.store(true, Ordering::Release);
    }

    /// Removes the encoder; it is destroyed once no callback still holds it.
    pub fn uninstall(&self) -> Option<Arc<dyn Encoder>> {
        self.running.store(false, Ordering::Release);
        #[cfg(target_os = "macos")]
        if self.hevc_444.swap(false, Ordering::AcqRel) {
            platform::notify_capture_controls();
        }
        self.has_encoder.store(false, Ordering::Release);
        self.encoder
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .take()
    }

    pub fn encoder(&self) -> std::sync::RwLockReadGuard<'_, Option<Arc<dyn Encoder>>> {
        self.encoder
            .read()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn current(&self) -> Option<Arc<dyn Encoder>> {
        if !self.has_encoder.load(Ordering::Acquire) {
            return None;
        }
        self.encoder().clone()
    }

    /// Hands one capture sample to the encoder. Returns whether the media worker needs a
    /// wake to re-arm the refresh schedule, which it does while the encoder runs.
    ///
    /// # Safety
    /// `pixels` is a buffer [`Encoder::submit`] takes, or null.
    #[cfg(target_os = "macos")]
    pub unsafe fn sample(&self, pixels: *mut std::ffi::c_void, timestamp_us: i64) -> bool {
        if pixels.is_null() {
            return false;
        }
        let Some(encoder) = self.current() else {
            return false;
        };
        unsafe { encoder.submit(pixels, timestamp_us) };
        if !self.is_feeding() {
            return false;
        }
        self.captured_us.fetch_max(timestamp_us, Ordering::AcqRel);
        true
    }

    /// Hands one picture to the encoder, as [`Self::sample`] does on macOS. Returns whether
    /// the media worker needs a wake to re-arm the refresh schedule, which it does while the
    /// encoder runs.
    #[cfg(target_os = "linux")]
    pub fn sample_picture(&self, picture: Arc<Picture>) -> bool {
        let Some(encoder) = self.current() else {
            return false;
        };
        let capture_us = picture.capture_us;
        encoder.submit_picture(picture);
        if !self.is_feeding() {
            return false;
        }
        self.captured_us.fetch_max(capture_us, Ordering::AcqRel);
        true
    }

    /// StartCapture's codec, set before the encoder runs. False when the encoder will not
    /// take it; true without an encoder, which has nothing to run.
    pub fn set_codec(&self, codec: VideoCodec) -> bool {
        let Some(encoder) = self.current() else {
            #[cfg(target_os = "macos")]
            if self.hevc_444.swap(false, Ordering::AcqRel) {
                platform::notify_capture_controls();
            }
            return true;
        };
        let accepted = encoder.set_codec(codec);
        #[cfg(target_os = "macos")]
        if accepted {
            let wants_444 = codec == VideoCodec::Hevc444;
            if self.hevc_444.swap(wants_444, Ordering::AcqRel) != wants_444 {
                platform::notify_capture_controls();
            }
        }
        accepted
    }

    /// Whether this session's active Direct encoder currently uses HEVC 4:4:4 (requiring BGRA).
    #[cfg(target_os = "macos")]
    pub fn is_hevc_444(&self) -> bool {
        self.hevc_444.load(Ordering::Acquire)
    }

    /// StartCapture and StopCapture. While the feed is closed the encoder stays stopped and
    /// starts when the feed opens.
    pub fn set_running(&self, running: bool) {
        if let Some(encoder) = self.current() {
            encoder.set_running(running && !self.feed_closed.load(Ordering::Acquire));
        }
        self.running.store(running, Ordering::Release);
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// Whether what capture hands the encoder is encoded now: an attempt runs and no
    /// display switch holds the feed closed.
    pub fn is_feeding(&self) -> bool {
        self.is_running() && !self.feed_closed.load(Ordering::Acquire)
    }

    /// Closes the feed for a display switch. Once this returns no frame of what capture
    /// handed the encoder before is submitted: stopping the encoder waits for its encodes.
    /// On a Mac the buffer it kept is dropped, so the next start is not made of it; a
    /// Windows encoder keeps its newest texture until capture hands it the first frame of the
    /// output it switches to, which a switch waits for before the feed opens. A Linux host
    /// switches no display (docs/direct.md §23.1).
    #[cfg(not(target_os = "linux"))]
    pub fn close_feed(&self) {
        self.feed_closed.store(true, Ordering::Release);
        if let Some(encoder) = self.current() {
            encoder.set_running(false);
            #[cfg(target_os = "macos")]
            encoder.drop_newest();
        }
    }

    /// Opens the feed again: a running attempt's encoder starts, with a key frame of the
    /// newest sample, which is the new display's.
    #[cfg(not(target_os = "linux"))]
    pub fn open_feed(&self) {
        self.feed_closed.store(false, Ordering::Release);
        if !self.is_running() {
            return;
        }
        if let Some(encoder) = self.current() {
            encoder.set_running(true);
        }
    }

    /// The controller accepted an encoded video frame of `encoded_bytes` at `at_us`.
    pub fn accepted(&self, at_us: i64, encoded_bytes: u64) {
        self.accepted_us.fetch_max(at_us, Ordering::AcqRel);
        self.accepted_bytes
            .fetch_add(encoded_bytes, Ordering::Relaxed);
        self.accepted_frames.fetch_add(1, Ordering::Release);
    }

    /// Cumulative `(frames, encoded_bytes)` accepted by the controller for this capture.
    pub fn accepted_totals(&self) -> (u64, u64) {
        let frames = self.accepted_frames.load(Ordering::Acquire);
        let bytes = self.accepted_bytes.load(Ordering::Relaxed);
        (frames, bytes)
    }

    /// The encoder failed or stalled; returns true, so the caller wakes the worker.
    pub fn encoder_failed(&self) -> bool {
        self.failed.store(true, Ordering::Release);
        true
    }

    pub fn take_failure(&self) -> bool {
        self.failed.swap(false, Ordering::AcqRel)
    }

    pub fn kick(&self) {
        if let Some(encoder) = self.current() {
            encoder.kick();
        }
    }

    pub fn inject_stall(&self) {
        if let Some(encoder) = self.current() {
            encoder.inject_stall();
        }
    }

    /// Forces a key frame; one forced while the encoder is busy applies to its next encode.
    pub fn request_key_frame(&self) {
        if let Some(encoder) = self.current() {
            encoder.refresh(true);
        }
    }

    /// Invalidates unacknowledged reference frames captured after `acked_capture_us`.
    pub fn invalidate_after(&self, acked_capture_us: i64) {
        if let Some(encoder) = self.current() {
            encoder.invalidate_after(acked_capture_us);
        }
    }
}

/// Runs the §8.3 refresh schedule and heartbeat against the encoder on the media worker,
/// and applies bitrate changes, re-arming the schedule when the QP cap loosens, and the
/// quality policy's frame-rate cap.
#[derive(Default)]
pub(crate) struct Refresher {
    schedule: RefreshSchedule,
    /// Capture ran at the previous tick.
    running: bool,
    seen_capture_us: i64,
    seen_accepted_us: i64,
    max_qp: Option<u8>,
    /// The bitrate of the newest SetBitrate, which a new frame-rate cap repeats.
    bitrate_bps: Option<u32>,
    /// The quality policy's frame-rate cap, 0 for none.
    max_fps: u8,
    heartbeats: u64,
}

impl Refresher {
    /// Synchronises capture and acceptance timestamps with the refresh schedule. Returns `true`
    /// while capture is actively feeding.
    pub fn observe(&mut self, now_us: i64, capture: &DirectCapture) -> bool {
        if !capture.is_feeding() {
            self.schedule.clear();
            self.running = false;
            return false;
        }
        // An attempt's start encodes the newest buffer as a key frame; on a still screen no capture follows, so the
        // schedule runs from the start as if one had.
        if !self.running {
            self.running = true;
            self.schedule.captured(now_us);
        }
        let captured = capture.captured_us.load(Ordering::Acquire);
        if captured > self.seen_capture_us {
            self.seen_capture_us = captured;
            self.schedule.captured(captured);
        }
        let accepted = capture.accepted_us.load(Ordering::Acquire);
        if accepted > self.seen_accepted_us {
            self.seen_accepted_us = accepted;
            self.schedule.accepted(accepted);
        }
        true
    }

    /// Re-encodes whatever is due at `now_us`; the encoder skips a refresh it cannot
    /// start, and a skipped heartbeat is retried at the next tick.
    pub fn tick(&mut self, now_us: i64, presenting: bool, capture: &DirectCapture) {
        if !self.observe(now_us, capture) {
            return;
        }
        let Some(encoder) = capture.current() else {
            return;
        };
        while let Some(refresh) = self.schedule.due(now_us, presenting) {
            let started = encoder.refresh(false);
            if refresh == Refresh::Heartbeat {
                if started {
                    self.heartbeats += 1;
                } else {
                    self.schedule.heartbeat_busy(now_us);
                }
            }
        }
    }

    /// Applies SetBitrate (docs/direct.md §7.7, §8.1).
    pub fn set_rate(
        &mut self,
        now_us: i64,
        bitrate_bps: u32,
        max_qp: u8,
        sampling_fps: u32,
        capture: &DirectCapture,
    ) {
        if let Some(encoder) = capture.current() {
            encoder.set_rate(bitrate_bps, self.expected_fps(sampling_fps), max_qp);
        }
        if leaves_constrained(self.max_qp, max_qp) && capture.is_running() {
            self.schedule.captured(now_us);
        }
        self.max_qp = Some(max_qp);
        self.bitrate_bps = Some(bitrate_bps);
    }

    /// Applies SetQuality's frame-rate cap (quality controls, "Host actuators"): the encoder
    /// admits at most `max_fps` encodes a second, and its frame-rate hint follows, with the
    /// bitrate and quantiser cap in force. 0 lifts the cap.
    pub fn set_max_fps(&mut self, max_fps: u8, sampling_fps: u32, capture: &DirectCapture) {
        if max_fps == self.max_fps {
            return;
        }
        self.max_fps = max_fps;
        let Some(encoder) = capture.current() else {
            return;
        };
        encoder.set_max_fps(max_fps.into());
        if let (Some(bitrate_bps), Some(max_qp)) = (self.bitrate_bps, self.max_qp) {
            encoder.set_rate(bitrate_bps, self.expected_fps(sampling_fps), max_qp);
        }
    }

    /// The encoder's frame-rate hint: capture's, under the frame-rate cap.
    fn expected_fps(&self, sampling_fps: u32) -> u32 {
        match self.max_fps {
            0 => expected_fps(sampling_fps),
            cap => expected_fps(sampling_fps).min(cap.into()),
        }
    }

    pub fn note_encoded_bytes(&mut self, bytes: u64) {
        self.schedule.note_encoded_bytes(bytes);
    }

    pub fn deadline(&self, presenting: bool) -> Option<i64> {
        self.schedule.next_deadline(presenting)
    }

    pub fn heartbeats(&self) -> u64 {
        self.heartbeats
    }
}

/// THE RELEASE SWITCH for Direct version 2 (docs/direct.md, "Release readiness"): whether a host
/// on any channel but development serves sessions without a WebRTC peer. On since the owner
/// answered the open questions of the release review (2026-10-23). It turns on macOS release
/// hosts, and Windows release hosts built with `windows-direct-session` (the build that ships
/// one must name it), and Linux hosts built with `linux-direct-session`. A host off development answers `direct` only while
/// it holds its identity (`answers_direct_now`). No host answers Direct version 1, beside a
/// WebRTC peer, any more (issue 402).
const RELEASE_SERVES_DIRECT_SESSIONS: bool = true;

/// Whether a host of `channel` serves Direct version 2 sessions, `release_serves_sessions`
/// being the release switch. A development host serves them while its development preference
/// (`preferred`) allows it. Any other host reads no preference: it serves them as the switch
/// says.
fn direct_answers(
    channel: &str,
    release_serves_sessions: bool,
    preferred: impl FnOnce() -> bool,
) -> bool {
    if channel == "development" {
        return preferred();
    }
    release_serves_sessions
}

fn answers_here() -> bool {
    direct_answers(
        rdx_control::CHANNEL,
        RELEASE_SERVES_DIRECT_SESSIONS,
        development_preference,
    )
}

/// Whether a host that serves Direct version 2 answers `direct` to a request now, holding
/// `is_signing`: whether it holds the identity it signs its acceptances with. A host of any
/// channel but development answers only while it does, since a viewer of such a channel takes
/// no unsigned `direct` acceptance over Tailscale (docs/direct.md §22.1); without one it
/// answers as a host that serves none, so the viewer is told `Unavailable` and not refused
/// as a protocol error. A development host answers either way, as its viewers take both.
/// Every host that answers desktop requests asks it; a macOS build without `public-session`
/// answers none.
#[cfg(any(not(target_os = "macos"), feature = "public-session"))]
pub(crate) fn answers_direct_now(is_signing: bool) -> bool {
    is_signing || rdx_control::CHANNEL == "development"
}

/// Whether this host serves Direct version 2, sessions without a WebRTC peer (docs/direct.md
/// §19): its build can ([`builds_direct_sessions`]), its channel and preference allow it
/// ([`direct_answers`]), and it has an encoder: a hardware H.264 one, or on a Windows host
/// without one, Microsoft's software H.264 encoder (§8.6).
pub(crate) fn serves_direct_sessions() -> bool {
    builds_direct_sessions() && answers_here() && DirectEncoder::available()
}

/// The Direct media start bitrate and QP cap (docs/direct.md §7.7, §17); the controller's
/// SetBitrate replaces both.
const START_BITRATE_BPS: u32 = 25_000_000;
const MAX_QP: u8 = 36;

/// Session totals for the latency line and `development_video_timing` (docs/direct.md §11.4).
#[derive(Debug, Clone, Default)]
pub(crate) struct DirectReport {
    pub host: HostStats,
    pub encoder: Option<EncoderStats>,
    pub heartbeats: u64,
    /// What a session's loop counts beside its controller; None until the loop adds it.
    pub peerless: Option<Peerless>,
    /// The session settled `quality`, and `host.quality` holds its policy's totals.
    pub quality: bool,
    /// The totals of the session's sound lane; None in a session that ran none.
    pub audio: Option<AudioReport>,
    /// The display switches of a session that settled `displays`; None in any other.
    pub displays: Option<rdx_host::display_switch::DisplayTotals>,
    /// Input events Windows refused or kept from the window in front, which ran with more
    /// rights than the host; None on a host that does not count them (macOS).
    pub input_refused: Option<u64>,
}

/// What a session's sound lane did (the Direct audio design, §7: the host's `dm_audio_*`
/// scalars). Counts and times only: nothing of the sound.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AudioReport {
    /// AUDIO the sink took.
    pub sent: u64,
    /// Frames encoded that the sink refused, and blocks an encoder error dropped.
    pub dropped: u64,
    /// Pauses the stream went into, for silence or for the policy's paused point.
    pub pauses: u64,
    pub encoder_errors: u64,
    /// The refused frames of `dropped` by the sink's reason: the socket would have blocked;
    /// it refused for another reason; the send budget's bucket did not hold them; and no
    /// attempt could take them (stale, consent-paused, or none validated).
    pub would_block: u64,
    pub send_failed: u64,
    pub over_budget: u64,
    pub no_attempt: u64,
    /// Each encode, from the block to its frame.
    pub encode: LatencySummary,
    /// Each block's age as the lane took it from the mailbox: from its first sample's
    /// capture to the take.
    pub capture_age: LatencySummary,
    /// The part of `capture_age` before capture's callback published the block (issue 171).
    pub callback_age: LatencySummary,
    /// The part of `capture_age` from the publish to the lane's take.
    pub mailbox: LatencySummary,
    /// Why the lane ended before the session stopped it, when it did.
    pub ended_by: Option<&'static str>,
    /// Where capture took the sound from, as `RDX_DESKTOP_AUDIO_*` of a macOS host's capture
    /// (1 ScreenCaptureKit, 2 the Core Audio tap, issue 171); 0 when the host did not say,
    /// which a Windows host never does.
    pub source: u64,
}

/// A session's sound lane as its Direct media drives it (the Direct audio design, §5.5 and
/// §5.6): the policy's point and the host's setting reach it, and the session's end stops
/// it.
pub(crate) trait SoundLane {
    /// The policy's newest point, which holds from the next block. Never blocks.
    fn set_point(&self, point: SoundPoint);
    /// Whether the host shares sound, by its setting: while it does not, no block goes
    /// further than the lane, and the first one after any change starts a new stream, with
    /// RESET. Holds from the next block. Never blocks.
    #[cfg(any(
        all(target_os = "macos", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session"),
        all(target_os = "linux", feature = "linux-direct-session")
    ))]
    fn set_sharing(&self, is_sharing: bool);
    /// Whether no block the lane took before the last [`Self::set_sharing`] is still on its
    /// way to the viewer.
    #[cfg(any(
        all(target_os = "macos", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session"),
        all(target_os = "linux", feature = "linux-direct-session")
    ))]
    fn is_quiet(&self) -> bool;
    /// Whether the lane ended by itself, before the session stopped it: it sends nothing
    /// more.
    #[cfg(any(
        all(target_os = "macos", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session"),
        all(target_os = "linux", feature = "linux-direct-session")
    ))]
    fn has_ended(&self) -> bool;
    /// Stops the lane and gives its totals; nothing is encoded or sent once this returns.
    fn stop(&mut self) -> AudioReport;
}

/// The totals of a session without a WebRTC peer that its Direct controller does not count
/// (the standalone Direct session design, "Observability"). The class of the address it used
/// and the viewer's upgrades are the controller's own totals, in `HostStats`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Peerless {
    /// How many addresses the list the session held at its end offered.
    pub paths_offered: u64,
    /// Input grants that went out over UDP.
    pub grants_sent: u64,
}

/// The Direct media side of one host session, on the media worker (docs/direct.md §12.2).
pub(crate) struct DirectSession {
    controller: HostController,
    capture: Arc<DirectCapture>,
    encoder: Option<Arc<DirectEncoder>>,
    refresher: Refresher,
    fault: Option<FaultTimer>,
    /// How many `StartCapture` and `StopCapture` actions were executed: the attempts that
    /// validated their source and started the encoder, and those of them that have ended.
    captures_started: u64,
    captures_stopped: u64,
    /// The encoder refused the codec of the newest StartCapture, so that attempt's
    /// StopCapture, the next one, ends no counted start.
    is_start_refused: bool,
    /// The session settled `quality` ([`Self::enable_quality`]).
    quality: bool,
    /// The newest SetQuality's long edge, in permille of native, for the owner of the
    /// viewport box ([`Self::take_quality_scale`]).
    quality_scale: Option<u16>,
    /// The newest encoded QUALITY_STATE not yet sent ([`Self::take_quality_state`]).
    quality_state: Option<Vec<u8>>,
    /// When the encoder's load last reached the controller.
    load_at_us: Option<i64>,
    /// Last observed admitted video frame/byte counters for static-refresh convergence.
    last_video_frames: u64,
    last_video_bytes: u64,
    /// The session's sound lane, once it settled `audio` ([`Self::enable_audio`]).
    audio: Option<Box<dyn SoundLane + Send>>,
    /// The policy's newest sound point; full until it gives one.
    sound_point: SoundPoint,
    /// Sound points the policy gave while no lane ran. None is expected: the policy gives
    /// them only once the session's sound is on ([`HostController::set_audio`]).
    sound_points_dropped: u64,
    /// The host shares sound, by its setting ([`Self::set_sharing`]).
    #[cfg(any(
        all(target_os = "macos", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session"),
        all(target_os = "linux", feature = "linux-direct-session")
    ))]
    is_sharing: bool,
    /// The lane's end by itself reached the controller ([`Self::follow_lane`]).
    #[cfg(any(
        all(target_os = "macos", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session"),
        all(target_os = "linux", feature = "linux-direct-session")
    ))]
    is_lane_end_followed: bool,
}

/// The controller's configuration for one host session: the media worker's wake, the
/// encoder's kick when the admission gate opens, and the session's input.
fn host_config(
    capture: &Arc<DirectCapture>,
    wake: SenderWake,
    input: Option<Arc<dyn HostInputSink>>,
    allow_hevc_444: bool,
) -> HostConfig {
    let admission = Arc::clone(capture);
    let mut encoders = encoder_codecs();
    if !allow_hevc_444 {
        encoders = encoders.without(VideoCodec::Hevc444);
    }
    HostConfig {
        enabled: true,
        preferred_port: DIRECT_MEDIA_PORT,
        // The firewall rule names the port, so a Windows host never binds another: a port in
        // use is `bind_failed` (docs/direct.md §3.9; the Windows Direct host design, §4.6).
        ephemeral_fallback: cfg!(not(windows)),
        wake: Arc::new(move || wake.wake()),
        admission: Arc::new(move || admission.kick()),
        input,
        encoders,
    }
}

impl DirectSession {
    pub fn new(
        controller: HostController,
        capture: Arc<DirectCapture>,
        encoder: Option<Arc<DirectEncoder>>,
        fault: Option<Fault>,
    ) -> Self {
        let (last_video_frames, last_video_bytes) = capture.accepted_totals();
        Self {
            controller,
            capture,
            encoder,
            refresher: Refresher::default(),
            fault: fault.map(FaultTimer::new),
            captures_started: 0,
            captures_stopped: 0,
            is_start_refused: false,
            quality: false,
            quality_scale: None,
            quality_state: None,
            load_at_us: None,
            last_video_frames,
            last_video_bytes,
            audio: None,
            sound_point: SoundPoint::Full,
            sound_points_dropped: 0,
            #[cfg(any(
                all(target_os = "macos", feature = "public-session"),
                all(target_os = "windows", feature = "windows-owned-session"),
                all(target_os = "linux", feature = "linux-direct-session")
            ))]
            is_sharing: true,
            #[cfg(any(
                all(target_os = "macos", feature = "public-session"),
                all(target_os = "windows", feature = "windows-owned-session"),
                all(target_os = "linux", feature = "linux-direct-session")
            ))]
            is_lane_end_followed: false,
        }
    }
}

#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
impl DirectSession {
    /// The session settled `quality` (quality controls, "Feature gate"): the policy runs from
    /// here. Its sound point follows the session's sound only while a lane runs (decision b
    /// of the Direct audio plan); otherwise no state carries one.
    pub fn enable_quality(&mut self) {
        self.controller.enable_quality();
        self.controller.set_audio(self.has_sound());
        self.quality = true;
    }

    /// The session settled `ecn` (RFC 9331 L4S/ECT(1)): the host marks validated Direct v2
    /// video datagrams with ECT(1) and feeds the viewer's authenticated ECT(1)/CE feedback into
    /// the bitrate controller and pacer.
    pub fn enable_ecn(&mut self) {
        self.controller.enable_ecn();
    }

    /// Direct v2: negotiated compact PING/PONG with periodic full-MTU PMTUD probes.
    pub fn enable_compact_ping(&mut self) {
        self.controller.enable_compact_ping();
    }

    /// Direct v2: negotiated adaptive low/zero FEC on 0%-loss NACK paths.
    pub fn enable_adaptive_fec(&mut self) {
        self.controller.enable_adaptive_fec();
    }

    /// Direct v2: negotiated unpadded single/last data shard on VIDEO / VIDEO_RETX.
    pub fn enable_unpadded_shards(&mut self) {
        self.controller.enable_unpadded_shards();
    }

    /// Direct v2: negotiated 20 ms low-data Opus mode for metered/low-rate links.
    pub fn enable_audio_low_data(&mut self) {
        self.controller.enable_audio_low_data();
    }

    /// The session settled `audio` (the Direct audio design, §5.1): its controller may seal
    /// AUDIO, and `start` starts its sound lane over the controller's sink. A lane that
    /// cannot start leaves the session without sound, which is said once in the host log.
    /// Only a host built with the codec has a lane to start.
    #[cfg(feature = "direct-audio")]
    pub fn enable_audio<L: SoundLane + Send + 'static>(
        &mut self,
        is_sharing: bool,
        start: impl FnOnce(rdx_direct_media::host::AudioSink) -> std::io::Result<L>,
    ) {
        self.is_sharing = is_sharing;
        self.controller.enable_audio();
        match start(self.controller.audio_sink()) {
            Ok(lane) => {
                self.audio = Some(Box::new(lane));
                self.controller.set_audio(self.has_sound());
            }
            Err(_) => log_note("direct media: the sound lane did not start; no sound is sent"),
        }
    }

    /// Whether the session's sound lane runs, has not ended by itself, and the host shares
    /// sound.
    fn has_sound(&self) -> bool {
        self.is_sharing && self.has_lane()
    }

    /// Whether a sound lane started and has not ended by itself.
    fn has_lane(&self) -> bool {
        self.audio.as_ref().is_some_and(|lane| !lane.has_ended())
    }

    /// What the host's AUDIO_STATE says of the session's sound now (the Direct audio design,
    /// §5.6). None in a session without a running lane.
    pub fn audio_state(&self) -> Option<HostAudioState> {
        self.audio_state_sharing(self.is_sharing)
    }

    /// What AUDIO_STATE says with the host sharing sound or not, in a session whose sound
    /// lane runs: off while the host does not share it, paused while the policy's point is,
    /// sending otherwise. None in any other session.
    pub fn audio_state_sharing(&self, is_sharing: bool) -> Option<HostAudioState> {
        self.has_lane()
            .then_some(match (is_sharing, self.sound_point) {
                (false, _) => HostAudioState::Off,
                (true, SoundPoint::Paused) => HostAudioState::Paused,
                (true, SoundPoint::Full | SoundPoint::Reduced) => HostAudioState::Sending,
            })
    }

    /// Whether the host shares sound, as the session last followed it.
    pub fn is_sharing(&self) -> bool {
        self.is_sharing
    }

    /// The host's setting (the Direct audio design, §5.6): from the lane's next block
    /// nothing is encoded or sent while the host does not share sound. Every change starts
    /// the sound point over at full, as the policy does when the session's sound reaches
    /// it ([`HostController::set_audio`]). Never blocks.
    pub fn set_sharing(&mut self, is_sharing: bool) {
        if self.is_sharing == is_sharing {
            return;
        }
        self.is_sharing = is_sharing;
        self.sound_point = SoundPoint::Full;
        if let Some(lane) = &self.audio {
            lane.set_point(SoundPoint::Full);
            lane.set_sharing(is_sharing);
        }
        self.controller.set_audio(self.has_sound());
    }

    /// A lane that ended by itself takes the session's sound with it: the policy's sound
    /// point stops following it, once.
    pub fn follow_lane(&mut self) {
        if self.is_lane_end_followed || self.audio.is_none() || self.has_lane() {
            return;
        }
        self.is_lane_end_followed = true;
        self.controller.set_audio(false);
    }

    /// Whether no block the lane took before the last [`Self::set_sharing`] can still reach
    /// the viewer: true at once in a session without a running lane.
    pub fn is_sound_quiet(&self) -> bool {
        self.audio
            .as_ref()
            .is_none_or(|lane| lane.has_ended() || lane.is_quiet())
    }

    /// The newest QUALITY_REQUEST of a session that settled `quality`, as decoded.
    pub fn set_quality(&mut self, request: rdx_input::quality::Request) {
        self.controller.set_quality(request);
    }

    /// The capture as the owner of the viewport box applied it
    /// ([`HostController::set_capture`]).
    pub fn set_capture(&mut self, capture: Capture) {
        self.controller.set_capture(capture);
    }

    /// The newest SetQuality's long edge in permille of the display's native long edge, once.
    pub fn take_quality_scale(&mut self) -> Option<u16> {
        self.quality_scale.take()
    }

    /// The newest QUALITY_STATE, encoded, once: the owner sends it as `control` when the
    /// control lane is free, and a newer one replaces it until then.
    pub fn take_quality_state(&mut self) -> Option<Vec<u8>> {
        self.quality_state.take()
    }

    /// Enables or disables reverse viewer-to-host microphone (`0x31`) datagram acceptance on
    /// the Direct v2 controller. Fail-closed (`false`) until a virtual mic sink is confirmed active.
    pub fn set_takes_mic(&mut self, takes: bool) {
        self.controller.set_takes_mic(takes);
    }

    /// Takes the controller's reverse microphone packet receiver once per session.
    pub fn take_mic_receiver(&mut self) -> Option<rdx_direct_media::host::MicReceiver> {
        self.controller.take_mic_receiver()
    }

    /// Attaches or clears the wake callback invoked when a validated `0x31` mic packet arrives.
    pub fn set_mic_wake(&mut self, wake: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.controller.set_mic_wake(wake);
    }
}

impl DirectSession {
    /// The encoder applies a new quantiser cap at its next encode: under low-latency rate
    /// control. Under the default rate control the cap waits for a key frame, so a state
    /// never claims it live there (§8.1).
    fn is_max_qp_live(&self) -> bool {
        self.encoder
            .as_ref()
            .is_some_and(|encoder| applies_max_qp_at_once(encoder))
    }

    /// Hands the encoder's counts to the policy at most every `ENCODER_LOAD_INTERVAL_US`
    /// while capture runs.
    fn report_load(&mut self, now_us: i64) {
        let is_due = self.load_due(now_us).is_some_and(|due| due <= now_us);
        let Some(encoder) = self.encoder.as_ref().filter(|_| is_due) else {
            return;
        };
        let stats = encoder.stats();
        self.controller
            .encoder_load(stats.submitted, stats.replaced_pending);
        self.load_at_us = Some(now_us);
    }

    /// When the encoder's load is next due, while a `quality` session captures.
    fn load_due(&self, now_us: i64) -> Option<i64> {
        if !self.quality || !self.capture.is_running() || self.encoder.is_none() {
            return None;
        }
        Some(
            self.load_at_us
                .map_or(now_us, |at| at + ENCODER_LOAD_INTERVAL_US),
        )
    }
}

#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
impl DirectSession {
    /// The Direct media of a session (the standalone Direct session design): a version 2
    /// controller that holds the session's `binding`, and the Direct encoder, gated by the
    /// controller's admission and installed for capture, which keeps the idle companion
    /// session open and codes CAVLC unless the development preferences turn them off
    /// (docs/direct.md §8.1). None when
    /// the controller or the encoder cannot be made, and then the session runs no Direct
    /// attempt. The controller is never let name a loopback address: only a harness makes
    /// one that may.
    pub fn start_standalone(
        capture: &Arc<DirectCapture>,
        wake: SenderWake,
        input: Option<Arc<dyn HostInputSink>>,
        fault: Option<Fault>,
        binding: [u8; 32],
        allow_hevc_444: bool,
    ) -> Option<Self> {
        let config = host_config(capture, wake.clone(), input, allow_hevc_444);
        let mut controller = HostController::new_for(DmVersion::V2, config).ok()?;
        controller.set_binding(binding).ok()?;
        let (companion, cavlc) = (companion_preference(), cavlc_preference());
        let encoder =
            start_encoder(controller.frame_sink(), capture, wake, companion, cavlc).ok()?;
        let capture = Arc::clone(capture);
        Some(Self::new(controller, capture, Some(encoder), fault))
    }

    /// One DM message of a session without a WebRTC peer, as its `direct` signal carried it.
    /// Nothing it contains ends the session (docs/direct.md §3.2).
    pub fn control(&mut self, message: &[u8]) {
        self.controller.control(message);
    }

    /// The addresses a session without a WebRTC peer may use, cheapest first
    /// (`HostController::set_paths`). The controller sends the list itself.
    pub fn set_paths(&mut self, paths: &[PathEntry]) -> Result<(), PathsError> {
        self.controller.set_paths(paths)
    }

    /// One input grant over UDP (`HostController::send_grant`). An `Err` sent nothing and is
    /// no fault of the session.
    pub fn send_grant(&mut self, grant: [u8; 24]) -> Result<(), GrantError> {
        self.controller.send_grant(grant)
    }

    /// A new layout generation for the next submitted frame, whatever its size
    /// (`HostController::begin_layout`): capture is pointed at another display.
    pub fn begin_layout(&mut self) -> u16 {
        self.controller.begin_layout()
    }

    /// How many attempts validated their source and started the encoder, and how many of
    /// those have ended; an attempt whose codec the encoder refused is in neither. Each such
    /// end ends the input lease of a session without a WebRTC peer.
    pub fn captures(&self) -> (u64, u64) {
        (self.captures_started, self.captures_stopped)
    }
}

impl DirectSession {
    /// Handles encoder failures and faults, executes every due action in order and runs
    /// the refresh schedule; returns how soon to poll again.
    pub fn poll(
        &mut self,
        now_us: i64,
        sampling_fps: u32,
        send: &mut impl FnMut(Vec<u8>),
    ) -> Option<Duration> {
        if self.capture.take_failure() {
            self.controller.encoder_failed();
        }
        self.report_load(now_us);
        self.drain(now_us, sampling_fps, send);
        let presenting = self.controller.is_presenting();
        match self
            .fault
            .as_mut()
            .and_then(|fault| fault.poll(now_us, presenting))
        {
            Some(FaultKind::EncoderFail) => {
                self.controller.encoder_failed();
                self.drain(now_us, sampling_fps, send);
            }
            Some(FaultKind::EncoderStall) => self.capture.inject_stall(),
            #[cfg(windows)]
            Some(FaultKind::Starve) => self.capture.inject_starve(),
            #[cfg(windows)]
            Some(FaultKind::AccessLost) => self.capture.inject_access_lost(),
            None => {}
        }
        let presenting = self.controller.is_presenting();
        self.refresher.observe(now_us, &self.capture);
        let (video_frames, video_bytes) = self.capture.accepted_totals();
        if video_frames < self.last_video_frames {
            self.last_video_frames = video_frames;
            self.last_video_bytes = video_bytes;
        } else if video_frames > self.last_video_frames {
            let delta_frames = video_frames - self.last_video_frames;
            let delta_bytes = video_bytes.saturating_sub(self.last_video_bytes);
            self.last_video_frames = video_frames;
            self.last_video_bytes = video_bytes;
            self.refresher
                .note_encoded_bytes(delta_bytes / delta_frames);
        }
        self.refresher.tick(now_us, presenting, &self.capture);
        self.next_wait(now_us, presenting)
    }

    fn drain(&mut self, now_us: i64, sampling_fps: u32, send: &mut impl FnMut(Vec<u8>)) {
        while let Some(action) = self.controller.poll() {
            self.execute(action, now_us, sampling_fps, send);
        }
    }

    /// Executes one host action (docs/direct.md §12.2, §13.1).
    fn execute(
        &mut self,
        action: HostAction,
        now_us: i64,
        sampling_fps: u32,
        send: &mut impl FnMut(Vec<u8>),
    ) {
        match action {
            HostAction::SendControl(message) => send(message),
            HostAction::StartCapture { codec } => {
                if !self.capture.set_codec(codec) {
                    self.is_start_refused = true;
                    self.capture.encoder_failed();
                    log_note(&format!(
                        "direct media: the encoder refused codec {}",
                        codec.name()
                    ));
                    return;
                }
                let (video_frames, video_bytes) = self.capture.accepted_totals();
                self.last_video_frames = video_frames;
                self.last_video_bytes = video_bytes;
                self.capture.set_running(true);
                self.captures_started += 1;
                log_note(&format!(
                    "direct media: validated attempts so far: {}",
                    self.captures_started
                ));
            }
            HostAction::StopCapture => {
                self.capture.set_running(false);
                if std::mem::take(&mut self.is_start_refused) {
                    return;
                }
                self.captures_stopped += 1;
                log_note(&format!(
                    "direct media: ended validated attempts so far: {}",
                    self.captures_stopped
                ));
            }
            HostAction::RequestKeyframe => self.capture.request_key_frame(),
            HostAction::InvalidateAfter { acked_capture_us } => {
                self.capture.invalidate_after(acked_capture_us);
            }
            HostAction::SetBitrate { bps, max_qp } => {
                // Hardware encoders take at most 200 Mbps (BITRATE_CEILING_MAX_ENCODER); hold any
                // higher rate to that so none is refused and its old rate kept.
                const MAX_ENCODER_BITRATE_BPS: u32 = 200_000_000;
                let bps = bps.min(MAX_ENCODER_BITRATE_BPS);
                self.refresher
                    .set_rate(now_us, bps, max_qp, sampling_fps, &self.capture);
            }
            // An attempt that presents says so, and one that ends after it did says so again,
            // for WebRTC video a host no longer runs beside it (issue 402): nothing to do.
            HostAction::PauseWebrtcVideo | HostAction::ResumeWebrtcVideo => {}
            HostAction::SetQuality {
                long_edge_permille,
                max_fps,
            } => {
                self.refresher
                    .set_max_fps(max_fps, sampling_fps, &self.capture);
                self.quality_scale = Some(long_edge_permille);
            }
            HostAction::QualityState(state) => self.queue_state(state),
            HostAction::SetAudioPoint(point) => self.set_sound_point(point),
        }
    }

    /// The policy's sound point reaches the lane, newest first; it holds from the next block.
    fn set_sound_point(&mut self, point: SoundPoint) {
        self.sound_point = point;
        match &self.audio {
            Some(lane) => lane.set_point(point),
            None => self.sound_points_dropped += 1,
        }
    }

    /// Encodes a QUALITY_STATE for the control lane, newest first. One that does not encode
    /// carries an enum number the codec does not know: a host bug, logged by its numbers
    /// and never sent.
    fn queue_state(&mut self, mut state: rdx_input::quality::State) {
        state.live_max_qp &= self.is_max_qp_live();
        match rdx_input::quality::encode_state(state) {
            Ok(bytes) => self.quality_state = Some(bytes.to_vec()),
            Err(_) => log_note(&format!(
                "direct media: a QUALITY_STATE did not encode (condition {}, change {}, reason {}); not sent",
                state.condition.wire(),
                state.last_change.wire(),
                state.last_reason.wire()
            )),
        }
    }

    fn next_wait(&self, now_us: i64, presenting: bool) -> Option<Duration> {
        let controller = self
            .controller
            .next_deadline()
            .map(|deadline| deadline.saturating_duration_since(std::time::Instant::now()));
        let timers = [
            self.refresher.deadline(presenting),
            self.fault.as_ref().and_then(FaultTimer::deadline),
            self.load_due(now_us),
        ]
        .into_iter()
        .flatten()
        .min()
        .map(|due| Duration::from_micros(u64::try_from(due - now_us).unwrap_or(0)));
        [controller, timers].into_iter().flatten().min()
    }

    /// The session is ending: stops the controller, executes its remaining actions without
    /// sending control messages, stops the sound lane, and releases the encoder. The
    /// stopped controller seals nothing, and the lane encodes nothing once this returns.
    pub fn finish(&mut self, now_us: i64) -> DirectReport {
        self.controller.set_takes_mic(false);
        self.controller.set_mic_wake(None);
        self.controller.stop();
        self.drain(now_us, 0, &mut |_| {});
        let audio = self.stop_sound();
        self.capture.uninstall();
        let encoder = self.encoder.take().map(|encoder| encoder.stats());
        let report = DirectReport {
            host: self.controller.stats(),
            encoder,
            heartbeats: self.refresher.heartbeats(),
            peerless: None,
            quality: self.quality,
            audio,
            displays: None,
            input_refused: None,
        };
        log_notes(&report);
        if self.sound_points_dropped > 0 {
            log_note(&format!(
                "direct media: sound points without an audio lane: {}",
                self.sound_points_dropped
            ));
        }
        report
    }

    /// Stops the sound lane, when one ran, and says once in the host log why it had ended
    /// by itself, when it had.
    fn stop_sound(&mut self) -> Option<AudioReport> {
        let report = self.audio.take()?.stop();
        if let Some(ended_by) = report.ended_by {
            log_note(&format!(
                "direct media: the sound lane ended by itself ({ended_by}); encoder errors {}",
                report.encoder_errors
            ));
        }
        Some(report)
    }
}

/// The host's Direct media UDP port (docs/direct.md §3.9).
const DIRECT_MEDIA_PORT: u16 = rdx_control::PUBLIC_PORT;

/// The development fault preference, parsed once per session; a value that does not parse
/// is ignored and logged once (docs/direct.md §8.7).
#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
pub(crate) fn development_fault() -> Option<Fault> {
    match fault_preference()? {
        Ok(fault) => Some(fault),
        Err(_) => {
            log_note(FAULT_NOTE);
            None
        }
    }
}

/// The session's notes: how many attempts it made, and when the last attempt ended because
/// no UDP reached the host.
fn log_notes(report: &DirectReport) {
    log_note(&format!("direct media: {} attempts", report.host.attempts));
    if report.host.last_reason == Reason::NoHello.code() {
        log_note(
            "direct media: no UDP datagram from the viewer reached the host; check the firewall",
        );
    }
}

/// Which Direct a host answers, on every OS (the release review's M1, and the release switch of
/// docs/direct.md, "Release readiness").
#[cfg(test)]
mod answer_tests {
    use super::*;

    /// The switch as the owner turned it (2026-10-23): a host on any channel but development,
    /// or one built for no channel, serves version 2 sessions and reads no preference to
    /// decide it.
    #[test]
    fn a_release_host_serves_version_2_sessions_and_reads_no_preference() {
        for channel in ["release", ""] {
            let answers = direct_answers(channel, RELEASE_SERVES_DIRECT_SESSIONS, || {
                panic!("a {channel:?} host read the development preference")
            });
            assert!(answers, "{channel:?}");
        }
    }

    /// The switch decides on a release host; on a development host the preference alone
    /// decides.
    #[test]
    fn the_release_switch_decides_only_off_the_development_channel() {
        for (channel, switch, preferred, answers) in [
            ("release", true, true, true),
            ("release", false, true, false),
            ("development", false, true, true),
            ("development", true, true, true),
            ("development", true, false, false),
        ] {
            assert_eq!(
                direct_answers(channel, switch, || preferred),
                answers,
                "{channel} switch {switch} preferred {preferred}"
            );
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;

    /// The native host reads the channel as the Rust host does: a development host without
    /// preferences answers Direct media, and one built for release, or for no channel at all,
    /// never does.
    #[test]
    fn only_a_development_host_without_preferences_answers_direct_media_without_faults() {
        assert_eq!(
            development_preference(),
            rdx_control::CHANNEL == "development"
        );
        assert_eq!(fault_preference(), None);
    }

    const MS: i64 = 1_000;

    /// Records what the integration asks of the encoder; `busy` refuses refreshes and
    /// `refuses_codec` every codec.
    #[derive(Default)]
    pub(crate) struct FakeEncoder {
        pub calls: Mutex<Vec<String>>,
        pub busy: AtomicBool,
        pub refuses_codec: AtomicBool,
    }

    impl FakeEncoder {
        fn record(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }

        pub fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }
    }

    impl Encoder for FakeEncoder {
        unsafe fn submit(&self, _pixels: *mut std::ffi::c_void, capture_us: i64) {
            self.record(format!("submit {capture_us}"));
        }
        fn kick(&self) {
            self.record("kick".into());
        }
        fn set_running(&self, running: bool) {
            self.record(format!("running {running}"));
        }
        fn set_codec(&self, codec: VideoCodec) -> bool {
            self.record(format!("codec {}", codec.name()));
            !self.refuses_codec.load(Ordering::Acquire)
        }
        fn drop_newest(&self) {
            self.record("drop_newest".into());
        }
        fn refresh(&self, force_key: bool) -> bool {
            self.record(format!("refresh key={force_key}"));
            !self.busy.load(Ordering::Acquire)
        }
        fn set_rate(&self, bitrate_bps: u32, expected_fps: u32, max_qp: u8) {
            self.record(format!("rate {bitrate_bps} {expected_fps} {max_qp}"));
        }
        fn set_max_fps(&self, max_fps: u32) {
            self.record(format!("max_fps {max_fps}"));
        }
        fn inject_stall(&self) {
            self.record("inject_stall".into());
        }
    }

    fn installed() -> (Arc<FakeEncoder>, DirectCapture) {
        let encoder = Arc::new(FakeEncoder::default());
        let capture = DirectCapture::default();
        capture.install(encoder.clone());
        (encoder, capture)
    }

    fn pixels() -> *mut std::ffi::c_void {
        std::ptr::NonNull::<u8>::dangling().as_ptr().cast()
    }

    #[test]
    fn samples_reach_the_stopped_encoder_and_wake_the_worker_only_while_it_runs() {
        let empty = DirectCapture::default();
        assert!(
            !unsafe { empty.sample(pixels(), 1) },
            "no encoder installed"
        );
        let (encoder, capture) = installed();
        assert!(!unsafe { capture.sample(pixels(), 10) });
        assert!(!unsafe { capture.sample(std::ptr::null_mut(), 11) });
        capture.set_running(true);
        assert!(unsafe { capture.sample(pixels(), 20) });
        capture.set_running(false);
        assert!(!unsafe { capture.sample(pixels(), 30) });
        assert_eq!(
            encoder.take(),
            [
                "submit 10",
                "running true",
                "submit 20",
                "running false",
                "submit 30"
            ]
        );
        assert!(capture.uninstall().is_some());
        assert!(!unsafe { capture.sample(pixels(), 40) });
        assert!(
            encoder.take().is_empty(),
            "nothing reaches a removed encoder"
        );
    }

    /// The display-switch design, section 5, steps 1 and 5: closing the feed stops the encoder
    /// and drops the buffer it kept; while a switch holds the feed closed the encoder stays
    /// stopped, also across an attempt that starts or stops, so what
    /// capture hands it is only kept as the newest, and no sample wakes the worker to refresh;
    /// opening the feed starts the encoder of a running attempt, which encodes the newest
    /// sample as a key frame, and leaves a stopped attempt's encoder stopped.
    #[test]
    fn a_closed_feed_keeps_the_encoder_stopped_until_it_opens() {
        let (encoder, capture) = installed();
        capture.set_running(true);
        capture.close_feed();
        assert!(!unsafe { capture.sample(pixels(), 10) });
        capture.set_running(true);
        assert!(!unsafe { capture.sample(pixels(), 20) });
        capture.open_feed();
        assert!(unsafe { capture.sample(pixels(), 30) });
        capture.close_feed();
        capture.set_running(false);
        capture.open_feed();
        assert!(!unsafe { capture.sample(pixels(), 40) });
        assert_eq!(
            encoder.take(),
            [
                "running true",
                "running false",
                "drop_newest",
                "submit 10",
                "running false",
                "submit 20",
                "running true",
                "submit 30",
                "running false",
                "drop_newest",
                "running false",
                "submit 40"
            ]
        );
    }

    #[test]
    fn an_encoder_failure_is_handled_once_by_the_worker() {
        let capture = DirectCapture::default();
        assert!(!capture.take_failure());
        assert!(capture.encoder_failed());
        assert!(capture.take_failure());
        assert!(!capture.take_failure());
    }

    #[test]
    fn the_refresher_follows_captures_while_running_and_counts_started_heartbeats() {
        let (encoder, capture) = installed();
        let mut refresher = Refresher::default();
        unsafe { capture.sample(pixels(), 1_000 * MS) };
        refresher.tick(1_000 * MS, true, &capture);
        assert_eq!(refresher.deadline(true), None, "stopped: nothing scheduled");
        capture.set_running(true);
        unsafe { capture.sample(pixels(), 1_000 * MS) };
        capture.accepted(1_000 * MS, 40_000);
        refresher.tick(1_000 * MS, true, &capture);
        assert_eq!(refresher.deadline(true), Some(1_100 * MS));
        encoder.take();
        refresher.tick(1_100 * MS, true, &capture);
        assert_eq!(encoder.take(), ["refresh key=false"]);
        // Past the schedule's end only heartbeats remain, one per second without an accepted frame.
        refresher.tick(6_100 * MS, true, &capture);
        assert_eq!(refresher.heartbeats(), 1);
        encoder.busy.store(true, Ordering::Release);
        refresher.tick(7_100 * MS, true, &capture);
        assert_eq!(
            refresher.heartbeats(),
            1,
            "a skipped heartbeat is not counted"
        );
        assert_eq!(
            refresher.deadline(true),
            Some(7_300 * MS),
            "and is retried at the next tick"
        );
        encoder.busy.store(false, Ordering::Release);
        refresher.tick(7_300 * MS, false, &capture);
        assert_eq!(refresher.heartbeats(), 1, "no heartbeat unless presenting");
        capture.set_running(false);
        refresher.tick(7_400 * MS, true, &capture);
        assert_eq!(refresher.deadline(true), None);
    }

    #[test]
    fn an_attempt_starting_on_a_still_screen_arms_the_refresh_schedule() {
        // No capture arrives on a still screen, so without the schedule the attempt's first key frame would be the only
        // frame the viewer gets until the screen changes.
        let (encoder, capture) = installed();
        let mut refresher = Refresher::default();
        capture.set_running(true);
        refresher.tick(1_000 * MS, false, &capture);
        assert_eq!(refresher.deadline(false), Some(1_100 * MS));
        encoder.take();
        refresher.tick(1_100 * MS, false, &capture);
        assert_eq!(encoder.take(), ["refresh key=false"]);
        refresher.tick(6_000 * MS, false, &capture);
        assert_eq!(refresher.deadline(false), None, "until 5 s after the start");
        capture.set_running(false);
        refresher.tick(7_000 * MS, false, &capture);
        capture.set_running(true);
        refresher.tick(8_000 * MS, false, &capture);
        assert_eq!(
            refresher.deadline(false),
            Some(8_100 * MS),
            "each attempt's start arms it again"
        );
    }

    #[test]
    fn set_rate_caps_the_frame_rate_hint_and_rearms_the_schedule_when_qp_loosens() {
        let (encoder, capture) = installed();
        capture.set_running(true);
        encoder.take();
        let mut refresher = Refresher::default();
        refresher.set_rate(0, 25_000_000, 36, 480, &capture);
        assert_eq!(refresher.deadline(false), None);
        refresher.set_rate(0, 6_000_000, 44, 30, &capture);
        assert_eq!(
            refresher.deadline(false),
            None,
            "constraining does not re-arm"
        );
        refresher.set_rate(2_000 * MS, 9_000_000, 36, 0, &capture);
        assert_eq!(refresher.deadline(false), Some(2_100 * MS));
        assert_eq!(
            encoder.take(),
            [
                "rate 25000000 240 36",
                "rate 6000000 30 44",
                "rate 9000000 60 36"
            ]
        );
    }

    /// A session over the fake encoder, and what executing `actions` asked of the encoder.
    #[cfg(feature = "public-session")]
    pub(crate) fn executed(session: &mut DirectSession, actions: Vec<HostAction>) {
        for action in actions {
            session.execute(action, 0, 120, &mut |_| {});
        }
    }

    #[cfg(feature = "public-session")]
    fn fake_session() -> (Arc<FakeEncoder>, DirectSession) {
        let (encoder, capture) = installed();
        let session = DirectSession::new(controller(), Arc::new(capture), None, None);
        encoder.take();
        (encoder, session)
    }

    /// The owner's codec decision (docs/direct.md §8.1): StartCapture runs the encoder in
    /// the codec the answer named, set before it runs, so its first output, a key frame, is
    /// of that codec. An encoder that will not take the codec is a failed encoder, which the
    /// worker handles as any other failure.
    #[cfg(feature = "public-session")]
    #[test]
    fn start_capture_runs_the_encoder_in_the_answered_codec() {
        let (encoder, mut session) = fake_session();
        let start = |codec| HostAction::StartCapture { codec };
        executed(&mut session, vec![start(VideoCodec::Hevc)]);
        assert_eq!(encoder.take(), ["codec hevc", "running true"]);
        assert!(!session.capture.take_failure());
        encoder.refuses_codec.store(true, Ordering::Release);
        executed(&mut session, vec![start(VideoCodec::H264)]);
        assert_eq!(encoder.take(), ["codec h264"], "it does not run");
        assert!(session.capture.take_failure(), "a codec it refused");
    }

    /// What a session's Direct media asked of its sound lane, in order, over a lane whose
    /// end by itself and whose block on its way the test says.
    #[cfg(all(feature = "direct-audio", feature = "public-session"))]
    #[derive(Clone, Default)]
    struct RecordedLane {
        asked: Arc<Mutex<Vec<String>>>,
        is_ended: Arc<std::sync::atomic::AtomicBool>,
        is_busy: Arc<std::sync::atomic::AtomicBool>,
    }

    #[cfg(all(feature = "direct-audio", feature = "public-session"))]
    impl RecordedLane {
        fn asked(&self) -> Vec<String> {
            self.asked.lock().unwrap().clone()
        }
    }

    #[cfg(all(feature = "direct-audio", feature = "public-session"))]
    impl SoundLane for RecordedLane {
        fn set_point(&self, point: SoundPoint) {
            self.asked.lock().unwrap().push(format!("point {point:?}"));
        }

        fn set_sharing(&self, is_sharing: bool) {
            self.asked
                .lock()
                .unwrap()
                .push(format!("sharing {is_sharing}"));
        }

        fn is_quiet(&self) -> bool {
            !self.is_busy.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn has_ended(&self) -> bool {
            self.is_ended.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn stop(&mut self) -> AudioReport {
            self.asked.lock().unwrap().push("stop".to_owned());
            AudioReport {
                sent: 7,
                ..AudioReport::default()
            }
        }
    }

    /// The Direct audio design, §5.5 and §5.6: a session whose sound lane started passes it
    /// the policy's newest point, says paused only while that point is paused, and stops
    /// the lane as it finishes, with the lane's totals in its report. A session without a
    /// lane, also one whose lane did not start, says nothing of sound and reports none.
    #[cfg(all(feature = "direct-audio", feature = "public-session"))]
    #[test]
    fn the_sound_lane_follows_the_policys_point_and_stops_with_the_session() {
        let point = HostAction::SetAudioPoint;
        let (_encoder, mut session) = fake_session();
        assert_eq!(session.audio_state(), None);
        let lane = RecordedLane::default();
        let started = lane.clone();
        session.enable_audio(true, move |_sink| Ok(started));
        assert_eq!(session.audio_state(), Some(HostAudioState::Sending));
        let said = [
            (SoundPoint::Reduced, HostAudioState::Sending),
            (SoundPoint::Paused, HostAudioState::Paused),
            (SoundPoint::Full, HostAudioState::Sending),
        ];
        for (given, state) in said {
            executed(&mut session, vec![point(given)]);
            assert_eq!(session.audio_state(), Some(state), "{given:?}");
        }
        let report = session.finish(0);
        assert_eq!(report.audio.map(|audio| audio.sent), Some(7));
        assert_eq!(
            lane.asked(),
            ["point Reduced", "point Paused", "point Full", "stop"]
        );

        let (_encoder, mut silent) = fake_session();
        silent.enable_audio(true, |_sink| {
            Err::<RecordedLane, _>(std::io::Error::other("no thread"))
        });
        executed(&mut silent, vec![point(SoundPoint::Paused)]);
        assert_eq!(silent.audio_state(), None);
        assert_eq!(silent.finish(0).audio, None);
    }

    /// The host's setting (the Direct audio design, §5.6): a session that stops sharing
    /// says off over any point the policy gave, its lane hears it, and it is quiet only once
    /// no block of the lane is on its way. Every change starts the point over at full.
    /// A lane that ended by itself takes the session's sound with it: nothing more is said
    /// of sound, and nothing of it is on its way.
    #[cfg(all(feature = "direct-audio", feature = "public-session"))]
    #[test]
    fn the_sound_lane_follows_the_hosts_setting_and_a_lane_that_ended_takes_the_sound_along() {
        use std::sync::atomic::Ordering::SeqCst;
        let (_encoder, mut session) = fake_session();
        let lane = RecordedLane::default();
        let started = lane.clone();
        session.enable_audio(true, move |_sink| Ok(started));
        executed(
            &mut session,
            vec![HostAction::SetAudioPoint(SoundPoint::Paused)],
        );
        assert_eq!(
            session.audio_state_sharing(false),
            Some(HostAudioState::Off),
            "what it would say, before it says it"
        );
        assert_eq!(session.audio_state(), Some(HostAudioState::Paused));

        lane.is_busy.store(true, SeqCst);
        session.set_sharing(false);
        session.set_sharing(false);
        assert!(!session.is_sharing());
        assert_eq!(session.audio_state(), Some(HostAudioState::Off));
        assert!(!session.is_sound_quiet(), "a block is on its way");
        lane.is_busy.store(false, SeqCst);
        assert!(session.is_sound_quiet());
        session.set_sharing(true);
        assert_eq!(session.audio_state(), Some(HostAudioState::Sending));
        assert_eq!(
            lane.asked(),
            [
                "point Paused",
                "point Full",
                "sharing false",
                "point Full",
                "sharing true"
            ]
        );

        lane.is_ended.store(true, SeqCst);
        lane.is_busy.store(true, SeqCst);
        session.follow_lane();
        assert_eq!(session.audio_state(), None);
        assert_eq!(session.audio_state_sharing(false), None);
        assert!(session.is_sound_quiet());
    }

    /// "Frame rate": SetQuality's cap reaches the encoder's admission, and `expected_fps` in
    /// `set_rate` follows it with the bitrate and quantiser in force; 0 lifts both. The long
    /// edge goes to the owner of the viewport box, newest first.
    #[cfg(feature = "public-session")]
    #[test]
    fn set_quality_caps_the_encoders_frame_rate_and_its_hint_and_hands_on_the_long_edge() {
        let (encoder, mut session) = fake_session();
        let quality = |long_edge_permille, max_fps| HostAction::SetQuality {
            long_edge_permille,
            max_fps,
        };
        executed(&mut session, vec![quality(1000, 30)]);
        assert_eq!(encoder.take(), ["max_fps 30"], "no rate in force to repeat");
        executed(
            &mut session,
            vec![
                HostAction::SetBitrate {
                    bps: 25_000_000,
                    max_qp: 36,
                },
                quality(500, 24),
                quality(400, 0),
            ],
        );
        assert_eq!(
            encoder.take(),
            [
                "rate 25000000 30 36",
                "max_fps 24",
                "rate 25000000 24 36",
                "max_fps 0",
                "rate 25000000 120 36"
            ]
        );
        assert_eq!(session.take_quality_scale(), Some(400), "the newest only");
        assert_eq!(session.take_quality_scale(), None);
    }

    #[cfg(feature = "public-session")]
    fn state() -> rdx_input::quality::State {
        use rdx_input::quality::{Change, Condition, Reason, State};
        State {
            manual: true,
            size_clamped: false,
            fps_clamped: false,
            bitrate_clamped: false,
            size_change_pending: false,
            sound: None,
            serial: 7,
            native_width: 3456,
            native_height: 2234,
            capture_width: 1728,
            capture_height: 1116,
            fps_cap: 30,
            max_qp: 36,
            target_bitrate_kbps: 25_000,
            ceiling_kbps: 100_000,
            fec_percent: 10,
            condition: Condition::Good,
            last_change: Change::SizeDown,
            last_reason: Reason::Requested,
            last_change_age_ms: 1_234,
            floor_long_edge: 960,
            fps_bound: 120,
            live_size: true,
            live_max_qp: true,
            live_fps: true,
        }
    }

    /// QUALITY_STATE is whole-state: the newest replaces one not yet sent. It claims a live
    /// quantiser cap only for an encoder that applies a new cap at the next encode, which
    /// low-latency rate control does and the default session does not (§8.1); a state that
    /// cannot be encoded is a host bug and goes nowhere.
    #[cfg(feature = "public-session")]
    #[test]
    fn quality_states_wait_for_the_control_lane_newest_first_and_claim_only_a_live_quantiser_cap() {
        use rdx_input::quality::{decode_state, Condition, State};
        let (_, mut session) = fake_session();
        let older = State {
            serial: 6,
            ..state()
        };
        executed(
            &mut session,
            vec![
                HostAction::QualityState(older),
                HostAction::QualityState(state()),
            ],
        );
        let sent = decode_state(&session.take_quality_state().expect("a state")).unwrap();
        assert_eq!(
            sent,
            State {
                live_max_qp: false,
                ..state()
            },
            "no Direct encoder"
        );
        assert_eq!(session.take_quality_state(), None);

        let unencodable = State {
            condition: Condition::Other(0),
            ..state()
        };
        executed(&mut session, vec![HostAction::QualityState(unencodable)]);
        assert_eq!(session.take_quality_state(), None);

        for low_latency_rc in [true, false] {
            let capture = Arc::new(DirectCapture::default());
            let encoder = DirectEncoder::new(
                EncoderSettings {
                    bitrate_bps: START_BITRATE_BPS,
                    expected_fps: START_EXPECTED_FPS,
                    max_qp: MAX_QP,
                    low_latency_rc,
                    companion: false,
                    cavlc: false,
                    codec: Codec::H264,
                },
                Box::new(|_| {}),
                Box::new(|_| {}),
                Box::new(|| true),
            )
            .expect("an encoder");
            let encoder = Arc::new(encoder);
            capture.install(encoder.clone());
            let mut session = DirectSession::new(controller(), capture, Some(encoder), None);
            executed(&mut session, vec![HostAction::QualityState(state())]);
            let sent = decode_state(&session.take_quality_state().expect("a state")).unwrap();
            assert_eq!(sent.live_max_qp, low_latency_rc);
            assert_eq!(
                State {
                    live_max_qp: true,
                    ..sent
                },
                state()
            );
        }
    }

    // ---- What the Direct session tests of other modules share ----

    use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

    /// Loopback sessions keep UDP, encoder and viewer threads busy; tests that time wakes
    /// below a millisecond hold this exclusively, so they never run beside one. A test holds
    /// at most one loopback session at a time: a second read while a writer waits would
    /// deadlock.
    static REAL_TIME: RwLock<()> = RwLock::new(());

    /// Held by a test whose timing assertions need the process to itself.
    pub(crate) fn exclusive_timing() -> RwLockWriteGuard<'static, ()> {
        REAL_TIME.write().unwrap_or_else(|error| error.into_inner())
    }

    pub(crate) fn shared_timing() -> RwLockReadGuard<'static, ()> {
        REAL_TIME.read().unwrap_or_else(|error| error.into_inner())
    }

    /// A 60 fps synthetic encoder behind the admission gate, like VideoToolbox would be:
    /// frames only while running, a key frame first and on request.
    pub(crate) struct FeedingEncoder {
        log: Arc<Mutex<Vec<String>>>,
        running: Arc<AtomicBool>,
        force_key: Arc<AtomicBool>,
        stalled: Arc<AtomicBool>,
        /// The id of the codec it encodes in.
        codec: Arc<std::sync::atomic::AtomicU8>,
    }

    impl FeedingEncoder {
        pub fn start(
            sink: FrameSink,
            capture: &Arc<DirectCapture>,
            log: Arc<Mutex<Vec<String>>>,
        ) -> Arc<Self> {
            let encoder = Arc::new(Self {
                log,
                running: Arc::new(AtomicBool::new(false)),
                force_key: Arc::new(AtomicBool::new(true)),
                stalled: Arc::new(AtomicBool::new(false)),
                codec: Arc::new(std::sync::atomic::AtomicU8::new(VideoCodec::H264.id())),
            });
            let (running, force_key, stalled, codec) = (
                encoder.running.clone(),
                encoder.force_key.clone(),
                encoder.stalled.clone(),
                encoder.codec.clone(),
            );
            let capture = Arc::downgrade(capture);
            std::thread::spawn(move || {
                while let Some(capture) = capture.upgrade() {
                    std::thread::sleep(Duration::from_millis(16));
                    if !running.load(Ordering::Acquire)
                        || !sink.ready()
                        || stalled.load(Ordering::Acquire)
                    {
                        continue;
                    }
                    let key = force_key.swap(false, Ordering::AcqRel);
                    let mut data = vec![0x5a; if key { 20_000 } else { 3_000 }];
                    let encoded_bytes = data.len() as u64;
                    data[..4].copy_from_slice(&[0, 0, 0, 1]);
                    let now = rdx_direct_media::now_us();
                    let accepted = sink.submit(EncodedFrame {
                        data,
                        codec: VideoCodec::from_id(codec.load(Ordering::Acquire))
                            .unwrap_or(VideoCodec::H264),
                        key,
                        recovery: key,
                        capture_us: now - 2_000,
                        encoded_us: now,
                        width: 1280,
                        height: 828,
                    });
                    if accepted {
                        capture.accepted(now, encoded_bytes);
                    } else if key {
                        force_key.store(true, Ordering::Release);
                    }
                }
            });
            encoder
        }

        fn note(&self, call: &str) {
            self.log.lock().unwrap().push(format!("encoder {call}"));
        }
    }

    impl Encoder for FeedingEncoder {
        unsafe fn submit(&self, _pixels: *mut std::ffi::c_void, _capture_us: i64) {}
        fn kick(&self) {}
        /// As the hardware encoder: a start encodes the newest buffer as a key frame.
        fn set_running(&self, running: bool) {
            self.note(&format!("running {running}"));
            if running {
                self.force_key.store(true, Ordering::Release);
            }
            self.running.store(running, Ordering::Release);
        }
        fn set_codec(&self, codec: VideoCodec) -> bool {
            self.codec.store(codec.id(), Ordering::Release);
            true
        }
        fn drop_newest(&self) {
            self.note("drop_newest");
        }
        fn refresh(&self, force_key: bool) -> bool {
            if force_key {
                self.force_key.store(true, Ordering::Release);
            }
            true
        }
        fn set_rate(&self, _bitrate_bps: u32, _expected_fps: u32, _max_qp: u8) {}
        fn set_max_fps(&self, _max_fps: u32) {}
        fn inject_stall(&self) {
            self.note("inject_stall");
            self.stalled.store(true, Ordering::Release);
        }
    }

    /// A version 2 controller on an ephemeral port, with no input.
    pub(crate) fn controller() -> HostController {
        let config = HostConfig {
            enabled: true,
            preferred_port: 0,
            ephemeral_fallback: true,
            wake: Arc::new(|| {}),
            admission: Arc::new(|| {}),
            input: None,
            encoders: rdx_direct_media::CodecSet::H264_ONLY,
        };
        HostController::new_for(rdx_direct_media::DmVersion::V2, config)
            .expect("a version 2 controller")
    }

    /// An attempt whose codec the encoder refused never started capture, so its end is not
    /// counted either: the next attempt's start leaves more started than stopped, which is
    /// what connects control (`direct_session.rs`, `follow_attempts`).
    #[cfg(feature = "public-session")]
    #[test]
    fn an_attempt_whose_codec_was_refused_leaves_the_next_attempt_counted_as_running() {
        let (encoder, mut session) = fake_session();
        let start = HostAction::StartCapture {
            codec: VideoCodec::H264,
        };
        encoder.refuses_codec.store(true, Ordering::Release);
        executed(&mut session, vec![start.clone(), HostAction::StopCapture]);
        assert_eq!(session.captures(), (0, 0));
        encoder.refuses_codec.store(false, Ordering::Release);
        executed(&mut session, vec![start]);
        assert_eq!(session.captures(), (1, 0));
    }

    #[test]
    fn fault_preferences_parse_kind_and_delay_and_reject_everything_else() {
        assert_eq!(
            parse_fault("encoder_fail:1500"),
            Some(Fault {
                kind: FaultKind::EncoderFail,
                after_us: 1_500 * MS
            })
        );
        assert_eq!(
            parse_fault("encoder_stall:0"),
            Some(Fault {
                kind: FaultKind::EncoderStall,
                after_us: 0
            })
        );
        for bad in [
            "",
            "encoder_fail",
            "encoder_fail:",
            "encoder_fail:-1",
            "encoder_fail:+5",
            "encoder_fail: 5",
            "encoder_fail:5 ",
            "encoder_fail:5ms",
            "encoder_fail:99999999999",
            "Encoder_fail:5",
            "drop_all:5",
            "encoder_stall:1:2",
        ] {
            assert_eq!(parse_fault(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_fault_fires_once_its_delay_after_each_attempt_starts_presenting() {
        let mut timer = FaultTimer::new(Fault {
            kind: FaultKind::EncoderFail,
            after_us: 300 * MS,
        });
        assert_eq!(timer.poll(0, false), None);
        assert_eq!(timer.deadline(), None, "armed only by presenting");
        assert_eq!(timer.poll(1_000 * MS, true), None);
        assert_eq!(timer.deadline(), Some(1_300 * MS));
        assert_eq!(timer.poll(1_299 * MS, true), None);
        assert_eq!(timer.poll(1_300 * MS, true), Some(FaultKind::EncoderFail));
        assert_eq!(timer.poll(2_000 * MS, true), None, "once per attempt");
        assert_eq!(timer.deadline(), None);
        assert_eq!(timer.poll(2_100 * MS, false), None);
        assert_eq!(timer.poll(3_000 * MS, true), None);
        assert_eq!(
            timer.poll(3_000 * MS + 300 * MS, true),
            Some(FaultKind::EncoderFail)
        );
        let mut left = FaultTimer::new(Fault {
            kind: FaultKind::EncoderStall,
            after_us: 300 * MS,
        });
        left.poll(0, true);
        assert_eq!(left.poll(100 * MS, false), None, "presenting ended first");
        assert_eq!(left.deadline(), None);
    }

    #[test]
    fn refreshes_run_at_100_ms_then_every_200_ms_until_5_s_after_the_last_capture() {
        let mut schedule = RefreshSchedule::default();
        assert_eq!(schedule.next_deadline(false), None);
        schedule.captured(0);
        let mut fired = Vec::new();
        let mut now = 0;
        while let Some(deadline) = schedule.next_deadline(false) {
            now = deadline;
            assert_eq!(schedule.due(now, false), Some(Refresh::Schedule));
            assert_eq!(schedule.due(now, false), None, "one refresh per tick");
            fired.push(now / MS);
        }
        let expected: Vec<i64> = (0..25).map(|tick| 100 + 200 * tick).collect();
        assert_eq!(fired, expected);
        assert_eq!(*fired.last().unwrap(), 4_900);
        assert!(now < REFRESH_SPAN_US);
    }

    #[test]
    fn a_new_capture_or_leaving_the_constrained_state_restarts_the_refresh_schedule() {
        let mut schedule = RefreshSchedule::default();
        schedule.captured(0);
        assert_eq!(schedule.due(100 * MS, false), Some(Refresh::Schedule));
        schedule.captured(150 * MS);
        assert_eq!(schedule.next_deadline(false), Some(250 * MS));
        assert!(leaves_constrained(Some(44), 36));
        assert!(!leaves_constrained(Some(36), 44));
        assert!(!leaves_constrained(Some(36), 36));
        assert!(!leaves_constrained(None, 36));
        schedule.clear();
        assert_eq!(schedule.next_deadline(true), None);
    }

    #[test]
    fn a_late_wake_skips_missed_ticks_instead_of_bursting() {
        let mut schedule = RefreshSchedule::default();
        schedule.captured(0);
        assert_eq!(schedule.due(750 * MS, false), Some(Refresh::Schedule));
        assert_eq!(schedule.next_deadline(false), Some(900 * MS));
        assert_eq!(schedule.due(750 * MS, false), None);
    }

    #[test]
    fn heartbeats_run_only_while_presenting_after_a_second_without_an_accepted_frame() {
        let mut schedule = RefreshSchedule::default();
        schedule.accepted(0);
        assert_eq!(schedule.next_deadline(false), None);
        assert_eq!(schedule.due(5_000 * MS, false), None);
        assert_eq!(schedule.next_deadline(true), Some(1_000 * MS));
        schedule.accepted(600 * MS);
        schedule.accepted(500 * MS);
        assert_eq!(
            schedule.next_deadline(true),
            Some(1_600 * MS),
            "the newest accepted frame counts"
        );
        assert_eq!(schedule.due(1_599 * MS, true), None);
        assert_eq!(schedule.due(1_600 * MS, true), Some(Refresh::Heartbeat));
        assert_eq!(schedule.next_deadline(true), Some(2_600 * MS));
        assert_eq!(schedule.due(2_600 * MS, true), Some(Refresh::Heartbeat));
        schedule.heartbeat_busy(2_600 * MS);
        assert_eq!(
            schedule.next_deadline(true),
            Some(2_800 * MS),
            "a skipped heartbeat is retried at the next tick"
        );
        schedule.accepted(2_700 * MS);
        assert_eq!(schedule.next_deadline(true), Some(3_700 * MS));
    }

    #[test]
    fn the_refresh_tick_comes_before_a_heartbeat_due_at_the_same_time() {
        let mut schedule = RefreshSchedule::default();
        schedule.accepted(0);
        schedule.captured(900 * MS);
        assert_eq!(schedule.next_deadline(true), Some(1_000 * MS));
        assert_eq!(schedule.due(1_000 * MS, true), Some(Refresh::Schedule));
        assert_eq!(schedule.due(1_000 * MS, true), Some(Refresh::Heartbeat));
    }

    #[test]
    fn refreshes_stop_early_once_encoded_bytes_converge_while_heartbeat_stays_at_1_s() {
        let mut schedule = RefreshSchedule::default();
        schedule.captured(0);
        schedule.accepted(0);
        // First refresh: still refining, even a tiny frame does not stop before REFRESH_MIN_FRAMES.
        assert_eq!(schedule.due(100 * MS, true), Some(Refresh::Schedule));
        schedule.note_encoded_bytes(2_000);
        assert_eq!(schedule.next_deadline(true), Some(300 * MS));
        // Second refresh: skip-frame size stops the post-capture schedule early.
        assert_eq!(schedule.due(300 * MS, true), Some(Refresh::Schedule));
        schedule.accepted(300 * MS);
        schedule.note_encoded_bytes(2_000);
        // Schedule is done, but the 1 s heartbeat stays intact (300 ms + 1000 ms).
        assert_eq!(schedule.next_deadline(true), Some(1_300 * MS));
        assert_eq!(schedule.due(1_300 * MS, true), Some(Refresh::Heartbeat));

        // Larger residual frames keep refining until 4 refreshes, then stop once <= 16 KiB.
        schedule.captured(2_000 * MS);
        for step in 0..4 {
            let at = (2_100 + 200 * step) * MS;
            assert_eq!(schedule.due(at, true), Some(Refresh::Schedule));
            schedule.accepted(at);
            schedule.note_encoded_bytes(10_000);
        }
        assert_eq!(schedule.next_deadline(true), Some(3_700 * MS));
        assert_eq!(schedule.due(3_700 * MS, true), Some(Refresh::Heartbeat));
    }

    #[cfg(feature = "public-session")]
    #[test]
    fn poll_tracks_accepted_video_bytes_across_attempts_without_false_convergence() {
        let (_encoder, mut session) = fake_session();
        let start = HostAction::StartCapture {
            codec: VideoCodec::H264,
        };
        executed(&mut session, vec![start.clone()]);
        // Seed attempt 1 with large encoded frames: even with zero paced wire bytes in
        // HostStats, the refresh schedule must keep refining instead of converging early.
        session.poll(0, 60, &mut |_| {});
        session.capture.accepted(100 * MS, 40_000);
        session.poll(100 * MS, 60, &mut |_| {});
        session.capture.accepted(300 * MS, 40_000);
        session.poll(300 * MS, 60, &mut |_| {});
        assert_eq!(
            session.refresher.deadline(false),
            Some(500 * MS),
            "large accepted frames keep the refresh schedule active"
        );

        // Attempt 2 starts after cumulative attempt-1 frames: cursors seed from current totals
        // rather than zeroing, so attempt-1 counts cannot skew attempt 2's convergence check.
        executed(&mut session, vec![HostAction::StopCapture]);
        session.poll(500 * MS, 60, &mut |_| {});
        executed(&mut session, vec![start]);
        session.poll(1_000 * MS, 60, &mut |_| {});
        // First refresh at +100 ms.
        session.poll(1_100 * MS, 60, &mut |_| {});
        session.capture.accepted(1_100 * MS, 2_000);
        session.poll(1_100 * MS, 60, &mut |_| {});
        assert_eq!(session.refresher.deadline(false), Some(1_300 * MS));
        // Second refresh at +300 ms with skip-frame size stops the post-capture schedule.
        session.poll(1_300 * MS, 60, &mut |_| {});
        session.capture.accepted(1_300 * MS, 2_000);
        session.poll(1_300 * MS, 60, &mut |_| {});
        assert_eq!(
            session.refresher.deadline(false),
            None,
            "skip-size frames in attempt 2 converge cleanly"
        );
    }

    #[test]
    fn the_encoder_rate_hint_follows_capture_sampling_up_to_the_highest_max_fps() {
        assert_eq!(expected_fps(240), 240);
        assert_eq!(expected_fps(165), 165);
        assert_eq!(expected_fps(120), 120);
        assert_eq!(expected_fps(30), 30);
        assert_eq!(expected_fps(480), 240, "the wire's highest max_fps");
        assert_eq!(
            expected_fps(0),
            60,
            "an unknown rate hints the standard rate"
        );
    }
}

#[cfg(all(
    test,
    feature = "direct-audio",
    any(
        all(target_os = "macos", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session"),
        all(target_os = "linux", feature = "linux-direct-session")
    )
))]
mod sound_opt_in_tests {
    use super::*;
    use std::sync::Mutex;

    struct SimpleLane(Arc<Mutex<Vec<String>>>);

    impl SoundLane for SimpleLane {
        fn set_point(&self, point: SoundPoint) {
            self.0.lock().unwrap().push(format!("point {point:?}"));
        }

        fn set_sharing(&self, is_sharing: bool) {
            self.0.lock().unwrap().push(format!("sharing {is_sharing}"));
        }

        fn is_quiet(&self) -> bool {
            true
        }

        fn has_ended(&self) -> bool {
            false
        }

        fn stop(&mut self) -> AudioReport {
            self.0.lock().unwrap().push("stop".to_owned());
            AudioReport::default()
        }
    }

    #[test]
    fn a_sound_lane_started_off_reports_off_and_opts_in_mid_session() {
        let config = HostConfig {
            enabled: true,
            preferred_port: 0,
            ephemeral_fallback: true,
            wake: Arc::new(|| {}),
            admission: Arc::new(|| {}),
            input: None,
            encoders: rdx_direct_media::CodecSet::H264_ONLY,
        };
        let controller = HostController::new_for(DmVersion::V2, config).unwrap();
        let capture = Arc::new(DirectCapture::default());
        let mut session = DirectSession::new(controller, capture, None, None);
        let asked = Arc::new(Mutex::new(Vec::new()));
        let lane_asked = Arc::clone(&asked);
        session.enable_audio(false, move |_sink| Ok(SimpleLane(lane_asked)));
        assert!(!session.is_sharing());
        assert_eq!(session.audio_state(), Some(HostAudioState::Off));
        assert!(session.is_sound_quiet());
        session.set_sharing(true);
        assert!(session.is_sharing());
        assert_eq!(session.audio_state(), Some(HostAudioState::Sending));
        assert_eq!(
            asked.lock().unwrap().as_slice(),
            ["point Full", "sharing true"]
        );
        let _ = session.finish(0);
    }
}
