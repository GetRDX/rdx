//! A guest's video on Windows (the guest video design, "Windows GPU encoder"): the Direct host's
//! Media Foundation encoder, [`DirectEncoder`], fed by the guest's own capture on the GPU. While
//! the session sends video the encoder is attached to the capture, which copies each new
//! duplication texture into the encoder's own texture there (`DirectFeed`); its video processor
//! scales it to the size the session asks for in the blit that converts it to NV12, and no picture
//! of the video path is read back to the CPU.
//!
//! The encoder runs as a Direct session's does, pushed by capture, and the session pulls one
//! frame at a time through its admission gate: closed but while the session waits for a frame,
//! and closed again by that frame's output. A capture made meanwhile waits as the encoder's
//! pending texture, newer textures replacing it, and the encoder keeps the newest texture, so a
//! frame asked for on a still screen is coded again from it.
//!
//! The screen that serves the guest lets go of the video from the host's loop ([`VideoHandle`]):
//! it takes the encoder out, so nothing starts it again, and [`close`]s it with no lock held.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, Sender},
    Arc, Mutex, MutexGuard, PoisonError,
};
use std::time::{Duration, Instant};

use rdx_guest_link::{
    FrameWake, Latched, VideoCodec, VideoFault, VideoFrame, VideoPoll, VideoRate,
};
use rdx_win_desktop::direct_encoder::{
    bitrate_follows_mid_stream, host_time_us, Admission, Backend, Codec, DirectEncoder,
    EncoderSettings, DEFAULT_RATE_CONTROL, STATUS_STALLED,
};

const VIDEO_FRAMES_PER_SECOND: u32 = rdx_guest_link::MAX_VIDEO_FPS;
/// The rate control's target until the session sets one: the Mac guest encoder's start, which no
/// guest path has been measured with.
const BITRATE_BPS: u32 = 6_000_000;
/// The Direct host's quantiser cap for a target below 8 Mbps (`MAX_QP_CONSTRAINED`,
/// docs/direct.md §7.7), as the Mac's guest encoder takes: text stays legible, and a still
/// picture sharpens over the next frames.
const MAX_QP: u8 = 44;
/// What the native encoder takes of a rate (`valid_config`): a bitrate of 100 kbps to 200 Mbps.
/// A rate outside it changes nothing.
const MIN_BITRATE_BPS: u32 = 100_000;
const MAX_BITRATE_BPS: u32 = 200_000_000;
/// Maximum rate-control `expected_fps` hint passed to the guest video encoder, matching macOS
/// `guest_video.rs`: hints above 60 force NVENC from P4/P3 down to P1 and shrink CBR's per-frame
/// bit budget without raising submission cadence (which `set_max_fps` governs separately).
const MAX_EXPECTED_FPS: u32 = 60;
/// How long a submitted frame may remain pending in the last transform session the encoder
/// opened. This is past the encoder's own watchdog (500 ms, docs/direct.md §8.7), which fails a
/// frame that gave no output. A session opened meanwhile (the first frame, a new size or codec,
/// or a replaced starved session) starts the deadline again.
const OUTPUT_WAIT: Duration = Duration::from_millis(750);
/// The longest an encode waits in all, however many sessions open meanwhile.
const MOST_WAIT: Duration = Duration::from_millis(2_000);
/// How often that wait asks again for an encode that has not started: a refresh the frame-rate
/// cap holds within its interval starts nothing by itself.
const ASK_AGAIN: Duration = Duration::from_millis(2);
/// How often [`close`] looks whether something else still holds the encoder.
const CLOSE_POLL: Duration = Duration::from_millis(1);
/// Minimum cooldown between bitrate-driven MFT session reopens on codecs that do not follow
/// bitrate changes mid-stream (AV1/HEVC hardware MFT and software MFT), preventing low-bandwidth
/// `pace.rs` adjustments (every 200–500 ms) from triggering forced-IDR / MFT-reopen flicker loops.
const RATE_REOPEN_COOLDOWN: Duration = Duration::from_millis(2_500);
/// Minimum relative bitrate change (`1 / RATE_REOPEN_DELTA_DENOM` = 25%) from the bitrate the
/// open MFT session was opened with before forcing a reopen on a non-mid-stream codec.
const RATE_REOPEN_DELTA_DENOM: u32 = 4;

#[derive(Clone, Copy)]
struct RateState {
    target_bitrate: u32,
    target_max_qp: u8,
    /// Bitrate the currently open transform session was configured with.
    session_bitrate: u32,
    /// When the last bitrate-driven transform reopen fired (`None` before the first).
    last_reopen: Option<Instant>,
}

/// Whether a bitrate change on a non-mid-stream MFT codec warrants reopening the transform
/// session with a forced key frame: requires at least a 25% drift from `session_bitrate` and at
/// least [`RATE_REOPEN_COOLDOWN`] since the last bitrate-driven reopen.
fn bitrate_reopen_due(
    session_bitrate: u32,
    target_bitrate: u32,
    last_reopen: Option<Instant>,
    now: Instant,
) -> bool {
    if target_bitrate == session_bitrate {
        return false;
    }
    let delta = target_bitrate.abs_diff(session_bitrate);
    if u64::from(delta) * u64::from(RATE_REOPEN_DELTA_DENOM) < u64::from(session_bitrate) {
        return false;
    }
    last_reopen.is_none_or(|at| now.saturating_duration_since(at) >= RATE_REOPEN_COOLDOWN)
}

enum Event {
    /// An access unit, as the encoder coded it.
    Unit {
        key: bool,
        codec: Codec,
        size: (u32, u32),
        data: Vec<u8>,
    },
    /// The encoder failed or stalled.
    Failed(i32),
    /// The screen let go of the video.
    Released,
}

/// What a guest's video and the screen that serves it share.
struct Hold {
    /// The encoder, until the screen lets go of the video and takes it out to close it. Held
    /// while the encoder is started or asked for a frame, so none follows the release.
    encoder: Mutex<Option<Arc<DirectEncoder>>>,
    /// The admission gate: open while the session waits for a frame, closed by its output, a
    /// failure, or the screen letting go.
    owed: Arc<AtomicBool>,
    /// The QP cap changed since the last submit: the transform keeps the cap it was made with, so
    /// the next submit asks for the key frame that opens a session at the new one.
    qp_key_due: AtomicBool,
    /// Latest requested rate and the bitrate/cooldown state of the open transform session.
    rate: Mutex<RateState>,
    wake: Mutex<Sender<Event>>,
    output_wake: Arc<Mutex<Option<FrameWake>>>,
}

impl Hold {
    fn encoder(&self) -> MutexGuard<'_, Option<Arc<DirectEncoder>>> {
        self.encoder.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The screen's hold on a guest's video.
#[derive(Clone)]
pub(super) struct VideoHandle(Arc<Hold>);

impl VideoHandle {
    /// Lets go of the video for good, as the screen does when an owner's session takes it, the
    /// guest's session ends or the session drops its source: the encoder is taken out, so no
    /// encode starts from now on, its gate closes, it stops, and an encode that waits returns
    /// failed at once. Gives the encoder, which the caller [`close`]s with no lock held.
    pub(super) fn release(&self) -> Option<Arc<DirectEncoder>> {
        let encoder = self.0.encoder().take()?;
        self.0.owed.store(false, Ordering::Release);
        encoder.set_running(false);
        let _ = self
            .0
            .wake
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .send(Event::Released);
        if let Some(wake) = self
            .0
            .output_wake
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            wake.frame();
        }
        Some(encoder)
    }

