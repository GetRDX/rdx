//! The Linux side of Direct media's two platform seams (docs/direct.md §23): the H.264 encoder
//! a Linux host's sessions without a WebRTC peer encode with, and the environment variables and
//! log a Linux host reads and writes in place of macOS's user defaults and `os_log`.
//!
//! The host ships no codec here. The encoder is NVIDIA NVENC (`linux_nvenc.rs`, opened at run time
//! via `libcuda.so.1` and `libnvidia-encode.so.1`), else the GPU's VA-API encoder (`rdx-vaapi`),
//! or else the system's own openh264, Cisco's BSD-licensed software encoder, opened at run time
//! (`rdx-openh264`, `linux_openh264.rs`). FFmpeg is deliberately not used: distributions build
//! their libavcodec with GPL code (libx264), and RDX avoids that licence question. A host that
//! has no encoder serves no session without a WebRTC peer, and says once in its log what to
//! install.
//!
//! Each of those encoders is synchronous, one picture in and its access unit out. What the
//! Direct encoder contract asks around it (docs/direct.md §8.2, §8.3, §8.6, §8.7, §13.3) lives
//! here, in [`Engine`]: the newest picture and a pending one, the admission gate before every
//! encode start, the frame-rate cap, forced key frames, the watchdog and fault injection.

use super::{DirectCapture, Encoder, Fault, MAX_QP, START_BITRATE_BPS, START_EXPECTED_FPS};
use rdx_direct_media::host::{EncodedFrameMeta, FrameSink};
use rdx_direct_media::{CodecSet, VideoCodec};
use rdx_host::media_primitives::sender_wait::SenderWake;
use std::ffi::OsStr;
use std::os::fd::AsRawFd;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError,
};
use std::thread::JoinHandle;

#[path = "linux_nvenc.rs"]
mod nvenc;
#[path = "linux_openh264.rs"]
mod openh264;

/// The environment variable that turns Direct media off on a Linux host (`"0"`).
const PREFERENCE_VARIABLE: &str = "RDX_DIRECT_MEDIA";

/// The environment variable that pins a development host to a specific encoder backend
/// (`"nvenc"`, `"vaapi"`, or `"software"`).
const ENCODER_VARIABLE: &str = "RDX_DIRECT_MEDIA_ENCODER";

/// The development fault (docs/direct.md §8.7), as on Windows.
const FAULT_VARIABLE: &str = "RDX_DIRECT_MEDIA_FAULT";

/// The most frames a second a session on a software encoder encodes, and the longest edge of
/// its picture: the Windows software encoder's guesses (docs/direct.md §8.6), not measured on
/// Linux either.
pub(crate) const SOFTWARE_MAX_FPS: u32 = 30;
pub(crate) const SOFTWARE_MAX_LONG_EDGE: u32 = 1920;

/// ENCODER_STALL (docs/direct.md §8.7): an encode without output for this long is a failure.
const ENCODER_STALL_US: i64 = 500_000;

/// How long dropping an encoder waits for its threads before it leaves them to end by
/// themselves. Neither hands anything on once the drop has begun.
const THREAD_JOIN_LIMIT: std::time::Duration = std::time::Duration::from_secs(1);

/// The bit rates and frame rates every encoder here takes (`rdx-vaapi`'s; openh264 takes them
/// too, and the software ceiling keeps its frame rate within its 60).
const MIN_BITRATE_BPS: u32 = 100_000;
const MAX_BITRATE_BPS: u32 = 200_000_000;
const MAX_FPS: u32 = 240;

/// What the host log says once of a fault preference that does not parse. It never repeats
/// the value, which is free text.
pub(crate) const FAULT_NOTE: &str =
    "direct media: RDX_DIRECT_MEDIA_FAULT is not <encoder_fail|encoder_stall>:<ms>; ignored";

/// What a host's Direct sessions encode with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Backend {
    /// NVIDIA NVENC through `libcuda.so.1` and `libnvidia-encode.so.1`.
    Nvenc,
    /// The GPU's H.264 encoder, through VA-API.
    Vaapi,
    /// The system's openh264, in software.
    Software,
}

/// An explicit backend requested through `RDX_DIRECT_MEDIA_ENCODER` on a development host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EncoderPreference {
    Nvenc,
    Vaapi,
    Software,
}

impl EncoderPreference {
    fn as_str(self) -> &'static str {
        match self {
            Self::Nvenc => "nvenc",
            Self::Vaapi => "vaapi",
            Self::Software => "software",
        }
    }
}

/// Why a session's encoder could not be made.
#[derive(Debug)]
pub(crate) enum EncoderError {
    /// The host has no encoder, or the one it chose did not open for this session.
    Unavailable,
    /// The encoder's threads could not start.
    Thread,
}

/// What a session's encoder did, for the host's totals (docs/direct.md §13.3's statistics, those
/// a Linux encoder keeps).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct EncoderStats {
    pub submitted: u64,
    pub encoded: u64,
    pub key_frames: u64,
    pub replaced_pending: u64,
    pub refreshes: u64,
    pub failures: u64,
    pub stalls: u64,
    pub gate_closed: u64,
}

/// Parses `RDX_DIRECT_MEDIA_ENCODER` on `channel`: only the development channel reads it, and
/// only `"nvenc"`, `"vaapi"`, or `"software"` are recognised.
pub(crate) fn encoder_preference(
    channel: &str,
    preference: Option<&OsStr>,
) -> Option<EncoderPreference> {
    if channel != "development" {
        return None;
    }
    match preference?.to_str()? {
        "nvenc" => Some(EncoderPreference::Nvenc),
        "vaapi" => Some(EncoderPreference::Vaapi),
        "software" => Some(EncoderPreference::Software),
        _ => None,
    }
}

/// Whether a host of `channel` with `preference` as its `RDX_DIRECT_MEDIA_ENCODER` encodes with
/// a software encoder whatever hardware offers: only the development channel, and only for the
/// value `software`.
#[allow(dead_code)]
pub(crate) fn software_forced(channel: &str, preference: Option<&OsStr>) -> bool {
    encoder_preference(channel, preference) == Some(EncoderPreference::Software)
}

/// The encoder a host's Direct sessions use:
/// - When `preference` pins a backend (`nvenc`, `vaapi`, or `software`), only that backend is
///   probed, and `None` is returned if it is unavailable.
/// - Otherwise (`None`), priority order is NVENC -> VA-API -> Software (openh264), without
///   probing lower-priority backends once a higher-priority one succeeds.
pub(crate) fn choose_backend(
    preference: Option<EncoderPreference>,
    has_nvenc: impl FnOnce() -> bool,
    has_vaapi: impl FnOnce() -> bool,
    has_software: impl FnOnce() -> bool,
) -> Option<Backend> {
    match preference {
        Some(EncoderPreference::Nvenc) => has_nvenc().then_some(Backend::Nvenc),
        Some(EncoderPreference::Vaapi) => has_vaapi().then_some(Backend::Vaapi),
        Some(EncoderPreference::Software) => has_software().then_some(Backend::Software),
        None => {
            if has_nvenc() {
                Some(Backend::Nvenc)
            } else if has_vaapi() {
                Some(Backend::Vaapi)
            } else {
                has_software().then_some(Backend::Software)
            }
        }
    }
}

/// The codecs a host on `backend` answers with (docs/direct.md §3.4):
/// - `Backend::Nvenc`: the codecs NVENC probed (H.264, HEVC, AV1, HEVC 4:4:4).
/// - `Backend::Vaapi`: the codecs VA-API probed (H.264, HEVC, AV1).
/// - `Backend::Software`: H.264 alone.
/// - `None`: none.
fn offered_codecs(
    backend: Option<Backend>,
    nvenc_codecs: impl FnOnce() -> Vec<VideoCodec>,
    vaapi_codecs: impl FnOnce() -> Vec<VideoCodec>,
) -> Vec<VideoCodec> {
    match backend {
        Some(Backend::Nvenc) => nvenc_codecs(),
        Some(Backend::Vaapi) => vaapi_codecs(),
        Some(Backend::Software) => vec![VideoCodec::H264],
        None => Vec::new(),
    }
}

/// The frame-rate cap an encoder of `backend` is given for the quality policy's `max_fps` (0
/// for none): on a software encoder within [`SOFTWARE_MAX_FPS`], which is its cap when the
/// policy sets none.
fn encoder_max_fps(backend: Backend, max_fps: u32) -> u32 {
    match (backend, max_fps) {
        (Backend::Nvenc | Backend::Vaapi, _) => max_fps.min(MAX_FPS),
        (Backend::Software, 0) => SOFTWARE_MAX_FPS,
        (Backend::Software, _) => max_fps.min(SOFTWARE_MAX_FPS),
    }
}

/// A frame rate (capture's sampling rate, or the encoder's hint) held within what an encoder
/// of `backend` encodes: [`SOFTWARE_MAX_FPS`] on a software encoder. 0, unknown, stays 0.
pub(crate) fn bounded_rate(backend: Option<Backend>, rate: u32) -> u32 {
    match backend {
        Some(Backend::Software) => rate.min(SOFTWARE_MAX_FPS),
        Some(Backend::Nvenc | Backend::Vaapi) | None => rate,
    }
}

