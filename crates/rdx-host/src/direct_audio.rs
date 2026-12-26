//! A host's sound lane in a session without a WebRTC peer (the Direct audio design, §5): the
//! system's sound as capture publishes it (ScreenCaptureKit's system audio on macOS), encoded
//! with Opus on a thread of its own and sent as Direct `AUDIO` packets through the session's
//! [`AudioSink`].
//!
//! One lane runs for the whole of a session that settled `audio`, from before its first
//! attempt validates to the step that stops its controller. It sleeps until capture
//! publishes a block, and for each block:
//!
//! - Nothing is encoded while no attempt takes sound ([`AudioSink::attempt`] is None: before
//!   validation, while consent-paused, between attempts and once the controller stopped).
//! - Each attempt gets a fresh encoder, its seq starts at 0 and its first packet says RESET
//!   (§5.2). The encoder is made anew, and the packet says RESET, whenever the stream was
//!   broken without a new attempt too: after a pause, after blocks that went unencoded while
//!   no attempt took sound (a consent pause), and after a send the attempt could not take at
//!   all (stale, paused, no attempt).
//! - Silence and the policy's paused point pause the stream alike (§5.3, §5.5): the first
//!   three paused blocks are encoded and sent with PAUSE, the ones after are neither encoded
//!   nor sent, and the first block sent after a pause, also during those three, starts a new
//!   stream with RESET.
//! - seq counts the frames encoded for the attempt, whether the sink took them or not: a
//!   frame the sink refused once it was encoded (would block, send failed, over budget, or an
//!   attempt that could not take it) is a loss the viewer tells by sequence, and the next
//!   packet carries it as its redundant frame. seq does not move while paused.
//! - The full point carries the previous frame of the same stream when it was captured
//!   10 000 µs earlier, within the microsecond capture itself allows between two blocks it
//!   calls continuous; the reduced point carries none (§4.4, §5.5). A switch between the two
//!   changes the encoder's bitrate before the next block and never resets it.
//! - An encoder error drops the block; three in a row end the lane, and the session goes on
//!   without sound (§5.4). A controller that takes no sound at all ends it too.
//!
//! The lane's numbers reach the host's latency line as `dm_audio_*` scalars; nothing of the
//! sound is logged or kept.