    /// Stops the encoder while the session sends JPEG, which closes its transform session on the
    /// encoder's thread; the next encode starts it again, with a key frame. Its newest texture is
    /// kept.
    pub(super) fn pause(&self) {
        let encoder = self.0.encoder().clone();
        if let Some(encoder) = encoder {
            self.0.owed.store(false, Ordering::Release);
            encoder.set_running(false);
        }
    }

    /// The encoder, unless the video was let go.
    pub(super) fn encoder(&self) -> Option<Arc<DirectEncoder>> {
        self.0.encoder().clone()
    }

    /// Whether this is the hold of `other`.
    pub(super) fn is(&self, other: &VideoHandle) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// How an encoder the screen let go of ended ([`close`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ended {
    /// Its thread stopped and every transform session it opened was closed: the hardware's
    /// encoding sessions are free.
    Closed,
    /// Its thread stopped, and this many of its transform sessions were left open: each never gave
    /// back a frame it held, and stays open, with one of the driver's encoding sessions, for the
    /// life of the process (the encoder's `leave_open`).
    LeftOpen(u32),
    /// Something else still held it when the wait ended: it is destroyed, and its session
    /// closed, when that lets go of it.
    StillHeld,
}

/// Destroys an encoder the screen let go of, and says how that went. It waits until `deadline` for
/// whatever else holds the encoder for a moment (the capture worker's turn, a call of the desktop
/// thread) to let go, then stops the encoder's thread and waits for it, which closes its transform
/// session: up to the watchdog's 500 ms for a frame in flight and the drain's 100 ms, plus the
/// transform's own calls, which have no bound of RDX's.
pub(super) fn close(mut encoder: Arc<DirectEncoder>, deadline: Instant) -> Ended {
    loop {
        match Arc::try_unwrap(encoder) {
            Ok(owned) => {
                return match owned.shut_down() {
                    0 => Ended::Closed,
                    left => Ended::LeftOpen(left),
                }
            }
            Err(shared) if Instant::now() < deadline => {
                encoder = shared;
                std::thread::sleep(CLOSE_POLL);
            }
            Err(_) => return Ended::StillHeld,
        }
    }
}

/// A guest's video: the encoder, and the frames it gives the desktop thread.
pub(super) struct GuestVideo {
    hold: Arc<Hold>,
    events: Receiver<Event>,
    /// The transform its sessions open with, which decides whether a new bitrate needs a key frame.
    backend: Backend,
    /// The codecs it encodes, as offer bits.
    codecs: u8,
    /// The encoder's count of textures at the last latch.
    seen: u64,
    /// Its count when the capture was last attached: a texture counted up to it may be one of an
    /// earlier spell of video, older than the screen.
    attached_at: u64,
    /// When the desktop had the texture the last latch took as new, on this process's clock.
    captured_at: Option<Instant>,
    pending: Option<Pending>,
    recovered_stall: bool,
}

/// The process-clock moment of a capture made at `capture_us` on the host clock, when that
/// clock read `now_us` as the process clock read `now`. A capture time after `now_us` is `now`;
/// None when the moment is before the process clock can say.
fn capture_instant(capture_us: i64, now_us: i64, now: Instant) -> Option<Instant> {
    let age_us = u64::try_from(now_us.saturating_sub(capture_us)).unwrap_or(0);
    now.checked_sub(Duration::from_micros(age_us))
}

#[derive(Clone, Copy)]
struct Pending {
    size: (u32, u32),
    codec: Codec,
    sessions: u64,
    started: Instant,
    deadline: Instant,
    next_retry: Instant,
}

impl GuestVideo {
    /// An encoder of `backend`, made stopped: it opens no transform session until the first
    /// encode. None when it cannot be made here.
    pub(super) fn new(backend: Backend) -> Option<Self> {
        let capture_rate =
            crate::direct_media::bounded_rate(Some(backend), VIDEO_FRAMES_PER_SECOND);
        let start_expected_fps = expected_fps_cap(0, backend);
        let (units, events) = mpsc::channel();
        let wake = Mutex::new(units.clone());
        let failures = Mutex::new(units.clone());
        let units = Mutex::new(units);
        let owed = Arc::new(AtomicBool::new(false));
        let output_wake = Arc::new(Mutex::new(None::<FrameWake>));
        let unit_output_wake = Arc::clone(&output_wake);
        let failed_output_wake = Arc::clone(&output_wake);
        let (taken, failed, gate) = (Arc::clone(&owed), Arc::clone(&owed), Arc::clone(&owed));
        let settings = EncoderSettings {
            bitrate_bps: BITRATE_BPS,
            expected_fps: start_expected_fps,
            max_qp: MAX_QP,
            rate_control: DEFAULT_RATE_CONTROL,
            codec: Codec::H264,
            backend,
        };
        // A send fails only once the receiver is gone, while the video is being dropped: nobody
        // waits then. The gate closes before the frame is sent, so no second frame starts once
        // the desktop thread has the first.
        let encoder = DirectEncoder::new(
            settings,
            Box::new(move |output| {
                taken.store(false, Ordering::Release);
                let _ = units
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .send(Event::Unit {
                        key: output.key,
                        codec: output.codec,
                        size: (output.width, output.height),
                        data: output.data.to_vec(),
                    });
                if let Some(wake) = unit_output_wake
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_ref()
                {
                    wake.frame();
                }
            }),
            Box::new(move |status| {
                failed.store(false, Ordering::Release);
                let _ = failures
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .send(Event::Failed(status));
                if let Some(wake) = failed_output_wake
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_ref()
                {
                    wake.frame();
                }
            }),
            Box::new(move || gate.load(Ordering::Acquire)),
        )
        .ok()?;
        // Capture samples no faster for an attached encoder, and the encoder starts no faster.
        encoder.set_max_fps(capture_rate).ok()?;
        Some(Self {
            hold: Arc::new(Hold {
                encoder: Mutex::new(Some(Arc::new(encoder))),
                owed,
                qp_key_due: AtomicBool::new(false),
                rate: Mutex::new(RateState {
                    target_bitrate: BITRATE_BPS,
                    target_max_qp: MAX_QP,
                    session_bitrate: BITRATE_BPS,
                    last_reopen: None,
                }),
                wake,
                output_wake,
            }),
            events,
            backend,
            codecs: offer_bits(backend),
            seen: 0,
            attached_at: 0,
            captured_at: None,
            pending: None,
            recovered_stall: false,
        })
    }

    /// The screen's hold on this video.
    pub(super) fn handle(&self) -> VideoHandle {
        VideoHandle(Arc::clone(&self.hold))
    }

    pub(super) fn codecs(&self) -> u8 {
        self.codecs
    }

    /// The capture was attached when the encoder had counted `count` textures: only a texture
    /// counted after it is the screen.
    pub(super) fn attached(&mut self, count: u64) {
        self.attached_at = count;
    }

