//! Viewer-to-host microphone codec, SPSC queue, and zero-alloc mono jitter/playout buffer.
//!
//! Wire format uses `AudioBody` (`body.rs`) with `CODEC_OPUS_MONO_20MS = 3` (default) or
//! `CODEC_OPUS_MONO_10MS = 4`. All hot-path decode/render methods are lock-free and allocate
//! nothing after construction.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use opus::{Application, Bandwidth, Bitrate, Channels, ErrorCode, Signal};

use crate::body::{
    decode_mic_body, encode_mic_body, AudioBody, BodyPoint, Flags, Malformed, MicCodec,
    BODY_MAX_LEN, PRIMARY_MAX_LEN,
};
use crate::buffer::slip::{self, Slip};
use crate::buffer::window::{Lead, Window};
use crate::codec::{packet_has_lbrr, should_send_redundant, CodecError};
use crate::queue::{is_after, Full, QUEUE_FRAMES};
use crate::{
    AUDIO_COMPLEXITY, AUDIO_CONCEAL_MAX_MS, MIC_10MS_BITRATE_MAX_BPS, MIC_10MS_FRAME_LEN,
    MIC_10MS_FRAME_MS, MIC_10MS_FRAME_SAMPLES, MIC_BITRATE_BPS, MIC_BITRATE_MAX_BPS,
    MIC_BITRATE_MIN_BPS, MIC_FRAME_LEN, MIC_FRAME_SAMPLES, MIC_PACKET_LOSS_DEFAULT_PERC,
    MIC_PACKET_LOSS_MAX_PERC, MIC_PACKET_LOSS_MIN_PERC, MIC_PAUSE_PACKETS, MIC_QUEUE_MAX_MS,
    MIC_TARGET_LAN_MAX_MS, MIC_TARGET_LAN_MIN_MS, MIC_TARGET_LAN_START_MS, MIC_TARGET_WAN_MAX_MS,
    MIC_TARGET_WAN_MIN_MS, MIC_TARGET_WAN_START_MS, SAMPLE_RATE,
};

const STORE_FRAMES: u32 = 32;
const RAISE_HOLD_US: i64 = 2_500_000;
const RAISE_US: i64 = 10_000;
const ABOVE_US: i64 = 6_000;
const FAST_DRAIN_ABOVE_US: i64 = 12_000;
const URGENT_SLIP_US: i64 = 20_000;
const BURST_US: i64 = 60_000;
const STEP_US: i64 = MIC_10MS_FRAME_MS as i64 * 1_000;
const SECOND_SAMPLES: u64 = SAMPLE_RATE as u64;
const DRAIN_HOLD_SAMPLES: u64 = SECOND_SAMPLES * 3 / 10;
const TARGET_DECAY_US_PER_SEC: i64 = 45_000;
const SLIP_GAP_SAMPLES: u64 = SECOND_SAMPLES / 10;
/// 5 ms ramp for mute, pause, and resume transitions.
const RAMP_SAMPLES: usize = SAMPLE_RATE as usize / 200;
const RAMP_STEPS: u16 = RAMP_SAMPLES as u16;
/// -40 dBFS RMS threshold below which a voice frame is treated as an inter-word low-energy pause.
const LOW_ENERGY_RMS: f32 = 0.01;
const SLIP_VOICE_DEFER_MAX: u8 = 5;
const NO_OFFSET: i64 = i64::MIN;

fn refused(error: opus::Error) -> CodecError {
    CodecError::Opus(error.code() as i32)
}

#[derive(Clone, Copy)]
struct PreviousFrame {
    seq: u32,
    capture_us: i64,
    len: usize,
    bytes: [u8; PRIMARY_MAX_LEN],
}

/// Viewer-side mono Opus encoder and `AudioBody` packetizer for reverse microphone audio.
pub struct MicEncoder {
    opus: opus::Encoder,
    codec: MicCodec,
    bitrate_bps: u32,
    packet_loss_perc: i32,
    dtx: bool,
    seq: u32,
    paused: bool,
    pause_remaining: u8,
    needs_reset: bool,
    previous_send_failed: bool,
    previous: Option<PreviousFrame>,
}

impl MicEncoder {
    /// Creates a 48 kHz mono 20 ms encoder at 32 kbps CBR with LBRR FEC on and DTX off.
    pub fn new() -> Result<Self, CodecError> {
        Self::with_codec(MicCodec::OpusMono20ms)
    }

    pub fn with_codec(codec: MicCodec) -> Result<Self, CodecError> {
        let mut opus =
            opus::Encoder::new(SAMPLE_RATE, Channels::Mono, Application::Voip).map_err(refused)?;
        opus.set_vbr(false).map_err(refused)?;
        opus.set_signal(Signal::Voice).map_err(refused)?;
        opus.set_bandwidth(Bandwidth::Superwideband)
            .map_err(refused)?;
        opus.set_inband_fec(true).map_err(refused)?;
        opus.set_packet_loss_perc(MIC_PACKET_LOSS_DEFAULT_PERC)
            .map_err(refused)?;
        opus.set_dtx(false).map_err(refused)?;
        opus.set_complexity(i32::from(AUDIO_COMPLEXITY))
            .map_err(refused)?;
        let mut encoder = Self {
            opus,
            codec,
            bitrate_bps: MIC_BITRATE_BPS,
            packet_loss_perc: MIC_PACKET_LOSS_DEFAULT_PERC,
            dtx: false,
            seq: 0,
            paused: false,
            pause_remaining: 0,
            needs_reset: true,
            previous_send_failed: false,
            previous: None,
        };
        encoder.set_bitrate(MIC_BITRATE_BPS)?;
        Ok(encoder)
    }

    pub fn codec(&self) -> MicCodec {
        self.codec
    }

    pub fn bitrate_bps(&self) -> u32 {
        self.bitrate_bps
    }

