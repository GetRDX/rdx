//! What both ends of Direct audio share, free of platform code
//! (`docs/superpowers/specs/2026-10-07-direct-audio-design.md`, "the spec" below): the Opus
//! encoder and decoder with the spec's settings ([`codec`]), the AUDIO body of UDP type 0x30
//! ([`body`]), the host's silence rule ([`silence`]), and the viewer's side: the bounded queue
//! the receive thread fills ([`queue`]), the buffer that orders, decodes and conceals
//! ([`buffer`]) and the pull the output device's callback makes ([`render`]).
//!
//! `rdx-direct-media` carries the body as opaque bytes and knows nothing of Opus; this crate
//! knows nothing of sockets, keys or sessions.
//!
//! Declared by unit a0 (contracts); unit a1 wrote the codec, the body and the silence rule,
//! unit a9 the viewer's side. Nothing here sends a packet or opens a device.

pub mod aec;
pub mod body;
pub mod buffer;
pub mod codec;
pub mod denoise;
pub mod mic;
pub mod queue;
pub mod render;
pub mod silence;

pub use aec::{AecError, AecProcessor, AecStats};
pub use body::{
    decode_body, decode_body_negotiated, decode_mic_body, encode_body, encode_body_with_codec,
    encode_mic_body, AudioBody, AudioCodec, BodyPoint, Flags, Malformed, MicCodec, CODEC_OPUS,
    CODEC_OPUS_20MS, CODEC_OPUS_MONO_10MS, CODEC_OPUS_MONO_20MS,
};
pub use buffer::{Buffer, BufferStats, Control, PlayoutTarget};
pub use codec::{packet_has_lbrr, should_send_redundant, CodecError, Decoder, Encoder};
pub use denoise::{DenoiseError, DenoiseFrameInfo, MicNoiseSuppressor, DENOISE_HOP_LEN};
pub use mic::{
    mic_queue, render_mic, MicBuffer, MicBufferStats, MicConsumer, MicControl, MicDecoder,
    MicEncoder, MicPlayoutTarget, MicProducer, MicPushError, MicQueuedFrame,
};
pub use queue::{Consumer, Producer, QueuedFrame};
pub use render::render;
pub use silence::Silence;

/// The capture format, which is also the codec's: 48 kHz, two channels, interleaved.
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// One frame is one capture block (§3.2, "Frame").
pub const AUDIO_FRAME_MS: u32 = 10;
/// Samples of one channel in a frame.
pub const FRAME_LEN: usize = (SAMPLE_RATE / 1000 * AUDIO_FRAME_MS) as usize;
/// Interleaved samples in a frame: the 960 of a capture block.
pub const FRAME_SAMPLES: usize = FRAME_LEN * CHANNELS;

/// Negotiated low-data 20 ms Opus mode (50 pps) for metered / cellular / low-rate links.
pub const AUDIO_LOW_DATA_FRAME_MS: u32 = 20;
pub const LOW_DATA_FRAME_LEN: usize = (SAMPLE_RATE / 1000 * AUDIO_LOW_DATA_FRAME_MS) as usize;
pub const LOW_DATA_FRAME_SAMPLES: usize = LOW_DATA_FRAME_LEN * CHANNELS;

/// Viewer-to-host microphone format: 48 kHz mono, 20 ms default (50 pps) + optional 10 ms (100 pps).
pub const MIC_CHANNELS: usize = 1;
pub const MIC_FRAME_MS: u32 = 20;
pub const MIC_FRAME_LEN: usize = (SAMPLE_RATE / 1000 * MIC_FRAME_MS) as usize;
pub const MIC_FRAME_SAMPLES: usize = MIC_FRAME_LEN * MIC_CHANNELS;
pub const MIC_10MS_FRAME_MS: u32 = 10;
pub const MIC_10MS_FRAME_LEN: usize = (SAMPLE_RATE / 1000 * MIC_10MS_FRAME_MS) as usize;
pub const MIC_10MS_FRAME_SAMPLES: usize = MIC_10MS_FRAME_LEN * MIC_CHANNELS;
pub const MIC_BITRATE_MIN_BPS: u32 = 16_000;
pub const MIC_BITRATE_BPS: u32 = 32_000;
pub const MIC_BITRATE_MAX_BPS: u32 = 40_000;
pub const MIC_10MS_BITRATE_MAX_BPS: u32 = 48_000;
pub const MIC_PACKET_LOSS_MIN_PERC: i32 = 5;
pub const MIC_PACKET_LOSS_DEFAULT_PERC: i32 = 10;
pub const MIC_PACKET_LOSS_MAX_PERC: i32 = 20;
pub const MIC_PAUSE_PACKETS: u8 = 3;
pub const MIC_TARGET_LAN_MIN_MS: u32 = 15;
pub const MIC_TARGET_LAN_START_MS: u32 = 20;
pub const MIC_TARGET_LAN_MAX_MS: u32 = 80;
pub const MIC_TARGET_WAN_MIN_MS: u32 = 20;
pub const MIC_TARGET_WAN_START_MS: u32 = 30;
pub const MIC_TARGET_WAN_MAX_MS: u32 = 120;
pub const MIC_QUEUE_MAX_MS: u32 = 200;
/// Low-data stereo bitrate (32–48 kbps range) with Opus in-band LBRR FEC + conditional duplication.
pub const AUDIO_LOW_DATA_MIN_BITRATE_BPS: u32 = 32_000;
pub const AUDIO_LOW_DATA_BITRATE_BPS: u32 = 40_000;
pub const AUDIO_LOW_DATA_MAX_BITRATE_BPS: u32 = 48_000;