    /// The encoder's newest texture as the frame the next encode codes: its size, and whether a
    /// texture came since the last latch. None before the capture handed it one since it was
    /// attached. An encode codes the newest texture when it starts, so a capture that came after
    /// the latch is coded in its place, and its age is then counted from the latched, older one.
    pub(super) fn latch(&mut self) -> Result<Option<Latched>, VideoFault> {
        let (count, size) = {
            let encoder = self.hold.encoder();
            let encoder = encoder.as_ref().ok_or(VideoFault::Failed)?;
            (encoder.submitted(), encoder.newest_size_and_capture_us())
        };
        let Some((width, height, capture_us)) = size.filter(|_| count > self.attached_at) else {
            return Ok(None);
        };
        let (Ok(width), Ok(height)) = (u16::try_from(width), u16::try_from(height)) else {
            return Err(VideoFault::Failed);
        };
        let is_new = count != self.seen;
        self.seen = count;
        if is_new {
            self.captured_at = capture_instant(capture_us, host_time_us(), Instant::now());
        }
        Ok(Some(Latched {
            width,
            height,
            is_new,
        }))
    }

    /// When the desktop had the texture the last latch took as new (its present time, which is
    /// earlier than a hand-over), on this process's clock; None until a texture counted after
    /// the capture was attached is latched, or when its time cannot be placed.
    pub(super) fn captured_at(&self) -> Option<Instant> {
        self.captured_at
    }

    /// Submits the newest texture scaled to `size` in `codec`, a key frame when `key` is set, the
    /// size or codec changed, or the rate set since the last submit needs one
    /// ([`GuestVideo::rate_key_due`]). Read the result with [`GuestVideo::poll`]. The encoder
    /// gives every frame it starts an output, so polling never reports that rate control dropped
    /// one.
    pub(super) fn submit(
        &mut self,
        size: (u16, u16),
        codec: VideoCodec,
        key: bool,
    ) -> Result<(), VideoFault> {
        if self.pending.is_some() {
            return Err(VideoFault::Failed);
        }
        if self.codecs & codec.bit() == 0 {
            return Err(VideoFault::Failed);
        }
        let codec = native_codec(codec);
        let size = (u32::from(size.0), u32::from(size.1));
        self.settle()?;
        let is_rate_key_due = self.rate_key_due(codec, key);
        let sessions = self.start(size, codec, key || is_rate_key_due)?;
        let started = Instant::now();
        self.pending = Some(Pending {
            size,
            codec,
            sessions,
            started,
            deadline: started + OUTPUT_WAIT,
            next_retry: started + ASK_AGAIN,
        });
        Ok(())
    }

    pub(super) fn watch_output(&self, wake: FrameWake) {
        *self
            .hold
            .output_wake
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(wake);
    }

    pub(super) fn fail(&mut self) {
        self.pending = None;
        self.hold.owed.store(false, Ordering::Release);
        self.handle().pause();
    }