    pub fn dtx(&self) -> bool {
        self.dtx
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Updates CBR bitrate continuously without resetting the encoder, clamped to 16–40 kbps
    /// (20 ms) or 16–48 kbps (10 ms).
    pub fn set_bitrate(&mut self, bps: u32) -> Result<(), CodecError> {
        let max_bps = match self.codec {
            MicCodec::OpusMono20ms => MIC_BITRATE_MAX_BPS,
            MicCodec::OpusMono10ms => MIC_10MS_BITRATE_MAX_BPS,
        };
        let clamped = bps.clamp(MIC_BITRATE_MIN_BPS, max_bps);
        let bits =
            i32::try_from(clamped).map_err(|_| CodecError::Opus(ErrorCode::BadArg as i32))?;
        self.opus
            .set_bitrate(Bitrate::Bits(bits))
            .map_err(refused)?;
        self.bitrate_bps = clamped;
        Ok(())
    }

    /// Tunes expected packet loss percentage (clamped to 5–20%) for in-band LBRR FEC.
    pub fn set_packet_loss_perc(&mut self, percent: i32) -> Result<(), CodecError> {
        let clamped = percent.clamp(MIC_PACKET_LOSS_MIN_PERC, MIC_PACKET_LOSS_MAX_PERC);
        self.opus.set_packet_loss_perc(clamped).map_err(refused)?;
        self.packet_loss_perc = clamped;
        Ok(())
    }

    /// Toggles Opus DTX (off by default; enable only on metered cellular or `< 1 Mbps` links).
    pub fn set_dtx(&mut self, enabled: bool) -> Result<(), CodecError> {
        self.opus.set_dtx(enabled).map_err(refused)?;
        self.dtx = enabled;
        Ok(())
    }

    /// Transitions mute / Push-to-Talk state. Entering pause schedules [`MIC_PAUSE_PACKETS`] (3)
    /// `FLAG_PAUSE` packets of silent PCM then stops emitting; resuming resets libopus and sends
    /// `FLAG_RESET` without carrying stale pre-pause redundancy.
    pub fn set_paused(&mut self, paused: bool) {
        if paused == self.paused {
            return;
        }
        self.paused = paused;
        self.previous = None;
        self.previous_send_failed = false;
        if paused {
            self.pause_remaining = MIC_PAUSE_PACKETS;
        } else {
            self.pause_remaining = 0;
            self.needs_reset = true;
        }
    }

    /// Forces the next active packet to attach `seq - 1` redundancy after a failed UDP send.
    pub fn note_send_failed(&mut self) {
        self.previous_send_failed = true;
    }

    pub fn reset(&mut self) -> Result<(), CodecError> {
        self.opus.reset_state().map_err(refused)?;
        self.previous = None;
        self.previous_send_failed = false;
        self.needs_reset = true;
        Ok(())
    }

    /// Encodes one mono PCM16 block (`960` samples for 20 ms, `480` for 10 ms) into raw Opus.
    pub fn encode_raw(
        &mut self,
        pcm: &[i16],
        out: &mut [u8; PRIMARY_MAX_LEN],
    ) -> Result<usize, CodecError> {
        if pcm.len() != self.codec.frame_len() {
            return Err(CodecError::Duration);
        }
        self.opus.encode(pcm, out).map_err(refused)
    }

    /// Encodes one mono PCM16 block into an `AudioBody` wire payload. Returns `Ok(None)` once the
    /// 3 `FLAG_PAUSE` packets following mute/PTT release have been emitted.
    pub fn encode_packet(
        &mut self,
        pcm: &[i16],
        capture_us: i64,
        p_level: f64,
        out: &mut [u8; BODY_MAX_LEN],
    ) -> Result<Option<usize>, CodecError> {
        let frame_len = self.codec.frame_len();
        if pcm.len() != frame_len {
            return Err(CodecError::Duration);
        }
        let mut primary = [0u8; PRIMARY_MAX_LEN];
        if self.paused {
            if self.pause_remaining == 0 {
                return Ok(None);
            }
            self.pause_remaining -= 1;
            let silence = [0i16; MIC_FRAME_SAMPLES];
            let primary_len = self
                .opus
                .encode(&silence[..frame_len], &mut primary)
                .map_err(refused)?;
            let body = AudioBody {
                seq: self.seq,
                capture_us,
                flags: Flags {
                    reset: false,
                    pause: true,
                    point: BodyPoint::Full,
                },
                primary: &primary[..primary_len],
                redundant: &[],
            };
            let written = encode_mic_body(&body, self.codec, out)
                .map_err(|_| CodecError::Opus(ErrorCode::InternalError as i32))?;
            self.seq = self.seq.wrapping_add(1);
            return Ok(Some(written));
        }

        let reset = std::mem::take(&mut self.needs_reset);
        if reset {
            self.opus.reset_state().map_err(refused)?;
            self.previous = None;
        }
        let primary_len = self.opus.encode(pcm, &mut primary).map_err(refused)?;
        let send_failed = std::mem::take(&mut self.previous_send_failed);
        let want_redundant = !reset && (should_send_redundant(p_level, true) || send_failed);
        let frame_us = self.codec.frame_us();
        let slack_us = frame_us.unsigned_abs() / 4;
        let redundant: &[u8] = if want_redundant {
            self.previous
                .as_ref()
                .filter(|prev| {
                    prev.seq == self.seq.wrapping_sub(1)
                        && capture_us
                            .saturating_sub(prev.capture_us)
                            .abs_diff(frame_us)
                            <= slack_us
                })
                .map_or(&[], |prev| &prev.bytes[..prev.len])
        } else {
            &[]
        };

        let body = AudioBody {
            seq: self.seq,
            capture_us,
            flags: Flags {
                reset,
                pause: false,
                point: BodyPoint::Full,
            },
            primary: &primary[..primary_len],
            redundant,
        };
        let written = encode_mic_body(&body, self.codec, out)
            .map_err(|_| CodecError::Opus(ErrorCode::InternalError as i32))?;
        self.previous = Some(PreviousFrame {
            seq: self.seq,
            capture_us,
            len: primary_len,
            bytes: primary,
        });
        self.seq = self.seq.wrapping_add(1);
        Ok(Some(written))
    }

    /// Allocation-free `f32` (`[-1.0, 1.0]`) wrapper over [`Self::encode_packet`].
    pub fn encode_packet_f32(
        &mut self,
        pcm: &[f32],
        capture_us: i64,
        p_level: f64,
        out: &mut [u8; BODY_MAX_LEN],
    ) -> Result<Option<usize>, CodecError> {
        let frame_len = self.codec.frame_len();
        if pcm.len() != frame_len {
            return Err(CodecError::Duration);
        }
        let mut pcm16 = [0i16; MIC_FRAME_SAMPLES];
        for (dst, &src) in pcm16[..frame_len].iter_mut().zip(pcm) {
            let clamped = if src.is_finite() {
                src.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            *dst = (clamped * 32767.0).round() as i16;
        }
        self.encode_packet(&pcm16[..frame_len], capture_us, p_level, out)
    }
}

/// Host-side mono Opus decoder for reverse microphone audio. Zero allocations after `new`.
pub struct MicDecoder {
    opus: opus::Decoder,
}

impl MicDecoder {
    pub fn new() -> Result<Self, CodecError> {
        let opus = opus::Decoder::new(SAMPLE_RATE, Channels::Mono).map_err(refused)?;
        Ok(Self { opus })
    }

    pub fn decode_20ms(
        &mut self,
        frame: Option<&[u8]>,
        out: &mut [f32; MIC_FRAME_SAMPLES],
    ) -> Result<(), CodecError> {
        let input = match frame {
            Some(frame) => {
                let samples = opus::packet::get_nb_samples(frame, SAMPLE_RATE).map_err(refused)?;
                if samples != MIC_FRAME_LEN {
                    return Err(CodecError::Duration);
                }
                frame
            }
            None => &[],
        };
        match self.opus.decode_float(input, out, false).map_err(refused)? {
            MIC_FRAME_LEN => Ok(()),
            _ => Err(CodecError::Duration),
        }
    }

    pub fn decode_10ms(
        &mut self,
        frame: Option<&[u8]>,
        out: &mut [f32; MIC_10MS_FRAME_SAMPLES],
    ) -> Result<(), CodecError> {
        let input = match frame {
            Some(frame) => {
                let samples = opus::packet::get_nb_samples(frame, SAMPLE_RATE).map_err(refused)?;
                if samples != MIC_10MS_FRAME_LEN {
                    return Err(CodecError::Duration);
                }
                frame
            }
            None => &[],
        };
        match self.opus.decode_float(input, out, false).map_err(refused)? {
            MIC_10MS_FRAME_LEN => Ok(()),
            _ => Err(CodecError::Duration),
        }
    }

    /// Recovers a lost 20 ms mono frame from the successor packet's SILK/Hybrid in-band LBRR FEC.
    pub fn decode_20ms_fec(
        &mut self,
        next_frame: &[u8],
        out: &mut [f32; MIC_FRAME_SAMPLES],
    ) -> Result<(), CodecError> {
        let samples = opus::packet::get_nb_samples(next_frame, SAMPLE_RATE).map_err(refused)?;
        if samples != MIC_FRAME_LEN {
            return Err(CodecError::Duration);
        }
        let is_20ms_silk_or_hybrid = next_frame
            .first()
            .is_some_and(|&toc| matches!(toc >> 3, 1 | 5 | 9 | 13 | 15));
        if !is_20ms_silk_or_hybrid || !packet_has_lbrr(next_frame) {
            return Err(CodecError::NoFec);
        }
        match self
            .opus
            .decode_float(next_frame, out, true)
            .map_err(refused)?
        {
            MIC_FRAME_LEN => Ok(()),
            _ => Err(CodecError::Duration),
        }
    }

    /// Recovers a lost 10 ms mono frame from the successor packet's SILK/Hybrid in-band LBRR FEC.
    pub fn decode_10ms_fec(
        &mut self,
        next_frame: &[u8],
        out: &mut [f32; MIC_10MS_FRAME_SAMPLES],
    ) -> Result<(), CodecError> {
        let samples = opus::packet::get_nb_samples(next_frame, SAMPLE_RATE).map_err(refused)?;
        if samples != MIC_10MS_FRAME_LEN {
            return Err(CodecError::Duration);
        }
        let is_10ms_silk_or_hybrid = next_frame
            .first()
            .is_some_and(|&toc| matches!(toc >> 3, 0 | 4 | 8 | 12 | 14));
        if !is_10ms_silk_or_hybrid || !packet_has_lbrr(next_frame) {
            return Err(CodecError::NoFec);
        }
        match self
            .opus
            .decode_float(next_frame, out, true)
            .map_err(refused)?
        {
            MIC_10MS_FRAME_LEN => Ok(()),
            _ => Err(CodecError::Duration),
        }
    }

    pub fn reset(&mut self) -> Result<(), CodecError> {
        self.opus.reset_state().map_err(refused)
    }
}

/// One queued microphone Opus frame in the lock-free SPSC ring.
#[derive(Clone, Copy)]
pub struct MicQueuedFrame {
    pub seq: u32,
    pub capture_us: i64,
    pub arrival_us: i64,
    pub flags: Flags,
    pub codec: MicCodec,
    pub redundant: bool,
    pub len: u16,
    pub bytes: [u8; PRIMARY_MAX_LEN],
}

impl MicQueuedFrame {
    const EMPTY: Self = Self {
        seq: 0,
        capture_us: 0,
        arrival_us: 0,
        flags: Flags {
            reset: false,
            pause: false,
            point: BodyPoint::Full,
        },
        codec: MicCodec::OpusMono20ms,
        redundant: false,
        len: 0,
        bytes: [0; PRIMARY_MAX_LEN],
    };

    pub fn frame_us(&self) -> i64 {
        self.codec.frame_us()
    }

    pub fn frame(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len).min(PRIMARY_MAX_LEN)]
    }

    fn of(
        seq: u32,
        capture_us: i64,
        arrival_us: i64,
        flags: Flags,
        codec: MicCodec,
        frame: &[u8],
    ) -> Self {
        let len = frame.len().min(PRIMARY_MAX_LEN);
        let mut bytes = [0u8; PRIMARY_MAX_LEN];
        bytes[..len].copy_from_slice(&frame[..len]);
        Self {
            seq,
            capture_us,
            arrival_us,
            flags,
            codec,
            redundant: false,
            len: len as u16,
            bytes,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicPushError {
    Malformed,
    Full,
}

#[repr(align(128))]
struct Counter(AtomicUsize);

struct MicRing {
    slots: [UnsafeCell<MicQueuedFrame>; QUEUE_FRAMES],
    head: Counter,
    tail: Counter,
}

// SAFETY: Single producer writes slot before Release store to `tail`; single consumer reads slot
// after Acquire load of `tail` and releases slot via Release store to `head`.
unsafe impl Sync for MicRing {}

#[derive(Default)]
struct Held {
    newest: Option<(u32, i64)>,
    bits: u64,
}

impl Held {
    fn has(&self, seq: u32) -> bool {
        let Some((newest, _)) = self.newest else {
            return false;
        };
        let back = newest.wrapping_sub(seq);
        back < 64 && (self.bits >> back) & 1 == 1
    }

    fn is_new_stream(&self, seq: u32, capture_us: i64) -> bool {
        self.newest.is_some_and(|(newest, newest_capture)| {
            !is_after(seq, newest) && capture_us > newest_capture
        })
    }

    fn mark(&mut self, seq: u32, capture_us: i64) {
        match self.newest {
            Some((newest, _)) if !is_after(seq, newest) => {
                let back = newest.wrapping_sub(seq);
                if back < 64 {
                    self.bits |= 1 << back;
                }
            }
            Some((newest, _)) => {
                let ahead = seq.wrapping_sub(newest);
                self.bits = if ahead >= 64 { 0 } else { self.bits << ahead } | 1;
                self.newest = Some((seq, capture_us));
            }
            None => {
                self.bits = 1;
                self.newest = Some((seq, capture_us));
            }
        }
    }
}

pub struct MicProducer {
    ring: Arc<MicRing>,
    held: Held,
}

pub struct MicConsumer {
    ring: Arc<MicRing>,
}

/// Allocates one lock-free 32-frame SPSC queue for reverse microphone frames.
pub fn mic_queue() -> (MicProducer, MicConsumer) {
    let ring = Arc::new(MicRing {
        slots: std::array::from_fn(|_| UnsafeCell::new(MicQueuedFrame::EMPTY)),
        head: Counter(AtomicUsize::new(0)),
        tail: Counter(AtomicUsize::new(0)),
    });
    (
        MicProducer {
            ring: Arc::clone(&ring),
            held: Held::default(),
        },
        MicConsumer { ring },
    )
}

impl MicProducer {
    pub fn push(&mut self, frame: &MicQueuedFrame) -> Result<(), Full> {
        let ring = &*self.ring;
        let tail = ring.tail.0.load(Ordering::Relaxed);
        let head = ring.head.0.load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= QUEUE_FRAMES {
            return Err(Full);
        }
        // SAFETY: `tail - head < QUEUE_FRAMES`, so this slot is owned solely by the producer until
        // published via the Release store below.
        unsafe { *ring.slots[tail % QUEUE_FRAMES].get() = *frame };
        ring.tail.0.store(tail.wrapping_add(1), Ordering::Release);
        Ok(())
    }

    pub fn push_body(
        &mut self,
        body: &AudioBody<'_>,
        codec: MicCodec,
        arrival_us: i64,
    ) -> Result<usize, Full> {
        if body.flags.reset || self.held.is_new_stream(body.seq, body.capture_us) {
            self.held = Held::default();
        }
        let frame_us = codec.frame_us();
        let mut pushed = 0;
        let mut refused = false;
        let carries_previous = !body.redundant.is_empty() && body.seq != 0;
        let previous = body.seq.wrapping_sub(1);
        if carries_previous && !self.held.has(previous) {
            let flags = Flags {
                reset: false,
                pause: false,
                point: body.flags.point,
            };
            let capture_us = body.capture_us.saturating_sub(frame_us);
            let mut frame = MicQueuedFrame::of(
                previous,
                capture_us,
                arrival_us,
                flags,
                codec,
                body.redundant,
            );
            frame.redundant = true;
            match self.push(&frame) {
                Ok(()) => {
                    self.held.mark(previous, capture_us);
                    pushed += 1;
                }
                Err(Full) => refused = true,
            }
        }
        if !self.held.has(body.seq) {
            let frame = MicQueuedFrame::of(
                body.seq,
                body.capture_us,
                arrival_us,
                body.flags,
                codec,
                body.primary,
            );
            match self.push(&frame) {
                Ok(()) => {
                    self.held.mark(body.seq, body.capture_us);
                    pushed += 1;
                }
                Err(Full) => refused = true,
            }
        }
        if refused {
            Err(Full)
        } else {
            Ok(pushed)
        }
    }

    pub fn push_encoded(
        &mut self,
        bytes: &[u8],
        allow_10ms: bool,
        arrival_us: i64,
    ) -> Result<usize, MicPushError> {
        let (body, codec) =
            decode_mic_body(bytes, allow_10ms).map_err(|Malformed| MicPushError::Malformed)?;
        self.push_body(&body, codec, arrival_us)
            .map_err(|Full| MicPushError::Full)
    }

    pub fn reset_dedup(&mut self) {
        self.held = Held::default();
    }
}

impl MicConsumer {
    pub fn pop(&mut self) -> Option<MicQueuedFrame> {
        let ring = &*self.ring;
        let head = ring.head.0.load(Ordering::Relaxed);
        let tail = ring.tail.0.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        // SAFETY: slot at `head` was published by the producer's Release store to `tail`.
        let frame = unsafe { *ring.slots[head % QUEUE_FRAMES].get() };
        ring.head.0.store(head.wrapping_add(1), Ordering::Release);
        Some(frame)
    }

    /// Wait-free O(1) drain of all currently published frames (bounded to `QUEUE_FRAMES`).
    pub fn drain_all(&mut self) -> u64 {
        let ring = &*self.ring;
        let head = ring.head.0.load(Ordering::Relaxed);
        let tail = ring.tail.0.load(Ordering::Acquire);
        let count = tail.wrapping_sub(head);
        if count > 0 {
            ring.head.0.store(tail, Ordering::Release);
        }
        count as u64
    }
}

/// Playout delay target for the host microphone buffer (LAN 15/20/80 ms, WAN 20/30/120 ms).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MicPlayoutTarget {
    min_ms: u32,
    start_ms: u32,
    max_ms: u32,
    queue_max_ms: u32,
}

impl MicPlayoutTarget {
    pub fn new(min_ms: u32, start_ms: u32, max_ms: u32, queue_max_ms: u32) -> Option<Self> {
        let room_ms = STORE_FRAMES * MIC_10MS_FRAME_MS;
        let valid = min_ms <= start_ms
            && start_ms <= max_ms
            && max_ms <= queue_max_ms
            && queue_max_ms <= room_ms;
        valid.then_some(Self {
            min_ms,
            start_ms,
            max_ms,
            queue_max_ms,
        })
    }

    pub fn lan() -> Self {
        Self {
            min_ms: MIC_TARGET_LAN_MIN_MS,
            start_ms: MIC_TARGET_LAN_START_MS,
            max_ms: MIC_TARGET_LAN_MAX_MS,
            queue_max_ms: MIC_QUEUE_MAX_MS,
        }
    }

    pub fn wan() -> Self {
        Self {
            min_ms: MIC_TARGET_WAN_MIN_MS,
            start_ms: MIC_TARGET_WAN_START_MS,
            max_ms: MIC_TARGET_WAN_MAX_MS,
            queue_max_ms: MIC_QUEUE_MAX_MS,
        }
    }

    fn min_us(self) -> i64 {
        i64::from(self.min_ms) * 1_000
    }

    fn start_us(self) -> i64 {
        i64::from(self.start_ms) * 1_000
    }

    fn max_us(self) -> i64 {
        i64::from(self.max_ms) * 1_000
    }

    fn held_max_us(self) -> i64 {
        i64::from(self.queue_max_ms) * 1_000
    }
}

impl Default for MicPlayoutTarget {
    fn default() -> Self {
        Self::lan()
    }
}

/// Scalar telemetry published atomically from [`MicBuffer`] to host/session diagnostics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MicBufferStats {
    pub received: u64,
    pub lost: u64,
    pub recovered: u64,
    pub late: u64,
    pub concealed_ms: u64,
    pub underruns: u64,
    pub slips: u64,
    pub target_delay_us: u32,
    pub current_delay_us: u32,
    pub dropped: u64,
    pub rejected: u64,
    pub flushes: u64,
    pub output_minus_capture_us: Option<i64>,
}

/// Lock-free control and statistics handle shared with [`MicBuffer`].
#[derive(Clone)]
pub struct MicControl {
    shared: Arc<MicShared>,
}

impl MicControl {
    /// Atomically gates microphone playout. Muting ramps out over 5 ms to exact `0.0f` digital
    /// zeros and flushes all queued frames so no stale audio leaks on unmute.
    pub fn set_muted(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::Release);
    }

