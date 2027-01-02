//! The macOS side of Direct media's two platform seams (the Windows Direct host design, §3): the
//! VideoToolbox encoder that capture's pixel callback feeds, and the development user defaults
//! and `os_log` category the host reads and writes through `video_session.m`.

use super::{DirectCapture, Encoder, Fault, MAX_QP, START_BITRATE_BPS, START_EXPECTED_FPS};
use rdx_direct_media::host::{EncodedFrameMeta, FrameSink};
use rdx_direct_media::{CodecSet, VideoCodec};
use rdx_host::direct_encoder::Admission;
pub(crate) use rdx_host::direct_encoder::{
    Codec, DirectEncoder, EncoderError, EncoderSettings, EncoderStats,
};
use rdx_host::media_primitives::sender_wait::SenderWake;
use std::sync::Arc;

impl Encoder for DirectEncoder {
    unsafe fn submit(&self, pixels: *mut std::ffi::c_void, capture_us: i64) {
        // SAFETY: forwarded from the caller's guarantee.
        unsafe { DirectEncoder::submit(self, pixels, capture_us) }
    }
    fn kick(&self) {
        DirectEncoder::kick(self);
    }
    fn set_running(&self, running: bool) {
        DirectEncoder::set_running(self, running);
    }
    fn set_codec(&self, codec: VideoCodec) -> bool {
        encoder_codec(codec).is_some_and(|codec| DirectEncoder::set_codec(self, codec).is_ok())
    }
    fn drop_newest(&self) {
        DirectEncoder::drop_newest(self);
    }
    fn refresh(&self, force_key: bool) -> bool {
        DirectEncoder::refresh(self, force_key) == Admission::Accepted
    }
    fn invalidate_after(&self, acked_capture_us: i64) {
        DirectEncoder::invalidate_after(self, acked_capture_us);
    }
    fn set_rate(&self, bitrate_bps: u32, expected_fps: u32, max_qp: u8) {
        DirectEncoder::set_rate(self, bitrate_bps, expected_fps, max_qp);
    }
    fn set_max_fps(&self, max_fps: u32) {
        DirectEncoder::set_max_fps(self, max_fps);
    }
    fn inject_stall(&self) {
        DirectEncoder::inject_stall(self);
    }
}

/// The encoder's codec for the wire's; None for AV1, which VideoToolbox does not encode.
fn encoder_codec(codec: VideoCodec) -> Option<Codec> {
    match codec {
        VideoCodec::H264 => Some(Codec::H264),
        VideoCodec::Hevc => Some(Codec::Hevc),
        VideoCodec::Hevc444 => Some(Codec::Hevc444),
        VideoCodec::Av1 => None,
    }
}

fn wire_codec(codec: Codec) -> VideoCodec {
    match codec {
        Codec::H264 => VideoCodec::H264,
        Codec::Hevc => VideoCodec::Hevc,
        Codec::Hevc444 => VideoCodec::Hevc444,
    }
}

/// The codecs this Mac has a hardware encoder for, which the host answers with
/// (docs/direct.md §3.4): H.264 and HEVC on Apple silicon.
pub(crate) fn encoder_codecs() -> CodecSet {
    let codecs: Vec<VideoCodec> = DirectEncoder::codecs()
        .into_iter()
        .map(wire_codec)
        .collect();
    CodecSet::of(&codecs)
}

/// Makes the Direct encoder, gated by the controller's admission through `sink`, and installs
/// it for capture's pixel callback. `companion` asks for the idle companion session and
/// `cavlc` for CAVLC entropy coding (docs/direct.md §8.1).
pub(crate) fn start_encoder(
    sink: FrameSink,
    capture: &Arc<DirectCapture>,
    wake: SenderWake,
    companion: bool,
    cavlc: bool,
) -> Result<Arc<DirectEncoder>, EncoderError> {
    let encoder = Arc::new(new_encoder(sink, capture, wake, companion, cavlc)?);
    capture.install(encoder.clone());
    Ok(encoder)
}