    pub(super) fn poll(&mut self) -> VideoPoll {
        let Some(mut pending) = self.pending else {
            return VideoPoll::Failed;
        };
        match self.events.try_recv() {
            Ok(Event::Unit {
                key,
                codec,
                size,
                data,
            }) => {
                self.pending = None;
                return if codec == pending.codec && size == pending.size {
                    VideoPoll::Frame(VideoFrame { key, annex_b: data })
                } else {
                    self.hold.owed.store(false, Ordering::Release);
                    self.handle().pause();
                    VideoPoll::Failed
                };
            }
            Ok(Event::Failed(STATUS_STALLED)) if !self.recovered_stall => {
                self.recovered_stall = true;
                self.handle().pause();
                if Instant::now() < pending.started + MOST_WAIT {
                    if let Ok(sessions) = self.start(pending.size, pending.codec, true) {
                        pending.sessions = sessions;
                        pending.deadline =
                            (Instant::now() + OUTPUT_WAIT).min(pending.started + MOST_WAIT);
                        self.pending = Some(pending);
                        return VideoPoll::Pending;
                    }
                }
                self.pending = None;
                self.hold.owed.store(false, Ordering::Release);
                return VideoPoll::Failed;
            }
            Ok(Event::Failed(_) | Event::Released) => {
                self.pending = None;
                self.hold.owed.store(false, Ordering::Release);
                return VideoPoll::Failed;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.pending = None;
                self.hold.owed.store(false, Ordering::Release);
                return VideoPoll::Failed;
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        let now = Instant::now();
        if now >= pending.next_retry {
            let opened = self.ask_again();
            if opened > pending.sessions {
                pending.sessions = opened;
                pending.deadline = (now + OUTPUT_WAIT).min(pending.started + MOST_WAIT);
            }
            pending.next_retry = now + ASK_AGAIN;
        }
        if now >= pending.deadline {
            self.pending = None;
            self.hold.owed.store(false, Ordering::Release);
            self.handle().pause();
            return VideoPoll::Failed;
        }
        self.pending = Some(pending);
        VideoPoll::Pending
    }

    /// The rate the session wants, within what the encoder takes. A new bitrate applies from the
    /// next frame where the open session follows one mid-stream, at no key frame; a new QP cap,
    /// and a new bitrate anywhere else, from the key frame the next submit asks for
    /// ([`GuestVideo::rate_key_due`]).
    pub(super) fn set_rate(&self, rate: VideoRate, sampling_fps: u32) {
        let (bitrate_bps, expected_fps) = encoder_rate(rate, sampling_fps, self.backend);
        let Some(encoder) = self.hold.encoder().clone() else {
            return;
        };
        let max_qp = rate.max_qp.clamp(1, 51);
        encoder.set_rate(bitrate_bps, expected_fps, max_qp);
        let mut applied = self
            .hold
            .rate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if max_qp != applied.target_max_qp {
            self.hold.qp_key_due.store(true, Ordering::Release);
        }
        applied.target_bitrate = bitrate_bps;
        applied.target_max_qp = max_qp;
    }

    /// Whether the rate set since the last submit needs a key frame of the frame about to start in
    /// `codec`: on Direct NVENC both bitrate and max QP reconfigure live with zero key frames for
    /// every codec (H.264, HEVC, AV1); on Media Foundation transforms a new QP cap always needs a
    /// key frame, and a new bitrate on a codec that does not follow mid-stream rate updates (or
    /// when the encoder holds a rate waiting for a new session) reopens only when cumulative drift
    /// from `session_bitrate` is at least 25% and [`RATE_REOPEN_COOLDOWN`] has elapsed, preventing
    /// low-bandwidth `pace.rs` adjustments from triggering IDR/reopen flicker.
    fn rate_key_due(&self, codec: Codec, external_key: bool) -> bool {
        let is_qp_changed = self.hold.qp_key_due.swap(false, Ordering::AcqRel);
        let encoder = self.hold.encoder().clone();
        let (is_rate_waiting, is_nvenc) = encoder.as_ref().map_or((false, false), |encoder| {
            (encoder.is_rate_waiting(), encoder.is_nvenc())
        });
        let mut state = self
            .hold
            .rate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let qp_needs_key = !is_nvenc && is_qp_changed;
        if external_key || qp_needs_key {
            state.session_bitrate = state.target_bitrate;
            return qp_needs_key;
        }
        let follows_bitrate = is_nvenc || bitrate_follows_mid_stream(self.backend, codec);
        if !follows_bitrate || is_rate_waiting {
            let now = Instant::now();
            if bitrate_reopen_due(
                state.session_bitrate,
                state.target_bitrate,
                state.last_reopen,
                now,
            ) {
                state.session_bitrate = state.target_bitrate;
                state.last_reopen = Some(now);
                return true;
            }
        } else {
            state.session_bitrate = state.target_bitrate;
        }
        false
    }

    /// Takes in what came after the last wait ended: a failure meanwhile fails the source.
    fn settle(&self) -> Result<(), VideoFault> {
        while let Ok(event) = self.events.try_recv() {
            if !matches!(event, Event::Unit { .. }) {
                return Err(VideoFault::Failed);
            }
        }
        Ok(())
    }

    /// Opens the gate for one frame of `size` in `codec` and starts it, and gives how many
    /// transform sessions the encoder had opened. A stopped encoder starts with a key frame of its
    /// newest texture. A running one codes its newest texture again, or a capture that waits as
    /// its pending texture, which leaves the refresh busy and a kick starts; a key frame asked for
    /// applies to either.
    fn start(&self, size: (u32, u32), codec: Codec, key: bool) -> Result<u64, VideoFault> {
        let encoder = self.hold.encoder().clone().ok_or(VideoFault::Failed)?;
        encoder
            .set_output_size(size.0, size.1)
            .map_err(|_| VideoFault::Failed)?;
        encoder.set_codec(codec).map_err(|_| VideoFault::Failed)?;
        let sessions = encoder.stats().sessions;
        self.hold.owed.store(true, Ordering::Release);
        if self.hold.encoder().is_none() {
            self.hold.owed.store(false, Ordering::Release);
            return Err(VideoFault::Failed);
        }
        if !encoder.is_running() {
            encoder.set_running(true);
        } else if encoder.refresh(key) == Admission::Busy {
            encoder.kick();
        }
        if self.hold.encoder().is_none() {
            self.hold.owed.store(false, Ordering::Release);
            encoder.set_running(false);
            return Err(VideoFault::Failed);
        }
        Ok(sessions)
    }

    /// Asks again for a frame that has not come, and gives how many transform sessions the
    /// encoder has opened. A refresh the frame-rate cap held starts once its interval is over; it
    /// is busy while the frame is in flight or waits as the pending one (which the encoder starts
    /// by itself when the cap lets it), and the gate refuses it once the frame's output came, so
    /// it never starts a second frame. Nothing needs a kick here: start's kick woke the encoder
    /// for a pending capture, and a busy refresh leaves nothing for a kick to start.
    fn ask_again(&self) -> u64 {
        let Some(encoder) = self.hold.encoder().clone() else {
            return 0;
        };
        encoder.refresh(false);
        encoder.stats().sessions
    }
}

/// The offer bits of the codecs an encoder of `backend` codes: on hardware those the primary
/// adapter has a transform for (H.264, and HEVC and AV1 where their sessions open), on
/// Microsoft's software transform H.264 alone.
fn offer_bits(backend: Backend) -> u8 {
    guest_bits(match backend {
        Backend::Hardware => DirectEncoder::codecs(),
        Backend::Software => vec![Codec::H264],
    })
}

/// The offer bits of `codecs` on the guest protocol.
fn guest_bits(codecs: Vec<Codec>) -> u8 {
    codecs
        .into_iter()
        .map(wire_codec)
        .fold(0, |bits, codec| bits | codec.bit())
}

/// The guest codec of an encoder codec. AV1 goes as the encoder gives it, one temporal unit of
/// sized OBUs with the sequence header first in every key frame, which is the guest's form too.
fn wire_codec(codec: Codec) -> VideoCodec {
    match codec {
        Codec::H264 => VideoCodec::H264,
        Codec::Hevc => VideoCodec::Hevc,
        Codec::Av1 => VideoCodec::Av1,
    }
}

fn native_codec(codec: VideoCodec) -> Codec {
    match codec {
        VideoCodec::H264 => Codec::H264,
        VideoCodec::Hevc => Codec::Hevc,
        VideoCodec::Av1 => Codec::Av1,
    }
}

/// Upper bound on the rate-control `expected_fps` hint: display capture `sampling_fps` (defaulting
/// to [`MAX_EXPECTED_FPS`] when unknown), bounded by [`MAX_EXPECTED_FPS`] and the backend's rate
/// ceiling (30 on software).
fn expected_fps_cap(sampling_fps: u32, backend: Backend) -> u32 {
    let display_cap = match sampling_fps {
        0 => MAX_EXPECTED_FPS,
        fps => fps.min(MAX_EXPECTED_FPS),
    };
    crate::direct_media::bounded_rate(Some(backend), display_cap).max(1)
}

/// A session's rate as the encoder takes it: the bitrate held within the native encoder's bounds,
/// and `expected_fps` capped by display `sampling_fps`, [`MAX_EXPECTED_FPS`], and `backend` so
/// `Preset::Native` (`max_fps = 0` -> 240 fps) never forces NVENC into P1 or 4x CBR starvation.
fn encoder_rate(rate: VideoRate, sampling_fps: u32, backend: Backend) -> (u32, u32) {
    let fps_cap = expected_fps_cap(sampling_fps, backend);
    (
        rate.bits_per_second.clamp(MIN_BITRATE_BPS, MAX_BITRATE_BPS),
        rate.frames_per_second.clamp(1, fps_cap),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_win_desktop::annexb;
    use rdx_win_desktop::direct_support::{Decoder, Pattern, TestSource};
    use std::sync::{Mutex, MutexGuard};

    /// Hardware encoders allow few concurrent sessions; the tests take turns.
    static HARDWARE: Mutex<()> = Mutex::new(());

    fn hardware() -> MutexGuard<'static, ()> {
        HARDWARE.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// H.264 NAL unit types (H.264 7.4.1.2): SPS, PPS, and the slices of IDR and other pictures.
    const SPS: u8 = 7;
    const PPS: u8 = 8;
    const IDR: u8 = 5;
    const NON_IDR: u8 = 1;
    /// HEVC types (H.265 table 7-1): VPS, SPS and PPS; IRAP pictures are 16-21.
    const HEVC_PARAMETER_SETS: [u8; 3] = [32, 33, 34];

    fn nal_types(unit: &[u8]) -> Vec<u8> {
        annexb::units(unit)
            .iter()
            .map(|nal| nal[0] & 0x1f)
            .collect()
    }

    fn hevc_nal_types(unit: &[u8]) -> Vec<u8> {
        annexb::units(unit)
            .iter()
            .map(|nal| nal[0] >> 1 & 0x3f)
            .collect()
    }

    fn is_slice(kind: u8) -> bool {
        (1..=5).contains(&kind)
    }

    /// An H.264 key frame: SPS and PPS before its first slice, which is an IDR picture's.
    fn assert_h264_key_frame(unit: &[u8]) {
        let types = nal_types(unit);
        let first_slice = types
            .iter()
            .position(|&kind| is_slice(kind))
            .expect("a slice");
        assert_eq!(types[first_slice], IDR, "{types:?}");
        assert!(
            types[..first_slice].contains(&SPS) && types[..first_slice].contains(&PPS),
            "SPS and PPS before the first slice: {types:?}"
        );
    }

    fn assert_h264_delta(unit: &[u8]) {
        let types = nal_types(unit);
        assert!(
            types.contains(&NON_IDR) && !types.contains(&IDR) && !types.contains(&SPS),
            "a frame that is not a key frame: {types:?}"
        );
    }

    fn guest_video(backend: Backend) -> GuestVideo {
        match backend {
            Backend::Hardware => assert!(DirectEncoder::available(), "a hardware encoder"),
            Backend::Software => assert!(
                DirectEncoder::software_available(),
                "Microsoft's software H.264 encoder"
            ),
        }
        GuestVideo::new(backend).expect("a guest's video")
    }

    /// What the guest's capture does with each new duplication frame: hands the texture to the
    /// encoder on the GPU.
    fn capture(video: &GuestVideo, source: &TestSource) {
        capture_at(video, source, host_time_us());
    }

    /// [`capture`] with the time the desktop presented the texture, on the host clock.
    fn capture_at(video: &GuestVideo, source: &TestSource, capture_us: i64) {
        let encoder = video.handle().encoder().expect("the video was not let go");
        // SAFETY: the source's texture lives as long as the source.
        let admitted = unsafe { encoder.submit_texture(source.texture(), capture_us) };
        assert_eq!(admitted, Admission::Accepted);
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(1)
    }

    fn encoded(
        video: &mut GuestVideo,
        size: (u16, u16),
        codec: VideoCodec,
        key: bool,
    ) -> VideoFrame {
        encode(video, size, codec, key)
            .expect("the encoder works")
            .expect("a frame")
    }

    fn encode(
        video: &mut GuestVideo,
        size: (u16, u16),
        codec: VideoCodec,
        key: bool,
    ) -> Result<Option<VideoFrame>, VideoFault> {
        video.submit(size, codec, key)?;
        loop {
            match video.poll() {
                VideoPoll::Pending => std::thread::sleep(ASK_AGAIN),
                VideoPoll::Frame(frame) => return Ok(Some(frame)),
                VideoPoll::Dropped => return Ok(None),
                VideoPoll::Failed => return Err(VideoFault::Failed),
            }
        }
    }

    fn page(width: u32, height: u32, pattern: Pattern) -> TestSource {
        let mut source = TestSource::new(width, height).expect("a texture on the primary adapter");
        source.draw(pattern).expect("drawn");
        source
    }

    fn latched(width: u16, height: u16, is_new: bool) -> Option<Latched> {
        Some(Latched {
            width,
            height,
            is_new,
        })
    }

    #[test]
    fn a_capture_time_becomes_an_instant_that_far_before_now() {
        let now = Instant::now() + Duration::from_secs(10);
        assert_eq!(
            capture_instant(995_000, 1_000_000, now),
            Some(now - Duration::from_millis(5))
        );
        assert_eq!(
            capture_instant(1_000_001, 1_000_000, now),
            Some(now),
            "a capture time after now is now"
        );
        assert_eq!(capture_instant(i64::MIN, 1_000_000, now), None);
    }

    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn the_age_of_a_frame_counts_from_when_the_desktop_had_its_texture() {
        let _hardware = hardware();
        let mut video = guest_video(Backend::Hardware);
        assert_eq!(video.captured_at(), None, "nothing latched yet");
        let source = page(1280, 720, Pattern::Text);
        let behind = Duration::from_millis(50);
        capture_at(&video, &source, host_time_us() - 50_000);
        assert_eq!(video.captured_at(), None, "a capture is not a latch");
        assert_eq!(video.latch(), Ok(latched(1280, 720, true)));
        let at = video.captured_at().expect("the latched texture's time");
        let age = Instant::now().duration_since(at);
        assert!(age >= behind, "{age:?}");
        assert!(
            age < Duration::from_secs(5),
            "{age:?}: counted from the texture's time, not from the start of the host clock"
        );
        assert_eq!(video.latch(), Ok(latched(1280, 720, false)));
        assert_eq!(video.captured_at(), Some(at), "nothing newer was captured");
    }

    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn the_first_frame_is_a_decodable_h264_key_frame_at_the_size_asked() {
        let _hardware = hardware();
        let mut video = guest_video(Backend::Hardware);
        assert_eq!(video.latch(), Ok(None), "nothing captured yet");
        let source = page(1280, 720, Pattern::Text);
        capture(&video, &source);
        assert_eq!(video.latch(), Ok(latched(1280, 720, true)));
        let first = encoded(&mut video, (640, 360), VideoCodec::H264, true);
        assert!(first.key);
        assert_h264_key_frame(&first.annex_b);
        let mut decoder = Decoder::new().expect("the H.264 decoder");
        let decoded = decoder.decode(&first.annex_b, 0).expect("decodes");
        assert_eq!(
            (decoded.frames, decoded.width, decoded.height),
            (1, 640, 360),
            "scaled on the GPU to the size asked"
        );
    }

    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn a_still_screen_is_encoded_again_from_the_kept_texture() {
        let _hardware = hardware();
        let mut video = guest_video(Backend::Hardware);
        let mut decoder = Decoder::new().expect("the H.264 decoder");
        let mut source = page(1280, 720, Pattern::Text);
        capture(&video, &source);
        assert_eq!(video.latch(), Ok(latched(1280, 720, true)));
        let first = encoded(&mut video, (640, 360), VideoCodec::H264, true);
        decoder.decode(&first.annex_b, 0).expect("decodes");

        // Nothing new was captured: the frame latched is the one kept, coded again.
        assert_eq!(video.latch(), Ok(latched(1280, 720, false)));
        let again = encoded(&mut video, (640, 360), VideoCodec::H264, false);
        assert!(!again.key);
        assert_h264_delta(&again.annex_b);
        assert_eq!(
            decoder.decode(&again.annex_b, 1).expect("decodes").frames,
            1
        );
        let keyed = encoded(&mut video, (640, 360), VideoCodec::H264, true);
        assert!(keyed.key, "a key frame of a still screen when asked");
        assert_h264_key_frame(&keyed.annex_b);

        source.draw(Pattern::Typing(1)).expect("drawn");
        capture(&video, &source);
        assert_eq!(video.latch(), Ok(latched(1280, 720, true)));
        let typed = encoded(&mut video, (640, 360), VideoCodec::H264, false);
        assert!(!typed.key);
        assert_eq!(
            decoder.decode(&typed.annex_b, 2).expect("decodes").frames,
            1
        );
    }

    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn a_new_size_gives_a_key_frame_of_that_size() {
        let _hardware = hardware();
        let mut video = guest_video(Backend::Hardware);
        let mut decoder = Decoder::new().expect("the H.264 decoder");
        let source = page(1280, 720, Pattern::Text);
        capture(&video, &source);
        video.latch().expect("latched");
        let small = encoded(&mut video, (640, 360), VideoCodec::H264, true);
        decoder.decode(&small.annex_b, 0).expect("decodes");
        let resized = encoded(&mut video, (1280, 720), VideoCodec::H264, false);
        assert!(resized.key, "a new size starts with a key frame");
        assert_h264_key_frame(&resized.annex_b);
        let decoded = decoder.decode(&resized.annex_b, 1).expect("decodes");
        assert_eq!((decoded.width, decoded.height), (1280, 720));
    }

    /// A rate as Automatic sets it, at 60 frames a second.
    fn rate(bits_per_second: u32, max_qp: u8) -> VideoRate {
        VideoRate {
            bits_per_second,
            frames_per_second: 60,
            max_qp,
        }
    }

    /// Automatic's steps change the bitrate alone, every few frames: in H.264 on hardware, whose
    /// open session follows a new bitrate mid-stream, each costs no key frame and no new session.
    /// A new QP cap still asks for the key frame that opens a session at it.
    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn in_hardware_h264_a_new_bitrate_costs_no_key_frame_and_a_new_qp_cap_still_does() {
        let _hardware = hardware();
        let mut video = guest_video(Backend::Hardware);
        let mut decoder = Decoder::new().expect("the H.264 decoder");
        let mut source = page(1280, 720, Pattern::Page(0));
        capture(&video, &source);
        video.latch().expect("latched");
        let first = encoded(&mut video, (1280, 720), VideoCodec::H264, true);
        decoder.decode(&first.annex_b, 0).expect("decodes");
        let sessions = video
            .handle()
            .encoder()
            .expect("not let go")
            .stats()
            .sessions;

        video.set_rate(rate(BITRATE_BPS / 4 * 3, MAX_QP), 60);
        source.draw(Pattern::Page(1)).expect("drawn");
        capture(&video, &source);
        video.latch().expect("latched");
        let cut = encoded(&mut video, (1280, 720), VideoCodec::H264, false);
        assert!(!cut.key, "a bitrate-only change costs no key frame");
        assert_h264_delta(&cut.annex_b);
        assert_eq!(decoder.decode(&cut.annex_b, 1).expect("decodes").frames, 1);
        let encoder = video.handle().encoder().expect("not let go");
        assert_eq!(
            encoder.stats().sessions,
            sessions,
            "the open session took it"
        );

        video.set_rate(rate(BITRATE_BPS / 4 * 3, 36), 60);
        source.draw(Pattern::Page(2)).expect("drawn");
        capture(&video, &source);
        video.latch().expect("latched");
        let capped = encoded(&mut video, (1280, 720), VideoCodec::H264, false);
        if encoder.is_nvenc() {
            assert!(
                !capped.key,
                "NVENC applies a new QP cap live with no key frame"
            );
            assert_h264_delta(&capped.annex_b);
            assert_eq!(encoder.stats().sessions, sessions);
        } else {
            assert!(
                capped.key,
                "a new QP cap asks for the key frame that carries it"
            );
            assert_h264_key_frame(&capped.annex_b);
            assert_eq!(encoder.stats().sessions, sessions + 1);
        }
    }

    /// Off the proven list (`bitrate_follows_mid_stream`) a new bitrate still asks for a key
    /// frame: HEVC and AV1 on MFT hardware, and Microsoft's software transform, whose session
    /// keeps the bitrate it was made with. On Direct NVENC, HEVC and AV1 follow mid-stream too.
    #[test]
    #[ignore = "needs the hardware encoder and the video processor of the interactive desktop session (session 1)"]
    fn off_the_proven_list_a_new_bitrate_still_asks_for_a_key_frame() {
        let _hardware = hardware();
        let mut cases = Vec::new();
        for codec in [VideoCodec::Hevc, VideoCodec::Av1] {
            if offer_bits(Backend::Hardware) & codec.bit() != 0 {
                cases.push((Backend::Hardware, codec));
            } else {
                eprintln!("{codec:?} skipped: the primary adapter offers guests none");
            }
        }
        if DirectEncoder::software_available() {
            cases.push((Backend::Software, VideoCodec::H264));
        } else {
            eprintln!("software H.264 skipped: Microsoft's software encoder is not available");
        }
        for (backend, codec) in cases {
            let mut video = guest_video(backend);
            let mut source = page(1280, 720, Pattern::Page(0));
            capture(&video, &source);
            video.latch().expect("latched");
            assert!(encoded(&mut video, (1280, 720), codec, true).key);
            video.set_rate(rate(BITRATE_BPS / 4 * 3, MAX_QP), 60);
            source.draw(Pattern::Page(1)).expect("drawn");
            capture(&video, &source);
            video.latch().expect("latched");
            let after = encoded(&mut video, (1280, 720), codec, false);
            let expect_key = !bitrate_follows_mid_stream(backend, native_codec(codec));
            assert_eq!(
                after.key, expect_key,
                "{backend:?} {codec:?}: key={expect_key}"
            );
        }
    }

    /// The OBU types of an AV1 temporal unit, in order. Every OBU has its size field, as the
    /// guest's form requires; `None` when one does not or runs past the unit.
    fn obu_types(mut unit: &[u8]) -> Option<Vec<u8>> {
        let mut types = Vec::new();
        while let Some(&header) = unit.first() {
            if header & 0x80 != 0 || header & 0x02 == 0 {
                return None;
            }
            let mut at = 1 + usize::from(header & 0x04 != 0);
            let mut size = 0usize;
            for shift in (0..56).step_by(7) {
                let byte = *unit.get(at)?;
                size |= usize::from(byte & 0x7f).checked_shl(shift)?;
                at += 1;
                if byte & 0x80 == 0 {
                    break;
                }
                if shift == 49 {
                    return None;
                }
            }
            types.push((header >> 3) & 0x0f);
            unit = unit.get(at.checked_add(size)?..)?;
        }
        Some(types)
    }

    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn a_codec_switch_starts_av1_with_its_sequence_header_and_h264_again() {
        const SEQUENCE_HEADER: u8 = 1;
        const TEMPORAL_DELIMITER: u8 = 2;
        let _hardware = hardware();
        let mut video = guest_video(Backend::Hardware);
        assert_eq!(
            video.codecs() & VideoCodec::Av1.bit() != 0,
            DirectEncoder::codecs().contains(&Codec::Av1),
            "AV1 offered exactly where the adapter's AV1 session opens"
        );
        if video.codecs() & VideoCodec::Av1.bit() == 0 {
            eprintln!(
                "skipped: the primary adapter has no hardware AV1 encoder transform that opens \
                 a session, so this computer offers guests no AV1"
            );
            return;
        }
        let mut source = page(1280, 720, Pattern::Text);
        capture(&video, &source);
        video.latch().expect("latched");
        encoded(&mut video, (1280, 720), VideoCodec::H264, true);

        let switched = encoded(&mut video, (1280, 720), VideoCodec::Av1, false);
        assert!(switched.key, "a new codec starts with a key frame");
        let types = obu_types(&switched.annex_b).expect("sized OBUs");
        assert_eq!(types.first(), Some(&SEQUENCE_HEADER), "{types:?}");
        assert!(!types.contains(&TEMPORAL_DELIMITER), "{types:?}");
        assert!(rdx_win_desktop::obu::is_key(&switched.annex_b));
        source.draw(Pattern::Typing(1)).expect("drawn");
        capture(&video, &source);
        video.latch().expect("latched");
        let delta = encoded(&mut video, (1280, 720), VideoCodec::Av1, false);
        assert!(!delta.key);
        obu_types(&delta.annex_b).expect("sized OBUs");
        assert!(!rdx_win_desktop::obu::is_key(&delta.annex_b));

        let back = encoded(&mut video, (1280, 720), VideoCodec::H264, false);
        assert!(back.key, "back to H.264 with a key frame");
        assert_h264_key_frame(&back.annex_b);
    }

    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn a_codec_switch_starts_hevc_with_its_parameter_sets_and_h264_again() {
        let _hardware = hardware();
        let mut video = guest_video(Backend::Hardware);
        assert_eq!(
            video.codecs() & VideoCodec::Hevc.bit() != 0,
            DirectEncoder::codecs().contains(&Codec::Hevc),
            "HEVC offered exactly where the adapter's HEVC session opens"
        );
        if video.codecs() & VideoCodec::Hevc.bit() == 0 {
            eprintln!(
                "skipped: the primary adapter has no hardware HEVC encoder transform that opens \
                 a session, so this computer offers guests H.264 alone"
            );
            return;
        }
        let mut source = page(1280, 720, Pattern::Text);
        capture(&video, &source);
        video.latch().expect("latched");
        encoded(&mut video, (1280, 720), VideoCodec::H264, true);

        let switched = encoded(&mut video, (1280, 720), VideoCodec::Hevc, false);
        assert!(switched.key, "a new codec starts with a key frame");
        let types = hevc_nal_types(&switched.annex_b);
        let irap = types
            .iter()
            .position(|kind| (16..=21).contains(kind))
            .expect("an IRAP picture");
        assert!(
            HEVC_PARAMETER_SETS
                .iter()
                .all(|set| types[..irap].contains(set)),
            "VPS, SPS and PPS before the IRAP picture: {types:?}"
        );
        source.draw(Pattern::Typing(1)).expect("drawn");
        capture(&video, &source);
        video.latch().expect("latched");
        let delta = encoded(&mut video, (1280, 720), VideoCodec::Hevc, false);
        assert!(!delta.key);
        assert!(!hevc_nal_types(&delta.annex_b)
            .iter()
            .any(|kind| (16..=21).contains(kind) || HEVC_PARAMETER_SETS.contains(kind)));

        let back = encoded(&mut video, (1280, 720), VideoCodec::H264, false);
        assert!(back.key, "back to H.264 with a key frame");
        assert_h264_key_frame(&back.annex_b);
        let mut decoder = Decoder::new().expect("the H.264 decoder");
        assert_eq!(decoder.decode(&back.annex_b, 0).expect("decodes").frames, 1);
    }

    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn one_encoder_stall_recovers_with_a_key_frame_and_another_fails_the_source() {
        let _hardware = hardware();
        let mut video = guest_video(Backend::Hardware);
        let mut source = page(640, 384, Pattern::Text);
        capture(&video, &source);
        video.latch().expect("latched");
        encoded(&mut video, (640, 384), VideoCodec::H264, true);
        video.handle().encoder().expect("not let go").inject_stall();
        source.draw(Pattern::Typing(1)).expect("drawn");
        capture(&video, &source);
        video.latch().expect("latched");
        let started = Instant::now();
        let recovered = encoded(&mut video, (640, 384), VideoCodec::H264, false);
        assert!(recovered.key, "recovery starts a new decode chain");
        let mut decoder = Decoder::new().expect("H.264 decoder");
        assert_eq!(
            decoder
                .decode(&recovered.annex_b, 0)
                .expect("key decodes")
                .frames,
            1
        );
        assert!(started.elapsed() < MOST_WAIT, "recovery stays bounded");
        assert_eq!(
            video.handle().encoder().expect("not let go").stats().stalls,
            1
        );
        video.handle().encoder().expect("not let go").inject_stall();
        source.draw(Pattern::Typing(2)).expect("drawn");
        capture(&video, &source);
        video.latch().expect("latched");
        assert_eq!(
            encode(&mut video, (640, 384), VideoCodec::H264, false),
            Err(VideoFault::Failed)
        );
    }

    /// The screen lets go of a guest's video as an owner's session takes it: the encoder is taken
    /// out, the source fails without starting it again, and closing it stops its thread and
    /// closes its transform session, leaving none open, before the owner's session opens one.
    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn a_released_video_fails_and_its_encoder_closes_leaving_no_session_open() {
        let _hardware = hardware();
        let mut video = guest_video(Backend::Hardware);
        let source = page(640, 384, Pattern::Text);
        capture(&video, &source);
        video.latch().expect("latched");
        encoded(&mut video, (640, 384), VideoCodec::H264, true);
        let encoder = video.handle().release().expect("the encoder");
        assert!(video.handle().release().is_none(), "let go of once");
        assert_eq!(video.latch(), Err(VideoFault::Failed));
        assert_eq!(
            encode(&mut video, (640, 384), VideoCodec::H264, true),
            Err(VideoFault::Failed)
        );
        assert!(!encoder.is_running(), "no session opened again");
        assert_eq!(encoder.stats().sessions, 1);
        assert_eq!(close(encoder, soon()), Ended::Closed);
    }

    /// An owner's admission that lets go of the video while the desktop thread waits for a frame
    /// ends that wait at once: it does not wait out the stalled frame's watchdog (500 ms) or the
    /// encode's own wait.
    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn a_release_ends_a_waiting_encode_at_once() {
        let _hardware = hardware();
        let mut video = guest_video(Backend::Hardware);
        let mut source = page(640, 384, Pattern::Text);
        capture(&video, &source);
        video.latch().expect("latched");
        encoded(&mut video, (640, 384), VideoCodec::H264, true);
        video.handle().encoder().expect("not let go").inject_stall();
        source.draw(Pattern::Typing(1)).expect("drawn");
        capture(&video, &source);
        video.latch().expect("latched");
        let handle = video.handle();
        let releasing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            handle.release()
        });
        let started = Instant::now();
        assert_eq!(
            encode(&mut video, (640, 384), VideoCodec::H264, false),
            Err(VideoFault::Failed)
        );
        let waited = started.elapsed();
        let encoder = releasing.join().expect("released").expect("the encoder");
        assert!(
            waited < Duration::from_millis(300),
            "the encode waited {waited:?} after a release 50 ms in"
        );
        assert_ne!(close(encoder, soon()), Ended::StillHeld);
    }

    /// A capture attached again after a spell of JPEG feeds the encoder the screen anew; until it
    /// has, the texture the encoder kept from the spell of video before is not latched.
    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn after_the_capture_is_attached_again_only_a_texture_it_fed_since_is_latched() {
        let _hardware = hardware();
        let mut video = guest_video(Backend::Hardware);
        let mut source = page(640, 384, Pattern::Text);
        capture(&video, &source);
        assert_eq!(video.latch(), Ok(latched(640, 384, true)));
        let count = video.handle().encoder().expect("not let go").submitted();
        video.attached(count);
        assert_eq!(video.latch(), Ok(None), "the old texture is not the screen");
        source.draw(Pattern::Typing(1)).expect("drawn");
        capture(&video, &source);
        assert_eq!(video.latch(), Ok(latched(640, 384, true)));
    }

    /// Where the adapter has no hardware encoder, Microsoft's software H.264 transform codes the
    /// guest's video: it offers H.264 alone.
    #[test]
    #[ignore = "needs the video processor of the primary adapter in the interactive desktop session (session 1)"]
    fn the_software_encoder_offers_h264_alone_and_starts_with_a_key_frame() {
        let _hardware = hardware();
        let mut video = guest_video(Backend::Software);
        assert_eq!(video.codecs(), VideoCodec::H264.bit());
        let source = page(1280, 720, Pattern::Text);
        capture(&video, &source);
        video.latch().expect("latched");
        let first = encoded(&mut video, (640, 360), VideoCodec::H264, true);
        assert!(first.key);
        assert_h264_key_frame(&first.annex_b);
        let mut decoder = Decoder::new().expect("the H.264 decoder");
        let decoded = decoder.decode(&first.annex_b, 0).expect("decodes");
        assert_eq!((decoded.width, decoded.height), (640, 360));
    }

    /// A session's rate reaches the encoder within its bounds, and `expected_fps` is capped by
    /// display `sampling_fps`, `MAX_EXPECTED_FPS` (60), and the software backend ceiling (30) so
    /// `Preset::Native` (`max_fps = 0` -> 240 fps) never forces NVENC into P1 + 4x CBR starvation.
    #[test]
    fn a_rate_is_held_within_what_the_encoder_takes() {
        let rate = |bits_per_second, frames_per_second| VideoRate {
            bits_per_second,
            frames_per_second,
            max_qp: MAX_QP,
        };
        let cases = [
            // (bitrate, requested_fps, sampling_fps, backend) -> expected (bitrate, expected_fps)
            ((0, 0, 60, Backend::Hardware), (100_000, 1)),
            (
                (u32::MAX, u32::MAX, 60, Backend::Hardware),
                (200_000_000, 60),
            ),
            ((8_000_000, 240, 60, Backend::Hardware), (8_000_000, 60)),
            ((8_000_000, 240, 144, Backend::Hardware), (8_000_000, 60)),
            ((8_000_000, 240, 0, Backend::Hardware), (8_000_000, 60)),
            ((6_000_000, 60, 30, Backend::Hardware), (6_000_000, 30)),
            ((6_000_000, 30, 60, Backend::Hardware), (6_000_000, 30)),
            ((6_000_000, 60, 60, Backend::Software), (6_000_000, 30)),
        ];
        for ((bps, fps, sampling, backend), expected) in cases {
            assert_eq!(
                encoder_rate(rate(bps, fps), sampling, backend),
                expected,
                "bps={bps} fps={fps} sampling={sampling} backend={backend:?}"
            );
        }
    }

    #[test]
    #[ignore = "hardware throughput probe; run in the interactive desktop with --nocapture"]
    fn hardware_guest_video_resolution_and_rate_probe() {
        let _hardware = hardware();
        println!(
            "encoder_vendor={:04x} pattern=prepared-static-text",
            DirectEncoder::hardware_vendor()
        );
        println!("codec,width,height,requested_fps,encoded,dropped,elapsed_seconds,fps,encode_p50_us,encode_p95_us");
        for (width, height) in [(2560_u16, 1440_u16), (3840, 2160)] {
            for codec in [VideoCodec::H264, VideoCodec::Hevc] {
                for fps in [60_u32, 120, 240] {
                    let mut video = guest_video(Backend::Hardware);
                    if video.codecs() & codec.bit() == 0 {
                        println!("unavailable={codec:?}");
                        break;
                    }
                    let source = page(width.into(), height.into(), Pattern::Text);
                    video.set_rate(
                        VideoRate {
                            bits_per_second: 40_000_000,
                            frames_per_second: fps,
                            max_qp: 44,
                        },
                        fps,
                    );
                    capture(&video, &source);
                    video.latch().expect("latched");
                    let first = encoded(&mut video, (width, height), codec, true);
                    if codec == VideoCodec::H264 {
                        let mut decoder = Decoder::new().expect("H.264 decoder");
                        let decoded = decoder.decode(&first.annex_b, 0).expect("key decodes");
                        assert_eq!(
                            (decoded.width, decoded.height),
                            (width.into(), height.into())
                        );
                    } else {
                        let types = hevc_nal_types(&first.annex_b);
                        assert!(HEVC_PARAMETER_SETS.iter().all(|kind| types.contains(kind)));
                    }
                    let start = Instant::now();
                    let interval = Duration::from_secs_f64(1.0 / f64::from(fps));
                    let mut times = Vec::new();
                    let mut frames = 0_u32;
                    let mut dropped = 0_u32;
                    for index in 0..fps * 2 {
                        if start.elapsed() >= Duration::from_secs(2) {
                            break;
                        }
                        capture(&video, &source);
                        video.latch().expect("latched");
                        let encode_start = Instant::now();
                        match encode(&mut video, (width, height), codec, false).expect("encodes") {
                            Some(_) => frames += 1,
                            None => dropped += 1,
                        }
                        times.push(encode_start.elapsed().as_micros());
                        let due = start + interval * (index + 1);
                        std::thread::sleep(due.saturating_duration_since(Instant::now()));
                    }
                    let elapsed = start.elapsed().as_secs_f64();
                    times.sort_unstable();
                    println!("{codec:?},{width},{height},{fps},{frames},{dropped},{elapsed:.3},{:.1},{},{}",
                        f64::from(frames) / elapsed, times[(times.len() - 1) / 2], times[(times.len() - 1) * 95 / 100]);
                    assert!(frames > 0, "prepared frames were encoded");
                }
            }
        }
    }

    /// Non-mid-stream MFT bitrate reopens require at least a 25% drift from the open session's
    /// bitrate and at least `RATE_REOPEN_COOLDOWN` between reopens so low-bandwidth `pace.rs`
    /// adjustments cannot trigger forced-IDR / reopen flicker storms.
    #[test]
    fn bitrate_reopen_throttles_small_and_frequent_changes() {
        let t0 = Instant::now();
        // Initial 25% drop (no prior reopen) fires immediately.
        assert!(bitrate_reopen_due(6_000_000, 4_500_000, None, t0));
        // Smaller than 25% change never reopens.
        assert!(!bitrate_reopen_due(6_000_000, 4_600_000, None, t0));
        assert!(!bitrate_reopen_due(6_000_000, 7_400_000, None, t0));
        // Inside cooldown window, even a 50% cut waits until RATE_REOPEN_COOLDOWN elapses.
        assert!(!bitrate_reopen_due(
            4_500_000,
            2_000_000,
            Some(t0),
            t0 + Duration::from_millis(500)
        ));
        assert!(!bitrate_reopen_due(
            4_500_000,
            2_000_000,
            Some(t0),
            t0 + Duration::from_millis(2_499)
        ));
        // Once cooldown elapses, cumulative >=25% drift reopens cleanly.
        assert!(bitrate_reopen_due(
            4_500_000,
            2_000_000,
            Some(t0),
            t0 + RATE_REOPEN_COOLDOWN
        ));
    }
}