/// The longest edge of the picture an encoder of `backend` is given, None for no bound beyond
/// the capture size rules': [`SOFTWARE_MAX_LONG_EDGE`] on a software encoder.
pub(crate) fn long_edge_ceiling(backend: Option<Backend>) -> Option<u32> {
    match backend {
        Some(Backend::Software) => Some(SOFTWARE_MAX_LONG_EDGE),
        Some(Backend::Nvenc | Backend::Vaapi) | None => None,
    }
}

/// One picture of the screen as the session encodes it: either tightly packed BGRA (`width * 4`
/// bytes a row) or a zero-copy Wayland DMA-BUF export, captured at `capture_us` on the host clock.
pub(crate) struct Picture {
    pub bgra: Arc<Vec<u8>>,
    pub dmabuf: Option<Arc<rdx_wayland::DmabufExport>>,
    pub width: u32,
    pub height: u32,
    pub capture_us: i64,
}

/// The rate an encode is coded at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rate {
    bitrate_bps: u32,
    fps: u32,
    max_qp: u8,
}

/// One access unit.
struct Coded {
    data: Vec<u8>,
    key: bool,
    /// True when this access unit is an IDR or a non-IDR RPI/LTR recovery P-frame.
    recovery: bool,
    width: u32,
    height: u32,
}

/// What codes pictures for the [`Engine`]: NVENC, VA-API, or openh264.
/// One picture in, its encoded access unit (Annex-B or AV1 OBU temporal unit) out, with parameter
/// sets / sequence header before every key frame.
trait PictureCoder: Send {
    /// Codes `picture` at `rate`: an IDR / key picture when `key`, or when its size is not the one
    /// before. A coder that takes a new rate only with a new session holds it until then.
    fn code(&mut self, picture: &Picture, key: bool, rate: Rate) -> Result<Coded, String>;

    /// Selects the codec for subsequent encodes; returns `false` when unsupported.
    fn set_codec(&mut self, codec: VideoCodec) -> bool {
        codec == VideoCodec::H264
    }

    /// Invalidates unacknowledged reference frames captured after `acked_capture_us` when
    /// Reference Picture Invalidation (RPI) is supported. Returns `true` when the next P-frame
    /// recovers cleanly from an acknowledged reference; returns `false` when unsupported or no
    /// acknowledged reference remains (caller falls back to IDR).
    fn invalidate_after(&mut self, _acked_capture_us: i64) -> bool {
        false
    }
}

/// One access unit the engine hands on.
struct Output {
    data: Vec<u8>,
    codec: VideoCodec,
    key: bool,
    recovery: bool,
    capture_us: i64,
    encoded_us: i64,
    width: u32,
    height: u32,
}

/// What the engine calls: with each output, on a failure (once per failure), and before every
/// encode start to ask the admission gate. None of them may call into the engine but `kick`.
struct Hooks {
    output: Box<dyn Fn(Output) + Send + Sync>,
    failure: Box<dyn Fn() + Send + Sync>,
    admission: Box<dyn Fn() -> bool + Send + Sync>,
}

/// The Direct encoder's contract around a synchronous coder (docs/direct.md §8.2, §8.3, §13.3):
/// a worker thread codes one picture at a time, and a watchdog thread ends an encode that has
/// given no output within ENCODER_STALL as a failure.
struct Engine {
    inner: Arc<Inner>,
    threads: Vec<JoinHandle<()>>,
}

/// What the engine's callers and its two threads share.
struct Inner {
    state: Mutex<State>,
    /// Told of every change either thread waits for.
    changed: Condvar,
    /// Held while an output is handed on, and by a stop, so that once a stop returns nothing
    /// of an encode it ended is handed on. Taken before `state`, never while holding it.
    output: Mutex<()>,
    hooks: Hooks,
}

/// One encode for the worker to start.
struct Job {
    picture: Arc<Picture>,
    codec: VideoCodec,
    key: bool,
    rate: Rate,
    generation: u64,
    id: u64,
}

/// The encode that started: waiting for the worker, or in it. The watchdog times it from its
/// start, so a start behind a coder that never returns fails as that coder's encode did.
#[derive(Clone, Copy)]
struct InFlight {
    id: u64,
    since_us: i64,
}

struct State {
    running: bool,
    /// The newest picture, kept while stopped too: a start and a refresh encode it.
    newest: Option<Arc<Picture>>,
    /// The picture that waits for the coder, the cap or the gate.
    pending: Option<Arc<Picture>>,
    /// The pending picture was held by the cap or refused by the gate since the last start, so
    /// a newer one replaces it uncounted (issue #169).
    is_pending_held: bool,
    /// The next encode is a key frame: the first after a start, or one forced while busy.
    force_key: bool,
    job: Option<Job>,
    in_flight: Option<InFlight>,
    next_id: u64,
    /// Moved on by every stop and failure: an encode of an older generation hands nothing on.
    generation: u64,
    /// The frame-rate cap, 0 for none.
    max_fps: u32,
    /// Under the cap, when the next capture may start (host clock).
    next_due_us: i64,
    rate: Rate,
    codec: VideoCodec,
    supported_codecs: CodecSet,
    /// §8.7: an injected stall discards outputs until the watchdog ends the encode.
    is_stalled: bool,
    /// The engine is being dropped.
    is_stopped: bool,
    /// Pending RPI acknowledgement cutoff (`capture_us`), drained on the worker thread before encoding.
    pending_invalidate_acked_us: Option<i64>,
    stats: EncoderStats,
}

impl State {
    fn new(rate: Rate, max_fps: u32, supported_codecs: CodecSet) -> Self {
        let initial_codec = if supported_codecs.contains(VideoCodec::H264) {
            VideoCodec::H264
        } else {
            VideoCodec::ALL
                .into_iter()
                .find(|c| supported_codecs.contains(*c))
                .unwrap_or(VideoCodec::H264)
        };
        Self {
            running: false,
            newest: None,
            pending: None,
            is_pending_held: false,
            force_key: false,
            job: None,
            in_flight: None,
            next_id: 0,
            generation: 0,
            max_fps,
            next_due_us: 0,
            rate,
            codec: initial_codec,
            supported_codecs,
            is_stalled: false,
            is_stopped: false,
            pending_invalidate_acked_us: None,
            stats: EncoderStats::default(),
        }
    }

    fn interval_us(&self) -> Option<i64> {
        (self.max_fps > 0).then(|| 1_000_000 / i64::from(self.max_fps))
    }

    fn is_within_interval(&self, now_us: i64) -> bool {
        self.interval_us().is_some() && now_us < self.next_due_us
    }

    /// An encode that starts at `now_us` spends its interval: on average no more than the cap
    /// starts a second, and no two closer than half an interval.
    fn spend_interval(&mut self, now_us: i64) {
        if let Some(interval) = self.interval_us() {
            let due = self.next_due_us.max(now_us - interval) + interval;
            self.next_due_us = due.max(now_us + interval / 2);
        }
    }

    /// How long the worker waits for the cap to let the pending picture go, None when it is
    /// not the cap that holds it.
    fn cap_wait(&self, now_us: i64) -> Option<std::time::Duration> {
        let is_held_by_cap = self.running
            && self.job.is_none()
            && self.in_flight.is_none()
            && self.pending.is_some()
            && !self.force_key
            && self.pending_invalidate_acked_us.is_none()
            && self.is_within_interval(now_us);
        is_held_by_cap.then(|| {
            std::time::Duration::from_micros(u64::try_from(self.next_due_us - now_us).unwrap_or(0))
        })
    }

    fn start_job(&mut self, picture: Arc<Picture>, key: bool, now_us: i64) {
        let id = self.next_id;
        self.next_id += 1;
        self.job = Some(Job {
            picture,
            codec: self.codec,
            key,
            rate: self.rate,
            generation: self.generation,
            id,
        });
        self.in_flight = Some(InFlight {
            id,
            since_us: now_us,
        });
        self.force_key = false;
    }