use crate::audio_feed::AudioFeed;
use crate::direct_media::{prefer_interactive_scheduling, AudioReport, SoundLane};
use rdx_direct_audio::{
    body::{BODY_MAX_LEN, PRIMARY_MAX_LEN},
    encode_body_with_codec, should_send_redundant, AudioBody, AudioCodec, BodyPoint, Encoder,
    Flags, Silence, AUDIO_BITRATE_BPS, AUDIO_FRAME_MS, AUDIO_LOW_DATA_FRAME_MS,
    AUDIO_REDUCED_BITRATE_BPS, FRAME_SAMPLES, LOW_DATA_FRAME_SAMPLES,
};
use rdx_direct_media::host::{AudioSendError, AudioSink};
use rdx_host::media_primitives::stage_latency::{
    LatencyHistogram, FINE_BUCKETS_US, MILLISECOND_BUCKETS_US,
};
use rdx_input::quality::SoundPoint;
use std::{
    io,
    sync::{
        atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicU8, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::Instant,
};

/// Paused blocks that are still sent, with PAUSE (§5.3).
const PAUSE_PACKETS: u8 = 3;
/// Encoder errors in a row that end the lane (§5.4).
const ENCODER_ERRORS_TO_STOP: u8 = 3;
/// One 10 ms frame's length on the capture clock.
const FRAME_US: i64 = AUDIO_FRAME_MS as i64 * 1_000;
/// One negotiated 20 ms low-data frame's length on the capture clock.
const LOW_DATA_FRAME_US: i64 = AUDIO_LOW_DATA_FRAME_MS as i64 * 1_000;
/// How far two blocks capture calls continuous may be from one frame apart: capture starts
/// a block over when its input is more than this off the time it expects.
const CONTINUOUS_SLACK_US: i64 = 1;
/// Narrow-link mono + DTX Opus bitrate bounds (guest links `< 1 Mbit/s`).
const MIN_NARROW_BITRATE_BPS: u32 = 16_000;
const MAX_NARROW_BITRATE_BPS: u32 = AUDIO_REDUCED_BITRATE_BPS;
/// Peak sample threshold (~-60 dBFS, above `Silence`'s 16 floor) and hangover (50 ms) for
/// narrow-link DTX quiet-frame suppression.
const NARROW_DTX_PEAK: u16 = 32;
const NARROW_DTX_HOLD_BLOCKS: u32 = 5;

/// Why a lane ended before its session stopped it.
pub(crate) const ENDED_BY_ENCODER: &str = "encoder_errors";
pub(crate) const ENDED_BY_UNSUPPORTED: &str = "unsupported";
pub(crate) const ENDED_BY_PANIC: &str = "panicked";
/// Capture failed and gave the lane nothing more (a Windows host, §4.10 "Faults").
pub(crate) const ENDED_BY_CAPTURE: &str = "capture_failed";

/// The sink's send: an attempt and one AUDIO body.
type SendBody<'a> = dyn FnMut(u64, &[u8]) -> Result<(), AudioSendError> + 'a;

/// Whether the lane goes on after a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flow {
    Go,
    Stop(&'static str),
}

/// One frame of the running stream, kept to be carried as the next packet's redundant one.
struct Frame {
    capture_us: i64,
    codec: AudioCodec,
    len: usize,
    bytes: [u8; PRIMARY_MAX_LEN],
}

impl Frame {
    fn bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// Maps observed link loss ratio `[0.0, 1.0]` to Opus in-band LBRR expected packet loss %.
fn expected_loss_perc(p_level: f64) -> i32 {
    ((p_level * 100.0).ceil() as i32).clamp(5, 30)
}

/// The encoder of the running stream, its operating point, and its negotiated codec cadence.
struct Coder {
    encoder: Encoder,
    point: BodyPoint,
    codec: AudioCodec,
    bitrate_bps: u32,
    loss_perc: i32,
}

impl Coder {
    /// A fresh encoder at `point`, `codec`, and `bitrate_bps`; None on an encoder error.
    fn new(point: BodyPoint, codec: AudioCodec, bitrate_bps: u32, p_level: f64) -> Option<Self> {
        let (encoder, loss_perc) = match codec {
            AudioCodec::Opus10ms => {
                let mut encoder = Encoder::new().ok()?;
                if bitrate_bps != AUDIO_BITRATE_BPS {
                    encoder.set_bitrate(bitrate_bps).ok()?;
                }
                (encoder, 0)
            }
            AudioCodec::Opus20ms => {
                let mut encoder = Encoder::new_low_data().ok()?;
                let loss_perc = expected_loss_perc(p_level);
                encoder.set_packet_loss_perc(loss_perc).ok()?;
                (encoder, loss_perc)
            }
        };
        Some(Self {
            encoder,
            point,
            codec,
            bitrate_bps,
            loss_perc,
        })
    }
}

fn is_dtx_quiet(block: &[i16; FRAME_SAMPLES]) -> bool {
    block
        .iter()
        .all(|&sample| sample.unsigned_abs() <= NARROW_DTX_PEAK)
}

fn downmix_mono(block: &[i16; FRAME_SAMPLES]) -> [i16; FRAME_SAMPLES] {
    let mut out = [0i16; FRAME_SAMPLES];
    for (src, dst) in block
        .as_chunks::<2>()
        .0
        .iter()
        .zip(out.as_chunks_mut::<2>().0.iter_mut())
    {
        let mid = ((i32::from(src[0]) + i32::from(src[1])) / 2) as i16;
        dst[0] = mid;
        dst[1] = mid;
    }
    out
}

/// The encoder's bitrate at a point (§5.5).
fn bitrate(point: BodyPoint) -> u32 {
    match point {
        BodyPoint::Full => AUDIO_BITRATE_BPS,
        BodyPoint::Reduced => AUDIO_REDUCED_BITRATE_BPS,
    }
}

/// When one block was captured (its first sample), published by capture's callback and
/// taken by the lane, on the capture clock.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Times {
    pub(crate) capture_us: i64,
    pub(crate) published_us: i64,
    pub(crate) taken_us: i64,
}

/// What the lane does with each block, apart from its thread and its sink.
pub(crate) struct Stream {
    /// The attempt whose seq runs, and the next seq of it.
    attempt: Option<u64>,
    seq: u32,
    /// None when the next frame starts a new stream, with RESET.
    coder: Option<Coder>,
    /// The last frame `coder` encoded.
    previous: Option<Frame>,
    /// True when the immediately preceding encoded frame failed to send (`WouldBlock`,
    /// `OverBudget`, `SendFailed`), so the next packet carries it redundantly even at 0% loss.
    previous_send_failed: bool,
    /// First 10 ms half buffered while assembling a negotiated 20 ms low-data frame.
    pending_20ms: Option<(i64, [i16; FRAME_SAMPLES])>,
    /// Observed link loss level `[0.0, 1.0]` from the transport controller.
    p_level: f64,
    /// Whether the session negotiated 20 ms low-data Opus mode (`CODEC_OPUS_20MS`) for `Reduced`.
    allow_low_data: bool,
    /// Optional narrow-link mono + DTX target bitrate (guest links `< 1 Mbit/s`).
    narrow_bitrate_bps: Option<u32>,
    /// Consecutive quiet 10 ms blocks observed while `narrow_bitrate_bps` is active.
    dtx_quiet_blocks: u32,
    silence: Silence,
    /// PAUSE packets sent in the running pause; None while not paused.
    paused: Option<u8>,
    /// The point the stream was last encoded at, kept through a pause.
    point: BodyPoint,
    errors_in_row: u8,
    encode_us: LatencyHistogram,
    capture_age_us: LatencyHistogram,
    callback_age_us: LatencyHistogram,
    mailbox_us: LatencyHistogram,
    report: AudioReport,
}

impl Stream {
    pub(crate) fn new() -> Self {
        Self {
            attempt: None,
            seq: 0,
            coder: None,
            previous: None,
            previous_send_failed: false,
            pending_20ms: None,
            p_level: 0.0,
            allow_low_data: false,
            narrow_bitrate_bps: None,
            dtx_quiet_blocks: 0,
            silence: Silence::new(),
            paused: None,
            point: BodyPoint::Full,
            errors_in_row: 0,
            encode_us: LatencyHistogram::new(FINE_BUCKETS_US),
            capture_age_us: LatencyHistogram::new(MILLISECOND_BUCKETS_US),
            callback_age_us: LatencyHistogram::new(MILLISECOND_BUCKETS_US),
            mailbox_us: LatencyHistogram::new(FINE_BUCKETS_US),
            report: AudioReport::default(),
        }
    }

    /// One capture block at its `times`, with the attempt the sink would take it for and the
    /// policy's newest point. `send` is the sink's.
    pub(crate) fn take(
        &mut self,
        block: &[i16; FRAME_SAMPLES],
        times: Times,
        attempt: Option<u64>,
        point: SoundPoint,
        send: &mut SendBody<'_>,
    ) -> Flow {
        let capture_us = times.capture_us;
        self.capture_age_us
            .record(times.taken_us.saturating_sub(capture_us));
        self.callback_age_us
            .record(times.published_us.saturating_sub(capture_us));
        self.mailbox_us
            .record(times.taken_us.saturating_sub(times.published_us));
        let is_silent = self.silence.is_paused_after(block);
        let is_dtx_paused = if self.narrow_bitrate_bps.is_some() && is_dtx_quiet(block) {
            self.dtx_quiet_blocks = self.dtx_quiet_blocks.saturating_add(1);
            self.dtx_quiet_blocks > NARROW_DTX_HOLD_BLOCKS
        } else {
            self.dtx_quiet_blocks = 0;
            false
        };
        let Some(attempt) = attempt else {
            self.dtx_quiet_blocks = 0;
            self.break_stream();
            return Flow::Go;
        };
        self.follow_attempt(attempt);
        if !self.is_sent_in_pause(is_silent || is_dtx_paused || point == SoundPoint::Paused) {
            return Flow::Go;
        }
        self.follow_point(point);
        self.encode_and_send(attempt, block, capture_us, send)
    }

    /// Configures narrow-link mono downmix + DTX (`Some(bitrate_bps)`) or standard stereo (`None`).
    pub(crate) fn set_narrow_mono_dtx(&mut self, bitrate_bps: Option<u32>) {
        self.narrow_bitrate_bps =
            bitrate_bps.map(|bps| bps.clamp(MIN_NARROW_BITRATE_BPS, MAX_NARROW_BITRATE_BPS));
        if self.narrow_bitrate_bps.is_none() {
            self.dtx_quiet_blocks = 0;
        }
    }

    fn target_bitrate_bps(&self) -> u32 {
        self.narrow_bitrate_bps
            .unwrap_or_else(|| bitrate(self.point))
    }

    /// Updates live link loss ratio and negotiated 20 ms low-data eligibility for the next frame.
    pub(crate) fn set_link(&mut self, p_level: f64, allow_low_data: bool) {
        self.p_level = if p_level.is_finite() {
            p_level.max(0.0)
        } else {
            0.0
        };
        self.allow_low_data = allow_low_data;
    }

    fn target_codec(&self) -> AudioCodec {
        if self.allow_low_data && self.point == BodyPoint::Reduced {
            AudioCodec::Opus20ms
        } else {
            AudioCodec::Opus10ms
        }
    }

    /// The next frame starts a new stream, from a fresh encoder and with RESET.
    pub(crate) fn break_stream(&mut self) {
        self.coder = None;
        self.previous = None;
        self.pending_20ms = None;
        self.previous_send_failed = false;
    }

    /// A new attempt starts its own stream at seq 0; the same one goes on with its seq.
    fn follow_attempt(&mut self, attempt: u64) {
        if self.attempt != Some(attempt) {
            self.attempt = Some(attempt);
            self.seq = 0;
            self.dtx_quiet_blocks = 0;
            self.break_stream();
        }
    }

    /// Whether a block is encoded and sent, by the pause rule: the first three paused ones
    /// are, the ones after are not, and the first after a pause starts a new stream.
    fn is_sent_in_pause(&mut self, is_paused: bool) -> bool {
        let limit = if self.target_codec() == AudioCodec::Opus20ms {
            PAUSE_PACKETS * 2
        } else {
            PAUSE_PACKETS
        };
        match (is_paused, self.paused) {
            (false, None) => true,
            (false, Some(_)) => {
                self.paused = None;
                self.break_stream();
                true
            }
            (true, None) => {
                self.report.pauses += 1;
                self.paused = Some(1);
                true
            }
            (true, Some(sent)) if sent < limit => {
                self.paused = Some(sent + 1);
                true
            }
            (true, Some(_)) => {
                self.pending_20ms = None;
                false
            }
        }
    }

    /// The point the next frame is encoded at: the policy's, or the stream's own while the
    /// policy pauses it. A switch within 10 ms changes the running encoder's bitrate; a switch
    /// between 10 ms and negotiated 20 ms low-data mode resets the stream cleanly (`FLAG_RESET`).
    fn follow_point(&mut self, point: SoundPoint) {
        self.point = match point {
            SoundPoint::Full => BodyPoint::Full,
            SoundPoint::Reduced => BodyPoint::Reduced,
            SoundPoint::Paused => return,
        };
        let want_codec = self.target_codec();
        if want_codec == AudioCodec::Opus10ms {
            self.pending_20ms = None;
        }
        let target_bps = self.target_bitrate_bps();
        let Some(coder) = &mut self.coder else {
            return;
        };
        if coder.codec != want_codec {
            self.break_stream();
            return;
        }
        match want_codec {
            AudioCodec::Opus10ms => {
                coder.point = self.point;
                if coder.bitrate_bps != target_bps {
                    if coder.encoder.set_bitrate(target_bps).is_ok() {
                        coder.bitrate_bps = target_bps;
                    } else {
                        self.break_stream();
                    }
                }
            }
            AudioCodec::Opus20ms => {
                coder.point = self.point;
                let loss_perc = expected_loss_perc(self.p_level);
                if coder.loss_perc != loss_perc
                    && coder.encoder.set_packet_loss_perc(loss_perc).is_ok()
                {
                    coder.loss_perc = loss_perc;
                }
            }
        }
    }

    /// Encodes the block (or pairs two continuous 10 ms blocks in 20 ms low-data mode), seals
    /// its body, advances seq and hands it to the sink.
    fn encode_and_send(
        &mut self,
        attempt: u64,
        block: &[i16; FRAME_SAMPLES],
        capture_us: i64,
        send: &mut SendBody<'_>,
    ) -> Flow {
        let want_codec = self.target_codec();
        let is_reset = self.coder.is_none();
        let frame = match want_codec {
            AudioCodec::Opus10ms => {
                let mono;
                let samples = if self.narrow_bitrate_bps.is_some() {
                    mono = downmix_mono(block);
                    &mono
                } else {
                    block
                };
                self.encode_frame(AudioCodec::Opus10ms, capture_us, |enc, out| {
                    enc.encode(samples, out).ok()
                })
            }
            AudioCodec::Opus20ms => {
                let Some((first_capture_us, first_block)) = self.pending_20ms.take() else {
                    self.pending_20ms = Some((capture_us, *block));
                    return Flow::Go;
                };
                if (capture_us - first_capture_us - FRAME_US).abs() > CONTINUOUS_SLACK_US {
                    // Non-continuous capture gap between halves: discard stale first half and
                    // start a fresh 20 ms frame from this block.
                    self.break_stream();
                    self.pending_20ms = Some((capture_us, *block));
                    return Flow::Go;
                }
                let mut combined = [0i16; LOW_DATA_FRAME_SAMPLES];
                combined[..FRAME_SAMPLES].copy_from_slice(&first_block);
                combined[FRAME_SAMPLES..].copy_from_slice(block);
                self.encode_frame(AudioCodec::Opus20ms, first_capture_us, |enc, out| {
                    enc.encode_20ms(&combined, out).ok()
                })
            }
        };
        let Some(frame) = frame else {
            return self.encoder_failed();
        };
        self.errors_in_row = 0;
        let mut body = [0u8; BODY_MAX_LEN];
        let sealed = self.body(&frame, is_reset, &mut body);
        self.seq = self.seq.wrapping_add(1);
        self.previous = Some(frame);
        let sent = match sealed {
            Some(len) => send(attempt, &body[..len]),
            None => Err(AudioSendError::Malformed),
        };
        self.follow_send(sent)
    }

    /// Encodes one frame from the stream's encoder (creating a fresh one at `self.point` if
    /// needed) and records encode latency.
    fn encode_frame(
        &mut self,
        codec: AudioCodec,
        capture_us: i64,
        encode: impl FnOnce(&mut Encoder, &mut [u8; PRIMARY_MAX_LEN]) -> Option<usize>,
    ) -> Option<Frame> {
        let (point, target_bps, p_level) = (self.point, self.target_bitrate_bps(), self.p_level);
        let coder = match &mut self.coder {
            Some(coder) => coder,
            None => self
                .coder
                .insert(Coder::new(point, codec, target_bps, p_level)?),
        };
        let mut frame = Frame {
            capture_us,
            codec,
            len: 0,
            bytes: [0; PRIMARY_MAX_LEN],
        };
        let started = Instant::now();
        frame.len = encode(&mut coder.encoder, &mut frame.bytes)?;
        let elapsed = i64::try_from(started.elapsed().as_micros()).unwrap_or(i64::MAX);
        self.encode_us.record(elapsed);
        Some(frame)
    }

    /// An encoder error drops the block and starts the stream over; three in a row end
    /// the lane.
    fn encoder_failed(&mut self) -> Flow {
        self.report.encoder_errors += 1;
        self.report.dropped += 1;
        self.errors_in_row += 1;
        self.break_stream();
        if self.errors_in_row >= ENCODER_ERRORS_TO_STOP {
            return Flow::Stop(ENDED_BY_ENCODER);
        }
        Flow::Go
    }

    /// The body of `frame` at the current seq into `out`, gating `seq - 1` redundancy on
    /// [`should_send_redundant`] (lossless LAN saves 50% audio bandwidth while lossy `Full` and
    /// `Reduced` links keep loss protection, and a refused send always repairs on the next packet).
    fn body(&self, frame: &Frame, is_reset: bool, out: &mut [u8; BODY_MAX_LEN]) -> Option<usize> {
        let point = self.point;
        let frame_us = match frame.codec {
            AudioCodec::Opus10ms => FRAME_US,
            AudioCodec::Opus20ms => LOW_DATA_FRAME_US,
        };
        let is_low_data = frame.codec == AudioCodec::Opus20ms;
        let follows = |previous: &&Frame| {
            let gap = frame.capture_us - previous.capture_us - frame_us;
            previous.codec == frame.codec && gap.abs() <= CONTINUOUS_SLACK_US
        };
        let want_redundant =
            should_send_redundant(self.p_level, is_low_data) || self.previous_send_failed;
        let previous = self.previous.as_ref().filter(follows);
        let redundant = match previous {
            Some(previous) if want_redundant => previous.bytes(),
            _ => &[],
        };
        let body = AudioBody {
            seq: self.seq,
            capture_us: frame.capture_us,
            flags: Flags {
                reset: is_reset,
                pause: self.paused.is_some(),
                point,
            },
            primary: frame.bytes(),
            redundant,
        };
        encode_body_with_codec(&body, frame.codec, out).ok()
    }

    /// What the sink's answer does to the stream: a frame it refused is a loss the next
    /// packet repairs; one the attempt could not take at all starts the stream over; a
    /// controller that takes no sound ends the lane.
    fn follow_send(&mut self, sent: Result<(), AudioSendError>) -> Flow {
        let refused = match sent {
            Ok(()) => {
                self.previous_send_failed = false;
                self.report.sent += 1;
                return Flow::Go;
            }
            Err(AudioSendError::Unsupported) => return Flow::Stop(ENDED_BY_UNSUPPORTED),
            Err(AudioSendError::Stale | AudioSendError::Paused | AudioSendError::NoAttempt) => {
                self.break_stream();
                &mut self.report.no_attempt
            }
            Err(AudioSendError::WouldBlock) => {
                self.previous_send_failed = true;
                &mut self.report.would_block
            }
            Err(AudioSendError::OverBudget) => {
                self.previous_send_failed = true;
                &mut self.report.over_budget
            }
            Err(AudioSendError::SendFailed) => {
                self.previous_send_failed = true;
                &mut self.report.send_failed
            }
            Err(AudioSendError::Malformed) => {
                self.previous_send_failed = false;
                self.report.dropped += 1;
                return Flow::Go;
            }
        };
        *refused += 1;
        self.report.dropped += 1;
        Flow::Go
    }

    /// The lane's totals so far.
    pub(crate) fn report(&self) -> AudioReport {
        AudioReport {
            encode: self.encode_us.summary(),
            capture_age: self.capture_age_us.summary(),
            callback_age: self.callback_age_us.summary(),
            mailbox: self.mailbox_us.summary(),
            ..self.report
        }
    }
}

/// The policy's point as the lane keeps it: one atomic, newest wins.
fn point_code(point: SoundPoint) -> u8 {
    match point {
        SoundPoint::Full => 0,
        SoundPoint::Reduced => 1,
        SoundPoint::Paused => 2,
    }
}

fn point_of(code: u8) -> SoundPoint {
    match code {
        1 => SoundPoint::Reduced,
        2 => SoundPoint::Paused,
        _ => SoundPoint::Full,
    }
}

/// What the lane's owner and its thread share, each word one atomic.
pub(crate) struct Control {
    point: AtomicU8,
    /// Optional narrow-link mono + DTX target bitrate (`0` = disabled / standard stereo).
    narrow_bitrate_bps: AtomicU32,
    /// Whether sound is shared, by the host's setting, and the turn of that: `turn << 1 |
    /// shared`. The turn rises with every change, so that the thread starts its stream over
    /// at a change it saw no block in.
    gate: AtomicU64,
    /// When sound was last shared again, on the capture clock: a block captured at or before
    /// it was captured while sound was not shared, and is discarded however late the thread
    /// takes it. Stored before the gate that opens, so a thread that reads that gate reads
    /// this too.
    opened_at_us: AtomicI64,
    /// The thread holds a block it took, from before it read the gate until the block was
    /// encoded and sent or discarded.
    is_busy: AtomicBool,
    /// The thread ended by itself: its sound stopped before its session stopped it.
    has_ended: AtomicBool,
}

impl Control {
    pub(crate) fn set_point(&self, point: SoundPoint) {
        self.point.store(point_code(point), Ordering::Release);
    }

    #[cfg(all(
        feature = "guest-links",
        any(
            all(target_os = "macos", feature = "public-session"),
            all(target_os = "windows", feature = "windows-owned-session")
        )
    ))]
    pub(crate) fn set_narrow_mono_dtx(&self, bitrate_bps: Option<u32>) {
        self.narrow_bitrate_bps
            .store(bitrate_bps.unwrap_or(0), Ordering::Release);
    }

    #[cfg(any(
        test,
        all(
            feature = "guest-links",
            any(
                all(target_os = "macos", feature = "public-session"),
                all(target_os = "windows", feature = "windows-owned-session")
            )
        )
    ))]
    pub(crate) fn new() -> Self {
        Self::with_sharing(true)
    }

    pub(crate) fn with_sharing(is_sharing: bool) -> Self {
        Self {
            point: AtomicU8::new(point_code(SoundPoint::Full)),
            narrow_bitrate_bps: AtomicU32::new(0),
            gate: AtomicU64::new(u64::from(is_sharing)),
            opened_at_us: AtomicI64::new(if is_sharing { i64::MIN } else { i64::MAX }),
            is_busy: AtomicBool::new(false),
            has_ended: AtomicBool::new(false),
        }
    }

    pub(crate) fn set_sharing(&self, is_sharing: bool, now_us: i64) {
        let gate = self.gate.load(Ordering::SeqCst);
        if (gate & 1 == 1) != is_sharing {
            if is_sharing {
                self.opened_at_us.store(now_us, Ordering::SeqCst);
            }
            let turn = (gate >> 1) + 1;
            self.gate
                .store((turn << 1) | u64::from(is_sharing), Ordering::SeqCst);
        }
    }

    pub(crate) fn is_quiet(&self) -> bool {
        !self.is_busy.load(Ordering::SeqCst)
    }

    pub(crate) fn has_ended(&self) -> bool {
        self.has_ended.load(Ordering::SeqCst)
    }
}