fn new_encoder(
    sink: FrameSink,
    capture: &Arc<DirectCapture>,
    wake: SenderWake,
    companion: bool,
    cavlc: bool,
) -> Result<DirectEncoder, EncoderError> {
    let output_sink = sink.clone();
    let output_capture = Arc::clone(capture);
    let failure_capture = Arc::clone(capture);
    DirectEncoder::new(
        EncoderSettings {
            bitrate_bps: START_BITRATE_BPS,
            expected_fps: START_EXPECTED_FPS,
            max_qp: MAX_QP,
            low_latency_rc: EncoderSettings::low_latency_rc_preference(),
            companion,
            cavlc,
            // The attempt's codec is set when it starts its encoder.
            codec: Codec::H264,
        },
        Box::new(move |output| {
            let encoded_bytes = output.data.len() as u64;
            let accepted = output_sink.submit_slice(
                output.data,
                EncodedFrameMeta {
                    codec: wire_codec(output.codec),
                    key: output.key,
                    recovery: output.recovery,
                    capture_us: output.capture_us,
                    encoded_us: output.encoded_us,
                    width: output.width,
                    height: output.height,
                },
            );
            if accepted {
                output_capture.accepted(rdx_direct_media::now_us(), encoded_bytes);
            }
        }),
        Box::new(move |_status| {
            failure_capture.encoder_failed();
            wake.wake();
        }),
        Box::new(move || sink.ready()),
    )
}

/// Whether a session without a WebRTC peer keeps the idle companion session open beside its
/// encoder: the development preference (docs/direct.md §8.1).
#[cfg(feature = "public-session")]
pub(crate) fn companion_preference() -> bool {
    EncoderSettings::companion_preference()
}

/// Whether a session without a WebRTC peer asks its encoder for CAVLC: the development
/// preference, on without it (docs/direct.md §8.1).
#[cfg(feature = "public-session")]
pub(crate) fn cavlc_preference() -> bool {
    EncoderSettings::cavlc_preference()
}

/// Whether the encoder applies a new quantiser cap at its next encode: under low-latency rate
/// control. Under the default rate control the cap waits for a key frame (§8.1).
pub(crate) fn applies_max_qp_at_once(encoder: &DirectEncoder) -> bool {
    encoder.low_latency_rc()
}

/// Whether the session's last encoding session had its idle companion session beside it.
pub(crate) fn had_companion(stats: &EncoderStats) -> bool {
    stats.companion
}

/// Whether the session's last encoding session took CAVLC entropy coding.
pub(crate) fn had_cavlc(stats: &EncoderStats) -> bool {
    stats.cavlc
}

/// Whether the session's newest encode took NV12 from capture rather than BGRA.
pub(crate) fn had_nv12(stats: &EncoderStats) -> bool {
    stats.nv12
}

/// Media workers carry every frame and input packet, so they run at the scheduler's
/// highest class instead of competing with background work.
pub(crate) fn prefer_interactive_scheduling() {
    // SAFETY: only changes the calling thread's own QoS class. Threads it creates inherit the
    // class. A failure keeps the default class and costs only latency.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
    }
}

extern "C" {
    fn rdx_video_direct_media_allowed() -> i32;
    fn rdx_video_direct_media_fault(out: *mut std::ffi::c_char, capacity: usize) -> usize;
    fn rdx_video_log_direct_media(note: *const std::ffi::c_char);
    fn rdx_video_notify_capture_controls();
}

pub(crate) fn notify_capture_controls() {
    unsafe { rdx_video_notify_capture_controls() };
}

/// What the host log says once of a fault preference that does not parse. It never repeats
/// the value, which is free text.
pub(crate) const FAULT_NOTE: &str =
    "direct media: RDXDirectMediaFault is not <encoder_fail|encoder_stall>:<ms>; ignored";

/// Writes a fixed Direct media note (text and counts, never an address) to the host log.
pub(crate) fn log_note(note: &str) {
    if let Ok(note) = std::ffi::CString::new(note) {
        unsafe { rdx_video_log_direct_media(note.as_ptr()) };
    }
}

/// The development preference: the `RDXDirectMedia` user default is absent or true. The native
/// code of a release host never reads it and says no, and `direct_answers` never asks it there.
pub(crate) fn development_preference() -> bool {
    unsafe { rdx_video_direct_media_allowed() == 1 }
}

/// Every macOS host is built with the code of a session without a WebRTC peer.
pub(crate) fn builds_direct_sessions() -> bool {
    true
}

/// The `RDXDirectMediaFault` development user default: None when unset, Err with the
/// value when it does not parse (the caller logs that once).
pub(crate) fn fault_preference() -> Option<Result<Fault, String>> {
    let mut buffer = [0u8; 64];
    let length = unsafe { rdx_video_direct_media_fault(buffer.as_mut_ptr().cast(), buffer.len()) };
    let value = std::str::from_utf8(buffer.get(..length)?).ok()?;
    if value.is_empty() {
        return None;
    }
    Some(super::parse_fault(value).ok_or_else(|| value.to_owned()))
}