    /// Atomically reflects whether the viewer microphone stream is active (`MIC_STATE::Active`).
    /// Setting `false` ramps out over 5 ms to exact `0.0f` and flushes queued frames.
    pub fn set_active(&self, active: bool) {
        self.shared.active.store(active, Ordering::Release);
    }

    /// Requests an immediate queue/store/decoder flush on the next render call.
    pub fn flush(&self) {
        self.shared.flush_epoch.fetch_add(1, Ordering::Release);
    }

    pub fn stats(&self) -> MicBufferStats {
        self.shared.load()
    }
}

struct MicShared {
    muted: AtomicBool,
    active: AtomicBool,
    flush_epoch: AtomicU64,
    received: AtomicU64,
    lost: AtomicU64,
    recovered: AtomicU64,
    late: AtomicU64,
    concealed_ms: AtomicU64,
    underruns: AtomicU64,
    slips: AtomicU64,
    target_delay_us: AtomicU32,
    current_delay_us: AtomicU32,
    dropped: AtomicU64,
    rejected: AtomicU64,
    flushes: AtomicU64,
    output_minus_capture_us: AtomicI64,
}

impl MicShared {
    fn new() -> Self {
        Self {
            muted: AtomicBool::new(false),
            active: AtomicBool::new(true),
            flush_epoch: AtomicU64::new(0),
            received: AtomicU64::new(0),
            lost: AtomicU64::new(0),
            recovered: AtomicU64::new(0),
            late: AtomicU64::new(0),
            concealed_ms: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            slips: AtomicU64::new(0),
            target_delay_us: AtomicU32::new(0),
            current_delay_us: AtomicU32::new(0),
            dropped: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            flushes: AtomicU64::new(0),
            output_minus_capture_us: AtomicI64::new(NO_OFFSET),
        }
    }

    fn store(&self, stats: &MicBufferStats) {
        let r = Ordering::Relaxed;
        self.received.store(stats.received, r);
        self.lost.store(stats.lost, r);
        self.recovered.store(stats.recovered, r);
        self.late.store(stats.late, r);
        self.concealed_ms.store(stats.concealed_ms, r);
        self.underruns.store(stats.underruns, r);
        self.slips.store(stats.slips, r);
        self.target_delay_us.store(stats.target_delay_us, r);
        self.current_delay_us.store(stats.current_delay_us, r);
        self.dropped.store(stats.dropped, r);
        self.rejected.store(stats.rejected, r);
        self.flushes.store(stats.flushes, r);
        self.output_minus_capture_us
            .store(stats.output_minus_capture_us.unwrap_or(NO_OFFSET), r);
    }

    fn load(&self) -> MicBufferStats {
        let r = Ordering::Relaxed;
        let offset = self.output_minus_capture_us.load(r);
        MicBufferStats {
            received: self.received.load(r),
            lost: self.lost.load(r),
            recovered: self.recovered.load(r),
            late: self.late.load(r),
            concealed_ms: self.concealed_ms.load(r),
            underruns: self.underruns.load(r),
            slips: self.slips.load(r),
            target_delay_us: self.target_delay_us.load(r),
            current_delay_us: self.current_delay_us.load(r),
            dropped: self.dropped.load(r),
            rejected: self.rejected.load(r),
            flushes: self.flushes.load(r),
            output_minus_capture_us: (offset != NO_OFFSET).then_some(offset),
        }
    }
}

#[derive(Clone, Copy)]
struct MicSlot {
    is_held: bool,
    frame: MicQueuedFrame,
}

struct MicStore {
    slots: [MicSlot; STORE_FRAMES as usize],
    held: usize,
}

struct Skipped {
    held: u64,
    missing: u64,
}

impl MicStore {
    fn new() -> Box<Self> {
        Box::new(Self {
            slots: [MicSlot {
                is_held: false,
                frame: MicQueuedFrame::EMPTY,
            }; STORE_FRAMES as usize],
            held: 0,
        })
    }

    fn slot(seq: u32) -> usize {
        (seq % STORE_FRAMES) as usize
    }

    fn held(&self) -> usize {
        self.held
    }

    fn get(&self, seq: u32) -> Option<&MicQueuedFrame> {
        let slot = &self.slots[Self::slot(seq)];
        (slot.is_held && slot.frame.seq == seq).then_some(&slot.frame)
    }

    fn take(&mut self, seq: u32) -> Option<MicQueuedFrame> {
        let slot = &mut self.slots[Self::slot(seq)];
        if !(slot.is_held && slot.frame.seq == seq) {
            return None;
        }
        slot.is_held = false;
        self.held -= 1;
        Some(slot.frame)
    }

    fn put(&mut self, frame: &MicQueuedFrame) {
        let slot = &mut self.slots[Self::slot(frame.seq)];
        if slot.is_held {
            return;
        }
        *slot = MicSlot {
            is_held: true,
            frame: *frame,
        };
        self.held += 1;
    }

    fn first(&self, from: u32) -> Option<u32> {
        (0..STORE_FRAMES)
            .map(|offset| from.wrapping_add(offset))
            .find(|&seq| self.get(seq).is_some())
    }

    fn last(&self, from: u32) -> Option<u32> {
        (0..STORE_FRAMES)
            .rev()
            .map(|offset| from.wrapping_add(offset))
            .find(|&seq| self.get(seq).is_some())
    }

    fn skip(&mut self, from: u32, count: u32) -> Skipped {
        let mut skipped = Skipped {
            held: 0,
            missing: u64::from(count),
        };
        for offset in 0..count.min(STORE_FRAMES) {
            if self.take(from.wrapping_add(offset)).is_some() {
                skipped.held += 1;
                skipped.missing -= 1;
            }
        }
        skipped
    }

    fn clear(&mut self) -> u64 {
        let held = self.held as u64;
        for slot in &mut self.slots {
            slot.is_held = false;
        }
        self.held = 0;
        held
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Waiting,
    Playing,
}

#[derive(Clone, Copy)]
struct Stream {
    newest: u32,
    capture_us: i64,
}

struct MonoPcm {
    samples: [f32; slip::LONGEST],
    len: usize,
    played: usize,
    capture_us: i64,
    span_us: i64,
}

impl MonoPcm {
    fn next_capture_us(&self) -> i64 {
        match self.len {
            0 => self.capture_us,
            len => self
                .capture_us
                .saturating_add(self.played as i64 * self.span_us / len as i64),
        }
    }