pub(crate) struct AudioLane {
    control: Arc<Control>,
    feed: Arc<AudioFeed>,
    thread: Option<JoinHandle<AudioReport>>,
}

impl AudioLane {
    pub(crate) fn start(
        sink: AudioSink,
        feed: Arc<AudioFeed>,
        is_sharing: bool,
    ) -> io::Result<Self> {
        let control = Arc::new(Control::with_sharing(is_sharing));
        let thread = {
            let (control, feed) = (Arc::clone(&control), Arc::clone(&feed));
            thread::Builder::new()
                .name("rdx-direct-audio".into())
                .spawn(move || {
                    let mut send = |attempt: u64, body: &[u8]| sink.send(attempt, body);
                    run_with_link(
                        &feed,
                        &control,
                        || sink.attempt(),
                        || (sink.loss_level(), sink.audio_low_data_enabled()),
                        &mut send,
                    )
                })?
        };
        Ok(Self {
            control,
            feed,
            thread: Some(thread),
        })
    }
}

impl SoundLane for AudioLane {
    /// The point the session's quality policy chose: it holds from the next block. Never
    /// blocks.
    fn set_point(&self, point: SoundPoint) {
        self.control.set_point(point);
    }

    #[cfg(any(
        all(target_os = "macos", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session"),
        all(target_os = "linux", feature = "linux-direct-session")
    ))]
    fn set_sharing(&self, is_sharing: bool) {
        self.control
            .set_sharing(is_sharing, rdx_direct_media::now_us());
    }

    #[cfg(any(
        all(target_os = "macos", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session"),
        all(target_os = "linux", feature = "linux-direct-session")
    ))]
    fn is_quiet(&self) -> bool {
        self.control.is_quiet()
    }

    #[cfg(any(
        all(target_os = "macos", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session"),
        all(target_os = "linux", feature = "linux-direct-session")
    ))]
    fn has_ended(&self) -> bool {
        self.control.has_ended()
    }

    /// Closes the feed and waits for the thread, which is at most one block's encode and
    /// send from seeing it, and gives the lane's totals. Nothing is encoded once this
    /// returns. A second call gives empty totals.
    fn stop(&mut self) -> AudioReport {
        self.feed.close();
        let Some(thread) = self.thread.take() else {
            return AudioReport::default();
        };
        thread.join().unwrap_or(AudioReport {
            ended_by: Some(ENDED_BY_PANIC),
            ..AudioReport::default()
        })
    }
}