/// The full operating point: stereo at 128 kbps, constant rate (§3.2, §5.5).
pub const AUDIO_BITRATE_BPS: u32 = 128_000;
/// The reduced point: stereo at 64 kbps, without redundancy (§5.5).
pub const AUDIO_REDUCED_BITRATE_BPS: u32 = 64_000;
pub const AUDIO_COMPLEXITY: u8 = 9;
/// How many earlier frames each packet carries at the full point (§4.4).
pub const AUDIO_REDUNDANCY: u8 = 1;
/// The longest gap libopus conceals before the buffer plays silence (§4.4).
pub const AUDIO_CONCEAL_MAX_MS: u32 = 50;
/// Silent blocks for this long, then PAUSE (§5.3).
pub const AUDIO_SILENCE_HOLD_MS: u32 = 200;
/// A block whose every sample's magnitude is at most this is silent (§5.3: small dither floor
/// (~-78 dBFS) so ±1–4 LSB mixer/OS dither does not defeat silence pause on idle cellular links).
pub const AUDIO_SILENCE_PEAK: u16 = 4;

/// The buffer's target delay: floor, start and ceiling (§6.1). They are the default
/// [`PlayoutTarget`]; a viewer may make its buffer with another.
pub const AUDIO_TARGET_MIN_MS: u32 = 15;
pub const AUDIO_TARGET_START_MS: u32 = 30;
pub const AUDIO_TARGET_MAX_MS: u32 = 120;
/// Cellular / high-jitter playout target ceiling and queue cap, avoiding 60 ms burst-drop loops.
pub const AUDIO_CELLULAR_TARGET_MAX_MS: u32 = 180;
pub const AUDIO_CELLULAR_QUEUE_MAX_MS: u32 = 240;
/// The window the jitter's p95 is taken over, and the margin added to it (§6.1).
pub const AUDIO_JITTER_WINDOW_MS: u32 = 10_000;
pub const AUDIO_JITTER_MARGIN_MS: u32 = 5;
/// The most audio the buffer holds by default; past it the oldest frames are dropped (§6.1).
pub const AUDIO_QUEUE_MAX_MS: u32 = 200;

const _: () = assert!(FRAME_SAMPLES == 960);
const _: () = assert!(LOW_DATA_FRAME_SAMPLES == 1920);
const _: () = assert!(MIC_FRAME_SAMPLES == 960);
const _: () = assert!(MIC_10MS_FRAME_SAMPLES == 480);
const _: () = assert!(MIC_TARGET_LAN_MIN_MS <= MIC_TARGET_LAN_START_MS);
const _: () = assert!(MIC_TARGET_LAN_START_MS <= MIC_TARGET_LAN_MAX_MS);
const _: () = assert!(MIC_TARGET_WAN_MIN_MS <= MIC_TARGET_WAN_START_MS);
const _: () = assert!(MIC_TARGET_WAN_START_MS <= MIC_TARGET_WAN_MAX_MS);
const _: () = assert!(AUDIO_TARGET_MIN_MS <= AUDIO_TARGET_START_MS);
const _: () = assert!(AUDIO_TARGET_START_MS <= AUDIO_TARGET_MAX_MS);
const _: () = assert!(AUDIO_TARGET_MAX_MS <= AUDIO_QUEUE_MAX_MS);
const _: () = assert!(AUDIO_CELLULAR_TARGET_MAX_MS <= AUDIO_CELLULAR_QUEUE_MAX_MS);