    fn remaining_us(&self) -> i64 {
        samples_us(self.len - self.played)
    }
}

fn samples_us(samples: usize) -> i64 {
    samples as i64 * 1_000_000 / i64::from(SAMPLE_RATE)
}

/// Host-side mono jitter and playout buffer feeding the virtual microphone sink.
pub struct MicBuffer {
    consumer: MicConsumer,
    decoder: MicDecoder,
    target: MicPlayoutTarget,
    shared: Arc<MicShared>,
    store: Box<MicStore>,
    window: Box<Window>,
    lead: Lead,
    pcm: Box<MonoPcm>,
    decoded_20ms: Box<[f32; MIC_FRAME_SAMPLES]>,
    decoded_10ms: Box<[f32; MIC_10MS_FRAME_SAMPLES]>,
    frame_codec: MicCodec,
    mode: Mode,
    stream: Option<Stream>,
    next: u32,
    is_started: bool,
    is_silent: bool,
    concealed_ms_run: u32,
    last_was_pause: bool,
    was_gated_off: bool,
    seen_flush_epoch: u64,
    fade_steps: u16,
    fade_target: u16,
    burst_skipped: bool,
    last_pcm: f32,
    crossfade_from: f32,
    crossfade_left: usize,
    clock: u64,
    next_output_us: Option<i64>,
    above_since: Option<u64>,
    above_fast_since: Option<u64>,
    last_slip: Option<u64>,
    pending: Option<Slip>,
    pending_urgent: bool,
    slip_defer_count: u8,
    raise: Option<(i64, i64)>,
    smoothed_target_us: i64,
    stats: MicBufferStats,
}

impl MicBuffer {
    pub fn new(consumer: MicConsumer, decoder: MicDecoder, target: MicPlayoutTarget) -> Self {
        Self {
            consumer,
            decoder,
            target,
            shared: Arc::new(MicShared::new()),
            store: MicStore::new(),
            window: Window::new(),
            lead: Lead::new(),
            pcm: Box::new(MonoPcm {
                samples: [0.0; slip::LONGEST],
                len: 0,
                played: 0,
                capture_us: 0,
                span_us: MicCodec::OpusMono20ms.frame_us(),
            }),
            decoded_20ms: Box::new([0.0; MIC_FRAME_SAMPLES]),
            decoded_10ms: Box::new([0.0; MIC_10MS_FRAME_SAMPLES]),
            frame_codec: MicCodec::OpusMono20ms,
            mode: Mode::Waiting,
            stream: None,
            next: 0,
            is_started: false,
            is_silent: true,
            concealed_ms_run: 0,
            last_was_pause: false,
            was_gated_off: false,
            seen_flush_epoch: 0,
            fade_steps: 0,
            fade_target: 0,
            burst_skipped: false,
            last_pcm: 0.0,
            crossfade_from: 0.0,
            crossfade_left: 0,
            clock: 0,
            next_output_us: None,
            above_since: None,
            above_fast_since: None,
            last_slip: None,
            pending: None,
            pending_urgent: false,
            slip_defer_count: 0,
            raise: None,
            smoothed_target_us: target.start_us(),
            stats: MicBufferStats::default(),
        }
    }

    pub fn control(&self) -> MicControl {
        MicControl {
            shared: Arc::clone(&self.shared),
        }
    }

    pub fn stats(&self) -> MicBufferStats {
        self.shared.load()
    }

    /// Fills `out` (48 kHz mono `f32` samples) without locking or allocating.
    pub fn render_into(&mut self, out: &mut [f32], output_time_us: i64) {
        let muted = self.shared.muted.load(Ordering::Acquire);
        let active = self.shared.active.load(Ordering::Acquire);
        let gated_off = muted || !active;
        let flush_epoch = self.shared.flush_epoch.load(Ordering::Acquire);
        let did_flush = flush_epoch != self.seen_flush_epoch;
        if did_flush {
            self.seen_flush_epoch = flush_epoch;
            self.flush_now();
        }

        self.follow_device(output_time_us, out.len());
        self.lead.roll(self.clock);

        if gated_off {
            if !self.was_gated_off {
                self.was_gated_off = true;
                self.fade_target = 0;
                if !did_flush {
                    self.flush_queues_for_gate();
                }
            } else {
                // Discard any late arrivals while gated off so nothing stale survives until unmute.
                self.stats.dropped += self.consumer.drain_all();
            }
            for sample in out.iter_mut() {
                if self.fade_steps > 0 {
                    let raw = if self.pcm.played < self.pcm.len {
                        let s = self.pcm.samples[self.pcm.played];
                        self.pcm.played += 1;
                        s
                    } else {
                        self.last_pcm
                    };
                    self.fade_steps -= 1;
                    let gain = f32::from(self.fade_steps) / f32::from(RAMP_STEPS);
                    let v = raw * gain;
                    *sample = if self.fade_steps == 0 || v == 0.0 || !v.is_finite() {
                        0.0
                    } else {
                        v
                    };
                    self.last_pcm = raw;
                    if self.fade_steps == 0 {
                        self.pcm.played = self.pcm.len;
                        self.last_pcm = 0.0;
                    }
                } else {
                    *sample = 0.0;
                }
                self.clock += 1;
            }
            self.stats.current_delay_us = 0;
            self.stats.output_minus_capture_us = None;
            self.shared.store(&self.stats);
            return;
        }

        if self.was_gated_off {
            self.was_gated_off = false;
            self.clear_pcm_state();
        }

        self.take_arrivals(output_time_us);
        self.window.refresh();
        self.plan(output_time_us, out.len());

        for sample in out.iter_mut() {
            if self.pcm.played >= self.pcm.len {
                self.produce();
            }
            let mut value = self.pcm.samples[self.pcm.played];
            self.pcm.played += 1;
            if self.crossfade_left > 0 {
                let old_gain = (self.crossfade_left - 1) as f32 / RAMP_SAMPLES as f32;
                let new_gain = 1.0 - old_gain;
                value = self.crossfade_from * old_gain + value * new_gain;
                self.crossfade_left -= 1;
            }
            let gain = self.next_fade();
            self.last_pcm = value;
            let scaled = value * gain;
            *sample = if scaled == 0.0 || !scaled.is_finite() {
                0.0
            } else {
                scaled
            };
            self.clock += 1;
        }
        self.shared.store(&self.stats);
    }

    fn flush_queues_for_gate(&mut self) {
        self.stats.dropped += self.consumer.drain_all();
        self.stats.dropped += self.store.clear();
        let _ = self.decoder.reset();
        self.stream = None;
        self.is_started = false;
        self.mode = Mode::Waiting;
        self.is_silent = true;
        self.concealed_ms_run = 0;
        self.last_was_pause = false;
        self.burst_skipped = false;
        self.crossfade_left = 0;
        self.above_since = None;
        self.above_fast_since = None;
        self.pending = None;
        self.pending_urgent = false;
        self.slip_defer_count = 0;
        self.stats.flushes += 1;
    }

    fn clear_pcm_state(&mut self) {
        self.pcm.len = 0;
        self.pcm.played = 0;
        self.last_pcm = 0.0;
        self.fade_steps = 0;
        self.fade_target = 0;
    }

    fn flush_now(&mut self) {
        self.flush_queues_for_gate();
        self.clear_pcm_state();
    }

    fn follow_device(&mut self, output_time_us: i64, samples: usize) {
        let expected = self.next_output_us;
        self.next_output_us = Some(output_time_us.saturating_add(samples_us(samples)));
        let Some(expected) = expected else {
            return;
        };
        let moved = output_time_us.abs_diff(expected);
        if moved <= STEP_US.unsigned_abs() {
            return;
        }
        self.lead = Lead::new();
        self.above_since = None;
        self.above_fast_since = None;
        if moved <= BURST_US.unsigned_abs() {
            return;
        }
        if self.mode == Mode::Playing {
            self.mode = Mode::Waiting;
            self.burst_skipped = false;
            self.crossfade_left = 0;
            self.fade_target = 0;
            self.is_silent = true;
        }
    }

    fn take_arrivals(&mut self, output_time_us: i64) {
        let mut newest_arrival: Option<i64> = None;
        for _ in 0..QUEUE_FRAMES {
            let Some(frame) = self.consumer.pop() else {
                break;
            };
            newest_arrival =
                Some(newest_arrival.map_or(frame.arrival_us, |at| at.max(frame.arrival_us)));
            self.ingest(&frame);
        }
        if let Some(arrival_us) = newest_arrival {
            self.lead.note(output_time_us.saturating_sub(arrival_us));
        }
    }

    fn ingest(&mut self, frame: &MicQueuedFrame) {
        self.window.add(frame.arrival_us, frame.capture_us);
        if !frame.redundant {
            self.stats.received += 1;
        }
        let is_new_stream = self.stream.is_some_and(|stream| {
            !is_after(frame.seq, stream.newest) && frame.capture_us > stream.capture_us
        });
        if is_new_stream {
            self.begin_stream();
        }
        if self.stream.is_none() {
            self.next = frame.seq;
            self.is_started = false;
        } else if is_after(self.next, frame.seq) {
            let reaches = self
                .store
                .last(self.next)
                .is_none_or(|last| last.wrapping_sub(frame.seq) < STORE_FRAMES);
            let next_is_reset = self
                .store
                .get(self.next)
                .is_some_and(|next_frame| next_frame.flags.reset);
            if self.is_started || !reaches || next_is_reset {
                self.stats.late += 1;
                return;
            }
            self.next = frame.seq;
        }
        let ahead = frame.seq.wrapping_sub(self.next);
        if ahead >= STORE_FRAMES {
            self.skip(ahead - (STORE_FRAMES - 1));
        }
        let stream = self.stream.get_or_insert(Stream {
            newest: frame.seq,
            capture_us: frame.capture_us,
        });
        if is_after(frame.seq, stream.newest) {
            stream.newest = frame.seq;
        }
        stream.capture_us = stream.capture_us.max(frame.capture_us);
        if frame.flags.pause {
            self.ingest_pause(frame);
        } else {
            self.store.put(frame);
        }
    }

    fn ingest_pause(&mut self, frame: &MicQueuedFrame) {
        let before = frame.seq.wrapping_sub(self.next);
        let scan = before.min(STORE_FRAMES);
        // Walk chronological slots in `self.next..frame.seq`: if the latest state before
        // `frame.seq` is already paused, treat this as a redundant trailing pause packet without
        // disturbing buffered fast-resume frames (`seq > frame.seq`) or counting lost slots.
        let mut pause_already_active = self.last_was_pause;
        for off in 0..scan {
            if let Some(held) = self.store.get(self.next.wrapping_add(off)) {
                pause_already_active = held.flags.pause;
            }
        }
        if pause_already_active {
            if self.last_was_pause {
                let after_pause = frame.seq.wrapping_add(1);
                if is_after(after_pause, self.next) {
                    let skipped = self
                        .store
                        .skip(self.next, after_pause.wrapping_sub(self.next));
                    self.stats.dropped += skipped.held;
                    self.next = after_pause;
                }
            }
            return;
        }
        // New pause event: flush only pre-pause queued frames strictly before `frame.seq`,
        // leaving any fast-resume frames with `seq > frame.seq` intact.
        if before > 0 {
            let skipped = self.store.skip(self.next, before);
            self.stats.dropped += skipped.held;
            self.next = frame.seq;
        }
        if self.mode == Mode::Waiting && self.is_silent {
            self.last_was_pause = true;
            self.is_started = true;
            self.next = frame.seq.wrapping_add(1);
            return;
        }
        self.fade_target = 0;
        self.slip_defer_count = 0;
        self.store.put(frame);
    }