impl Drop for AudioLane {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The encoder thread: block by block until the feed closes or the stream ends the lane.
/// `attempt` and `send` are the sink's (a guest link's sound has its own, `guest_sound`).
/// A lane that ends by itself says so and closes the feed, so that capture queues nothing more
/// for it. A feed that capture failed ends the lane by itself too: no block will come.
#[cfg(any(
    test,
    all(
        feature = "guest-links",
        any(
            all(target_os = "macos", feature = "public-session"),
            all(target_os = "windows", feature = "windows-owned-session")
        )
    )
))]
pub(crate) fn run(
    feed: &AudioFeed,
    control: &Control,
    attempt: impl Fn() -> Option<u64>,
    send: &mut SendBody<'_>,
) -> AudioReport {
    run_with_link(feed, control, attempt, || (0.0, false), send)
}

fn run_with_link(
    feed: &AudioFeed,
    control: &Control,
    attempt: impl Fn() -> Option<u64>,
    link: impl Fn() -> (f64, bool),
    send: &mut SendBody<'_>,
) -> AudioReport {
    prefer_interactive_scheduling();
    let mut stream = Stream::new();
    let mut gate = control.gate.load(Ordering::SeqCst);
    while let Some((block, published)) = feed.next_for_lane() {
        let taken_us = rdx_direct_media::now_us();
        let waited_us = i64::try_from(published.elapsed().as_micros()).unwrap_or(i64::MAX);
        let times = Times {
            capture_us: block.timestamp_us(),
            published_us: taken_us.saturating_sub(waited_us),
            taken_us,
        };
        let (p_level, allow_low_data) = link();
        stream.set_link(p_level, allow_low_data);
        let flow = step(
            &mut stream,
            control,
            &mut gate,
            (block.samples(), times),
            &attempt,
            send,
        );
        if let Flow::Stop(ended_by) = flow {
            return ended(feed, control, &stream, ended_by);
        }
    }
    if feed.has_failed() {
        return ended(feed, control, &stream, ENDED_BY_CAPTURE);
    }
    stream.report()
}