    /// Stops encoding: nothing in flight is handed on and nothing waits; the newest stays.
    fn halt(&mut self) {
        self.running = false;
        self.generation += 1;
        self.job = None;
        self.in_flight = None;
        self.pending = None;
        self.is_pending_held = false;
        self.force_key = false;
        self.pending_invalidate_acked_us = None;
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_output(&self) -> MutexGuard<'_, ()> {
        self.output.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts the pending picture when nothing is in flight, the cap lets it go (a key frame
    /// is never held) and the admission gate is open.
    fn advance(&self, state: &mut State) {
        if !state.running || state.job.is_some() || state.in_flight.is_some() {
            return;
        }
        let Some(pending) = state.pending.clone() else {
            return;
        };
        let now_us = rdx_direct_media::now_us();
        if !state.force_key
            && state.pending_invalidate_acked_us.is_none()
            && state.is_within_interval(now_us)
        {
            state.is_pending_held = true;
            // The worker times the interval's end.
            self.changed.notify_all();
            return;
        }
        if !(self.hooks.admission)() {
            state.is_pending_held = true;
            state.stats.gate_closed += 1;
            return;
        }
        state.pending = None;
        state.is_pending_held = false;
        state.spend_interval(now_us);
        let key = state.force_key;
        state.start_job(pending, key, now_us);
        // The worker takes the job, and the watchdog times it.
        self.changed.notify_all();
    }

    /// The worker: codes each job, one at a time, until the engine is dropped.
    fn work(&self, mut coder: Box<dyn PictureCoder>) {
        let mut active_codec = None;
        while let Some(job) = self.next_job() {
            if active_codec != Some(job.codec) {
                if !coder.set_codec(job.codec) {
                    self.finish(
                        &job,
                        Err(format!("encoder refused codec {}", job.codec.name())),
                    );
                    continue;
                }
                active_codec = Some(job.codec);
            }
            let mut job_key = job.key;
            let pending_invalidate = self.lock().pending_invalidate_acked_us.take();
            if let Some(acked_capture_us) = pending_invalidate {
                if !job_key && !coder.invalidate_after(acked_capture_us) {
                    job_key = true;
                }
            }
            let coded = coder
                .code(&job.picture, job_key, job.rate)
                .map(|mut coded| {
                    if coded.key {
                        coded.recovery = true;
                    }
                    coded
                });
            self.finish(&job, coded);
        }
    }

    /// Waits for the next job; None once the engine is dropped.
    fn next_job(&self) -> Option<Job> {
        let mut state = self.lock();
        loop {
            if state.is_stopped {
                return None;
            }
            self.advance(&mut state);
            if let Some(job) = state.job.take() {
                return Some(job);
            }
            state = match state.cap_wait(rdx_direct_media::now_us()) {
                Some(wait) => {
                    self.changed
                        .wait_timeout(state, wait)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                None => self
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
            };
        }
    }

    /// Hands on what the coder gave for `job`, unless a stop, the watchdog or an injected stall
    /// ended it; a coder that failed stops the encoder until the next start.
    fn finish(&self, job: &Job, coded: Result<Coded, String>) {
        let output = self.lock_output();
        let mut state = self.lock();
        let is_current = job.generation == state.generation
            && state
                .in_flight
                .is_some_and(|in_flight| in_flight.id == job.id);
        // An injected stall keeps the encode in flight, so the watchdog ends it (§8.7).
        if !is_current || state.is_stalled {
            return;
        }
        state.in_flight = None;
        self.changed.notify_all();
        match coded {
            Ok(coded) => {
                state.stats.encoded += 1;
                state.stats.key_frames += u64::from(coded.key);
                drop(state);
                (self.hooks.output)(Output {
                    data: coded.data,
                    codec: job.codec,
                    key: coded.key,
                    recovery: coded.recovery,
                    capture_us: job.picture.capture_us,
                    encoded_us: rdx_direct_media::now_us(),
                    width: coded.width,
                    height: coded.height,
                });
            }
            Err(reason) => {
                state.stats.failures += 1;
                state.halt();
                drop(state);
                log_note(&format!(
                    "direct media: the session's encoder failed ({reason})"
                ));
                (self.hooks.failure)();
                drop(output);
            }
        }
    }

    /// The watchdog: an encode in flight for ENCODER_STALL is a failure (§8.7, §13.3).
    fn watch(&self) {
        let mut state = self.lock();
        loop {
            if state.is_stopped {
                return;
            }
            let now_us = rdx_direct_media::now_us();
            state = match state.in_flight {
                Some(in_flight) if now_us - in_flight.since_us >= ENCODER_STALL_US => {
                    let stalled_id = in_flight.id;
                    let stalled_gen = state.generation;
                    drop(state);
                    // Synchronise failure reporting with `set_running(false)` through `output`
                    // (always acquired before `state`) so a stale stall cannot race into Attempt 2.
                    let output = self.lock_output();
                    let mut state = self.lock();
                    if state.is_stopped {
                        return;
                    }
                    let still_stalled = state.generation == stalled_gen
                        && state.in_flight.is_some_and(|current| {
                            current.id == stalled_id
                                && rdx_direct_media::now_us() - current.since_us >= ENCODER_STALL_US
                        });
                    if still_stalled {
                        state.stats.stalls += 1;
                        state.is_stalled = false;
                        state.halt();
                        drop(state);
                        (self.hooks.failure)();
                    } else {
                        drop(state);
                    }
                    drop(output);
                    self.lock()
                }
                Some(in_flight) => {
                    let left = in_flight.since_us + ENCODER_STALL_US - now_us;
                    let left = std::time::Duration::from_micros(u64::try_from(left).unwrap_or(0));
                    self.changed
                        .wait_timeout(state, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                None => self
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
            };
        }
    }
}

impl Engine {
    fn start(
        coder: Box<dyn PictureCoder>,
        hooks: Hooks,
        rate: Rate,
        max_fps: u32,
        supported_codecs: CodecSet,
    ) -> std::io::Result<Self> {
        let inner = Arc::new(Inner {
            state: Mutex::new(State::new(rate, max_fps, supported_codecs)),
            changed: Condvar::new(),
            output: Mutex::new(()),
            hooks,
        });
        let working = Arc::clone(&inner);
        let worker = std::thread::Builder::new()
            .name("rdx-direct-encode".into())
            .spawn(move || working.work(coder))?;
        let watching = Arc::clone(&inner);
        let watchdog = std::thread::Builder::new()
            .name("rdx-direct-watchdog".into())
            .spawn(move || watching.watch());
        let mut engine = Self {
            inner,
            threads: vec![worker],
        };
        // On an error the engine's drop ends the worker.
        engine.threads.push(watchdog?);
        Ok(engine)
    }

    /// Keeps `picture` as the newest, and while running encodes it as soon as the coder, the
    /// cap and the gate let it; a picture that waited replaces the one before.
    fn submit(&self, picture: Arc<Picture>) {
        let mut state = self.inner.lock();
        state.newest = Some(Arc::clone(&picture));
        if !state.running {
            return;
        }
        state.stats.submitted += 1;
        if state.pending.is_some() && !state.is_pending_held {
            state.stats.replaced_pending += 1;
        }
        state.pending = Some(picture);
        self.inner.advance(&mut state);
    }

    /// The admission gate may have opened.
    fn kick(&self) {
        let mut state = self.inner.lock();
        self.inner.advance(&mut state);
    }

    /// A start encodes the newest picture at once, as a key frame. Once a stop returns nothing
    /// of an encode in flight is handed on.
    fn set_running(&self, running: bool) {
        if !running {
            let _output = self.inner.lock_output();
            self.inner.lock().halt();
            self.inner.changed.notify_all();
            return;
        }
        let mut state = self.inner.lock();
        state.running = true;
        state.force_key = true;
        if state.pending.is_none() {
            state.pending = state.newest.clone();
        }
        state.is_pending_held = false;
        self.inner.advance(&mut state);
    }

    /// Re-encodes the newest picture; false when busy, within the cap's interval (unless a key
    /// frame is forced) or refused by the gate. While running, a forced key frame when busy or
    /// gated queues the newest picture (and wakes any cap-held pending picture) so still-screen
    /// recovery never stalls. A refresh that starts spends none of the interval; a key frame spends it.
    fn refresh(&self, force_key: bool) -> bool {
        let mut state = self.inner.lock();
        state.force_key |= force_key;
        if !state.running {
            return false;
        }
        if state.job.is_some() || state.in_flight.is_some() {
            if force_key && state.pending.is_none() {
                if let Some(newest) = state.newest.clone() {
                    state.pending = Some(newest);
                    state.is_pending_held = false;
                }
            }
            return false;
        }
        if state.pending.is_some() {
            if force_key {
                // The cap never holds a forced key frame: advance and wake the worker now.
                self.inner.advance(&mut state);
                self.inner.changed.notify_all();
            }
            return false;
        }
        let Some(newest) = state.newest.clone() else {
            return false;
        };
        let key = state.force_key;
        let now_us = rdx_direct_media::now_us();
        if !key && state.is_within_interval(now_us) {
            return false;
        }
        if !(self.inner.hooks.admission)() {
            if force_key {
                state.pending = Some(newest);
                state.is_pending_held = true;
            }
            state.stats.gate_closed += 1;
            return false;
        }
        if key {
            state.spend_interval(now_us);
        }
        state.stats.refreshes += 1;
        state.start_job(newest, key, now_us);
        self.inner.changed.notify_all();
        true
    }

    /// Selects `codec` for subsequent encodes when supported, forcing a key frame if it changed.
    fn set_codec(&self, codec: VideoCodec) -> bool {
        let mut state = self.inner.lock();
        if !state.supported_codecs.contains(codec) {
            return false;
        }
        if state.codec != codec {
            state.codec = codec;
            state.force_key = true;
        }
        true
    }

    /// The rate of every encode from the next on.
    fn set_rate(&self, rate: Rate) {
        self.inner.lock().rate = rate;
    }

    /// The frame-rate cap, 0 for none.
    fn set_max_fps(&self, max_fps: u32) {
        let mut state = self.inner.lock();
        state.max_fps = max_fps;
        self.inner.advance(&mut state);
        self.inner.changed.notify_all();
    }

    fn inject_stall(&self) {
        self.inner.lock().is_stalled = true;
    }

    /// Invalidates references after `acked_capture_us` and immediately wakes the worker (even on
    /// an idle screen with no new captures arriving) to emit an RPI recovery P-frame or IDR fallback.
    fn invalidate_after(&self, acked_capture_us: i64) {
        let mut state = self.inner.lock();
        state.pending_invalidate_acked_us = Some(acked_capture_us);
        if state.running {
            if state.pending.is_none() {
                state.pending = state.newest.clone();
            }
            state.is_pending_held = false;
            self.inner.advance(&mut state);
            self.inner.changed.notify_all();
        }
    }

    fn stats(&self) -> EncoderStats {
        self.inner.lock().stats
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        {
            let _output = self.inner.lock_output();
            let mut state = self.inner.lock();
            state.is_stopped = true;
            state.halt();
        }
        self.inner.changed.notify_all();
        let until = std::time::Instant::now() + THREAD_JOIN_LIMIT;
        for thread in self.threads.drain(..) {
            while !thread.is_finished() && std::time::Instant::now() < until {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            if !thread.is_finished() {
                // A coder stuck in its driver; it hands nothing on once it returns.
                log_note("direct media: an encoder thread did not end within a second; left to end by itself");
            } else if thread.join().is_err() {
                log_note("direct media: an encoder thread panicked");
            }
        }
    }
}

/// A session's Direct encoder.
pub(crate) struct DirectEncoder {
    engine: Engine,
    backend: Backend,
}

impl DirectEncoder {
    /// Whether this host has an encoder for its Direct sessions ([`encoder_backend`]).
    pub(crate) fn available() -> bool {
        encoder_backend().is_some()
    }

    pub(crate) fn stats(&self) -> EncoderStats {
        self.engine.stats()
    }
}

impl Encoder for DirectEncoder {
    fn submit_picture(&self, picture: Arc<Picture>) {
        self.engine.submit(picture);
    }
    fn kick(&self) {
        self.engine.kick();
    }
    fn set_running(&self, running: bool) {
        self.engine.set_running(running);
    }
    fn set_codec(&self, codec: VideoCodec) -> bool {
        self.engine.set_codec(codec)
    }
    fn refresh(&self, force_key: bool) -> bool {
        self.engine.refresh(force_key)
    }
    fn set_rate(&self, bitrate_bps: u32, expected_fps: u32, max_qp: u8) {
        self.engine.set_rate(rate_of(
            Some(self.backend),
            bitrate_bps,
            expected_fps,
            max_qp,
        ));
    }
    fn set_max_fps(&self, max_fps: u32) {
        self.engine
            .set_max_fps(encoder_max_fps(self.backend, max_fps));
    }
    fn inject_stall(&self) {
        self.engine.inject_stall();
    }
    fn invalidate_after(&self, acked_capture_us: i64) {
        self.engine.invalidate_after(acked_capture_us);
    }
}

/// A rate every encoder here takes, of what the controller asked for.
fn rate_of(backend: Option<Backend>, bitrate_bps: u32, expected_fps: u32, max_qp: u8) -> Rate {
    Rate {
        bitrate_bps: bitrate_bps.clamp(MIN_BITRATE_BPS, MAX_BITRATE_BPS),
        fps: bounded_rate(backend, expected_fps).clamp(1, MAX_FPS),
        max_qp: max_qp.min(51),
    }
}

/// Tracks whether VA-API VPP DMA-BUF import is still viable; flipped off on the first VPP/PRIME
/// failure so Wayland capture switches back to CPU BGRA and box-filter scaling cleanly.
static DMABUF_VPP_AVAILABLE: AtomicBool = AtomicBool::new(true);

pub(crate) fn dmabuf_vpp_available() -> bool {
    DMABUF_VPP_AVAILABLE.load(Ordering::Acquire)
}

fn disable_dmabuf_vpp() {
    DMABUF_VPP_AVAILABLE.store(false, Ordering::Release);
}

fn vaapi_codec(codec: VideoCodec) -> Option<rdx_vaapi::Codec> {
    match codec {
        VideoCodec::H264 => Some(rdx_vaapi::Codec::H264),
        VideoCodec::Hevc => Some(rdx_vaapi::Codec::Hevc),
        VideoCodec::Av1 => Some(rdx_vaapi::Codec::Av1),
        _ => None,
    }
}

/// Probes VA-API hardware encode codecs once per process (H.264, HEVC Main, AV1 Profile 0).
fn vaapi_probe_detail() -> &'static Result<Vec<VideoCodec>, String> {
    static PROBED: OnceLock<Result<Vec<VideoCodec>, String>> = OnceLock::new();
    PROBED.get_or_init(|| {
        let mut codecs = Vec::new();
        let h264 = rdx_vaapi::probe();
        let h264_err = match h264.encode {
            Ok(_) => {
                codecs.push(VideoCodec::H264);
                None
            }
            Err(reason) => Some(reason.to_string()),
        };
        if rdx_vaapi::probe_hevc().encode_main.is_some() {
            codecs.push(VideoCodec::Hevc);
        }
        if rdx_vaapi::probe_av1().encode.is_some() {
            codecs.push(VideoCodec::Av1);
        }
        if codecs.is_empty() {
            Err(h264_err.unwrap_or_else(|| "no supported VA-API encode codec".to_owned()))
        } else {
            Ok(codecs)
        }
    })
}

fn vaapi_probe_codecs() -> Vec<VideoCodec> {
    vaapi_probe_detail().clone().unwrap_or_default()
}

/// Nearest-neighbour BGRA scale fallback used only when a zero-copy Wayland DMA-BUF falls back to
/// CPU readback and capture dimensions differ from the encoder target dimensions.
fn scale_bgra_into(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst: &mut Vec<u8>,
    dst_w: u32,
    dst_h: u32,
) -> Result<(), String> {
    let expected_src = (src_w as usize)
        .checked_mul(src_h as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "DMA-BUF CPU fallback dimensions overflowed".to_owned())?;
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || src.len() < expected_src {
        return Err("invalid DMA-BUF CPU fallback dimensions".to_owned());
    }
    let dst_len = (dst_w as usize)
        .checked_mul(dst_h as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "DMA-BUF target dimensions overflowed".to_owned())?;
    dst.resize(dst_len, 0);
    let src_stride = src_w as usize * 4;
    let dst_stride = dst_w as usize * 4;
    for y in 0..dst_h as usize {
        let sy = (y * src_h as usize) / dst_h as usize;
        let src_row = &src[sy * src_stride..(sy + 1) * src_stride];
        let dst_row = &mut dst[y * dst_stride..(y + 1) * dst_stride];
        for x in 0..dst_w as usize {
            let sx = (x * src_w as usize) / dst_w as usize;
            let sp = sx * 4;
            let dp = x * 4;
            dst_row[dp..dp + 4].copy_from_slice(&src_row[sp..sp + 4]);
        }
    }
    Ok(())
}

/// The encoder this host's Direct sessions use ([`choose_backend`]), chosen once per process.
pub(crate) fn encoder_backend() -> Option<Backend> {
    static CHOSEN: OnceLock<Option<Backend>> = OnceLock::new();
    *CHOSEN.get_or_init(|| {
        let preference = encoder_preference(
            rdx_control::CHANNEL,
            std::env::var_os(ENCODER_VARIABLE).as_deref(),
        );
        let mut nvenc_err = None;
        let mut vaapi_err = None;
        let mut software_err = None;
        let chosen = choose_backend(
            preference,
            || match nvenc::probe_detail() {
                Ok(codecs) if !codecs.is_empty() => true,
                Ok(_) => {
                    nvenc_err = Some("NVENC: no supported codecs".to_owned());
                    false
                }
                Err(reason) => {
                    nvenc_err = Some(format!("NVENC: {reason}"));
                    false
                }
            },
            || match vaapi_probe_detail() {
                Ok(codecs) if !codecs.is_empty() => true,
                Ok(_) => {
                    vaapi_err = Some("VA-API: no supported codecs".to_owned());
                    false
                }
                Err(reason) => {
                    vaapi_err = Some(format!("VA-API: {reason}"));
                    false
                }
            },
            || match openh264::probe() {
                Ok(()) => true,
                Err(reason) => {
                    software_err = Some(reason);
                    false
                }
            },
        );
        if chosen.is_none() {
            let reasons: Vec<String> = nvenc_err
                .into_iter()
                .chain(vaapi_err)
                .chain(software_err)
                .collect();
            log_note(&no_encoder_note(preference, &reasons));
        }
        chosen
    })
}

/// What the host log says once of a host without an encoder: why each one was not taken, and
/// what to install.
fn no_encoder_note(preference: Option<EncoderPreference>, reasons: &[String]) -> String {
    let forced = match preference {
        Some(pref) => format!("RDX_DIRECT_MEDIA_ENCODER is {}, and ", pref.as_str()),
        None => String::new(),
    };
    format!(
        "direct media: {forced}this host has no video encoder ({}); install the NVIDIA NVENC / \
         CUDA driver, the GPU's VA-API driver, or Cisco's openh264 2.3 to 2.6 (libopenh264-7 on \
         Debian and Ubuntu, openh264 on Fedora and Arch; RDX does not use FFmpeg); this host \
         serves no Direct session",
        reasons.join("; ")
    )
}

/// The GPU's H.264 / HEVC / AV1 encoder through VA-API: supports zero-copy Wayland DMA-BUF VPP
/// input with clean CPU fallback, runtime codec switching, and multi-ref RPI invalidation.
struct Vaapi {
    encoder: rdx_vaapi::Encoder,
    codec: VideoCodec,
    supported: CodecSet,
    rate: Rate,
    fallback_scale_scratch: Vec<u8>,
}

impl PictureCoder for Vaapi {
    fn set_codec(&mut self, codec: VideoCodec) -> bool {
        if !self.supported.contains(codec) {
            return false;
        }
        if self.codec == codec {
            return true;
        }
        let Some(va_codec) = vaapi_codec(codec) else {
            return false;
        };
        let settings = rdx_vaapi::EncoderSettings {
            bitrate_bps: self.rate.bitrate_bps,
            fps: self.rate.fps,
            max_qp: self.rate.max_qp,
            intra_period: None,
        };
        match rdx_vaapi::Encoder::open_codec(va_codec, settings) {
            Ok(encoder) => {
                self.encoder = encoder;
                self.codec = codec;
                true
            }
            Err(_) => false,
        }
    }

    fn invalidate_after(&mut self, acked_capture_us: i64) -> bool {
        self.encoder.invalidate_after(acked_capture_us)
    }

    fn code(&mut self, picture: &Picture, key: bool, rate: Rate) -> Result<Coded, String> {
        if rate != self.rate {
            self.encoder
                .set_rate(rate.bitrate_bps, rate.fps, rate.max_qp)
                .map_err(|error| error.to_string())?;
            self.rate = rate;
        }
        if key {
            self.encoder.request_key_frame();
        }
        let coded = if let Some(dmabuf) = &picture.dmabuf {
            let input = rdx_vaapi::DmabufInput {
                fd: dmabuf.fd.as_raw_fd(),
                width: dmabuf.width,
                height: dmabuf.height,
                stride: dmabuf.stride,
                offset: dmabuf.offset,
                drm_fourcc: dmabuf.format,
                modifier: dmabuf.modifier,
                y_invert: dmabuf.y_invert,
            };
            match self.encoder.encode_dmabuf(
                &input,
                picture.width,
                picture.height,
                picture.capture_us,
            ) {
                Ok(coded) => coded,
                Err(_) => {
                    // VPP/PRIME import failed on this driver or modifier: disable zero-copy
                    // preference so subsequent frames use CPU BGRA + box-filter scaling, and
                    // fall back cleanly on this frame without dropping the session.
                    disable_dmabuf_vpp();
                    let bgra = dmabuf.read_bgra().map_err(|error| error.to_string())?;
                    let pixels: &[u8] =
                        if (dmabuf.width, dmabuf.height) == (picture.width, picture.height) {
                            &bgra
                        } else {
                            scale_bgra_into(
                                &bgra,
                                dmabuf.width,
                                dmabuf.height,
                                &mut self.fallback_scale_scratch,
                                picture.width,
                                picture.height,
                            )?;
                            &self.fallback_scale_scratch
                        };
                    let frame = rdx_vaapi::BgraFrame::new(
                        pixels,
                        picture.width,
                        picture.height,
                        picture.width as usize * 4,
                    )
                    .map_err(|error| error.to_string())?;
                    self.encoder
                        .encode_tagged(&frame, picture.capture_us)
                        .map_err(|error| error.to_string())?
                }
            }
        } else {
            let frame = rdx_vaapi::BgraFrame::new(
                &picture.bgra,
                picture.width,
                picture.height,
                picture.width as usize * 4,
            )
            .map_err(|error| error.to_string())?;
            self.encoder
                .encode_tagged(&frame, picture.capture_us)
                .map_err(|error| error.to_string())?
        };
        Ok(Coded {
            data: coded.data,
            key: coded.key,
            recovery: coded.recovery,
            width: coded.width,
            height: coded.height,
        })
    }
}

/// Opens a session's coder of `backend` at `rate`, and says what it is for the host log.
fn open_coder(backend: Backend, rate: Rate) -> Result<(Box<dyn PictureCoder>, String), String> {
    match backend {
        Backend::Nvenc => {
            let coder = nvenc::NvencCoder::open(nvenc::probe_codecs())?;
            let note = coder.describe();
            Ok((Box::new(coder), note))
        }
        Backend::Vaapi => {
            let codecs = vaapi_probe_codecs();
            let supported = CodecSet::of(&codecs);
            let initial_codec = if supported.contains(VideoCodec::H264) {
                VideoCodec::H264
            } else {
                codecs.first().copied().unwrap_or(VideoCodec::H264)
            };
            let va_codec = vaapi_codec(initial_codec).unwrap_or(rdx_vaapi::Codec::H264);
            let encoder = rdx_vaapi::Encoder::open_codec(
                va_codec,
                rdx_vaapi::EncoderSettings {
                    bitrate_bps: rate.bitrate_bps,
                    fps: rate.fps,
                    max_qp: rate.max_qp,
                    intra_period: None,
                },
            )
            .map_err(|error| error.to_string())?;
            let names: Vec<&str> = codecs.iter().map(|codec| codec.name()).collect();
            let note = format!(
                "the GPU's VA-API encoder ({}; {})",
                names.join(", "),
                encoder.driver()
            );
            Ok((
                Box::new(Vaapi {
                    encoder,
                    codec: initial_codec,
                    supported,
                    rate,
                    fallback_scale_scratch: Vec::new(),
                }),
                note,
            ))
        }
        Backend::Software => Ok((Box::new(openh264::Software::new()), openh264::describe())),
    }
}

/// What the engine of a session calls: outputs go to the controller's sink, a failure to the
/// media worker, and the sink's admission gate is asked before every encode start.
fn session_hooks(sink: FrameSink, capture: &Arc<DirectCapture>, wake: SenderWake) -> Hooks {
    let output_sink = sink.clone();
    let output_capture = Arc::clone(capture);
    let failure_capture = Arc::clone(capture);
    Hooks {
        output: Box::new(move |output| {
            let encoded_bytes = output.data.len() as u64;
            let is_accepted = output_sink.submit_slice(
                &output.data,
                EncodedFrameMeta {
                    codec: output.codec,
                    key: output.key,
                    recovery: output.recovery,
                    capture_us: output.capture_us,
                    encoded_us: output.encoded_us,
                    width: output.width,
                    height: output.height,
                },
            );
            if is_accepted {
                output_capture.accepted(rdx_direct_media::now_us(), encoded_bytes);
            }
        }),
        failure: Box::new(move || {
            failure_capture.encoder_failed();
            wake.wake();
        }),
        admission: Box::new(move || sink.ready()),
    }
}

/// The codecs the host answers with (docs/direct.md §3.4).
pub(crate) fn encoder_codecs() -> CodecSet {
    CodecSet::of(&offered_codecs(
        encoder_backend(),
        nvenc::probe_codecs,
        vaapi_probe_codecs,
    ))
}

/// Makes the session's Direct encoder, gated by the controller's admission through `sink`.
pub(crate) fn start_encoder(
    sink: FrameSink,
    capture: &Arc<DirectCapture>,
    wake: SenderWake,
    _companion: bool,
    _cavlc: bool,
) -> Result<Arc<DirectEncoder>, EncoderError> {
    let backend = encoder_backend().ok_or(EncoderError::Unavailable)?;
    let rate = rate_of(Some(backend), START_BITRATE_BPS, START_EXPECTED_FPS, MAX_QP);
    let supported = CodecSet::of(&offered_codecs(
        Some(backend),
        nvenc::probe_codecs,
        vaapi_probe_codecs,
    ));
    let (coder, note) = open_coder(backend, rate).map_err(|reason| {
        log_note(&format!(
            "direct media: the session's encoder did not open ({reason})"
        ));
        EncoderError::Unavailable
    })?;
    let hooks = session_hooks(sink, capture, wake);
    let engine = Engine::start(coder, hooks, rate, encoder_max_fps(backend, 0), supported)
        .map_err(|_| EncoderError::Thread)?;
    let encoder = Arc::new(DirectEncoder { engine, backend });
    capture.install(encoder.clone());
    log_note(&format!("direct media: this session encodes with {note}"));
    Ok(encoder)
}

/// No encoder here has an idle companion session (docs/direct.md §8.1 is the VideoToolbox
/// one's).
pub(crate) fn companion_preference() -> bool {
    false
}

/// No encoder here is asked for CAVLC (docs/direct.md §8.1 is the VideoToolbox one's).
pub(crate) fn cavlc_preference() -> bool {
    false
}

/// NVENC and VA-API take a new quantiser cap at their next encode; openh264 only with its next
/// session, which a key frame opens (§23.3).
pub(crate) fn applies_max_qp_at_once(encoder: &DirectEncoder) -> bool {
    matches!(encoder.backend, Backend::Nvenc | Backend::Vaapi)
}

/// No encoder here opens a companion session.
pub(crate) fn had_companion(_stats: &EncoderStats) -> bool {
    false
}

/// No encoder here is asked for CAVLC.
pub(crate) fn had_cavlc(_stats: &EncoderStats) -> bool {
    false
}

/// A Linux encoder takes BGRA pictures, never NV12 from capture.
pub(crate) fn had_nv12(_stats: &EncoderStats) -> bool {
    false
}

/// A Linux host leaves its media threads at the default priority: raising it needs a
/// privilege an ordinary account does not have (docs/direct.md §23.12).
pub(crate) fn prefer_interactive_scheduling() {}

/// Writes a fixed Direct media note (text and counts, never an address) to the host's
/// standard error, which a host started by `rdx host` keeps in its log.
pub(crate) fn log_note(note: &str) {
    eprintln!("{note}");
}

/// The development preference (§4.1): `RDX_DIRECT_MEDIA` is not `"0"`. Only a development host
/// reads it (`direct_answers`).
pub(crate) fn development_preference() -> bool {
    preferred(std::env::var_os(PREFERENCE_VARIABLE).as_deref())
}

/// Whether `preference`, the value of `RDX_DIRECT_MEDIA`, leaves Direct media on: any value
/// but `"0"`, and none.
pub(crate) fn preferred(preference: Option<&OsStr>) -> bool {
    preference.is_none_or(|value| value != "0")
}

/// Whether this host was built with the code of a session without a WebRTC peer: only one with
/// `linux-direct-session`, which its build script refuses outside the development channel.
pub(crate) fn builds_direct_sessions() -> bool {
    cfg!(feature = "linux-direct-session")
}

/// The `RDX_DIRECT_MEDIA_FAULT` environment variable of a development host: None when unset or
/// empty, Err with the value when it does not parse (the caller logs that once).
pub(crate) fn fault_preference() -> Option<Result<Fault, String>> {
    let value = fault_value_on(rdx_control::CHANNEL, || std::env::var(FAULT_VARIABLE).ok())?;
    if value.is_empty() {
        return None;
    }
    Some(super::parse_fault(&value).ok_or(value))
}

/// The fault is read on the development channel only: a release host takes none from its
/// environment (the release review's L1).
fn fault_value_on(channel: &str, read: impl FnOnce() -> Option<String>) -> Option<String> {
    if channel == "development" {
        read()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
    use std::time::Duration;

    const SOFTWARE: Backend = Backend::Software;
    const START_RATE: Rate = Rate {
        bitrate_bps: 2_000_000,
        fps: 30,
        max_qp: 36,
    };

    /// Stands in for NVENC, VA-API, or openh264: codes a picture as its first byte, records how
    /// it was asked to, and, while held, waits before it answers, as an encode that takes a while.
    #[derive(Clone)]
    struct FakeCoder {
        calls: Arc<Mutex<Vec<(u8, bool, Rate)>>>,
        codecs: Arc<Mutex<Vec<VideoCodec>>>,
        supported: CodecSet,
        held: Arc<(Mutex<bool>, Condvar)>,
        fails: Arc<AtomicBool>,
        rpi_succeeds: Arc<AtomicBool>,
        pending_recovery: Arc<AtomicBool>,
    }

    impl Default for FakeCoder {
        fn default() -> Self {
            Self::with_codecs(CodecSet::H264_ONLY)
        }
    }

    impl FakeCoder {
        fn with_codecs(supported: CodecSet) -> Self {
            Self {
                calls: Arc::default(),
                codecs: Arc::default(),
                supported,
                held: Arc::default(),
                fails: Arc::default(),
                rpi_succeeds: Arc::default(),
                pending_recovery: Arc::default(),
            }
        }

        fn hold(&self, held: bool) {
            *self.held.0.lock().unwrap() = held;
            self.held.1.notify_all();
        }

        fn calls(&self) -> Vec<(u8, bool, Rate)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl PictureCoder for FakeCoder {
        fn set_codec(&mut self, codec: VideoCodec) -> bool {
            if !self.supported.contains(codec) {
                return false;
            }
            self.codecs.lock().unwrap().push(codec);
            true
        }

        fn invalidate_after(&mut self, _acked_capture_us: i64) -> bool {
            let ok = self.rpi_succeeds.load(Ordering::Acquire);
            self.pending_recovery.store(ok, Ordering::Release);
            ok
        }

        fn code(&mut self, picture: &Picture, key: bool, rate: Rate) -> Result<Coded, String> {
            self.calls
                .lock()
                .unwrap()
                .push((picture.bgra[0], key, rate));
            let held = self.held.0.lock().unwrap();
            drop(self.held.1.wait_while(held, |held| *held).unwrap());
            let recovered = self.pending_recovery.swap(false, Ordering::AcqRel);
            if self.fails.load(Ordering::Acquire) {
                return Err("failed".into());
            }
            Ok(Coded {
                data: vec![picture.bgra[0]],
                key,
                recovery: key || recovered,
                width: picture.width,
                height: picture.height,
            })
        }
    }

    struct Harness {
        engine: Engine,
        coder: FakeCoder,
        gate: Arc<AtomicBool>,
        outputs: Receiver<(u8, bool)>,
        failures: Receiver<()>,
    }

    fn harness(max_fps: u32) -> Harness {
        let coder = FakeCoder::default();
        let gate = Arc::new(AtomicBool::new(true));
        let (sent, outputs) = mpsc::channel();
        let (failed, failures) = mpsc::channel();
        let open = Arc::clone(&gate);
        let sent = Mutex::new(sent);
        let failed = Mutex::new(failed);
        let hooks = Hooks {
            output: Box::new(move |output| {
                let _ = sent.lock().unwrap().send((output.data[0], output.key));
            }),
            failure: Box::new(move || {
                let _ = failed.lock().unwrap().send(());
            }),
            admission: Box::new(move || open.load(Ordering::Acquire)),
        };
        let engine = Engine::start(
            Box::new(coder.clone()),
            hooks,
            START_RATE,
            max_fps,
            CodecSet::H264_ONLY,
        )
        .unwrap();
        Harness {
            engine,
            coder,
            gate,
            outputs,
            failures,
        }
    }

    fn picture(tag: u8) -> Arc<Picture> {
        Arc::new(Picture {
            bgra: Arc::new(vec![tag; 16 * 16 * 4]),
            dmabuf: None,
            width: 16,
            height: 16,
            capture_us: rdx_direct_media::now_us(),
        })
    }

    const SOON: Duration = Duration::from_secs(2);
    const QUIET: Duration = Duration::from_millis(60);

    impl Harness {
        fn next(&self) -> (u8, bool) {
            self.outputs.recv_timeout(SOON).expect("an output")
        }

        fn is_quiet(&self, quiet: Duration) -> bool {
            matches!(
                self.outputs.recv_timeout(quiet),
                Err(RecvTimeoutError::Timeout)
            )
        }

        /// Waits until the coder has been asked for `count` pictures.
        fn wait_calls(&self, count: usize) {
            let until = std::time::Instant::now() + SOON;
            while self.coder.calls().len() < count {
                assert!(std::time::Instant::now() < until, "the coder was not asked");
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    /// `RDX_DIRECT_MEDIA_ENCODER` recognises `nvenc`, `vaapi`, and `software` on the development
    /// channel only; release builds ignore it completely.
    #[test]
    fn only_a_development_host_reads_encoder_preference() {
        assert_eq!(
            encoder_preference("development", Some(OsStr::new("nvenc"))),
            Some(EncoderPreference::Nvenc)
        );
        assert_eq!(
            encoder_preference("development", Some(OsStr::new("vaapi"))),
            Some(EncoderPreference::Vaapi)
        );
        assert_eq!(
            encoder_preference("development", Some(OsStr::new("software"))),
            Some(EncoderPreference::Software)
        );
        assert_eq!(
            encoder_preference("development", Some(OsStr::new("unknown"))),
            None
        );
        assert_eq!(encoder_preference("development", None), None);
        assert_eq!(
            encoder_preference("release", Some(OsStr::new("nvenc"))),
            None
        );
        assert_eq!(
            encoder_preference("release", Some(OsStr::new("vaapi"))),
            None
        );
        assert_eq!(
            encoder_preference("release", Some(OsStr::new("software"))),
            None
        );

        assert!(software_forced("development", Some(OsStr::new("software"))));
        assert!(!software_forced("development", None));
        assert!(!software_forced("development", Some(OsStr::new("vaapi"))));
        assert!(!software_forced("development", Some(OsStr::new("nvenc"))));
        assert!(!software_forced("release", Some(OsStr::new("software"))));
    }

    /// Priority order without an explicit preference is NVENC -> VA-API -> openh264, and lower-
    /// priority backends are not probed once a higher-priority one succeeds. Explicit preferences
    /// probe only the requested backend.
    #[test]
    fn a_host_takes_nvenc_then_vaapi_then_openh264_and_respects_explicit_preferences() {
        let cases = [
            // (preference, nvenc, vaapi, openh264): chosen
            ((None, true, true, true), Some(Backend::Nvenc)),
            ((None, false, true, true), Some(Backend::Vaapi)),
            ((None, false, false, true), Some(SOFTWARE)),
            ((None, false, false, false), None),
            (
                (Some(EncoderPreference::Nvenc), true, true, true),
                Some(Backend::Nvenc),
            ),
            ((Some(EncoderPreference::Nvenc), false, true, true), None),
            (
                (Some(EncoderPreference::Vaapi), true, true, true),
                Some(Backend::Vaapi),
            ),
            ((Some(EncoderPreference::Vaapi), true, false, true), None),
            (
                (Some(EncoderPreference::Software), true, true, true),
                Some(SOFTWARE),
            ),
            ((Some(EncoderPreference::Software), true, true, false), None),
        ];
        for ((pref, nvenc_ok, vaapi_ok, sw_ok), chosen) in cases {
            let vaapi_probed = std::cell::Cell::new(false);
            let sw_probed = std::cell::Cell::new(false);
            let result = choose_backend(
                pref,
                || nvenc_ok,
                || {
                    vaapi_probed.set(true);
                    vaapi_ok
                },
                || {
                    sw_probed.set(true);
                    sw_ok
                },
            );
            assert_eq!(
                result, chosen,
                "pref {pref:?}, nvenc {nvenc_ok}, vaapi {vaapi_ok}, software {sw_ok}"
            );
            if pref.is_none() && nvenc_ok {
                assert!(!vaapi_probed.get(), "VA-API must not be probed after NVENC");
                assert!(!sw_probed.get(), "openh264 must not be probed after NVENC");
            }
            if pref.is_none() && !nvenc_ok && vaapi_ok {
                assert!(!sw_probed.get(), "openh264 must not be probed after VA-API");
            }
        }
    }

    /// A pinned host must never even open the other backends' probes.
    #[test]
    fn an_explicit_preference_never_probes_other_backends() {
        assert_eq!(
            choose_backend(
                Some(EncoderPreference::Nvenc),
                || true,
                || panic!("VA-API was probed"),
                || panic!("openh264 was probed"),
            ),
            Some(Backend::Nvenc)
        );
        assert_eq!(
            choose_backend(
                Some(EncoderPreference::Vaapi),
                || panic!("NVENC was probed"),
                || true,
                || panic!("openh264 was probed"),
            ),
            Some(Backend::Vaapi)
        );
        assert_eq!(
            choose_backend(
                Some(EncoderPreference::Software),
                || panic!("NVENC was probed"),
                || panic!("VA-API was probed"),
                || true,
            ),
            Some(SOFTWARE)
        );
    }

    /// docs/direct.md §3.4: NVENC and VA-API offer their probed codec sets, openh264 offers H.264
    /// alone, and a host without an encoder offers none.
    #[test]
    fn a_linux_host_offers_probed_nvenc_or_vaapi_codecs_or_h264_on_software() {
        let nvenc_all = || {
            vec![
                VideoCodec::H264,
                VideoCodec::Hevc,
                VideoCodec::Hevc444,
                VideoCodec::Av1,
            ]
        };
        let vaapi_all = || vec![VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1];
        assert_eq!(
            offered_codecs(Some(Backend::Nvenc), nvenc_all, || {
                panic!("VA-API codecs queried")
            }),
            [
                VideoCodec::H264,
                VideoCodec::Hevc,
                VideoCodec::Hevc444,
                VideoCodec::Av1,
            ]
        );
        assert_eq!(
            offered_codecs(
                Some(Backend::Vaapi),
                || panic!("NVENC codecs queried"),
                vaapi_all,
            ),
            [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1]
        );
        assert_eq!(
            offered_codecs(
                Some(SOFTWARE),
                || panic!("NVENC codecs queried"),
                || panic!("VA-API codecs queried"),
            ),
            [VideoCodec::H264]
        );
        assert_eq!(
            offered_codecs(
                None,
                || panic!("NVENC codecs queried"),
                || panic!("VA-API codecs queried"),
            ),
            []
        );
    }

    /// A session on a software encoder is held to the Windows software ceilings: 30 frames a
    /// second, none included, and a 1920-pixel long edge; NVENC and VA-API are held to neither.
    #[test]
    fn a_software_encoder_is_held_to_its_ceilings_and_hardware_encoders_are_not() {
        assert_eq!(encoder_max_fps(SOFTWARE, 0), SOFTWARE_MAX_FPS);
        assert_eq!(encoder_max_fps(SOFTWARE, 120), SOFTWARE_MAX_FPS);
        assert_eq!(encoder_max_fps(SOFTWARE, 24), 24);
        for hw in [Backend::Nvenc, Backend::Vaapi] {
            assert_eq!(encoder_max_fps(hw, 0), 0);
            assert_eq!(encoder_max_fps(hw, 120), 120);
            assert_eq!(bounded_rate(Some(hw), 60), 60);
            assert_eq!(long_edge_ceiling(Some(hw)), None);
        }
        assert_eq!(bounded_rate(Some(SOFTWARE), 60), SOFTWARE_MAX_FPS);
        assert_eq!(bounded_rate(Some(SOFTWARE), 0), 0, "unknown stays unknown");
        assert_eq!(
            long_edge_ceiling(Some(SOFTWARE)),
            Some(SOFTWARE_MAX_LONG_EDGE)
        );
        assert_eq!(long_edge_ceiling(None), None);
    }

    /// Switching codecs on a multi-codec engine notifies the coder, forces a key frame on the
    /// next encode, tags outputs with the active codec, and rejects unsupported codecs cleanly.
    #[test]
    fn engine_switches_supported_codecs_forces_key_and_rejects_unsupported() {
        let supported = CodecSet::of(&[VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1]);
        let coder = FakeCoder::with_codecs(supported);
        let (sent, outputs) = mpsc::channel();
        let sent = Mutex::new(sent);
        let hooks = Hooks {
            output: Box::new(move |output| {
                let _ = sent
                    .lock()
                    .unwrap()
                    .send((output.codec, output.data[0], output.key));
            }),
            failure: Box::new(|| {}),
            admission: Box::new(|| true),
        };
        let engine =
            Engine::start(Box::new(coder.clone()), hooks, START_RATE, 0, supported).unwrap();

        assert!(!engine.set_codec(VideoCodec::Hevc444));
        assert!(engine.set_codec(VideoCodec::Hevc));
        engine.submit(picture(1));
        engine.set_running(true);
        assert_eq!(
            outputs.recv_timeout(SOON).unwrap(),
            (VideoCodec::Hevc, 1, true)
        );
        engine.submit(picture(2));
        assert_eq!(
            outputs.recv_timeout(SOON).unwrap(),
            (VideoCodec::Hevc, 2, false)
        );

        assert!(engine.set_codec(VideoCodec::Av1));
        engine.submit(picture(3));
        assert_eq!(
            outputs.recv_timeout(SOON).unwrap(),
            (VideoCodec::Av1, 3, true)
        );
        assert_eq!(
            *coder.codecs.lock().unwrap(),
            vec![VideoCodec::Hevc, VideoCodec::Av1]
        );
    }

    /// Before an attempt runs the encoder only keeps the newest picture; the attempt's start
    /// encodes it at once as a key frame, so a still screen shows without a new capture.
    #[test]
    fn a_stopped_encoder_keeps_the_newest_picture_and_starts_with_it_as_a_key_frame() {
        let harness = harness(0);
        harness.engine.submit(picture(1));
        harness.engine.submit(picture(2));
        assert!(
            harness.is_quiet(QUIET),
            "nothing is encoded before the start"
        );
        harness.engine.set_running(true);
        assert_eq!(harness.next(), (2, true));
        harness.engine.submit(picture(3));
        assert_eq!(harness.next(), (3, false));
        assert_eq!(
            harness.engine.stats().submitted,
            1,
            "only pictures while running count"
        );
    }

    /// At most one frame is in flight: a picture that comes meanwhile waits, a newer one
    /// replaces it, which is counted, and the newest is encoded once the coder is free.
    #[test]
    fn a_picture_that_comes_while_one_is_coded_waits_and_the_newest_replaces_it() {
        let harness = harness(0);
        harness.engine.set_running(true);
        harness.coder.hold(true);
        harness.engine.submit(picture(1));
        harness.wait_calls(1);
        harness.engine.submit(picture(2));
        harness.engine.submit(picture(3));
        harness.coder.hold(false);
        assert_eq!(harness.next(), (1, true));
        assert_eq!(harness.next(), (3, false));
        assert!(
            harness.is_quiet(QUIET),
            "the replaced picture is never encoded"
        );
        assert_eq!(harness.engine.stats().replaced_pending, 1);
    }

    /// The admission gate is asked before every start: a refresh it refuses does not start,
    /// a picture it refuses waits for the kick that says it opened, and one replaced meanwhile
    /// is not counted (issue #169).
    #[test]
    fn a_closed_gate_holds_the_picture_until_the_kick_and_its_replacement_is_not_counted() {
        let harness = harness(0);
        harness.engine.submit(picture(1));
        harness.engine.set_running(true);
        assert_eq!(harness.next(), (1, true));
        harness.gate.store(false, Ordering::Release);
        // Nothing is in flight or waits, so only the gate can refuse it.
        assert!(
            !harness.engine.refresh(false),
            "a refresh waits for the gate too"
        );
        harness.engine.submit(picture(2));
        harness.engine.submit(picture(3));
        assert!(harness.is_quiet(QUIET));
        harness.gate.store(true, Ordering::Release);
        harness.engine.kick();
        assert_eq!(harness.next(), (3, false));
        let stats = harness.engine.stats();
        assert_eq!(stats.replaced_pending, 0);
        assert!(stats.gate_closed >= 1);
    }

    /// A refresh re-encodes the newest picture, and is busy while a frame is in flight; a key
    /// frame forced while busy or gated queues the newest picture so still-screen recovery runs
    /// immediately once the encoder is idle and admitted.
    #[test]
    fn a_refresh_is_busy_while_a_frame_is_in_flight_and_a_forced_key_queues_newest() {
        let harness = harness(0);
        assert!(!harness.engine.refresh(false), "not running");
        harness.engine.submit(picture(1));
        harness.engine.set_running(true);
        assert_eq!(harness.next(), (1, true));
        assert!(harness.engine.refresh(false));
        assert_eq!(harness.next(), (1, false));
        harness.coder.hold(true);
        harness.engine.submit(picture(2));
        harness.wait_calls(3);
        assert!(!harness.engine.refresh(false));
        assert!(!harness.engine.refresh(true));
        harness.coder.hold(false);
        assert_eq!(harness.next(), (2, false));
        assert_eq!(
            harness.next(),
            (2, true),
            "the forced key frame queued while busy emits immediately after the in-flight frame"
        );
        assert_eq!(harness.engine.stats().refreshes, 1);

        // Admission gate closed on a still screen: refresh(true) queues newest until kick().
        harness.gate.store(false, Ordering::Release);
        assert!(!harness.engine.refresh(true));
        assert!(harness.is_quiet(QUIET));
        harness.gate.store(true, Ordering::Release);
        harness.engine.kick();
        assert_eq!(harness.next(), (2, true));

        // Cap-held pending picture: refresh(true) wakes the worker immediately without waiting.
        let capped = self::harness(1);
        capped.engine.submit(picture(1));
        capped.engine.set_running(true);
        assert_eq!(capped.next(), (1, true));
        capped.engine.submit(picture(2));
        assert!(capped.is_quiet(QUIET), "held by the 1 fps cap");
        assert!(!capped.engine.refresh(true));
        assert_eq!(
            capped.outputs.recv_timeout(Duration::from_millis(150)),
            Ok((2, true)),
            "forced key frame wakes a cap-held pending picture immediately"
        );
    }

    /// Under the frame-rate cap a picture that comes early waits for its interval and is then
    /// encoded without a key frame; a refresh within the interval is busy, a forced key frame
    /// is never held.
    #[test]
    fn the_frame_rate_cap_holds_an_early_picture_until_its_interval_ends() {
        let harness = harness(5);
        harness.engine.submit(picture(1));
        harness.engine.set_running(true);
        assert_eq!(harness.next(), (1, true));
        // The start's key frame spent the interval; nothing is in flight or waits, so only
        // the cap can refuse the refresh.
        assert!(!harness.engine.refresh(false), "within the interval");
        harness.engine.submit(picture(2));
        assert!(harness.is_quiet(QUIET), "held by the cap");
        harness.engine.submit(picture(3));
        assert_eq!(harness.next(), (3, false));
        assert_eq!(
            harness.engine.stats().replaced_pending,
            0,
            "a picture the cap held is replaced uncounted"
        );
        assert!(
            harness.engine.refresh(true),
            "a forced key frame is never held"
        );
        assert_eq!(harness.next(), (3, true));
    }

    /// A refresh that starts spends none of the interval: a change right after it is encoded
    /// at once.
    #[test]
    fn a_refresh_that_starts_spends_none_of_the_interval() {
        let harness = harness(5);
        harness.engine.submit(picture(1));
        harness.engine.set_running(true);
        assert_eq!(harness.next(), (1, true));
        std::thread::sleep(Duration::from_millis(250));
        assert!(harness.engine.refresh(false));
        assert_eq!(harness.next(), (1, false));
        harness.engine.submit(picture(2));
        assert_eq!(
            harness.outputs.recv_timeout(Duration::from_millis(100)),
            Ok((2, false)),
            "not held for an interval the refresh did not spend"
        );
    }

    /// The rate in force reaches the coder with the next encode.
    #[test]
    fn a_new_rate_reaches_the_next_encode() {
        let harness = harness(0);
        harness.engine.submit(picture(1));
        harness.engine.set_running(true);
        assert_eq!(harness.next(), (1, true));
        let lower = Rate {
            bitrate_bps: 500_000,
            ..START_RATE
        };
        harness.engine.set_rate(lower);
        assert!(harness.engine.refresh(false));
        harness.next();
        let calls = harness.coder.calls();
        assert_eq!(calls[0].2, START_RATE);
        assert_eq!(calls[1].2, lower);
    }

    /// A coder that fails stops the encoder, which says so once and encodes nothing more
    /// until the next attempt starts it.
    #[test]
    fn a_coder_failure_stops_the_encoder_until_it_runs_again() {
        let harness = harness(0);
        harness.coder.fails.store(true, Ordering::Release);
        harness.engine.submit(picture(1));
        harness.engine.set_running(true);
        harness.failures.recv_timeout(SOON).expect("a failure");
        harness.coder.fails.store(false, Ordering::Release);
        harness.engine.submit(picture(2));
        assert!(harness.is_quiet(QUIET), "stopped by its failure");
        assert!(harness.failures.try_recv().is_err(), "said once");
        harness.engine.set_running(true);
        assert_eq!(harness.next(), (2, true));
        assert_eq!(harness.engine.stats().failures, 1);
    }

    /// docs/direct.md §8.7: with a stall injected the encoder discards its outputs, so its
    /// watchdog ends the encode as a failure after ENCODER_STALL.
    #[test]
    fn an_injected_stall_discards_the_output_and_the_watchdog_reports_it() {
        let harness = harness(0);
        harness.engine.inject_stall();
        harness.engine.submit(picture(1));
        let started = std::time::Instant::now();
        harness.engine.set_running(true);
        harness
            .failures
            .recv_timeout(SOON)
            .expect("the watchdog fired");
        assert!(started.elapsed() >= Duration::from_micros(ENCODER_STALL_US as u64));
        assert!(
            harness.outputs.try_recv().is_err(),
            "the output was discarded"
        );
        assert_eq!(harness.engine.stats().stalls, 1);
    }

    /// A coder stuck in its driver keeps the worker: the watchdog ends that encode, and a
    /// start the worker cannot take while it is stuck is ended by the watchdog too, never left
    /// waiting with no failure said.
    #[test]
    fn a_start_behind_a_coder_that_never_returns_fails_too() {
        let harness = harness(0);
        harness.coder.hold(true);
        harness.engine.submit(picture(1));
        harness.engine.set_running(true);
        harness
            .failures
            .recv_timeout(SOON)
            .expect("the stuck encode failed");
        harness.engine.set_running(true);
        harness
            .failures
            .recv_timeout(SOON)
            .expect("the start behind it failed");
        assert_eq!(harness.engine.stats().stalls, 2);
        harness.coder.hold(false);
        assert!(harness.is_quiet(QUIET), "the stuck encode hands nothing on");
    }

    /// Once stopping returns, nothing of a frame in flight is handed on (§8.2: the feed of a
    /// switch, and an attempt's end).
    #[test]
    fn stopping_drops_the_output_of_the_frame_in_flight() {
        let harness = harness(0);
        harness.engine.submit(picture(1));
        harness.coder.hold(true);
        harness.engine.set_running(true);
        harness.wait_calls(1);
        harness.engine.set_running(false);
        harness.coder.hold(false);
        assert!(harness.is_quiet(Duration::from_millis(150)));
    }

    /// `invalidate_after` immediately wakes the worker on an idle screen, propagates `recovery = true`
    /// on non-key RPI P-frames when the coder succeeds, and falls back cleanly to a forced IDR when
    /// the coder reports `false`.
    #[test]
    fn invalidate_after_wakes_idle_worker_and_falls_back_to_idr_when_rpi_refused() {
        let coder = FakeCoder::default();
        let (sent, outputs) = mpsc::channel();
        let sent = Mutex::new(sent);
        let hooks = Hooks {
            output: Box::new(move |output| {
                let _ = sent
                    .lock()
                    .unwrap()
                    .send((output.data[0], output.key, output.recovery));
            }),
            failure: Box::new(|| {}),
            admission: Box::new(|| true),
        };
        let engine = Engine::start(
            Box::new(coder.clone()),
            hooks,
            START_RATE,
            5,
            CodecSet::H264_ONLY,
        )
        .unwrap();
        engine.submit(picture(1));
        engine.set_running(true);
        assert_eq!(outputs.recv_timeout(SOON).unwrap(), (1, true, true));

        // RPI succeeds on idle screen (even within fps cap): emits non-key recovery P-frame immediately.
        coder.rpi_succeeds.store(true, Ordering::Release);
        engine.invalidate_after(100);
        assert_eq!(
            outputs.recv_timeout(Duration::from_millis(120)).unwrap(),
            (1, false, true)
        );

        // RPI returns false on idle screen: falls back immediately to a forced IDR.
        coder.rpi_succeeds.store(false, Ordering::Release);
        engine.invalidate_after(100);
        assert_eq!(
            outputs.recv_timeout(Duration::from_millis(120)).unwrap(),
            (1, true, true)
        );
    }

    /// The release review's L1: only a development host reads the fault from its environment.
    #[test]
    fn only_a_development_host_reads_its_fault_from_the_environment() {
        let value = || Some("encoder_stall:5".to_owned());
        assert_eq!(
            fault_value_on("development", value).as_deref(),
            Some("encoder_stall:5")
        );
        assert_eq!(
            fault_value_on("release", || panic!("a release host read its fault")),
            None
        );
    }
}