    fn begin_stream(&mut self) {
        self.stats.dropped += self.store.clear();
        self.stream = None;
        self.is_started = false;
        self.mode = Mode::Waiting;
        self.is_silent = true;
        self.burst_skipped = false;
        self.crossfade_left = 0;
        self.last_pcm = 0.0;
        self.last_was_pause = false;
        self.above_since = None;
        self.above_fast_since = None;
        self.slip_defer_count = 0;
        self.smoothed_target_us = self.raw_target_us();
    }

    fn skip(&mut self, count: u32) {
        if count > 0 && self.mode == Mode::Playing && !self.is_silent {
            self.burst_skipped = true;
        }
        let skipped = self.store.skip(self.next, count);
        self.stats.dropped += skipped.held;
        if self.is_started && !self.last_was_pause {
            self.stats.lost += skipped.missing;
        }
        self.next = self.next.wrapping_add(count);
    }

    fn raw_target_us(&self) -> i64 {
        let now = self.window.now_us();
        let raised = match self.raise {
            Some((value, until)) if now.is_some_and(|now| now < until) => value,
            _ => 0,
        };
        self.window
            .wanted_us(self.target.start_us())
            .max(raised)
            .clamp(self.target.min_us(), self.target.max_us())
    }

    fn update_target(&mut self, samples: usize) -> i64 {
        let raw = self.raw_target_us();
        if raw >= self.smoothed_target_us {
            self.smoothed_target_us = raw;
        } else {
            let max_drop = (samples as i64 * TARGET_DECAY_US_PER_SEC) / i64::from(SAMPLE_RATE);
            self.smoothed_target_us = self
                .smoothed_target_us
                .saturating_sub(max_drop.max(1))
                .max(raw);
        }
        self.smoothed_target_us
    }

    fn raise_target(&mut self) {
        if let Some(now) = self.window.now_us() {
            let value = self
                .smoothed_target_us
                .max(self.raw_target_us())
                .saturating_add(RAISE_US)
                .clamp(self.target.min_us(), self.target.max_us());
            self.smoothed_target_us = value;
            self.raise = Some((value, now.saturating_add(RAISE_HOLD_US)));
        }
    }

    fn plan(&mut self, output_time_us: i64, samples: usize) {
        self.pending = None;
        self.pending_urgent = false;
        self.stats.output_minus_capture_us = None;
        let target = self.update_target(samples);
        self.stats.target_delay_us = clamp_u32(target);
        let (Some(min_transit), Some(lead)) = (self.window.min_transit_us(), self.lead.get())
        else {
            self.stats.current_delay_us = 0;
            return;
        };
        let call_end_us = output_time_us
            .saturating_sub(lead)
            .saturating_sub(samples_us(samples));
        let level_from = |capture_us: i64| {
            call_end_us
                .saturating_sub(capture_us)
                .saturating_sub(min_transit)
        };
        let level = match self.mode {
            Mode::Playing => {
                let frame_us = self.frame_codec.frame_us();
                let level = level_from(self.pcm.next_capture_us());
                let held = held_us(&self.store, self.next, frame_us) + self.pcm.remaining_us();
                let (drop, dropped_us) = burst(
                    &self.store,
                    self.next,
                    level,
                    held,
                    target,
                    self.target.held_max_us(),
                    frame_us,
                );
                self.skip(drop);
                let level = level.saturating_sub(dropped_us);
                self.plan_slip(level, target);
                level
            }
            Mode::Waiting => {
                self.above_since = None;
                self.above_fast_since = None;
                let Some(mut first) = self.store.first(self.next) else {
                    self.stats.current_delay_us = 0;
                    return;
                };
                let frame_us = self
                    .store
                    .get(first)
                    .map_or(MicCodec::OpusMono20ms.frame_us(), MicQueuedFrame::frame_us);
                let mut level = level_from(capture_of(&self.store, first));
                let held = held_us(&self.store, first, frame_us);
                let (drop, _) = burst(
                    &self.store,
                    first,
                    level,
                    held,
                    target,
                    self.target.held_max_us(),
                    frame_us,
                );
                if drop > 0 {
                    self.skip(first.wrapping_sub(self.next).wrapping_add(drop));
                    let Some(seq) = self.store.first(self.next) else {
                        self.stats.current_delay_us = 0;
                        return;
                    };
                    first = seq;
                    level = level_from(capture_of(&self.store, first));
                }
                if level >= target {
                    self.restart(first);
                }
                level
            }
        };
        self.stats.current_delay_us = clamp_u32(level);
        self.stats.output_minus_capture_us = (self.mode == Mode::Playing)
            .then(|| output_time_us.saturating_sub(self.pcm.next_capture_us()));
    }

    fn plan_slip(&mut self, level: i64, target: i64) {
        if level > target + ABOVE_US {
            self.above_since.get_or_insert(self.clock);
        } else {
            self.above_since = None;
        }
        if level > target + FAST_DRAIN_ABOVE_US {
            self.above_fast_since.get_or_insert(self.clock);
        } else {
            self.above_fast_since = None;
        }
        let may_slip = self
            .last_slip
            .is_none_or(|at| self.clock - at >= SLIP_GAP_SAMPLES);
        let held_above = self
            .above_since
            .is_some_and(|since| self.clock - since >= SECOND_SAMPLES)
            || self
                .above_fast_since
                .is_some_and(|since| self.clock - since >= DRAIN_HOLD_SAMPLES);
        self.pending = match (may_slip, level < target, held_above) {
            (false, _, _) => None,
            (true, true, _) => Some(Slip::Repeat),
            (true, false, true) => Some(Slip::Remove),
            (true, false, false) => None,
        };
        self.pending_urgent = level.abs_diff(target) > URGENT_SLIP_US as u64;
    }

    fn restart(&mut self, first: u32) {
        if self.is_started && !self.last_was_pause {
            self.stats.lost += u64::from(first.wrapping_sub(self.next));
        }
        let (codec, capture_us) = match self.store.get(first) {
            Some(frame) => (frame.codec, frame.capture_us),
            None => (MicCodec::OpusMono20ms, 0),
        };
        let frame_us = codec.frame_us();
        let frame_len = codec.frame_len();
        self.next = first;
        self.mode = Mode::Playing;
        self.frame_codec = codec;
        self.pcm.capture_us = capture_us.saturating_sub(frame_us);
        self.pcm.span_us = frame_us;
        self.pcm.len = frame_len;
        self.pcm.played = frame_len;
        self.above_since = None;
        self.above_fast_since = None;
        self.burst_skipped = false;
        self.crossfade_left = 0;
        self.slip_defer_count = 0;
    }

    fn produce(&mut self) {
        let follows = self.pcm.capture_us.saturating_add(self.pcm.span_us);
        if self.mode == Mode::Waiting {
            self.conceal(follows);
            return;
        }
        if let Some(frame) = self.store.take(self.next) {
            self.next = self.next.wrapping_add(1);
            self.is_started = true;
            self.decode(&frame);
        } else if self.last_was_pause {
            self.mode = Mode::Waiting;
            self.is_silent = true;
            self.conceal(follows);
        } else if self.store.held() > 0 {
            if self.try_recover_lbrr_fec() {
                return;
            }
            self.stats.lost += 1;
            self.next = self.next.wrapping_add(1);
            self.is_started = true;
            self.conceal(follows);
        } else {
            self.stats.underruns += 1;
            self.raise_target();
            self.mode = Mode::Waiting;
            self.conceal(follows);
        }
    }

    fn try_recover_lbrr_fec(&mut self) -> bool {
        if self.is_silent {
            return false;
        }
        let Some(next) = self.store.get(self.next.wrapping_add(1)).copied() else {
            return false;
        };
        if next.flags.reset || !packet_has_lbrr(next.frame()) {
            return false;
        }
        let recovered = match next.codec {
            MicCodec::OpusMono20ms => self
                .decoder
                .decode_20ms_fec(next.frame(), &mut self.decoded_20ms),
            MicCodec::OpusMono10ms => self
                .decoder
                .decode_10ms_fec(next.frame(), &mut self.decoded_10ms),
        };
        if recovered.is_err() {
            return false;
        }
        let slip = self.pending.take();
        if std::mem::take(&mut self.burst_skipped) {
            self.crossfade_from = self.last_pcm;
            self.crossfade_left = RAMP_SAMPLES;
        }
        let recovered_capture_us = next.capture_us.saturating_sub(next.codec.frame_us());
        self.frame_codec = next.codec;
        self.next = self.next.wrapping_add(1);
        self.is_started = true;
        self.concealed_ms_run = 0;
        self.fade_target = RAMP_STEPS;
        self.stats.recovered += 1;
        self.load_pcm(next.codec, slip, recovered_capture_us);
        true
    }

    fn decode(&mut self, frame: &MicQueuedFrame) {
        let slip = self.pending.take();
        let had_burst_skip = std::mem::take(&mut self.burst_skipped);
        self.frame_codec = frame.codec;
        let was_silent = self.is_silent;
        let reset = if was_silent || frame.flags.reset {
            self.decoder.reset()
        } else {
            Ok(())
        };
        let decoded = reset.and_then(|()| match frame.codec {
            MicCodec::OpusMono20ms => self
                .decoder
                .decode_20ms(Some(frame.frame()), &mut self.decoded_20ms),
            MicCodec::OpusMono10ms => self
                .decoder
                .decode_10ms(Some(frame.frame()), &mut self.decoded_10ms),
        });
        if decoded.is_err() {
            self.burst_skipped = had_burst_skip;
            self.stats.rejected += 1;
            self.conceal(frame.capture_us);
            return;
        }
        if was_silent {
            self.fade_steps = 0;
            self.crossfade_left = 0;
        } else if had_burst_skip {
            self.crossfade_from = self.last_pcm;
            self.crossfade_left = RAMP_SAMPLES;
        }
        self.is_silent = false;
        self.concealed_ms_run = 0;
        if frame.redundant {
            self.stats.recovered += 1;
        }
        if frame.flags.pause {
            self.fade_target = 0;
            self.last_was_pause = true;
            self.slip_defer_count = 0;
            self.load_pcm(frame.codec, None, frame.capture_us);
        } else {
            self.fade_target = RAMP_STEPS;
            self.last_was_pause = false;
            self.load_pcm(frame.codec, slip, frame.capture_us);
        }
    }

    fn conceal(&mut self, capture_us: i64) {
        let frame_ms = self.frame_codec.frame_ms();
        let may_conceal = !self.is_silent && self.concealed_ms_run < AUDIO_CONCEAL_MAX_MS;
        let concealed = may_conceal
            && match self.frame_codec {
                MicCodec::OpusMono20ms => self
                    .decoder
                    .decode_20ms(None, &mut self.decoded_20ms)
                    .is_ok(),
                MicCodec::OpusMono10ms => self
                    .decoder
                    .decode_10ms(None, &mut self.decoded_10ms)
                    .is_ok(),
            };
        if concealed {
            self.stats.concealed_ms += u64::from(frame_ms);
            self.concealed_ms_run = self.concealed_ms_run.saturating_add(frame_ms);
            if self.concealed_ms_run >= AUDIO_CONCEAL_MAX_MS {
                self.fade_target = 0;
                self.is_silent = true;
            }
        } else {
            match self.frame_codec {
                MicCodec::OpusMono20ms => self.decoded_20ms.fill(0.0),
                MicCodec::OpusMono10ms => self.decoded_10ms.fill(0.0),
            }
            self.is_silent = true;
            self.fade_steps = 0;
            self.fade_target = 0;
        }
        self.load_pcm(self.frame_codec, None, capture_us);
    }