/// The lane ended by itself, by `ended_by`: it says so, and capture queues nothing more.
fn ended(
    feed: &AudioFeed,
    control: &Control,
    stream: &Stream,
    ended_by: &'static str,
) -> AudioReport {
    control.has_ended.store(true, Ordering::SeqCst);
    feed.close();
    let mut report = stream.report();
    report.ended_by = Some(ended_by);
    report
}

/// One block at its times, under the gate as it is now: `gate` is the gate the last block
/// was taken under.
fn step(
    stream: &mut Stream,
    control: &Control,
    gate: &mut u64,
    (block, times): (&[i16; FRAME_SAMPLES], Times),
    attempt: &impl Fn() -> Option<u64>,
    send: &mut SendBody<'_>,
) -> Flow {
    // Said before the gate is read: see `Control::is_quiet`.
    control.is_busy.store(true, Ordering::SeqCst);
    let now = control.gate.load(Ordering::SeqCst);
    if now != *gate {
        stream.break_stream();
        *gate = now;
    }
    // While sound is not shared no attempt takes it, nor one captured before it was shared
    // again: the block goes no further.
    let is_shared = now & 1 == 1 && times.capture_us > control.opened_at_us.load(Ordering::SeqCst);
    let attempt = if is_shared { attempt() } else { None };
    let narrow_bps = control.narrow_bitrate_bps.load(Ordering::Acquire);
    stream.set_narrow_mono_dtx((narrow_bps != 0).then_some(narrow_bps));
    let flow = stream.take(
        block,
        times,
        attempt,
        point_of(control.point.load(Ordering::Acquire)),
        send,
    );
    control.is_busy.store(false, Ordering::SeqCst);
    flow
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rdx_direct_audio::{decode_body, decode_body_negotiated, Decoder, FRAME_LEN, SAMPLE_RATE};
    use rdx_host::media_primitives::{stage_latency::LatencySummary, StereoPcm10ms};
    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::f64::consts::TAU;

    const SILENT: [i16; FRAME_SAMPLES] = [0; FRAME_SAMPLES];

    /// A block published and taken the moment it was captured.
    fn at(capture_us: i64) -> Times {
        Times {
            capture_us,
            published_us: capture_us,
            taken_us: capture_us,
        }
    }
    /// The silence hold in blocks: 200 ms.
    const HOLD: usize = 20;
    /// The capture time of block 0.
    const START_US: i64 = 5_000_000;

    /// Block `index` of a tone on each channel, continuous from block to block.
    pub(crate) fn tone(index: usize) -> [i16; FRAME_SAMPLES] {
        let mut block = [0i16; FRAME_SAMPLES];
        for (offset, pair) in block.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let at = (index * FRAME_LEN + offset) as f64 / f64::from(SAMPLE_RATE);
            pair[0] = (6000.0 * (TAU * 997.0 * at).sin()).round() as i16;
            pair[1] = (6000.0 * (TAU * 1747.0 * at).sin()).round() as i16;
        }
        block
    }

    /// What a fresh encoder makes of `block` at the full point: a frame that starts a
    /// stream.
    fn fresh_frame(block: &[i16; FRAME_SAMPLES]) -> Vec<u8> {
        let mut encoder = Encoder::new().unwrap();
        let mut out = [0u8; PRIMARY_MAX_LEN];
        let len = encoder.encode(block, &mut out).unwrap();
        out[..len].to_vec()
    }

    /// One AUDIO the lane handed its sink, as the viewer would read it.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Sent {
        attempt: u64,
        seq: u32,
        capture_us: i64,
        codec: AudioCodec,
        reset: bool,
        pause: bool,
        point: BodyPoint,
        primary: Vec<u8>,
        redundant: Vec<u8>,
    }

    /// The lane's stream over a sink that records every send and answers each from
    /// `answers` (Ok once they run out). Blocks are captured 10 ms apart.
    struct Lane {
        stream: Stream,
        sent: Vec<Sent>,
        answers: VecDeque<Result<(), AudioSendError>>,
        next_block: usize,
        allow_20ms: bool,
    }

    impl Lane {
        fn new() -> Self {
            Self {
                stream: Stream::new(),
                sent: Vec::new(),
                answers: VecDeque::new(),
                next_block: 0,
                allow_20ms: false,
            }
        }

        fn set_link(&mut self, p_level: f64, allow_low_data: bool) {
            self.allow_20ms = allow_low_data;
            self.stream.set_link(p_level, allow_low_data);
        }

        fn take(
            &mut self,
            block: &[i16; FRAME_SAMPLES],
            attempt: Option<u64>,
            point: SoundPoint,
        ) -> Flow {
            let capture_us = START_US + self.next_block as i64 * FRAME_US;
            self.next_block += 1;
            let (sent, answers, allow_20ms) = (&mut self.sent, &mut self.answers, self.allow_20ms);
            let mut send = |attempt: u64, body: &[u8]| {
                let (body, codec) =
                    decode_body_negotiated(body, allow_20ms).expect("a body within the table");
                sent.push(Sent {
                    attempt,
                    seq: body.seq,
                    capture_us: body.capture_us,
                    codec,
                    reset: body.flags.reset,
                    pause: body.flags.pause,
                    point: body.flags.point,
                    primary: body.primary.to_vec(),
                    redundant: body.redundant.to_vec(),
                });
                answers.pop_front().unwrap_or(Ok(()))
            };
            self.stream
                .take(block, at(capture_us), attempt, point, &mut send)
        }

        /// `count` blocks of the tone, which goes on from block to block.
        fn tones(&mut self, count: usize, attempt: Option<u64>, point: SoundPoint) {
            for _ in 0..count {
                let block = tone(self.next_block);
                assert_eq!(self.take(&block, attempt, point), Flow::Go);
            }
        }

        fn silent(&mut self, count: usize, attempt: Option<u64>) {
            for _ in 0..count {
                assert_eq!(self.take(&SILENT, attempt, SoundPoint::Full), Flow::Go);
            }
        }
    }

    fn seqs(sent: &[Sent]) -> Vec<u32> {
        sent.iter().map(|sent| sent.seq).collect()
    }

    /// §5.3: 200 ms of silent blocks are sent as they are, then three with PAUSE, then
    /// nothing; seq does not move through the pause, and the first sound starts a new
    /// stream: RESET, a really reset encoder (its frame is a fresh encoder's), and no
    /// redundant frame. The stream then goes on, carrying the previous frame.
    #[test]
    fn silence_sends_three_pause_packets_then_nothing_and_sound_resumes_with_a_reset() {
        let mut lane = Lane::new();
        let attempt = Some(1);
        lane.tones(5, attempt, SoundPoint::Full);
        lane.silent(HOLD + 3 + 40, attempt);
        let paused = &lane.sent;
        assert_eq!(paused.len(), 5 + HOLD + 3, "nothing after the three");
        assert_eq!(seqs(paused), (0..28).collect::<Vec<u32>>());
        assert!(paused[..5 + HOLD].iter().all(|sent| !sent.pause));
        assert!(paused[5 + HOLD..].iter().all(|sent| sent.pause));
        assert_eq!(lane.stream.report().pauses, 1);

        let resumed_at = lane.next_block;
        lane.set_link(0.02, false);
        lane.tones(2, attempt, SoundPoint::Full);
        let resumed = &lane.sent[28..];
        assert_eq!(seqs(resumed), [28, 29], "seq stood still while paused");
        assert!(resumed[0].reset && !resumed[0].pause);
        assert_eq!(
            resumed[0].primary,
            fresh_frame(&tone(resumed_at)),
            "the encoder was reset"
        );
        assert!(resumed[0].redundant.is_empty());
        assert!(!resumed[1].reset);
        assert_eq!(resumed[1].redundant, resumed[0].primary);
        assert_eq!(lane.stream.report().sent, 30);
    }

    /// Sound that returns while the three PAUSE packets go out resumes the same way: the
    /// viewer was told of a pause, so the stream starts over. A second pause is counted.
    #[test]
    fn sound_during_the_three_pause_packets_also_resumes_with_a_reset() {
        let mut lane = Lane::new();
        let attempt = Some(4);
        lane.tones(3, attempt, SoundPoint::Full);
        lane.silent(HOLD + 1, attempt);
        assert!(lane.sent.last().unwrap().pause, "one PAUSE went out");
        let resumed_at = lane.next_block;
        lane.tones(1, attempt, SoundPoint::Full);
        let resumed = lane.sent.last().unwrap();
        assert!(resumed.reset && !resumed.pause);
        assert_eq!(resumed.seq, 3 + HOLD as u32 + 1);
        assert_eq!(resumed.primary, fresh_frame(&tone(resumed_at)));
        assert!(resumed.redundant.is_empty());

        lane.silent(HOLD + 3, attempt);
        assert_eq!(lane.stream.report().pauses, 2);
    }

    /// §5.5 + loss-aware redundancy: full and reduced switch between two blocks with no reset
    /// and no lost frame. On a lossless link (`p_level == 0.0`), both points omit redundant copies
    /// to save bandwidth; on a lossy link (`p_level > 0.0`), BOTH `Full` and `Reduced` keep
    /// `seq - 1` redundancy so `Reduced` does not drop all loss protection.
    #[test]
    fn the_operating_points_switch_within_one_block_and_paused_pauses_like_silence() {
        let mut lane = Lane::new();
        let attempt = Some(2);
        // Lossless LAN: zero redundant overhead at Full, then lossy link keeps redundancy in both
        // Reduced and Full.
        lane.set_link(0.0, false);
        lane.tones(5, attempt, SoundPoint::Full);
        lane.set_link(0.02, false);
        lane.tones(5, attempt, SoundPoint::Full);
        lane.tones(10, attempt, SoundPoint::Reduced);
        lane.tones(10, attempt, SoundPoint::Full);
        let sent = lane.sent.clone();
        assert_eq!(seqs(&sent), (0..30).collect::<Vec<u32>>());
        assert!(sent[0].reset && sent[1..].iter().all(|sent| !sent.reset));
        for (index, packet) in sent.iter().enumerate() {
            let (point, primary) = if (10..20).contains(&index) {
                (BodyPoint::Reduced, 80)
            } else {
                (BodyPoint::Full, 160)
            };
            let redundant = match index {
                0..5 => 0,
                5..=10 => 160,
                11..=20 => 80,
                _ => 160,
            };
            assert_eq!(
                (packet.point, packet.primary.len(), packet.redundant.len()),
                (point, primary, redundant),
                "block {index}"
            );
            if redundant > 0 {
                assert_eq!(packet.redundant, sent[index - 1].primary, "block {index}");
            }
        }
        let mut decoder = Decoder::new().unwrap();
        let mut out = [0f32; FRAME_SAMPLES];
        for packet in &sent {
            decoder.decode(Some(&packet.primary), &mut out).unwrap();
        }

        lane.tones(10, attempt, SoundPoint::Paused);
        let paused = &lane.sent[30..];
        assert_eq!(seqs(paused), [30, 31, 32]);
        assert!(paused.iter().all(|sent| sent.pause));
        lane.tones(1, attempt, SoundPoint::Full);
        let resumed = lane.sent.last().unwrap();
        assert_eq!((resumed.seq, resumed.reset), (33, true));
        assert_eq!(lane.stream.report().pauses, 1);
    }

    /// Negotiated 20 ms low-data mode: when `allow_low_data` is enabled and the quality policy
    /// selects `Reduced`, pairs two continuous 10 ms blocks into a 20 ms `CODEC_OPUS_20MS` LBRR
    /// packet (50 pps) with `FLAG_RESET` on codec switch, omits full-frame duplication below 1%
    /// loss, adds conditional `seq - 1` redundancy at >= 1% loss, and resets cleanly back to 10 ms.
    #[test]
    fn low_data_20ms_mode_encodes_pairs_with_lbrr_and_conditional_redundancy() {
        let mut lane = Lane::new();
        let attempt = Some(9);
        lane.set_link(0.0, true);
        lane.tones(2, attempt, SoundPoint::Full);
        assert_eq!(lane.sent.len(), 2);
        assert!(lane.sent.iter().all(|p| p.codec == AudioCodec::Opus10ms));

        // Switch to Reduced at 0.5% loss: 6 x 10 ms blocks -> 3 x 20 ms LBRR packets, no dup yet.
        lane.set_link(0.005, true);
        lane.tones(6, attempt, SoundPoint::Reduced);
        assert_eq!(lane.sent.len(), 5, "6 blocks pair into 3 20 ms packets");
        let low = &lane.sent[2..5];
        assert!(low[0].reset, "codec switch to 20 ms must emit FLAG_RESET");
        assert!(low.iter().all(|p| p.codec == AudioCodec::Opus20ms));
        assert!(low.iter().all(|p| p.point == BodyPoint::Reduced));
        assert!(
            low.iter().all(|p| p.redundant.is_empty()),
            "below 1% loss, 20 ms LBRR relies on in-band FEC without full-frame dup"
        );
        assert_eq!(low[1].capture_us - low[0].capture_us, LOW_DATA_FRAME_US);

        // Loss rises to 2%: next 20 ms packet carries conditional seq-1 redundancy too.
        lane.set_link(0.02, true);
        lane.tones(2, attempt, SoundPoint::Reduced);
        let lossy = lane.sent.last().unwrap();
        assert_eq!(lossy.codec, AudioCodec::Opus20ms);
        assert!(!lossy.reset);
        assert_eq!(lossy.redundant, lane.sent[4].primary);

        // Verify all 20 ms frames decode cleanly and support in-band LBRR FEC recovery.
        let mut decoder = Decoder::new().unwrap();
        let mut out = [0f32; LOW_DATA_FRAME_SAMPLES];
        for packet in &lane.sent[2..6] {
            decoder
                .decode_20ms(Some(&packet.primary), &mut out)
                .unwrap();
        }
        decoder
            .decode_20ms_fec(&lane.sent[5].primary, &mut out)
            .unwrap();

        // Switching back to Full resets cleanly to 10 ms codec.
        lane.tones(1, attempt, SoundPoint::Full);
        let back = lane.sent.last().unwrap();
        assert_eq!(back.codec, AudioCodec::Opus10ms);
        assert!(
            back.reset,
            "codec switch back to 10 ms must emit FLAG_RESET"
        );
        assert!(back.redundant.is_empty());
    }

    /// §5.2: nothing is encoded or handed to the sink while no attempt takes sound. Each
    /// attempt starts at seq 0 with RESET; the same attempt after a consent pause goes on
    /// with its seq and starts its stream over, since the blocks between were never
    /// encoded.
    #[test]
    fn nothing_goes_without_an_attempt_and_each_attempt_starts_its_own_stream() {
        let mut lane = Lane::new();
        lane.tones(8, None, SoundPoint::Full);
        assert!(lane.sent.is_empty(), "nothing before validation");
        let report = lane.stream.report();
        assert_eq!((report.encode.count, report.dropped), (0, 0));

        lane.tones(3, Some(1), SoundPoint::Full);
        lane.tones(4, None, SoundPoint::Full);
        let resumed_at = lane.next_block;
        lane.tones(2, Some(1), SoundPoint::Full);
        lane.tones(2, Some(2), SoundPoint::Full);
        let sent = &lane.sent;
        let named: Vec<(u64, u32, bool)> = sent
            .iter()
            .map(|sent| (sent.attempt, sent.seq, sent.reset))
            .collect();
        assert_eq!(
            named,
            [
                (1, 0, true),
                (1, 1, false),
                (1, 2, false),
                (1, 3, true),
                (1, 4, false),
                (2, 0, true),
                (2, 1, false),
            ]
        );
        assert_eq!(sent[3].primary, fresh_frame(&tone(resumed_at)));
        assert!(sent[3].redundant.is_empty() && sent[5].redundant.is_empty());
        assert_eq!(
            sent[0].capture_us,
            START_US + 8 * FRAME_US,
            "the first block after validation"
        );
    }

    /// A frame the sink refused once it was encoded is a loss: seq moves past it and the
    /// next packet carries it. After a send the attempt could not take at all the stream
    /// starts over in the same attempt, and a controller that takes no sound ends the lane.
    /// Each refusal is counted under its reason too, so the latency line says why sound
    /// was lost and not only how much.
    #[test]
    fn a_refused_frame_is_a_loss_the_next_packet_repairs_and_unsupported_ends_the_lane() {
        let mut lane = Lane::new();
        let attempt = Some(3);
        lane.answers = VecDeque::from([
            Ok(()),
            Err(AudioSendError::WouldBlock),
            Ok(()),
            Err(AudioSendError::OverBudget),
            Ok(()),
            Err(AudioSendError::Stale),
            Ok(()),
            Err(AudioSendError::SendFailed),
            Ok(()),
            Err(AudioSendError::Paused),
            Err(AudioSendError::WouldBlock),
            Ok(()),
            Err(AudioSendError::SendFailed),
            Ok(()),
        ]);
        lane.tones(14, attempt, SoundPoint::Full);
        let sent = lane.sent.clone();
        assert_eq!(seqs(&sent), (0..14).collect::<Vec<u32>>());
        for refused in [1, 3, 7] {
            assert_eq!(sent[refused + 1].redundant, sent[refused].primary);
        }
        assert!(sent[6].reset, "after a stale send");
        assert!(sent[6].redundant.is_empty());
        let report = lane.stream.report();
        assert_eq!((report.sent, report.dropped), (7, 7));
        assert_eq!(
            (
                report.would_block,
                report.over_budget,
                report.send_failed,
                report.no_attempt
            ),
            (2, 1, 2, 2),
            "each refusal under its reason"
        );

        lane.answers = VecDeque::from([Err(AudioSendError::Unsupported)]);
        let block = tone(lane.next_block);
        assert_eq!(
            lane.take(&block, attempt, SoundPoint::Full),
            Flow::Stop(ENDED_BY_UNSUPPORTED)
        );
    }
    /// The steps of a lane under the host's setting, on the test's thread, over a sink that
    /// takes every send: each body as it reached the sink, as (seq, capture, RESET).
    struct Gated {
        control: Control,
        gate: u64,
        stream: Stream,
        sent: Vec<(u32, i64, bool)>,
        asked: Cell<usize>,
        next_block: usize,
    }

    impl Gated {
        fn new() -> Self {
            let control = Control::new();
            let gate = control.gate.load(Ordering::SeqCst);
            Self {
                control,
                gate,
                stream: Stream::new(),
                sent: Vec::new(),
                asked: Cell::new(0),
                next_block: 0,
            }
        }

        fn capture_us(index: usize) -> i64 {
            START_US + index as i64 * FRAME_US
        }

        /// A moment after the capture of the last block handed to the lane and before the
        /// next one's.
        fn between(&self) -> i64 {
            Self::capture_us(self.next_block) - FRAME_US / 2
        }

        fn blocks(&mut self, count: usize) {
            for _ in 0..count {
                let index = self.next_block;
                self.next_block += 1;
                let block = tone(index);
                let Self {
                    control,
                    gate,
                    stream,
                    sent,
                    asked,
                    ..
                } = self;
                let control = &*control;
                let attempt = || {
                    assert!(!control.is_quiet(), "busy before an attempt is asked");
                    asked.set(asked.get() + 1);
                    Some(1)
                };
                let mut send = |_attempt: u64, body: &[u8]| {
                    assert!(!control.is_quiet(), "busy while a body is sent");
                    let body = decode_body(body).expect("a body within the table");
                    sent.push((body.seq, body.capture_us, body.flags.reset));
                    Ok(())
                };
                let flow = step(
                    stream,
                    control,
                    gate,
                    (&block, at(Self::capture_us(index))),
                    &attempt,
                    &mut send,
                );
                assert_eq!(flow, Flow::Go);
                assert!(control.is_quiet(), "quiet between blocks");
            }
        }
    }

    /// The host's setting off: from the next block on nothing is encoded, no attempt is
    /// asked for and nothing reaches the sink. On again, the next block starts a new stream
    /// with RESET, and seq goes on from the last frame encoded.
    #[test]
    fn while_sound_is_not_shared_no_block_is_encoded_and_sharing_again_starts_a_new_stream() {
        let mut lane = Gated::new();
        lane.blocks(3);
        lane.control.set_sharing(false, lane.between());
        lane.blocks(5);
        assert_eq!(lane.asked.get(), 3);
        assert_eq!(
            lane.stream.report().encode.count,
            3,
            "nothing encoded while off"
        );
        lane.control.set_sharing(true, lane.between());
        lane.blocks(2);
        assert_eq!(
            lane.sent,
            [
                (0, Gated::capture_us(0), true),
                (1, Gated::capture_us(1), false),
                (2, Gated::capture_us(2), false),
                (3, Gated::capture_us(8), true),
                (4, Gated::capture_us(9), false),
            ]
        );
    }

    /// Off and on again between two blocks: no block went unencoded, yet the viewer may have
    /// been told sound stopped, so the next block starts a new stream all the same.
    #[test]
    fn a_change_of_the_setting_that_no_block_saw_still_starts_a_new_stream() {
        let mut lane = Gated::new();
        lane.blocks(2);
        let between = lane.between();
        lane.control.set_sharing(false, between);
        lane.control.set_sharing(true, between);
        lane.control.set_sharing(true, between);
        lane.blocks(2);
        assert_eq!(
            lane.sent,
            [
                (0, Gated::capture_us(0), true),
                (1, Gated::capture_us(1), false),
                (2, Gated::capture_us(2), true),
                (3, Gated::capture_us(3), false),
            ]
        );
    }

    /// The Direct audio design, §5.6: a block captured while sound was not shared is not
    /// encoded once sound is shared again, also when the lane takes it only after that: the
    /// gate judges each block by its capture, against the moment sharing turned on.
    #[test]
    fn a_block_captured_before_sharing_turned_on_is_not_sent_once_it_is_on() {
        let mut lane = Gated::new();
        lane.blocks(2);
        lane.control.set_sharing(false, lane.between());
        lane.blocks(1);
        // Block 3 was captured while off, and waits for the lane as sharing turns on.
        lane.control
            .set_sharing(true, Gated::capture_us(3) + FRAME_US / 2);
        lane.blocks(2);
        assert_eq!(
            lane.sent,
            [
                (0, Gated::capture_us(0), true),
                (1, Gated::capture_us(1), false),
                (2, Gated::capture_us(4), true),
            ]
        );
        assert_eq!(lane.stream.report().encode.count, 3, "block 3 was encoded");
    }

    /// Issue 171: a block's age as the lane takes it splits at capture's publish into the
    /// callback's part (capture to publish) and the mailbox's (publish to take), each in a
    /// group of its own, also for a block no attempt takes.
    #[test]
    fn a_blocks_age_splits_at_its_publish_into_the_callbacks_part_and_the_mailboxs() {
        let mut stream = Stream::new();
        let mut send = |_attempt: u64, _body: &[u8]| Ok(());
        for attempt in [Some(1), None] {
            let times = Times {
                capture_us: START_US,
                published_us: START_US + 31_500,
                taken_us: START_US + 51_250,
            };
            let flow = stream.take(&tone(0), times, attempt, SoundPoint::Full, &mut send);
            assert_eq!(flow, Flow::Go);
        }
        let report = stream.report();
        let ages = |group: LatencySummary| (group.count, group.max_us);
        assert_eq!(ages(report.capture_age), (2, 51_250));
        assert_eq!(ages(report.callback_age), (2, 31_500));
        assert_eq!(ages(report.mailbox), (2, 19_750));
    }

    /// A lane whose controller takes no sound ends by itself: it says so, and its feed is
    /// closed so that capture queues nothing more for it.
    #[test]
    fn a_lane_that_ends_by_itself_says_so_and_closes_its_feed() {
        let feed = Arc::new(AudioFeed::default());
        let control = Arc::new(Control::new());
        let lane = {
            let (feed, control) = (Arc::clone(&feed), Arc::clone(&control));
            thread::spawn(move || {
                let mut send = |_attempt: u64, _body: &[u8]| Err(AudioSendError::Unsupported);
                run(&feed, &control, || Some(1), &mut send)
            })
        };
        let mut index = 0;
        while !lane.is_finished() {
            let block = StereoPcm10ms::new(tone(index), Gated::capture_us(index)).unwrap();
            feed.publish(block).unwrap();
            index += 1;
            thread::yield_now();
        }
        let report = lane.join().unwrap();
        assert_eq!(report.ended_by, Some(ENDED_BY_UNSUPPORTED));
        assert!(control.has_ended());
        // An open feed refuses a block older than its last; a closed one takes any without
        // looking at it.
        let older = StereoPcm10ms::new(tone(0), 1).unwrap();
        assert!(feed.publish(older).is_ok(), "the feed was closed");
    }

    /// The lane of `feed` on a thread of its own, over a sink that takes every send.
    fn lane_over(feed: &Arc<AudioFeed>, control: &Arc<Control>) -> JoinHandle<AudioReport> {
        let (feed, control) = (Arc::clone(feed), Arc::clone(control));
        thread::spawn(move || {
            let mut send = |_attempt: u64, _body: &[u8]| Ok(());
            run(&feed, &control, || Some(1), &mut send)
        })
    }

    /// The Windows Direct host design, §4.10 "Faults": a capture fault stops sound, not the
    /// session. Capture that failed fails its feed, and the lane ends by itself as one whose
    /// capture failed, which takes the session's sound with it. A feed closed by the
    /// session's own stop ends the lane as stopped, not as ended by itself.
    #[test]
    fn a_lane_whose_capture_failed_ends_by_itself_and_says_why() {
        for (is_fault, ended_by) in [(true, Some(ENDED_BY_CAPTURE)), (false, None)] {
            let feed = Arc::new(AudioFeed::default());
            let control = Arc::new(Control::new());
            let lane = lane_over(&feed, &control);
            for index in 0..3 {
                let block = StereoPcm10ms::new(tone(index), Gated::capture_us(index)).unwrap();
                feed.publish(block).unwrap();
            }
            if is_fault {
                feed.fail();
            } else {
                feed.close();
            }
            let report = lane.join().unwrap();
            assert_eq!(report.ended_by, ended_by, "fault {is_fault}");
            assert_eq!(control.has_ended(), is_fault);
        }
    }

    /// A capture that failed before the lane started (a Windows host whose capture could not
    /// start for the session) ends the lane at once, as one whose capture failed.
    #[test]
    fn a_lane_over_a_feed_that_already_failed_ends_at_once() {
        let feed = Arc::new(AudioFeed::default());
        feed.fail();
        let control = Arc::new(Control::new());
        let report = lane_over(&feed, &control).join().unwrap();
        assert_eq!(report.ended_by, Some(ENDED_BY_CAPTURE));
        assert!(control.has_ended());
        assert_eq!(report.sent, 0);
    }

    #[test]
    fn a_control_started_off_discards_until_shared_and_resets_on_opt_in() {
        let control = Control::with_sharing(false);
        let mut lane = Gated {
            gate: control.gate.load(Ordering::SeqCst),
            control,
            stream: Stream::new(),
            next_block: 0,
            sent: Vec::new(),
            asked: Cell::new(0),
        };
        lane.blocks(4);
        assert_eq!(lane.asked.get(), 0);
        assert_eq!(lane.stream.report().encode.count, 0);
        assert!(lane.sent.is_empty());
        lane.control.set_sharing(true, lane.between());
        lane.blocks(2);
        assert_eq!(
            lane.sent,
            [
                (0, Gated::capture_us(4), true),
                (1, Gated::capture_us(5), false),
            ]
        );
    }
}