    fn load_pcm(&mut self, codec: MicCodec, slip: Option<Slip>, capture_us: i64) {
        let (src, frame_len, span_us): (&[f32], usize, i64) = match codec {
            MicCodec::OpusMono20ms => (&self.decoded_20ms[..], MIC_FRAME_LEN, codec.frame_us()),
            MicCodec::OpusMono10ms => {
                (&self.decoded_10ms[..], MIC_10MS_FRAME_LEN, codec.frame_us())
            }
        };
        // Bias clock-drift slips toward low-energy pauses (< -40 dBFS) to avoid mid-syllable edits.
        let apply_slip = match slip {
            Some(s) => {
                let quiet = slip::rms_mono(src) <= LOW_ENERGY_RMS;
                if quiet || self.pending_urgent || self.slip_defer_count >= SLIP_VOICE_DEFER_MAX {
                    self.slip_defer_count = 0;
                    Some(s)
                } else {
                    self.slip_defer_count = self.slip_defer_count.saturating_add(1);
                    None
                }
            }
            None => {
                self.slip_defer_count = 0;
                None
            }
        };
        self.pcm.len = match apply_slip {
            None => {
                self.pcm.samples[..src.len()].copy_from_slice(src);
                frame_len
            }
            Some(slip) => slip::apply_mono(slip, src, frame_len, &mut self.pcm.samples),
        };
        self.pcm.played = 0;
        self.pcm.capture_us = capture_us;
        self.pcm.span_us = span_us;
        if apply_slip.is_some() {
            self.stats.slips += 1;
            self.last_slip = Some(self.clock);
        }
    }

    fn next_fade(&mut self) -> f32 {
        if self.fade_steps < self.fade_target {
            self.fade_steps += 1;
        } else if self.fade_steps > self.fade_target {
            self.fade_steps -= 1;
        }
        f32::from(self.fade_steps) / f32::from(RAMP_STEPS)
    }
}

/// Real-time pull for the host virtual microphone sink: fills `out` with 48 kHz mono `f32`.
pub fn render_mic(buffer: &mut MicBuffer, out: &mut [f32], output_time_us: i64) -> usize {
    buffer.render_into(out, output_time_us);
    out.len()
}

fn capture_of(store: &MicStore, seq: u32) -> i64 {
    store.get(seq).map_or(0, |frame| frame.capture_us)
}

fn held_us(store: &MicStore, from: u32, fallback_frame_us: i64) -> i64 {
    let Some(last) = store.last(from) else {
        return 0;
    };
    let count = last.wrapping_sub(from) + 1;
    let mut total = 0i64;
    let mut slot_us = fallback_frame_us;
    for offset in 0..count.min(STORE_FRAMES) {
        let seq = from.wrapping_add(offset);
        if let Some(frame) = store.get(seq) {
            slot_us = frame.frame_us();
        }
        total = total.saturating_add(slot_us);
    }
    total
}

fn burst(
    store: &MicStore,
    from: u32,
    level: i64,
    held: i64,
    target: i64,
    held_max: i64,
    fallback_frame_us: i64,
) -> (u32, i64) {
    let over = level.saturating_sub(target);
    let excess_held = held.saturating_sub(held_max);
    if over <= BURST_US && excess_held <= 0 {
        return (0, 0);
    }
    let mut drop = 0u32;
    let mut dropped_us = 0i64;
    let mut slot_us = fallback_frame_us;
    while drop < STORE_FRAMES {
        let seq = from.wrapping_add(drop);
        if let Some(frame) = store.get(seq) {
            slot_us = frame.frame_us();
        }
        let needs_for_limit = dropped_us < excess_held;
        let fits_for_target = over > 0 && dropped_us.saturating_add(slot_us) <= over;
        if !needs_for_limit && !fits_for_target {
            break;
        }
        dropped_us = dropped_us.saturating_add(slot_us);
        drop += 1;
    }
    (drop, dropped_us)
}

fn clamp_u32(value: i64) -> u32 {
    value.clamp(0, i64::from(u32::MAX)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MIC_FRAME_MS;
    use std::f64::consts::TAU;

    fn voice_tone_20ms(seq: u32, hz: f64, amplitude: f64) -> [i16; MIC_FRAME_SAMPLES] {
        let first = seq as usize * MIC_FRAME_LEN;
        std::array::from_fn(|i| {
            let t = (first + i) as f64 / f64::from(SAMPLE_RATE);
            let s = (TAU * hz * t).sin() + 0.35 * (TAU * hz * 2.0 * t).sin();
            (s * amplitude).clamp(-32767.0, 32767.0).round() as i16
        })
    }

    #[test]
    fn mic_encoder_cbr_lbrr_pause_resume_and_redundancy_contract() {
        let mut enc = MicEncoder::new().expect("mic encoder");
        assert_eq!(enc.codec(), MicCodec::OpusMono20ms);
        assert_eq!(enc.bitrate_bps(), 32_000);
        assert!(!enc.dtx());

        let mut wire = [0u8; BODY_MAX_LEN];
        let mut packets = Vec::new();
        for seq in 0..8u32 {
            let pcm = voice_tone_20ms(seq, 420.0, 14_000.0);
            let len = enc
                .encode_packet(&pcm, i64::from(seq) * 20_000, 0.0, &mut wire)
                .unwrap()
                .expect("active packet");
            let (body, codec) = decode_mic_body(&wire[..len], false).unwrap();
            assert_eq!(codec, MicCodec::OpusMono20ms);
            assert_eq!(body.seq, seq);
            assert_eq!(body.flags.reset, seq == 0);
            assert!(!body.flags.pause);
            // 32 kbps CBR * 20 ms = 80 bytes per frame.
            assert_eq!(body.primary.len(), 80, "CBR frame size at 32 kbps");
            assert!(body.redundant.is_empty(), "lossless path skips redundancy");
            assert_eq!(
                opus::packet::get_nb_channels(body.primary).unwrap(),
                Channels::Mono
            );
            packets.push(body.primary.to_vec());
        }

        // Verify libopus 1.6.1 embeds real SILK/Hybrid LBRR FEC at 32 kbps CBR Superwideband.
        assert!(
            (packets[5][0] >> 3) < 16,
            "expected SILK/Hybrid TOC config < 16, got {}",
            packets[5][0] >> 3
        );
        assert!(
            packet_has_lbrr(&packets[5]),
            "32 kbps CBR mono VoIP packet must carry in-band LBRR FEC"
        );

        // Conditional redundancy activates at p_level >= 1% (including realistic OS timestamp drift)
        // and on `note_send_failed()`, then clears automatically on the following clean frame.
        let pcm8 = voice_tone_20ms(8, 420.0, 14_000.0);
        let len8 = enc
            .encode_packet(&pcm8, 8 * 20_000 + 250, 0.01, &mut wire)
            .unwrap()
            .unwrap();
        let (body8, _) = decode_mic_body(&wire[..len8], false).unwrap();
        assert_eq!(body8.redundant.len(), 80);

        enc.note_send_failed();
        let len_retry = enc
            .encode_packet(
                &voice_tone_20ms(9, 420.0, 14_000.0),
                9 * 20_000 + 250,
                0.0,
                &mut wire,
            )
            .unwrap()
            .unwrap();
        let (body_retry, _) = decode_mic_body(&wire[..len_retry], false).unwrap();
        assert_eq!(
            body_retry.redundant.len(),
            80,
            "note_send_failed must attach seq - 1 redundancy"
        );

        // Dynamic bitrate steps down to 16 kbps (40 B) and up to 40 kbps (100 B) continuously,
        // and lossless packets after send failure omit redundancy again.
        enc.set_bitrate(16_000).unwrap();
        let len9 = enc
            .encode_packet(
                &voice_tone_20ms(10, 420.0, 14_000.0),
                10 * 20_000 + 250,
                0.0,
                &mut wire,
            )
            .unwrap()
            .unwrap();
        let (body9, _) = decode_mic_body(&wire[..len9], false).unwrap();
        assert_eq!(body9.primary.len(), 40);
        assert!(body9.redundant.is_empty());

        enc.set_bitrate(48_000).unwrap();
        assert_eq!(enc.bitrate_bps(), 40_000, "20 ms mono clamps at 40 kbps");
        let len10 = enc
            .encode_packet(
                &voice_tone_20ms(11, 420.0, 14_000.0),
                11 * 20_000 + 250,
                0.0,
                &mut wire,
            )
            .unwrap()
            .unwrap();
        let (body10, _) = decode_mic_body(&wire[..len10], false).unwrap();
        assert_eq!(body10.primary.len(), 100);

        // 10 ms mono allows up to 48 kbps CBR (60 B/frame) per spec §2.1.
        let mut enc10 = MicEncoder::with_codec(MicCodec::OpusMono10ms).unwrap();
        enc10.set_bitrate(48_000).unwrap();
        assert_eq!(enc10.bitrate_bps(), 48_000);
        let len_10ms = enc10
            .encode_packet(&[0i16; MIC_10MS_FRAME_SAMPLES], 0, 0.0, &mut wire)
            .unwrap()
            .unwrap();
        let (body_10ms, codec_10ms) = decode_mic_body(&wire[..len_10ms], true).unwrap();
        assert_eq!(codec_10ms, MicCodec::OpusMono10ms);
        assert_eq!(body_10ms.primary.len(), 60);

        // Pause emits exactly 3 FLAG_PAUSE packets with no stale redundancy, then returns None.
        enc.set_paused(true);
        for p in 0..3u32 {
            let len = enc
                .encode_packet(
                    &voice_tone_20ms(12 + p, 420.0, 14_000.0),
                    i64::from(12 + p) * 20_000,
                    0.05,
                    &mut wire,
                )
                .unwrap()
                .expect("pause packet");
            let (body, _) = decode_mic_body(&wire[..len], false).unwrap();
            assert!(body.flags.pause);
            assert!(body.redundant.is_empty());
        }
        assert_eq!(
            enc.encode_packet(
                &voice_tone_20ms(15, 420.0, 14_000.0),
                15 * 20_000,
                0.05,
                &mut wire
            )
            .unwrap(),
            None
        );

        // Resume resets libopus, sets FLAG_RESET, and carries no pre-pause redundant audio.
        enc.set_paused(false);
        let len_res = enc
            .encode_packet(
                &voice_tone_20ms(16, 420.0, 14_000.0),
                16 * 20_000,
                0.05,
                &mut wire,
            )
            .unwrap()
            .unwrap();
        let (body_res, _) = decode_mic_body(&wire[..len_res], false).unwrap();
        assert!(body_res.flags.reset);
        assert!(!body_res.flags.pause);
        assert!(body_res.redundant.is_empty());

        // DTX toggles cleanly without breaking encoding.
        enc.set_dtx(true).unwrap();
        assert!(enc.dtx());
        assert!(enc
            .encode_packet(&[0i16; MIC_FRAME_SAMPLES], 17 * 20_000, 0.0, &mut wire)
            .unwrap()
            .is_some());
    }

    #[test]
    fn mic_buffer_recovers_loss_via_lbrr_and_enforces_mute_ramp_flush_and_plc_cap() {
        let mut enc = MicEncoder::new().unwrap();
        enc.set_packet_loss_perc(20).unwrap();
        let (mut prod, cons) = mic_queue();
        let mut buf = MicBuffer::new(cons, MicDecoder::new().unwrap(), MicPlayoutTarget::lan());
        let ctrl = buf.control();

        let mut packets = Vec::new();
        let mut wire = [0u8; BODY_MAX_LEN];
        for seq in 0..14u32 {
            let pcm = voice_tone_20ms(seq, 440.0, 16_000.0);
            let len = enc
                .encode_packet(&pcm, i64::from(seq) * 20_000, 0.0, &mut wire)
                .unwrap()
                .unwrap();
            packets.push((seq, i64::from(seq) * 20_000, wire[..len].to_vec()));
        }

        // Drop seq 6 while feeding seq 0..13 with 40 ms lead: seq 6 must recover via LBRR from seq 7.
        let mut out = [0.0f32; MIC_10MS_FRAME_SAMPLES];
        for &(seq, cap, ref bytes) in &packets {
            if seq != 6 {
                prod.push_encoded(bytes, false, cap).unwrap();
            }
            for half in 0..2 {
                render_mic(&mut buf, &mut out, cap + half * 10_000 + 40_000);
            }
        }
        let stats = ctrl.stats();
        assert_eq!(stats.recovered, 1, "seq 6 must recover via LBRR: {stats:?}");
        assert_eq!(
            stats.lost, 0,
            "LBRR recovery must not count lost: {stats:?}"
        );
        assert_eq!(stats.concealed_ms, 0);

        // Queue several fresh frames and then atomically mute: must ramp to exact 0.0f within 5 ms
        // (240 samples), flush queued frames, and emit exact 0.0f thereafter with zero stale leak
        // after unmuting.
        for seq in 14..18u32 {
            let pcm = voice_tone_20ms(seq, 880.0, 16_000.0);
            let len = enc
                .encode_packet(&pcm, i64::from(seq) * 20_000, 0.0, &mut wire)
                .unwrap()
                .unwrap();
            prod.push_encoded(&wire[..len], false, i64::from(seq) * 20_000)
                .unwrap();
        }
        ctrl.set_muted(true);
        let mut mute_block = [99.0f32; MIC_10MS_FRAME_SAMPLES];
        render_mic(&mut buf, &mut mute_block, 14 * 20_000 + 40_000);
        // After the 5 ms (240 sample) fade-out ramp, every sample must be bit-for-bit exact +0.0f.
        for (i, &s) in mute_block[RAMP_SAMPLES..].iter().enumerate() {
            assert_eq!(
                s.to_bits(),
                0.0f32.to_bits(),
                "sample {} post-ramp nonzero",
                RAMP_SAMPLES + i
            );
        }
        let stats_muted = ctrl.stats();
        assert!(stats_muted.flushes >= 1);
        assert!(
            stats_muted.dropped >= 4,
            "queued frames must be flushed on mute"
        );

        // Unmute with no new frames pushed: must stay exact 0.0f (zero stale pre-mute audio).
        ctrl.set_muted(false);
        render_mic(&mut buf, &mut mute_block, 15 * 20_000 + 40_000);
        assert!(mute_block.iter().all(|&s| s.to_bits() == 0.0f32.to_bits()));

        // Verify PLC stops concealing at AUDIO_CONCEAL_MAX_MS (50 ms) and outputs exact 0.0f.
        let (mut prod2, cons2) = mic_queue();
        let mut buf2 = MicBuffer::new(cons2, MicDecoder::new().unwrap(), MicPlayoutTarget::lan());
        let mut enc2 = MicEncoder::new().unwrap();
        for seq in 0..5u32 {
            let pcm = voice_tone_20ms(seq, 500.0, 16_000.0);
            let len = enc2
                .encode_packet(&pcm, i64::from(seq) * 20_000, 0.0, &mut wire)
                .unwrap()
                .unwrap();
            prod2
                .push_encoded(&wire[..len], false, i64::from(seq) * 20_000)
                .unwrap();
            for half in 0..2 {
                render_mic(
                    &mut buf2,
                    &mut out,
                    i64::from(seq) * 20_000 + half * 10_000 + 40_000,
                );
            }
        }
        // Stop feeding packets for 200 ms -> PLC conceals at most 60 ms (3x20ms reaching >= 50ms) then exact zeros.
        for tick in 0..20i64 {
            render_mic(&mut buf2, &mut out, 5 * 20_000 + tick * 10_000 + 40_000);
        }
        let concealed = buf2.stats().concealed_ms;
        assert!(
            concealed >= u64::from(AUDIO_CONCEAL_MAX_MS)
                && concealed <= u64::from(AUDIO_CONCEAL_MAX_MS) + u64::from(MIC_FRAME_MS),
            "PLC must conceal up to cap without passing vacuously: {:?}",
            buf2.stats()
        );
        assert!(out.iter().all(|&s| s.to_bits() == 0.0f32.to_bits()));
    }

    #[test]
    fn mic_10ms_mode_pause_drain_and_clock_drift_slips() {
        let mut enc = MicEncoder::with_codec(MicCodec::OpusMono10ms).unwrap();
        let (mut prod, cons) = mic_queue();
        let mut buf = MicBuffer::new(cons, MicDecoder::new().unwrap(), MicPlayoutTarget::wan());
        let mut wire = [0u8; BODY_MAX_LEN];
        let mut out = [0.0f32; MIC_10MS_FRAME_SAMPLES];

        // Feed 2.5 s of 10 ms mono frames arriving 1% faster than device playout (simulating
        // viewer-vs-host clock drift) with alternating voiced and quiet frames so slips trigger
        // cleanly without burst hard-drops.
        for seq in 0..250u32 {
            let amp = if (seq / 10) % 2 == 0 { 12_000.0 } else { 0.0 };
            let pcm: [i16; MIC_10MS_FRAME_SAMPLES] = std::array::from_fn(|i| {
                let t = (seq as usize * MIC_10MS_FRAME_LEN + i) as f64 / f64::from(SAMPLE_RATE);
                ((TAU * 380.0 * t).sin() * amp).round() as i16
            });
            let cap = i64::from(seq) * 10_000;
            let len = enc
                .encode_packet(&pcm, cap, 0.0, &mut wire)
                .unwrap()
                .unwrap();
            let _ = prod.push_encoded(&wire[..len], true, cap);
            // Device clock runs ~1.5% slower (+150 us per 10 ms tick) so buffer delay grows and slips remove excess.
            let dev_time = i64::from(seq) * 10_150 + 35_000;
            render_mic(&mut buf, &mut out, dev_time);
        }
        let stats = buf.stats();
        assert!(
            stats.slips > 0,
            "clock drift should trigger crossfaded slips: {stats:?}"
        );
        assert_eq!(
            stats.underruns, 0,
            "no underruns on positive clock drift: {stats:?}"
        );

        // Send FLAG_PAUSE packets: buffer must drain cleanly to exact 0.0f with zero underruns.
        let underruns_before = stats.underruns;
        enc.set_paused(true);
        let silence = [0i16; MIC_10MS_FRAME_SAMPLES];
        for k in 0..3u32 {
            let cap = i64::from(250 + k) * 10_000;
            let len = enc
                .encode_packet(&silence, cap, 0.0, &mut wire)
                .unwrap()
                .unwrap();
            let _ = prod.push_encoded(&wire[..len], true, cap);
        }
        for tick in 0..10i64 {
            render_mic(&mut buf, &mut out, 250 * 10_150 + 35_000 + tick * 10_000);
        }
        assert_eq!(
            buf.stats().underruns,
            underruns_before,
            "pause drain must not count as underrun"
        );
        assert!(out.iter().all(|&s| s.to_bits() == 0.0f32.to_bits()));
    }

    #[test]
    fn mic_buffer_extreme_capture_us_and_malformed_opus_never_panic() {
        let mut enc = MicEncoder::new().unwrap();
        let (mut prod, cons) = mic_queue();
        let mut buf = MicBuffer::new(cons, MicDecoder::new().unwrap(), MicPlayoutTarget::lan());
        let mut wire = [0u8; BODY_MAX_LEN];
        let mut out = [0.0f32; MIC_10MS_FRAME_SAMPLES];

        // Start playing normal frames so `buf` is in `Mode::Playing`.
        for seq in 0..4u32 {
            let pcm = voice_tone_20ms(seq, 440.0, 14_000.0);
            let cap = i64::from(seq) * 20_000;
            let len = enc
                .encode_packet(&pcm, cap, 0.0, &mut wire)
                .unwrap()
                .unwrap();
            prod.push_encoded(&wire[..len], false, cap).unwrap();
            for half in 0..2 {
                render_mic(&mut buf, &mut out, cap + half * 10_000 + 40_000);
            }
        }
        // Keep one more valid frame buffered so `buf` stays in `Mode::Playing`.
        let len4 = enc
            .encode_packet(
                &voice_tone_20ms(4, 440.0, 14_000.0),
                4 * 20_000,
                0.0,
                &mut wire,
            )
            .unwrap()
            .unwrap();
        prod.push_encoded(&wire[..len4], false, 4 * 20_000).unwrap();

        // Replace all 1024 entries in `Window` with late frames carrying untrusted
        // `capture_us = i64::MIN` while `Mode::Playing` stays active, saturating `min_transit` to
        // `i64::MAX` and `level_from()` to `i64::MIN` inside `plan_slip()`.
        let mut raw_opus = [0u8; PRIMARY_MAX_LEN];
        let opus_len = enc
            .encode_raw(&voice_tone_20ms(99, 440.0, 14_000.0), &mut raw_opus)
            .unwrap();
        let mut one_sample = [0.0f32; 1];
        for batch in 0..35i64 {
            let arr_base = 80_000 + batch * 100;
            for j in 0..(QUEUE_FRAMES - 1) as i64 {
                let late_min = MicQueuedFrame::of(
                    0,
                    i64::MIN,
                    arr_base + j,
                    Flags {
                        reset: false,
                        pause: false,
                        point: BodyPoint::Full,
                    },
                    MicCodec::OpusMono20ms,
                    &raw_opus[..opus_len],
                );
                prod.push(&late_min).unwrap();
            }
            render_mic(&mut buf, &mut one_sample, arr_base + 40_000);
            assert!(one_sample[0].is_finite());
        }

        // Also verify malformed Opus payloads fail closed and `capture_us = i64::MAX` never panics.
        let (mut prod2, cons2) = mic_queue();
        let mut buf2 = MicBuffer::new(cons2, MicDecoder::new().unwrap(), MicPlayoutTarget::lan());
        let len0 = enc
            .encode_packet(&voice_tone_20ms(5, 440.0, 14_000.0), 0, 0.0, &mut wire)
            .unwrap()
            .unwrap();
        prod2.push_encoded(&wire[..len0], false, 0).unwrap();
        let corrupt = MicQueuedFrame::of(
            6,
            20_000,
            20_000,
            Flags {
                reset: false,
                pause: false,
                point: BodyPoint::Full,
            },
            MicCodec::OpusMono20ms,
            &[0xff, 0x00, 0xfe, 0x01],
        );
        prod2.push(&corrupt).unwrap();
        for tick in 0..8i64 {
            render_mic(&mut buf2, &mut out, tick * 10_000 + 40_000);
            assert!(out.iter().all(|s| s.is_finite()));
        }
        assert!(
            buf2.stats().rejected >= 1,
            "corrupt Opus frame must be rejected: {:?}",
            buf2.stats()
        );
        let max_cap = MicQueuedFrame::of(
            7,
            i64::MAX,
            120_000,
            Flags {
                reset: false,
                pause: false,
                point: BodyPoint::Full,
            },
            MicCodec::OpusMono20ms,
            &raw_opus[..opus_len],
        );
        prod2.push(&max_cap).unwrap();
        render_mic(&mut buf2, &mut out, 160_000);
        assert!(out.iter().all(|s| s.is_finite()));
    }

    #[test]
    fn mic_buffer_flag_pause_flushes_pre_pause_preserves_trailing_pause_and_fast_resume() {
        let mut enc = MicEncoder::new().unwrap();
        let (mut prod, cons) = mic_queue();
        let mut buf = MicBuffer::new(cons, MicDecoder::new().unwrap(), MicPlayoutTarget::lan());
        let mut wire = [0u8; BODY_MAX_LEN];
        let mut out = [0.0f32; MIC_10MS_FRAME_SAMPLES];

        // 1. Prime playback with seq 0..5.
        for seq in 0..5u32 {
            let cap = i64::from(seq) * 20_000;
            let len = enc
                .encode_packet(&voice_tone_20ms(seq, 440.0, 16_000.0), cap, 0.0, &mut wire)
                .unwrap()
                .unwrap();
            prod.push_encoded(&wire[..len], false, cap).unwrap();
            for half in 0..2 {
                render_mic(&mut buf, &mut out, cap + half * 10_000 + 40_000);
            }
        }
        assert_eq!(buf.stats().lost, 0);

        // 2. Queue 2 pre-pause speech frames (seq 5, 6), then enter pause (seq 7, 8, 9).
        // Deliver seq 5, 6, and pause seq 7 together; seq 8 is dropped on the wire; pause seq 9
        // arrives next callback, then resume seq 10 (FLAG_RESET) + seq 11.
        let mut encode_next = |seq: u32, enc: &mut MicEncoder| -> (i64, Vec<u8>) {
            let cap = i64::from(seq) * 20_000;
            let len = enc
                .encode_packet(&voice_tone_20ms(seq, 660.0, 16_000.0), cap, 0.0, &mut wire)
                .unwrap()
                .unwrap();
            (cap, wire[..len].to_vec())
        };
        let (cap5, pkt5) = encode_next(5, &mut enc);
        let (cap6, pkt6) = encode_next(6, &mut enc);
        enc.set_paused(true);
        let (cap7, pkt7) = encode_next(7, &mut enc);
        let (_cap8, _pkt8) = encode_next(8, &mut enc); // lost trailing pause packet
        let (cap9, pkt9) = encode_next(9, &mut enc);

        let dropped_before = buf.stats().dropped;
        prod.push_encoded(&pkt5, false, cap5).unwrap();
        prod.push_encoded(&pkt6, false, cap6).unwrap();
        prod.push_encoded(&pkt7, false, cap7).unwrap();
        for half in 0..2 {
            render_mic(&mut buf, &mut out, cap5 + half * 10_000 + 40_000);
        }
        assert!(
            buf.stats().dropped >= dropped_before + 2,
            "pre-pause queued frames seq 5 & 6 must be flushed on FLAG_PAUSE arrival: {:?}",
            buf.stats()
        );
        // Trailing pause packet 9 arrives with seq 8 missing: must stay exact 0.0f with zero PLC / lost.
        prod.push_encoded(&pkt9, false, cap9).unwrap();
        for tick in 0..4i64 {
            render_mic(&mut buf, &mut out, cap7 + tick * 10_000 + 40_000);
        }
        assert!(out.iter().all(|&s| s.to_bits() == 0.0f32.to_bits()));
        assert_eq!(
            buf.stats().lost,
            0,
            "dropped middle pause packet must not count as lost: {:?}",
            buf.stats()
        );
        assert_eq!(
            buf.stats().concealed_ms,
            0,
            "pause gap must not invoke PLC: {:?}",
            buf.stats()
        );
        assert_eq!(buf.stats().underruns, 0);

        // 3. Resume with seq 10 (FLAG_RESET) + seq 11..14, then test fast-resume in the SAME burst
        // as FLAG_PAUSE: pause seq 14, 15 + resume seq 16 (FLAG_RESET), 17 arrive in one jitter
        // burst (with causal arrival_us <= output_time_us).
        enc.set_paused(false);
        for seq in 10..14u32 {
            let (cap, pkt) = encode_next(seq, &mut enc);
            prod.push_encoded(&pkt, false, cap).unwrap();
            for half in 0..2 {
                render_mic(&mut buf, &mut out, cap + half * 10_000 + 40_000);
            }
        }
        assert_eq!(
            buf.stats().lost,
            0,
            "resuming after staggered pause must not count lost: {:?}",
            buf.stats()
        );

        enc.set_paused(true);
        let (cap14, pkt14) = encode_next(14, &mut enc);
        let (_cap15, pkt15) = encode_next(15, &mut enc);
        enc.set_paused(false);
        let (cap16, pkt16) = encode_next(16, &mut enc);
        // Encode seq 17 as silence so post-pause audio can ONLY come from fast-resume seq 16.
        let cap17 = 17 * 20_000;
        let len17 = enc
            .encode_packet(&[0i16; MIC_FRAME_SAMPLES], cap17, 0.0, &mut wire)
            .unwrap()
            .unwrap();
        let pkt17 = wire[..len17].to_vec();

        // Deliver pause seq 14, trailing pause seq 15, and fast-resume seq 16 (FLAG_RESET) in one
        // causal burst at `arrival = cap16`, then follow with silent seq 17.
        for pkt in [&pkt14, &pkt15, &pkt16] {
            prod.push_encoded(pkt, false, cap16).unwrap();
        }
        let mut saw_pause_silence = false;
        let mut resumed_peak = 0.0f32;
        for tick in 0..8i64 {
            if tick == 2 {
                prod.push_encoded(&pkt17, false, cap17).unwrap();
            }
            let out_us = cap14 + 40_000 + tick * 10_000;
            render_mic(&mut buf, &mut out, out_us.max(cap16 + 20_000));
            let peak = out.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
            if peak == 0.0 {
                saw_pause_silence = true;
            } else if saw_pause_silence {
                resumed_peak = resumed_peak.max(peak);
            }
        }
        assert!(
            saw_pause_silence && resumed_peak > 0.1,
            "fast-resume FLAG_RESET in same jitter burst as FLAG_PAUSE must play after pause silence (saw_silence={saw_pause_silence}, peak={resumed_peak})"
        );
        assert_eq!(
            buf.stats().lost,
            0,
            "fast-resume burst must not double-count lost: {:?}",
            buf.stats()
        );
        assert_eq!(buf.stats().underruns, 0);
    }

    #[test]
    fn mic_buffer_unmute_preserves_fresh_post_unmute_frames() {
        let mut enc = MicEncoder::new().unwrap();
        let (mut prod, cons) = mic_queue();
        let mut buf = MicBuffer::new(cons, MicDecoder::new().unwrap(), MicPlayoutTarget::lan());
        let ctrl = buf.control();
        let mut wire = [0u8; BODY_MAX_LEN];
        let mut out = [0.0f32; MIC_10MS_FRAME_SAMPLES];

        for seq in 0..4u32 {
            let cap = i64::from(seq) * 20_000;
            let len = enc
                .encode_packet(&voice_tone_20ms(seq, 440.0, 16_000.0), cap, 0.0, &mut wire)
                .unwrap()
                .unwrap();
            prod.push_encoded(&wire[..len], false, cap).unwrap();
            for half in 0..2 {
                render_mic(&mut buf, &mut out, cap + half * 10_000 + 40_000);
            }
        }

        // Mute and run one callback to ramp out and flush.
        ctrl.set_muted(true);
        render_mic(&mut buf, &mut out, 4 * 20_000 + 40_000);
        let flushes_after_mute = ctrl.stats().flushes;
        assert_eq!(flushes_after_mute, 1);

        // Unmute and push fresh post-unmute frames (starting with FLAG_RESET) BEFORE the next callback.
        ctrl.set_muted(false);
        enc.reset().unwrap();
        let mut fresh_caps = Vec::new();
        for seq in 4..8u32 {
            let cap = i64::from(seq + 2) * 20_000;
            let len = enc
                .encode_packet(&voice_tone_20ms(seq, 520.0, 16_000.0), cap, 0.0, &mut wire)
                .unwrap()
                .unwrap();
            prod.push_encoded(&wire[..len], false, cap).unwrap();
            fresh_caps.push(cap);
        }

        let dropped_after_mute = ctrl.stats().dropped;
        let mut post_unmute_peak = 0.0f32;
        for tick in 0..10i64 {
            render_mic(&mut buf, &mut out, fresh_caps[0] + tick * 10_000 + 40_000);
            for &s in &out {
                post_unmute_peak = post_unmute_peak.max(s.abs());
            }
        }
        let stats = ctrl.stats();
        assert_eq!(
            stats.flushes, flushes_after_mute,
            "unmuting must not trigger a redundant second flush: {stats:?}"
        );
        assert_eq!(
            stats.dropped, dropped_after_mute,
            "fresh post-unmute frames arriving before the next callback must not be dropped: {stats:?}"
        );
        assert!(
            post_unmute_peak > 0.1,
            "fresh post-unmute frames must produce audible output (peak={post_unmute_peak})"
        );
    }

    #[test]
    fn mic_spsc_bounded_full_and_wait_free_drain_all_under_flood() {
        let (mut prod, mut cons) = mic_queue();
        let mut frame = MicQueuedFrame::EMPTY;
        for i in 0..QUEUE_FRAMES {
            frame.seq = i as u32;
            assert_eq!(prod.push(&frame), Ok(()));
        }
        assert_eq!(prod.push(&frame), Err(Full));
        assert_eq!(cons.drain_all(), QUEUE_FRAMES as u64);
        assert!(cons.pop().is_none());

        // Under continuous producer flooding from another thread, O(1) wait-free drain_all must
        // always complete immediately and never drain more than QUEUE_FRAMES in one call.
        let stop = Arc::new(AtomicBool::new(false));
        let stop_prod = Arc::clone(&stop);
        let producer = std::thread::spawn(move || {
            let mut seq = 0u32;
            let mut f = MicQueuedFrame::EMPTY;
            while !stop_prod.load(Ordering::Relaxed) {
                f.seq = seq;
                if prod.push(&f).is_ok() {
                    seq = seq.wrapping_add(1);
                }
            }
        });
        for _ in 0..500 {
            let drained = cons.drain_all();
            assert!(
                drained <= QUEUE_FRAMES as u64,
                "wait-free drain_all must be bounded to QUEUE_FRAMES ({QUEUE_FRAMES}), got {drained}"
            );
            std::thread::yield_now();
        }
        stop.store(true, Ordering::Relaxed);
        producer.join().unwrap();
    }
}
