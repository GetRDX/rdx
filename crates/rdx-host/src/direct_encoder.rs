//! The Direct media host encoder on macOS: VideoToolbox H.264/HEVC, fed with ScreenCaptureKit
//! IOSurface buffers behind the Direct media admission gate.

use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::{self, NonNull};
use std::sync::Arc;

/// Low-latency rate control, unless the development host user default [`LOW_LATENCY_RC_PREFERENCE`] says otherwise
/// (docs/direct.md §8.1). It alone applies a changed QP cap to the next P-frames, which §7.7's constrained state
/// relies on; the default VideoToolbox session, the measured alternative, takes a new cap only with a new session at
/// the next key frame.
pub const LOW_LATENCY_RC_DEFAULT: bool = true;
/// The development host user default (boolean) that overrides [`LOW_LATENCY_RC_DEFAULT`].
pub const LOW_LATENCY_RC_PREFERENCE: &str = "RDXDirectMediaLowLatencyRC";

/// A session without a WebRTC peer keeps an idle companion session open beside the encoding one
/// ([`EncoderSettings::companion`]), unless the development host user default [`COMPANION_PREFERENCE`] says
/// otherwise (docs/direct.md §8.1).
pub const COMPANION_DEFAULT: bool = true;
/// The development host user default (`"0"` off, `"1"` on) that overrides [`COMPANION_DEFAULT`], so that both
/// ways can be measured with one build.
pub const COMPANION_PREFERENCE: &str = "RDXDirectEncoderCompanion";

/// A session without a WebRTC peer asks its encoder for CAVLC entropy coding ([`EncoderSettings::cavlc`],
/// docs/direct.md §8.1), unless the development host user default [`CAVLC_PREFERENCE`] says otherwise. On since the
/// owner's decision on issue #166.
pub const CAVLC_DEFAULT: bool = true;
/// The development host user default (`"0"` off, `"1"` on, anything else the default) that overrides
/// [`CAVLC_DEFAULT`], so that both ways can be measured with one build.
pub const CAVLC_PREFERENCE: &str = "RDXDirectEncoderCAVLC";

/// The codec of an encoding session: H.264 High, HEVC Main (SDR 4:2:0), or HEVC Main 4:4:4
/// (SDR 4:4:4, BGRA capture only). Wire id 4 is reserved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
    Hevc444,
}

impl Codec {
    /// The wire's codec id, which the native encoder numbers its codecs by.
    fn id(self) -> u32 {
        match self {
            Self::H264 => ffi::CODEC_H264,
            Self::Hevc => ffi::CODEC_HEVC,
            Self::Hevc444 => ffi::CODEC_HEVC_444,
        }
    }

    fn from_id(id: u32) -> Option<Self> {
        match id {
            ffi::CODEC_H264 => Some(Self::H264),
            ffi::CODEC_HEVC => Some(Self::Hevc),
            ffi::CODEC_HEVC_444 => Some(Self::Hevc444),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderSettings {
    pub bitrate_bps: u32,
    pub expected_fps: u32,
    pub max_qp: u8,
    pub low_latency_rc: bool,
    /// Keeps one small VideoToolbox H.264 session with default rate control open for as long as the encoding
    /// session is open; it encodes one blank frame and is idle from then on. On the hardware and OS this was
    /// measured on, the low-latency session encodes markedly faster while such a session exists in the process.
    /// Beside a WebRTC peer libwebrtc's own encoder is that session; a session without a peer has none, so it
    /// asks for this.
    pub companion: bool,
    /// Asks every H.264 encoding session for CAVLC entropy coding instead of CABAC, best effort: a session that
    /// refuses it codes CABAC, which its PPS says and [`EncoderStats::cavlc`] reports. HEVC has no CAVLC.
    pub cavlc: bool,
    /// The codec of the first encoding session; [`DirectEncoder::set_codec`] changes it.
    pub codec: Codec,
}

impl EncoderSettings {
    /// Whether this host uses low-latency rate control: the [`LOW_LATENCY_RC_PREFERENCE`] user default when set,
    /// else [`LOW_LATENCY_RC_DEFAULT`].
    pub fn low_latency_rc_preference() -> bool {
        // SAFETY: reads a user default; callable from any thread.
        low_latency_rc_from(unsafe { ffi::rdx_direct_encoder_low_latency_rc_preference() })
    }

    /// Whether a session without a WebRTC peer on this host asks for the companion session: the
    /// [`COMPANION_PREFERENCE`] user default when set, else [`COMPANION_DEFAULT`].
    pub fn companion_preference() -> bool {
        // SAFETY: reads a user default; callable from any thread.
        companion_from(unsafe { ffi::rdx_direct_encoder_companion_preference() })
    }

    /// Whether a session without a WebRTC peer on this host asks for CAVLC: the [`CAVLC_PREFERENCE`] user default
    /// when set, else [`CAVLC_DEFAULT`].
    pub fn cavlc_preference() -> bool {
        // SAFETY: reads a user default; callable from any thread.
        cavlc_from(unsafe { ffi::rdx_direct_encoder_cavlc_preference() })
    }
}

fn low_latency_rc_from(preference: i32) -> bool {
    match preference {
        1 => true,
        0 => false,
        _ => LOW_LATENCY_RC_DEFAULT,
    }
}

fn companion_from(preference: i32) -> bool {
    match preference {
        1 => true,
        0 => false,
        _ => COMPANION_DEFAULT,
    }
}

fn cavlc_from(preference: i32) -> bool {
    match preference {
        1 => true,
        0 => false,
        _ => CAVLC_DEFAULT,
    }
}

pub struct EncoderOutput<'a> {
    pub data: &'a [u8],
    /// The codec of the session that encoded it.
    pub codec: Codec,
    pub key: bool,
    /// True when this frame is a key frame or a non-IDR LTR/RPI recovery P-frame.
    pub recovery: bool,
    pub capture_us: i64,
    pub encoded_us: i64,
    pub width: u32,
    pub height: u32,
}

pub struct NewestFrame {
    pub bgra: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub capture_us: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Accepted,
    Busy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderError {
    Unavailable,
    Invalid,
    Failed,
}

/// Status passed to the failure callback by the watchdog (§8.7).
pub const STATUS_STALLED: i32 = 1;

#[derive(Debug, Clone, Copy, Default)]
pub struct EncoderStats {
    pub submitted: u64,
    pub encoded: u64,
    pub key_frames: u64,
    pub replaced_pending: u64,
    pub refreshes: u64,
    pub failures: u64,
    pub sessions: u64,
    pub gate_closed: u64,
    pub stalls: u64,
    /// Encodes that finished without output because rate control dropped the frame, and that are not encoded again:
    /// a dropped key frame that was asked for is asked for again from the newest buffer and not counted.
    pub dropped: u64,
    pub encode_p50_us: u32,
    pub encode_p90_us: u32,
    pub encode_max_us: u32,
    /// Whether the newest encoding session that was opened got its companion session
    /// ([`EncoderSettings::companion`]). It stays so after that session closed, so a session's last word says
    /// what its last encoding session had; false for an encoder that asked for none or could not open one.
    pub companion: bool,
    /// Whether the newest encoding session that was opened took CAVLC entropy coding
    /// ([`EncoderSettings::cavlc`]); like [`Self::companion`], it stays so after that session closed.
    pub cavlc: bool,
    /// Whether the newest encode started from a 420v buffer rather than BGRA (docs/direct.md §8.1); false before
    /// the first encode.
    pub nv12: bool,
    /// The codec of the newest encoding session that was opened; None before the first.
    pub codec: Option<Codec>,
}

mod ffi {
    use std::ffi::c_void;

    pub const OK: u32 = 0;
    pub const INVALID: u32 = 1;
    pub const UNAVAILABLE: u32 = 2;
    pub const LOW_LATENCY_RC: u32 = 1;
    pub const COMPANION: u32 = 2;
    pub const CAVLC: u32 = 4;
    pub const OUTPUT_KEY: i32 = 1;
    pub const OUTPUT_RECOVERY: i32 = 2;
    pub const CODEC_H264: u32 = 1;
    pub const CODEC_HEVC: u32 = 2;
    // Wire id 4 is reserved.
    pub const CODEC_HEVC_444: u32 = 5;

    #[repr(C)]
    pub struct Encoder {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct Config {
        pub bitrate_bps: u32,
        pub expected_fps: u32,
        pub max_qp: u32,
        pub flags: u32,
        pub codec: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct Stats {
        pub submitted: u64,
        pub encoded: u64,
        pub key_frames: u64,
        pub replaced_pending: u64,
        pub refreshes: u64,
        pub failures: u64,
        pub sessions: u64,
        pub gate_closed: u64,
        pub stalls: u64,
        pub dropped: u64,
        pub encode_p50_us: u32,
        pub encode_p90_us: u32,
        pub encode_max_us: u32,
        pub companion: u32,
        pub cavlc: u32,
        pub nv12: u32,
        pub codec: u32,
    }

    pub type Output =
        unsafe extern "C" fn(*mut c_void, *const u8, usize, i32, i64, i64, u32, u32, u32);
    pub type Failure = unsafe extern "C" fn(*mut c_void, i32);
    pub type Admission = unsafe extern "C" fn(*mut c_void) -> i32;

    extern "C" {
        pub fn rdx_direct_encoder_available() -> i32;
        pub fn rdx_direct_encoder_codecs() -> u32;
        pub fn rdx_direct_encoder_set_codec(encoder: *mut Encoder, codec: u32) -> u32;
        pub fn rdx_direct_encoder_create(
            config: *const Config,
            output: Output,
            failure: Failure,
            admission: Admission,
            context: *mut c_void,
            encoder: *mut *mut Encoder,
        ) -> u32;
        pub fn rdx_direct_encoder_submit(
            encoder: *mut Encoder,
            pixels: *mut c_void,
            capture_us: i64,
        ) -> u32;
        pub fn rdx_direct_encoder_kick(encoder: *mut Encoder) -> u32;
        pub fn rdx_direct_encoder_set_running(encoder: *mut Encoder, running: i32) -> u32;
        pub fn rdx_direct_encoder_drop_newest(encoder: *mut Encoder) -> u32;
        pub fn rdx_direct_encoder_refresh(encoder: *mut Encoder, force_key: i32) -> u32;
        pub fn rdx_direct_encoder_invalidate_after(
            encoder: *mut Encoder,
            acked_capture_us: i64,
        ) -> u32;
        pub fn rdx_direct_encoder_set_rate(
            encoder: *mut Encoder,
            bitrate_bps: u32,
            expected_fps: u32,
            max_qp: u32,
        ) -> u32;
        pub fn rdx_direct_encoder_set_max_fps(encoder: *mut Encoder, max_fps: u32) -> u32;
        pub fn rdx_direct_encoder_copy_newest(
            encoder: *mut Encoder,
            out: *mut u8,
            capacity: usize,
            width: *mut u32,
            height: *mut u32,
            capture_us: *mut i64,
        ) -> u32;
        pub fn rdx_direct_encoder_inject_stall(encoder: *mut Encoder) -> u32;
        pub fn rdx_direct_encoder_read_stats(encoder: *mut Encoder, stats: *mut Stats) -> u32;
        pub fn rdx_direct_encoder_destroy(encoder: *mut Encoder);
        pub fn rdx_direct_encoder_low_latency_rc_preference() -> i32;
        pub fn rdx_direct_encoder_companion_preference() -> i32;
        pub fn rdx_direct_encoder_cavlc_preference() -> i32;
    }
}

type OutputCallback = Box<dyn Fn(EncoderOutput<'_>) + Send + Sync>;
type FailureCallback = Box<dyn Fn(i32) + Send + Sync>;
type AdmissionCallback = Box<dyn Fn() -> bool + Send + Sync>;

struct Callbacks {
    output: OutputCallback,
    failure: FailureCallback,
    admission: AdmissionCallback,
}

/// A panic must not unwind into the native encoder's threads.
fn without_unwinding<T>(call: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(call)).unwrap_or_else(|_| std::process::abort())
}

/// Takes a reference on the callbacks for the duration of one native callback, so a callback that drops the
/// encoder (which releases the encoder's own reference) frees the closures only once it has returned.
///
/// # Safety
/// `context` is the pointer `Arc::into_raw` gave for a `DirectEncoder`'s callbacks, whose reference is still held:
/// the native encoder runs callbacks only before `destroy` returns, and the encoder's reference goes after that.
unsafe fn callbacks_for_call(context: *mut c_void) -> Arc<Callbacks> {
    let callbacks = context.cast_const().cast::<Callbacks>();
    // SAFETY: per the contract, `callbacks` came from `Arc::into_raw` and its reference is live.
    unsafe {
        Arc::increment_strong_count(callbacks);
        Arc::from_raw(callbacks)
    }
}

/// # Safety
/// `context` is the `Callbacks` of a live `DirectEncoder`, and `data` holds `length` bytes for the call.
#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn output_trampoline(
    context: *mut c_void,
    data: *const u8,
    length: usize,
    flags: i32,
    capture_us: i64,
    encoded_us: i64,
    width: u32,
    height: u32,
    codec: u32,
) {
    // SAFETY: `context` is the encoder's callbacks, and the native encoder runs no callback after destroy returns.
    let callbacks = unsafe { callbacks_for_call(context) };
    // The native encoder opens sessions of the codecs it knows only.
    let Some(codec) = Codec::from_id(codec) else {
        return;
    };
    let data = if data.is_null() || length == 0 {
        &[][..]
    } else {
        // SAFETY: the native encoder lends `length` bytes at `data` for this call.
        unsafe { std::slice::from_raw_parts(data, length) }
    };
    let key = (flags & ffi::OUTPUT_KEY) != 0;
    let recovery = key || (flags & ffi::OUTPUT_RECOVERY) != 0;
    without_unwinding(|| {
        (callbacks.output)(EncoderOutput {
            data,
            codec,
            key,
            recovery,
            capture_us,
            encoded_us,
            width,
            height,
        })
    });
}

/// # Safety
/// `context` is the `Callbacks` of a live `DirectEncoder`.
unsafe extern "C" fn failure_trampoline(context: *mut c_void, status: i32) {
    // SAFETY: as in `output_trampoline`.
    let callbacks = unsafe { callbacks_for_call(context) };
    without_unwinding(|| (callbacks.failure)(status));
}

/// # Safety
/// `context` is the `Callbacks` of a live `DirectEncoder`.
unsafe extern "C" fn admission_trampoline(context: *mut c_void) -> i32 {
    // SAFETY: as in `output_trampoline`.
    let callbacks = unsafe { callbacks_for_call(context) };
    i32::from(without_unwinding(|| (callbacks.admission)()))
}

/// Send + Sync; Drop destroys the native encoder.
///
/// Callbacks run on the encoder's own serial queue, one at a time, never after Drop returns. The output of a frame
/// still in flight when the encoder stops (`set_running(false)`, a failure or the watchdog) is discarded. After
/// `inject_stall` every later output is discarded for the encoder's lifetime.
///
/// `submit` and `kick` never wait. `set_running`, `refresh`, `set_rate` and Drop wait for the encoder's queue, so a
/// caller must not hold a lock the callbacks take; from inside the output or failure callback they run inline, and a
/// Drop there frees the callbacks once that callback returns. The admission callback must not call into the encoder.
/// A requested key frame that low-latency rate control drops is requested again from the newest buffer; other dropped
/// frames produce no output.
pub struct DirectEncoder {
    raw: NonNull<ffi::Encoder>,
    /// From `Arc::into_raw`: the encoder's reference to its callbacks, the native context. A running callback holds
    /// its own reference, so dropping the encoder from inside a callback is sound.
    callbacks: *const Callbacks,
    low_latency_rc: bool,
}

// SAFETY: every native entry point may be called from any thread, and the callbacks are Send + Sync.
unsafe impl Send for DirectEncoder {}
// SAFETY: as above; the native encoder serializes its own state.
unsafe impl Sync for DirectEncoder {}

impl DirectEncoder {
    pub fn available() -> bool {
        // SAFETY: no arguments; checked once per process.
        unsafe { ffi::rdx_direct_encoder_available() == 1 }
    }

    /// The codecs this Mac has a hardware encoder for, H.264 first.
    pub fn codecs() -> Vec<Codec> {
        // SAFETY: no arguments; checked once per process.
        let bits = unsafe { ffi::rdx_direct_encoder_codecs() };
        [Codec::H264, Codec::Hevc, Codec::Hevc444]
            .into_iter()
            .filter(|codec| bits & 1 << (codec.id() - 1) != 0)
            .collect()
    }

    pub fn new(
        settings: EncoderSettings,
        output: Box<dyn Fn(EncoderOutput<'_>) + Send + Sync>,
        failure: Box<dyn Fn(i32) + Send + Sync>,
        admission: Box<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<Self, EncoderError> {
        let mut flags = 0;
        if settings.low_latency_rc {
            flags |= ffi::LOW_LATENCY_RC;
        }
        if settings.companion {
            flags |= ffi::COMPANION;
        }
        if settings.cavlc {
            flags |= ffi::CAVLC;
        }
        let config = ffi::Config {
            bitrate_bps: settings.bitrate_bps,
            expected_fps: settings.expected_fps,
            max_qp: u32::from(settings.max_qp),
            flags,
            codec: settings.codec.id(),
        };
        let callbacks = Arc::into_raw(Arc::new(Callbacks {
            output,
            failure,
            admission,
        }));
        let mut raw = ptr::null_mut();
        // SAFETY: the config and out pointer are valid for the call; the context stays valid until Drop.
        let status = unsafe {
            ffi::rdx_direct_encoder_create(
                &config,
                output_trampoline,
                failure_trampoline,
                admission_trampoline,
                callbacks.cast_mut().cast(),
                &mut raw,
            )
        };
        match NonNull::new(raw) {
            Some(raw) if status == ffi::OK => Ok(Self {
                raw,
                callbacks,
                low_latency_rc: settings.low_latency_rc,
            }),
            _ => {
                // SAFETY: creation failed, so the native side keeps no reference to the callbacks.
                drop(unsafe { Arc::from_raw(callbacks) });
                Err(match status {
                    ffi::UNAVAILABLE => EncoderError::Unavailable,
                    ffi::INVALID => EncoderError::Invalid,
                    _ => EncoderError::Failed,
                })
            }
        }
    }

    /// # Safety
    /// `pixels` is a valid `CVPixelBufferRef` for the duration of the call.
    pub unsafe fn submit(&self, pixels: *mut c_void, capture_us: i64) {
        // SAFETY: the caller guarantees `pixels`; the encoder retains what it keeps. A buffer that is not
        // IOSurface-backed BGRA is refused without effect.
        unsafe { ffi::rdx_direct_encoder_submit(self.raw.as_ptr(), pixels, capture_us) };
    }

    pub fn kick(&self) {
        // SAFETY: `raw` is live until Drop.
        unsafe { ffi::rdx_direct_encoder_kick(self.raw.as_ptr()) };
    }

    pub fn set_running(&self, running: bool) {
        // SAFETY: `raw` is live until Drop.
        unsafe { ffi::rdx_direct_encoder_set_running(self.raw.as_ptr(), i32::from(running)) };
    }

    /// Releases the newest buffer, and a pending one: no refresh, start or [`Self::copy_newest`] uses it until
    /// the next submit (the display-switch design, section 5, switch step 1).
    pub fn drop_newest(&self) {
        // SAFETY: `raw` is live until Drop.
        unsafe { ffi::rdx_direct_encoder_drop_newest(self.raw.as_ptr()) };
    }

    pub fn refresh(&self, force_key: bool) -> Admission {
        // SAFETY: `raw` is live until Drop.
        match unsafe { ffi::rdx_direct_encoder_refresh(self.raw.as_ptr(), i32::from(force_key)) } {
            ffi::OK => Admission::Accepted,
            _ => Admission::Busy,
        }
    }

    /// Invalidates unacknowledged reference frames captured after `acked_capture_us` using
    /// VideoToolbox LTR/RPI when supported by hardware, falling back to a forced key frame
    /// otherwise.
    pub fn invalidate_after(&self, acked_capture_us: i64) {
        // SAFETY: `raw` is live until Drop.
        unsafe { ffi::rdx_direct_encoder_invalidate_after(self.raw.as_ptr(), acked_capture_us) };
    }

    /// The codec of the encoding sessions opened from now on. An open session of another codec closes before the
    /// next encode, whose output is a key frame of the new codec. A codec this Mac has no hardware encoder for is
    /// refused and changes nothing.
    pub fn set_codec(&self, codec: Codec) -> Result<(), EncoderError> {
        // SAFETY: `raw` is live until Drop.
        match unsafe { ffi::rdx_direct_encoder_set_codec(self.raw.as_ptr(), codec.id()) } {
            ffi::OK => Ok(()),
            ffi::UNAVAILABLE => Err(EncoderError::Unavailable),
            _ => Err(EncoderError::Invalid),
        }
    }

    /// Out-of-range values (bitrate 100 kbps to 200 Mbps, 1 to 240 fps, max_qp 0 or 1 to 51) are ignored.
    pub fn set_rate(&self, bitrate_bps: u32, expected_fps: u32, max_qp: u8) {
        // SAFETY: `raw` is live until Drop.
        unsafe {
            ffi::rdx_direct_encoder_set_rate(
                self.raw.as_ptr(),
                bitrate_bps,
                expected_fps,
                u32::from(max_qp),
            )
        };
    }

    /// The frame-rate cap (quality controls, "Host actuators"): encodes start at most `max_fps` times a second, and a
    /// capture that comes earlier waits as the pending buffer, which a newer one replaces, until the interval ends.
    /// A scheduled refresh within the interval is busy; a forced key frame is not held. 0 lifts the cap; a value
    /// above 240 is ignored.
    pub fn set_max_fps(&self, max_fps: u32) {
        // SAFETY: `raw` is live until Drop.
        unsafe { ffi::rdx_direct_encoder_set_max_fps(self.raw.as_ptr(), max_fps) };
    }

    pub fn copy_newest(&self) -> Option<NewestFrame> {
        // The newest buffer can change size between the size query and the copy; a third try is not needed in
        // practice but keeps the loop bounded.
        const ATTEMPTS: usize = 3;
        let mut bgra = Vec::new();
        for _ in 0..ATTEMPTS {
            let (mut width, mut height, mut capture_us) = (0u32, 0u32, 0i64);
            // SAFETY: `bgra` holds `bgra.len()` writable bytes; the out pointers are valid for the call.
            let status = unsafe {
                ffi::rdx_direct_encoder_copy_newest(
                    self.raw.as_ptr(),
                    bgra.as_mut_ptr(),
                    bgra.len(),
                    &mut width,
                    &mut height,
                    &mut capture_us,
                )
            };
            let bytes = width as usize * height as usize * 4;
            match status {
                ffi::OK => {
                    bgra.truncate(bytes);
                    return Some(NewestFrame {
                        bgra,
                        width,
                        height,
                        capture_us,
                    });
                }
                ffi::INVALID if bytes > bgra.len() => bgra.resize(bytes, 0),
                _ => return None,
            }
        }
        None
    }

    pub fn inject_stall(&self) {
        // SAFETY: `raw` is live until Drop.
        unsafe { ffi::rdx_direct_encoder_inject_stall(self.raw.as_ptr()) };
    }

    /// Whether the encoder was made with low-latency rate control, under which a new quantiser cap
    /// applies at the next encode; under the default rate control it waits for a key frame.
    pub fn low_latency_rc(&self) -> bool {
        self.low_latency_rc
    }

    pub fn stats(&self) -> EncoderStats {
        let mut stats = ffi::Stats::default();
        // SAFETY: `raw` is live until Drop and `stats` is a valid out pointer.
        unsafe { ffi::rdx_direct_encoder_read_stats(self.raw.as_ptr(), &mut stats) };
        EncoderStats {
            submitted: stats.submitted,
            encoded: stats.encoded,
            key_frames: stats.key_frames,
            replaced_pending: stats.replaced_pending,
            refreshes: stats.refreshes,
            failures: stats.failures,
            sessions: stats.sessions,
            gate_closed: stats.gate_closed,
            stalls: stats.stalls,
            dropped: stats.dropped,
            encode_p50_us: stats.encode_p50_us,
            encode_p90_us: stats.encode_p90_us,
            encode_max_us: stats.encode_max_us,
            companion: stats.companion != 0,
            cavlc: stats.cavlc != 0,
            nv12: stats.nv12 != 0,
            codec: Codec::from_id(stats.codec),
        }
    }
}

impl Drop for DirectEncoder {
    fn drop(&mut self) {
        // SAFETY: destroy waits for output and starts no callback after it returns, so the encoder's reference can go
        // after it; a callback still running (one that dropped the encoder) holds its own.
        unsafe {
            ffi::rdx_direct_encoder_destroy(self.raw.as_ptr());
            drop(Arc::from_raw(self.callbacks));
        }
    }
}

/// They drive the encoder with the native test buffers and decoder, which a release host's
/// native code does not have (`rdx_release_host`).
#[cfg(all(test, not(rdx_release_host)))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{mpsc, Arc, LazyLock};
    use std::time::{Duration, Instant};

    mod native {
        use std::ffi::c_void;

        extern "C" {
            pub fn rdx_direct_encoder_test_buffer(width: u32, height: u32, rgb: u32)
                -> *mut c_void;
            pub fn rdx_direct_encoder_test_nv12_buffer_from_bgra(
                width: u32,
                height: u32,
                bgra: *const u8,
                stride: usize,
            ) -> *mut c_void;
            pub fn rdx_direct_encoder_test_fill(
                pixels: *mut c_void,
                x: u32,
                y: u32,
                width: u32,
                height: u32,
                rgb: u32,
            ) -> u32;
            pub fn rdx_direct_encoder_test_draw_text(
                pixels: *mut c_void,
                x: f64,
                y: f64,
                point_size: f64,
                utf8: *const std::ffi::c_char,
                rgb: u32,
            ) -> u32;
            pub fn rdx_direct_encoder_test_render_code_page(
                bgra: *mut u8,
                width: u32,
                height: u32,
                stride: usize,
                scale: f64,
                seed: u32,
            ) -> u32;
            pub fn rdx_direct_encoder_test_now_us() -> i64;
            pub fn rdx_direct_encoder_test_probe_h264() -> i32;
            pub fn rdx_direct_encoder_test_decoder_create(
                codec: u32,
                output_format: u32,
            ) -> *mut c_void;
            pub fn rdx_direct_encoder_test_decode(
                decoder: *mut c_void,
                data: *const u8,
                length: usize,
                out: *mut u8,
                capacity: usize,
                width: *mut u32,
                height: *mut u32,
            ) -> u32;
            pub fn rdx_direct_encoder_test_decoder_destroy(decoder: *mut c_void);
            pub fn rdx_direct_encoder_test_hold_outputs(
                encoder: *mut super::ffi::Encoder,
                hold: i32,
            ) -> u32;
            pub fn rdx_direct_encoder_test_use_nominal_pts(
                encoder: *mut super::ffi::Encoder,
            ) -> u32;
            pub fn CVPixelBufferRelease(pixels: *mut c_void);
            pub fn CFGetRetainCount(object: *const c_void) -> isize;
        }
    }

    const WHITE: u32 = 0xffffff;
    const INK: u32 = 0x202020;
    const OUTPUT_WAIT: Duration = Duration::from_secs(3);
    /// Long enough that a frame the encoder should not produce would have arrived.
    const QUIET: Duration = Duration::from_millis(250);

    static H264_READY: LazyLock<Result<(), String>> = LazyLock::new(|| {
        let started = Instant::now();
        let (sender, result) = mpsc::channel();
        std::thread::spawn(move || {
            // SAFETY: native owns the session, buffer, and callback state for the entire operation.
            let _ = sender.send(unsafe { native::rdx_direct_encoder_test_probe_h264() });
        });
        let remaining = OUTPUT_WAIT.saturating_sub(started.elapsed());
        match result.recv_timeout(remaining) {
            Ok(0) => Ok(()),
            Ok(status) => Err(format!(
                "accelerated low-latency H.264 probe failed with status {status}"
            )),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(format!(
                "accelerated low-latency H.264 probe exceeded {OUTPUT_WAIT:?}"
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("accelerated low-latency H.264 probe worker disconnected".into())
            }
        }
    });

    fn require_h264() {
        if let Err(error) = H264_READY.as_ref() {
            panic!("{error}");
        }
    }

    /// A synthetic ScreenCaptureKit-like buffer: IOSurface-backed BGRA, tagged sRGB.
    struct Buffer(*mut c_void);

    impl Buffer {
        fn new(width: u32, height: u32) -> Self {
            // SAFETY: plain constructor; NULL is checked below.
            let pixels = unsafe { native::rdx_direct_encoder_test_buffer(width, height, WHITE) };
            assert!(!pixels.is_null(), "test buffer {width}x{height}");
            Self(pixels)
        }

        fn fill(&self, x: u32, y: u32, width: u32, height: u32, rgb: u32) {
            // SAFETY: `self.0` is a live pixel buffer.
            assert_eq!(
                unsafe { native::rdx_direct_encoder_test_fill(self.0, x, y, width, height, rgb) },
                0
            );
        }

        fn text(&self, x: f64, y: f64, size: f64, text: &str) {
            let text = std::ffi::CString::new(text).expect("no NUL");
            // SAFETY: `self.0` is a live pixel buffer and `text` a NUL-terminated string.
            let status = unsafe {
                native::rdx_direct_encoder_test_draw_text(self.0, x, y, size, text.as_ptr(), INK)
            };
            assert_eq!(status, 0);
        }

        /// A screen of text lines that differ with `seed`, like switching documents. Every line has the same length,
        /// so screens of different seeds cost about the same to encode.
        fn text_screen(width: u32, height: u32, seed: u32) -> Self {
            let buffer = Self::new(width, height);
            let line_height = 36;
            for line in 0..height / line_height {
                let words: Vec<String> = (0..24)
                    .map(|word| {
                        format!(
                            "{:08x}",
                            hash(seed.wrapping_mul(7919) ^ (line * 131 + word))
                        )
                    })
                    .collect();
                buffer.text(6.0, f64::from(line * line_height), 13.0, &words.join(" "));
            }
            buffer
        }

        /// A 420v buffer of BGRA rows, as capture hands the encoder in a session without a WebRTC peer.
        fn nv12(width: u32, height: u32, bgra: &[u8]) -> Self {
            // SAFETY: `bgra` holds `height` rows of `width * 4` bytes; NULL is checked below.
            let pixels = unsafe {
                native::rdx_direct_encoder_test_nv12_buffer_from_bgra(
                    width,
                    height,
                    bgra.as_ptr(),
                    width as usize * 4,
                )
            };
            assert!(!pixels.is_null(), "420v buffer {width}x{height}");
            Self(pixels)
        }

        fn retain_count(&self) -> isize {
            // SAFETY: `self.0` is a live CoreFoundation object.
            unsafe { native::CFGetRetainCount(self.0) }
        }

        fn submit_to(&self, encoder: &DirectEncoder, capture_us: i64) {
            // SAFETY: `self.0` is a valid CVPixelBufferRef for the call.
            unsafe { encoder.submit(self.0, capture_us) };
        }
    }

    impl Drop for Buffer {
        fn drop(&mut self) {
            // SAFETY: this buffer owns one retain.
            unsafe { native::CVPixelBufferRelease(self.0) };
        }
    }

    fn hash(mut value: u32) -> u32 {
        value ^= value >> 16;
        value = value.wrapping_mul(0x7feb_352d);
        value ^= value >> 15;
        value = value.wrapping_mul(0x846c_a68b);
        value ^ (value >> 16)
    }

    #[derive(Debug, Clone)]
    struct Frame {
        data: Vec<u8>,
        key: bool,
        recovery: bool,
        capture_us: i64,
        encoded_us: i64,
        width: u32,
        height: u32,
    }

    impl Frame {
        /// NAL unit types in order; every unit must start with a four-byte start code.
        fn nal_types(&self) -> Vec<u8> {
            let data = &self.data;
            assert!(data.starts_with(&[0, 0, 0, 1]), "Annex-B start code first");
            let mut types = Vec::new();
            let mut at = 0;
            while at + 4 < data.len() {
                if data[at..at + 4] == [0, 0, 0, 1] {
                    types.push(data[at + 4] & 0x1f);
                    at += 5;
                } else {
                    at += 1;
                }
            }
            types
        }

        /// HEVC NAL unit types in order (H.265 7.3.1.2: bits 1-6 of the first header byte).
        fn hevc_nal_types(&self) -> Vec<u8> {
            let data = &self.data;
            assert!(data.starts_with(&[0, 0, 0, 1]), "Annex-B start code first");
            (0..data.len().saturating_sub(5))
                .filter(|&at| data[at..at + 4] == [0, 0, 0, 1])
                .map(|at| data[at + 4] >> 1 & 0x3f)
                .collect()
        }

        /// The PPS's `entropy_coding_mode_flag` (H.264 7.3.2.2): true for CABAC, false for CAVLC.
        fn pps_cabac(&self) -> bool {
            let data = &self.data;
            let start = (0..data.len() - 4)
                .find(|&at| data[at..at + 4] == [0, 0, 0, 1] && data[at + 4] & 0x1f == 8)
                .expect("a PPS");
            let mut bits = Bits {
                data: &data[start + 5..],
                at: 0,
            };
            bits.ue(); // pic_parameter_set_id
            bits.ue(); // seq_parameter_set_id
            bits.bit()
        }
    }

    /// Reads an RBSP bit by bit. The PPS's first fields come before any emulation-prevention byte could.
    struct Bits<'a> {
        data: &'a [u8],
        at: usize,
    }

    impl Bits<'_> {
        fn bit(&mut self) -> bool {
            let bit = self.data[self.at / 8] >> (7 - self.at % 8) & 1 == 1;
            self.at += 1;
            bit
        }

        fn ue(&mut self) -> u32 {
            let mut zeros = 0;
            while !self.bit() {
                zeros += 1;
            }
            (0..zeros).fold(1u32, |value, _| value << 1 | u32::from(self.bit())) - 1
        }
    }

    struct Harness {
        encoder: DirectEncoder,
        frames: mpsc::Receiver<Frame>,
        failures: mpsc::Receiver<i32>,
        gate: Arc<AtomicBool>,
    }

    fn settings() -> EncoderSettings {
        EncoderSettings {
            bitrate_bps: 25_000_000,
            expected_fps: 60,
            max_qp: 36,
            low_latency_rc: true,
            companion: false,
            cavlc: false,
            codec: Codec::H264,
        }
    }

    impl Harness {
        fn new() -> Self {
            Self::with(settings())
        }

        fn with(settings: EncoderSettings) -> Self {
            require_h264();
            let (frame_sender, frames) = mpsc::channel();
            let (failure_sender, failures) = mpsc::channel();
            let gate = Arc::new(AtomicBool::new(true));
            let admission_gate = gate.clone();
            let encoder = DirectEncoder::new(
                settings,
                Box::new(move |output| {
                    let _ = frame_sender.send(Frame {
                        data: output.data.to_vec(),
                        key: output.key,
                        recovery: output.recovery,
                        capture_us: output.capture_us,
                        encoded_us: output.encoded_us,
                        width: output.width,
                        height: output.height,
                    });
                }),
                Box::new(move |status| {
                    let _ = failure_sender.send(status);
                }),
                Box::new(move || admission_gate.load(Ordering::SeqCst)),
            )
            .expect("encoder");
            Self {
                encoder,
                frames,
                failures,
                gate,
            }
        }

        #[track_caller]
        fn next(&self) -> Frame {
            match self.frames.recv_timeout(OUTPUT_WAIT) {
                Ok(frame) => frame,
                Err(error) => panic!(
                    "an encoded frame: {error}; stats: {:?}; failure callback: {:?}",
                    self.encoder.stats(),
                    self.failures.try_recv()
                ),
            }
        }

        fn assert_quiet(&self) {
            if let Ok(frame) = self.frames.recv_timeout(QUIET) {
                panic!(
                    "unexpected frame: key {} capture {}",
                    frame.key, frame.capture_us
                );
            }
        }

        fn set_gate(&self, open: bool) {
            self.gate.store(open, Ordering::SeqCst);
        }

        fn hold_outputs(&self, hold: bool) {
            // SAFETY: the encoder is live.
            let status = unsafe {
                native::rdx_direct_encoder_test_hold_outputs(
                    self.encoder.raw.as_ptr(),
                    i32::from(hold),
                )
            };
            assert_eq!(status, 0);
        }

        fn use_nominal_pts(&self) {
            // SAFETY: the encoder is live, and native serializes its private presentation clock on its queue.
            let status = unsafe {
                native::rdx_direct_encoder_test_use_nominal_pts(self.encoder.raw.as_ptr())
            };
            assert_eq!(status, 0);
        }

        /// Starts running on a first buffer and returns its key frame.
        fn start(&self, buffer: &Buffer, capture_us: i64) -> Frame {
            buffer.submit_to(&self.encoder, capture_us);
            self.encoder.set_running(true);
            let frame = self.next();
            assert!(frame.key, "running starts with a key frame");
            frame
        }
    }

    fn now_us() -> i64 {
        // SAFETY: reads the host clock.
        unsafe { native::rdx_direct_encoder_test_now_us() }
    }

    fn decode_sequence(frames: &[&Frame], codec: Codec) -> (u32, u32, Vec<u8>) {
        assert!(!frames.is_empty());
        // SAFETY: plain constructor; destroyed below.
        let decoder = unsafe { native::rdx_direct_encoder_test_decoder_create(codec.id(), 0) };
        assert!(!decoder.is_null());
        let mut last = (0, 0, Vec::new());
        for (idx, frame) in frames.iter().enumerate() {
            let mut out = vec![0u8; frame.width as usize * frame.height as usize * 4];
            let (mut width, mut height) = (0, 0);
            // SAFETY: the pointers are valid for their lengths during the call.
            let status = unsafe {
                native::rdx_direct_encoder_test_decode(
                    decoder,
                    frame.data.as_ptr(),
                    frame.data.len(),
                    out.as_mut_ptr(),
                    out.len(),
                    &mut width,
                    &mut height,
                )
            };
            if status != 0 {
                // SAFETY: created above.
                unsafe { native::rdx_direct_encoder_test_decoder_destroy(decoder) };
                panic!("frame {idx} decoded with status {status}");
            }
            last = (width, height, out);
        }
        // SAFETY: created above.
        unsafe { native::rdx_direct_encoder_test_decoder_destroy(decoder) };
        last
    }

    fn decode(frame: &Frame, codec: Codec) -> (u32, u32, Vec<u8>) {
        decode_sequence(&[frame], codec)
    }

    /// Builds and runs `native/direct_encoder_capture_test.m`, which drives the capture pixel callback through the
    /// stream output handler without ScreenCaptureKit.
    #[test]
    fn capture_pixel_callback_native_tests() {
        let native = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("native");
        let directory =
            std::env::temp_dir().join(format!("rdx-capture-pixel-test-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("test directory");
        let binary = directory.join("capture_pixel_test");
        let mut compile = std::process::Command::new("xcrun");
        compile
            .args([
                "clang",
                "-fobjc-arc",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-mmacosx-version-min=13.0",
            ])
            .args([
                "-DRDX_DESKTOP_CAPTURE_TESTING=1",
                "-DRDX_RELEASE_HOST=0",
                "-DRDX_PUBLIC_SESSION=1",
            ])
            .arg(native.join("direct_encoder_capture_test.m"))
            .arg(native.join("desktop_capture.m"))
            .arg(native.join("audio_tap.m"))
            .arg(native.join("tap_blocks.m"))
            .arg(native.join("app_window.m"))
            .arg(native.join("viewing_notice.m"));
        for framework in [
            "Foundation",
            "AppKit",
            "ApplicationServices",
            "AudioToolbox",
            "CoreAudio",
            "CoreGraphics",
            "CoreMedia",
            "CoreVideo",
            "ScreenCaptureKit",
        ] {
            compile.args(["-framework", framework]);
        }
        let status = compile
            .arg("-o")
            .arg(&binary)
            .status()
            .expect("xcrun clang");
        assert!(status.success(), "native capture test compiles");
        let output = std::process::Command::new(&binary)
            .output()
            .expect("native capture test runs");
        let _ = std::fs::remove_dir_all(&directory);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn preference_overrides_the_named_default() {
        assert!(low_latency_rc_from(1));
        assert!(!low_latency_rc_from(0));
        assert_eq!(low_latency_rc_from(-1), LOW_LATENCY_RC_DEFAULT);
    }

    #[test]
    fn low_latency_rate_control_is_the_default_without_a_preference() {
        // §7.7's constrained QP cap must reach P-frames mid-session, which only low-latency rate control does.
        assert!(low_latency_rc_from(-1));
    }

    fn code_page(width: u32, height: u32, stride: usize, seed: u32) -> Vec<u8> {
        let mut bgra = vec![0u8; stride * height as usize];
        // SAFETY: `bgra` holds `height` rows of `stride` bytes.
        let status = unsafe {
            native::rdx_direct_encoder_test_render_code_page(
                bgra.as_mut_ptr(),
                width,
                height,
                stride,
                f64::from(width) / 1728.0,
                seed,
            )
        };
        assert_eq!(status, 0);
        bgra
    }

    #[test]
    fn code_page_is_the_latency_benchs_dense_coloured_text() {
        let (width, height) = (1188, 768);
        let page = code_page(width, height, width as usize * 4, 0x5244_5831);
        assert_eq!(
            page,
            code_page(width, height, width as usize * 4, 0x5244_5831),
            "a fixed seed draws the same page"
        );
        assert_ne!(page, code_page(width, height, width as usize * 4, 7));
        let pixels: Vec<&[u8; 4]> = page.as_chunks::<4>().0.iter().collect();
        let inked = pixels.iter().filter(|p| p[..3] != [255, 255, 255]).count();
        assert!(
            inked * 5 > pixels.len(),
            "dense text: {inked} of {} pixels inked",
            pixels.len()
        );
        // The responder's blue ink (sRGB 0.1, 0.2, 0.7), in BGRA.
        let blue = pixels
            .iter()
            .filter(|p| {
                let [b, g, r] = [p[0], p[1], p[2]].map(i32::from);
                b > 140 && b > r + 80 && b > g + 60
            })
            .count();
        assert!(blue > 100, "{blue} blue pixels");
        assert!(pixels.iter().all(|p| p[3] == 255), "opaque");
        let padded = code_page(width, height, width as usize * 4 + 64, 0x5244_5831);
        assert_eq!(&padded[..width as usize * 4], &page[..width as usize * 4]);
    }

    #[test]
    fn hardware_encoder_is_available() {
        assert!(DirectEncoder::available());
        let codecs = DirectEncoder::codecs();
        assert!(codecs.contains(&Codec::H264) && codecs.contains(&Codec::Hevc));
    }

    #[test]
    fn out_of_range_settings_are_invalid() {
        for settings in [
            EncoderSettings {
                bitrate_bps: 99_999,
                ..settings()
            },
            EncoderSettings {
                bitrate_bps: 200_000_001,
                ..settings()
            },
            EncoderSettings {
                expected_fps: 0,
                ..settings()
            },
            EncoderSettings {
                expected_fps: 241,
                ..settings()
            },
            EncoderSettings {
                max_qp: 52,
                ..settings()
            },
        ] {
            let result = DirectEncoder::new(
                settings,
                Box::new(|_| {}),
                Box::new(|_| {}),
                Box::new(|| true),
            );
            assert_eq!(result.err(), Some(EncoderError::Invalid), "{settings:?}");
        }
    }

    #[test]
    fn stopped_encoder_keeps_the_newest_buffer_and_starts_with_its_idr() {
        let harness = Harness::new();
        let first = Buffer::new(640, 400);
        let newest = Buffer::new(640, 400);
        newest.text(10.0, 10.0, 20.0, "newest");
        first.submit_to(&harness.encoder, 1_000);
        newest.submit_to(&harness.encoder, 2_000);
        harness.assert_quiet();
        harness.encoder.set_running(true);
        let frame = harness.next();
        assert!(frame.key);
        assert_eq!(frame.capture_us, 2_000);
        assert_eq!((frame.width, frame.height), (640, 400));
        assert!(frame.encoded_us > 0);
        let types = frame.nal_types();
        assert_eq!(&types[..2], &[7, 8], "SPS and PPS lead the IDR");
        assert!(types.contains(&5), "an IDR slice");
        assert_eq!(decode(&frame, Codec::H264).0, 640);
        harness.assert_quiet();
    }

    #[test]
    fn every_idr_carries_sps_and_pps_and_p_frames_do_not() {
        let harness = Harness::new();
        let buffer = Buffer::new(640, 400);
        harness.start(&buffer, 1);
        buffer.fill(20, 20, 16, 16, INK);
        buffer.submit_to(&harness.encoder, 2);
        let delta = harness.next();
        assert!(!delta.key);
        assert!(!delta.nal_types().contains(&7));
        assert!(delta.nal_types().contains(&1));
        assert_eq!(harness.encoder.refresh(true), Admission::Accepted);
        let forced = harness.next();
        assert!(forced.key);
        assert_eq!(&forced.nal_types()[..2], &[7, 8]);
        assert_eq!(
            forced.capture_us, 2,
            "a refresh re-encodes the newest capture"
        );
        assert_eq!(harness.encoder.refresh(false), Admission::Accepted);
        assert!(!harness.next().key);
    }

    /// HEVC types (H.265 table 7-1): VPS 32, SPS 33, PPS 34; IDR_W_RADL 19 and IDR_N_LP 20 are IRAP pictures, as
    /// is CRA 21; TRAIL_R 1 and TRAIL_N 0 are not.
    const HEVC_PARAMETER_SETS: [u8; 3] = [32, 33, 34];

    fn is_hevc_irap(types: &[u8]) -> bool {
        types.iter().any(|kind| (16..=21).contains(kind))
    }

    #[test]
    fn every_hevc_key_frame_leads_with_vps_sps_and_pps_and_decodes_on_its_own() {
        let harness = Harness::with(EncoderSettings {
            codec: Codec::Hevc,
            ..settings()
        });
        let buffer = Buffer::new(640, 400);
        let start = harness.start(&buffer, 1);
        let types = start.hevc_nal_types();
        assert_eq!(&types[..3], &HEVC_PARAMETER_SETS, "{types:?}");
        assert!(is_hevc_irap(&types), "{types:?}");
        assert_eq!(decode(&start, Codec::Hevc).0, 640);
        assert_eq!(harness.encoder.stats().codec, Some(Codec::Hevc));
        buffer.fill(20, 20, 16, 16, INK);
        buffer.submit_to(&harness.encoder, 2);
        let delta = harness.next();
        assert!(!delta.key);
        let types = delta.hevc_nal_types();
        assert!(!types.iter().any(|kind| HEVC_PARAMETER_SETS.contains(kind)));
        assert!(!is_hevc_irap(&types), "{types:?}");
        assert_eq!(harness.encoder.refresh(true), Admission::Accepted);
        let forced = harness.next();
        assert!(forced.key);
        assert_eq!(&forced.hevc_nal_types()[..3], &HEVC_PARAMETER_SETS);
        assert_eq!(decode(&forced, Codec::Hevc).0, 640);
    }

    #[test]
    fn a_new_codec_starts_with_a_key_frame_of_that_codec() {
        let harness = Harness::new();
        let buffer = Buffer::new(640, 400);
        let first = harness.start(&buffer, 1);
        assert_eq!(&first.nal_types()[..2], &[7, 8]);
        assert_eq!(harness.encoder.set_codec(Codec::Hevc), Ok(()));
        buffer.fill(20, 20, 16, 16, INK);
        buffer.submit_to(&harness.encoder, 2);
        let switched = harness.next();
        assert!(
            switched.key,
            "the first frame of the new codec is a key frame"
        );
        assert_eq!(&switched.hevc_nal_types()[..3], &HEVC_PARAMETER_SETS);
        assert_eq!(decode(&switched, Codec::Hevc).0, 640);
        assert_eq!(harness.encoder.stats().sessions, 2);
        assert_eq!(harness.encoder.stats().codec, Some(Codec::Hevc));
    }

    fn assert_no_periodic_key_frames(low_latency_rc: bool) {
        let harness = Harness::with(EncoderSettings {
            low_latency_rc,
            ..settings()
        });
        let buffer = Buffer::new(320, 192);
        harness.start(&buffer, 1);
        // Spread over more than VideoToolbox's default key-frame interval of about 2 s.
        let deadline = Instant::now() + Duration::from_millis(3_500);
        let mut frames = 0;
        while Instant::now() < deadline {
            buffer.fill(frames % 300, 10, 1, 8, INK);
            buffer.submit_to(&harness.encoder, now_us());
            assert!(!harness.next().key, "no key frame after {frames} frames");
            frames += 1;
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn low_latency_rate_control_adds_no_periodic_key_frames() {
        assert_no_periodic_key_frames(true);
    }

    #[test]
    fn default_rate_control_adds_no_periodic_key_frames() {
        assert_no_periodic_key_frames(false);
    }

    #[test]
    fn closed_gate_keeps_only_the_newest_pending_and_kick_encodes_it() {
        let harness = Harness::new();
        harness.set_gate(false);
        let buffers: Vec<Buffer> = (0..3).map(|_| Buffer::new(640, 400)).collect();
        harness.encoder.set_running(true);
        for (index, buffer) in buffers.iter().enumerate() {
            buffer.submit_to(&harness.encoder, 10 + index as i64);
        }
        harness.assert_quiet();
        assert!(harness.encoder.stats().gate_closed >= 1);
        assert_eq!(
            buffers[0].retain_count(),
            1,
            "a replaced buffer is released"
        );
        harness.set_gate(true);
        harness.encoder.kick();
        let frame = harness.next();
        assert!(frame.key, "the start key frame waited for the gate");
        assert_eq!(frame.capture_us, 12);
        harness.assert_quiet();
    }

    /// `replaced_pending` is what the quality policy reads as an encoder too slow for the capture rate (`host_busy`,
    /// issue #169): a capture that replaced one waiting for the encode in flight counts, and one that replaced a
    /// capture the closed admission gate held does not, since that capture waited for the pace, not for the encoder.
    #[test]
    fn a_capture_replaced_at_the_closed_gate_is_not_counted_as_replaced_behind_the_encoder() {
        let harness = Harness::new();
        let buffer = Buffer::new(640, 400);
        harness.start(&buffer, 1);
        harness.hold_outputs(true);
        buffer.fill(40, 40, 30, 30, INK);
        buffer.submit_to(&harness.encoder, 2);
        // A refresh waits for the encoder's queue, so capture 2 is in flight once it answers.
        assert_eq!(harness.encoder.refresh(false), Admission::Busy, "in flight");
        buffer.submit_to(&harness.encoder, 3);
        buffer.submit_to(&harness.encoder, 4);
        assert_eq!(
            harness.encoder.stats().replaced_pending,
            1,
            "capture 4 replaced capture 3 behind the encode"
        );
        harness.set_gate(false);
        harness.hold_outputs(false);
        assert_eq!(harness.next().capture_us, 2);
        // The output's pump found the gate closed before this refresh could run.
        assert_eq!(
            harness.encoder.refresh(false),
            Admission::Busy,
            "pending at the closed gate"
        );
        buffer.submit_to(&harness.encoder, 5);
        buffer.submit_to(&harness.encoder, 6);
        harness.assert_quiet();
        let stats = harness.encoder.stats();
        assert_eq!(
            stats.replaced_pending, 1,
            "captures 5 and 6 replaced captures the closed gate held"
        );
        assert!(stats.gate_closed >= 1);
        harness.set_gate(true);
        harness.hold_outputs(true);
        harness.encoder.kick();
        assert_eq!(harness.encoder.refresh(false), Admission::Busy, "in flight");
        // The encode of capture 6 ended the gate's hold: a replacement behind it counts again.
        buffer.submit_to(&harness.encoder, 7);
        buffer.submit_to(&harness.encoder, 8);
        assert_eq!(
            harness.encoder.stats().replaced_pending,
            2,
            "capture 8 replaced capture 7 behind the encode"
        );
        harness.hold_outputs(false);
        assert_eq!(harness.next().capture_us, 6, "the newest capture");
        assert_eq!(harness.next().capture_us, 8);
        harness.assert_quiet();
    }

    #[test]
    fn key_frame_forced_while_the_gate_is_closed_applies_after_it_opens() {
        let harness = Harness::new();
        let buffer = Buffer::new(640, 400);
        harness.start(&buffer, 1);
        harness.set_gate(false);
        buffer.fill(40, 40, 30, 30, INK);
        buffer.submit_to(&harness.encoder, 2);
        assert_eq!(harness.encoder.refresh(true), Admission::Busy);
        harness.assert_quiet();
        harness.set_gate(true);
        harness.encoder.kick();
        let frame = harness.next();
        assert!(frame.key);
        assert_eq!(frame.capture_us, 2);
    }

    #[test]
    fn refresh_is_busy_while_stopped_empty_in_flight_pending_or_gated() {
        let harness = Harness::new();
        assert_eq!(harness.encoder.refresh(false), Admission::Busy, "stopped");
        harness.encoder.set_running(true);
        assert_eq!(harness.encoder.refresh(false), Admission::Busy, "no buffer");
        let buffer = Buffer::new(640, 400);
        buffer.submit_to(&harness.encoder, 1);
        assert!(harness.next().key);
        harness.hold_outputs(true);
        assert_eq!(harness.encoder.refresh(false), Admission::Accepted);
        assert_eq!(harness.encoder.refresh(false), Admission::Busy, "in flight");
        buffer.submit_to(&harness.encoder, 2);
        assert_eq!(harness.encoder.refresh(false), Admission::Busy, "pending");
        harness.hold_outputs(false);
        assert_eq!(harness.next().capture_us, 1, "the refresh");
        assert_eq!(harness.next().capture_us, 2, "the pending capture after it");
        harness.set_gate(false);
        let gated = harness.encoder.stats().gate_closed;
        assert_eq!(
            harness.encoder.refresh(false),
            Admission::Busy,
            "gate closed"
        );
        assert_eq!(harness.encoder.stats().gate_closed, gated + 1);
        assert_eq!(harness.encoder.stats().refreshes, 1);
    }

    #[test]
    fn key_frame_forced_while_busy_queues_newest_for_immediate_recovery() {
        let harness = Harness::new();
        let buffer = Buffer::new(640, 400);
        harness.start(&buffer, 1);
        harness.hold_outputs(true);
        assert_eq!(harness.encoder.refresh(false), Admission::Accepted);
        assert_eq!(harness.encoder.refresh(true), Admission::Busy);
        harness.hold_outputs(false);
        assert!(!harness.next().key, "the frame already in flight");
        let forced = harness.next();
        assert!(
            forced.key,
            "the forced key frame queued while busy emits right after the in-flight frame"
        );
        assert_eq!(forced.capture_us, 1);
        harness.assert_quiet();

        // Gate closed on a still screen: refresh(true) queues newest so kick() emits an IDR.
        harness.set_gate(false);
        assert_eq!(harness.encoder.refresh(true), Admission::Busy);
        harness.assert_quiet();
        harness.set_gate(true);
        harness.encoder.kick();
        let recovered = harness.next();
        assert!(recovered.key, "still-screen key frame after gate opens");
        assert_eq!(recovered.capture_us, 1);
    }

    /// Every frame until the one of capture `last`, which must come.
    fn frames_until(harness: &Harness, last: i64) -> Vec<Frame> {
        let mut frames = Vec::new();
        loop {
            let frame = harness.next();
            let is_last = frame.capture_us == last;
            frames.push(frame);
            if is_last {
                return frames;
            }
        }
    }

    /// "Frame-rate cap": captures that come faster than the cap wait as the pending buffer, the newest replacing
    /// the older, and the last one is encoded once the interval ends with nothing else to start it. Load can only
    /// make encodes fewer, so the bound below holds on a busy machine too.
    #[test]
    fn a_frame_rate_cap_holds_early_captures_pending_and_encodes_the_last_without_key_frames() {
        const CAP_FPS: u32 = 20;
        const CAPTURES: i64 = 60;
        let interval_us = 1_000_000 / i64::from(CAP_FPS);
        let harness = Harness::new();
        let buffer = Buffer::new(640, 400);
        harness.start(&buffer, 1);
        harness.encoder.set_max_fps(CAP_FPS);
        let started = now_us();
        for index in 0..CAPTURES {
            buffer.fill((index as u32 % 60) * 10, 100, 8, 8, INK);
            buffer.submit_to(&harness.encoder, 2 + index);
            std::thread::sleep(Duration::from_millis(4));
        }
        let frames = frames_until(&harness, 1 + CAPTURES);
        let elapsed = now_us() - started;
        let allowed = elapsed / interval_us + 2;
        assert!(
            frames.len() as i64 <= allowed,
            "{} encodes in {elapsed} µs under a {CAP_FPS} fps cap",
            frames.len()
        );
        assert!(
            frames.iter().all(|frame| !frame.key),
            "a held capture forces no key frame"
        );
        let stats = harness.encoder.stats();
        assert_eq!(stats.key_frames, 1);
        // A capture the cap held is no sign of a busy encoder: the policy reads replaced_pending as one.
        let held = CAPTURES - frames.len() as i64;
        assert!(
            (stats.replaced_pending as i64) < held / 2,
            "{} of {held} held captures counted as replaced while the encoder was busy",
            stats.replaced_pending
        );

        harness.encoder.set_max_fps(0);
        for index in 0..3 {
            buffer.fill(index * 10, 200, 8, 8, INK);
            buffer.submit_to(&harness.encoder, 100 + i64::from(index));
            assert_eq!(harness.next().capture_us, 100 + i64::from(index), "no cap");
        }
    }

    /// Under a cap a scheduled refresh waits for the interval like a capture, and says so; a forced key frame does
    /// not wait, since a viewer that asked for one cannot decode until it comes, but it spends the interval.
    #[test]
    fn under_a_frame_rate_cap_a_refresh_is_busy_within_the_interval_and_a_forced_key_is_not() {
        let interval = Duration::from_secs(1);
        let harness = Harness::new();
        let buffer = Buffer::new(640, 400);
        harness.start(&buffer, 1);
        // One frame a second: the forced key frame comes within the start key frame's interval.
        harness.encoder.set_max_fps(1);
        let forced = Instant::now();
        assert_eq!(harness.encoder.refresh(true), Admission::Accepted);
        assert!(harness.next().key, "the forced key frame");
        // Past the start key frame's interval: only the forced key frame's own start holds the refresh.
        std::thread::sleep(
            (interval + Duration::from_millis(100)).saturating_sub(forced.elapsed()),
        );
        assert_eq!(
            harness.encoder.refresh(false),
            Admission::Busy,
            "within the forced key frame's interval"
        );
        harness.assert_quiet();
        let refreshes = harness.encoder.stats().refreshes;
        assert_eq!(refreshes, 1, "a refresh the cap held started nothing");
    }

    /// A change after a quiet spell is encoded as it arrives, also just after an idle refresh: the refresh
    /// re-encodes a picture the viewer has, so it spends none of the cap's interval. Before, the capture that
    /// followed waited half an interval behind it (8 ms under the 60 fps cap of a 60 Hz viewer). A refresh the
    /// cap holds is the test above; how many captures the cap admits, the one before it.
    #[test]
    fn under_a_frame_rate_cap_a_capture_right_after_an_idle_refresh_is_not_held() {
        const CAP_FPS: u32 = 2;
        let interval = Duration::from_micros(1_000_000 / u64::from(CAP_FPS));
        let harness = Harness::new();
        let buffer = Buffer::new(640, 400);
        harness.start(&buffer, 1);
        harness.encoder.set_max_fps(CAP_FPS);
        // Quiet for longer than an interval: the cap would let a capture start now.
        std::thread::sleep(interval + Duration::from_millis(50));
        assert_eq!(harness.encoder.refresh(false), Admission::Accepted);
        assert_eq!(harness.next().capture_us, 1, "the refresh");
        buffer.fill(0, 0, 50, 50, INK);
        let submitted = Instant::now();
        buffer.submit_to(&harness.encoder, 2);
        assert_eq!(harness.next().capture_us, 2);
        let waited = submitted.elapsed();
        assert!(
            waited < interval / 4,
            "the capture after the refresh waited {waited:?} under a {interval:?} interval"
        );
        assert_eq!(
            harness.encoder.refresh(false),
            Admission::Busy,
            "the capture's own encode still holds the next refresh to the cap"
        );
    }

    /// An idle forced key frame is a new picture the viewer must decode, not a refresh of one it has: it starts at
    /// once and spends the cap's interval like a capture (§8.3), so the capture that follows it waits.
    #[test]
    fn under_a_frame_rate_cap_a_capture_right_after_an_idle_forced_key_is_held() {
        const CAP_FPS: u32 = 2;
        let interval = Duration::from_micros(1_000_000 / u64::from(CAP_FPS));
        let harness = Harness::new();
        let buffer = Buffer::new(640, 400);
        harness.start(&buffer, 1);
        harness.encoder.set_max_fps(CAP_FPS);
        // Quiet for longer than an interval: the cap would let a capture start now.
        std::thread::sleep(interval + Duration::from_millis(50));
        let forced = Instant::now();
        assert_eq!(harness.encoder.refresh(true), Admission::Accepted);
        assert!(harness.next().key, "the forced key frame");
        buffer.fill(0, 0, 50, 50, INK);
        buffer.submit_to(&harness.encoder, 2);
        assert_eq!(harness.next().capture_us, 2);
        // The cap starts the next encode no sooner than half an interval after the forced key frame's start.
        let since_forced = forced.elapsed();
        assert!(
            since_forced >= interval / 2,
            "the capture started {since_forced:?} after the forced key frame under a {interval:?} interval"
        );
    }

    #[test]
    fn watchdog_stops_a_stalled_encoder_with_the_stalled_status() {
        let harness = Harness::new();
        let buffer = Buffer::new(640, 400);
        harness.start(&buffer, 1);
        harness.encoder.inject_stall();
        buffer.fill(0, 0, 50, 50, INK);
        let submitted = Instant::now();
        buffer.submit_to(&harness.encoder, 2);
        let status = harness
            .failures
            .recv_timeout(OUTPUT_WAIT)
            .expect("a failure");
        let elapsed = submitted.elapsed();
        assert_eq!(status, STATUS_STALLED);
        assert!(
            elapsed >= Duration::from_millis(450),
            "fired after {elapsed:?}"
        );
        assert!(elapsed < Duration::from_secs(2), "fired after {elapsed:?}");
        let stats = harness.encoder.stats();
        assert_eq!(stats.stalls, 1);
        assert_eq!(stats.failures, 1);
        assert_eq!(harness.encoder.refresh(false), Admission::Busy, "stopped");
        buffer.submit_to(&harness.encoder, 3);
        harness.assert_quiet();
        assert!(harness.failures.try_recv().is_err(), "one failure");
    }

    /// A change that rate control drops produces no output, and the stats count it: a caller waiting for that frame's
    /// output learns from the count that none will come. At 100 kbps a full-screen text change after the key frame is
    /// far over its budget.
    #[test]
    fn a_frame_that_rate_control_drops_is_counted() {
        let harness = Harness::with(EncoderSettings {
            bitrate_bps: 100_000,
            max_qp: 0,
            ..settings()
        });
        harness.start(&Buffer::text_screen(1280, 828, 0), now_us());
        Buffer::text_screen(1280, 828, 1).submit_to(&harness.encoder, now_us());
        harness.assert_quiet();
        let stats = harness.encoder.stats();
        assert_eq!((stats.encoded, stats.dropped), (1, 1));
    }

    /// The mean size of a burst of full-screen text changes at the current QP cap. One change per 60 fps frame
    /// interval far exceeds the frame budget at a constrained bitrate, so the cap binds. Each burst starts after the
    /// data-rate window has drained. Low-latency rate control drops changes over its budget, most after the cap
    /// is lowered again, so only produced frames count.
    const CHANGE_SPACING: Duration = Duration::from_millis(16);
    const RATE_WINDOW_DRAIN: Duration = Duration::from_millis(2_000);
    const CHANGES_PER_CAP: u32 = 10;

    fn mean_change_bytes(harness: &Harness, burst: u32) -> f64 {
        let screens: Vec<Buffer> = (0..CHANGES_PER_CAP)
            .map(|change| Buffer::text_screen(1280, 828, 1 + burst * CHANGES_PER_CAP + change))
            .collect();
        let mut sizes = Vec::new();
        std::thread::sleep(RATE_WINDOW_DRAIN);
        for screen in &screens {
            std::thread::sleep(CHANGE_SPACING);
            screen.submit_to(&harness.encoder, now_us());
            if let Ok(frame) = harness.frames.recv_timeout(Duration::from_millis(500)) {
                assert!(!frame.key);
                sizes.push(frame.data.len() as f64);
            }
        }
        assert!(sizes.len() >= 2, "too many dropped changes: {sizes:?}");
        sizes.iter().sum::<f64>() / sizes.len() as f64
    }

    #[test]
    fn low_latency_rate_control_applies_a_changed_max_qp_to_the_next_p_frames_both_ways() {
        // At a constrained bitrate (§7.7) a full-screen change far exceeds its frame budget, so the QP cap binds, as
        // the constrained cap assumes. §7.6 rule 3 restores 36 after its constrained key frame, so lowering the cap
        // must take effect as well, without a key frame. The default session ignores both changes (§8.1).
        const CONSTRAINED_BPS: u32 = 6_000_000;
        let harness = Harness::with(EncoderSettings {
            bitrate_bps: CONSTRAINED_BPS,
            max_qp: 36,
            low_latency_rc: true,
            ..settings()
        });
        harness.use_nominal_pts();
        harness.start(&Buffer::text_screen(1280, 828, 0), now_us());
        let capped_36 = mean_change_bytes(&harness, 0);
        harness.encoder.set_rate(CONSTRAINED_BPS, 60, 44);
        let capped_44 = mean_change_bytes(&harness, 1);
        harness.encoder.set_rate(CONSTRAINED_BPS, 60, 36);
        let restored_36 = mean_change_bytes(&harness, 2);
        assert!(
            capped_44 < capped_36 * 0.85 && capped_44 < restored_36 * 0.85,
            "max_qp 36: {capped_36:.0} B, 44: {capped_44:.0} B, back to 36: {restored_36:.0} B"
        );
        assert_eq!(harness.encoder.stats().sessions, 1);
    }

    #[test]
    fn default_rate_control_applies_a_new_qp_cap_with_a_new_session_at_the_next_key_frame() {
        let harness = Harness::with(EncoderSettings {
            low_latency_rc: false,
            ..settings()
        });
        let buffer = Buffer::new(640, 400);
        harness.start(&buffer, 1);
        harness.encoder.set_rate(25_000_000, 60, 44);
        assert_eq!(harness.encoder.refresh(false), Admission::Accepted);
        assert!(!harness.next().key);
        assert_eq!(
            harness.encoder.stats().sessions,
            1,
            "a P-frame keeps the session"
        );
        assert_eq!(harness.encoder.refresh(true), Admission::Accepted);
        assert!(harness.next().key);
        assert_eq!(harness.encoder.stats().sessions, 2);
        assert_eq!(harness.encoder.refresh(true), Admission::Accepted);
        assert!(harness.next().key);
        assert_eq!(
            harness.encoder.stats().sessions,
            2,
            "an unchanged cap keeps the session"
        );
    }

    #[test]
    fn low_latency_rate_control_changes_the_qp_cap_in_the_open_session() {
        let harness = Harness::new();
        let buffer = Buffer::new(640, 400);
        harness.start(&buffer, 1);
        harness.encoder.set_rate(25_000_000, 60, 44);
        assert_eq!(harness.encoder.refresh(true), Admission::Accepted);
        assert!(harness.next().key);
        assert_eq!(harness.encoder.stats().sessions, 1);
    }

    #[test]
    fn stopping_keeps_the_newest_buffer_and_starting_again_sends_its_key_frame() {
        let harness = Harness::new();
        let buffer = Buffer::new(640, 400);
        harness.start(&buffer, 1);
        harness.encoder.set_running(false);
        let later = Buffer::new(640, 400);
        later.fill(0, 0, 100, 100, INK);
        later.submit_to(&harness.encoder, 5);
        harness.assert_quiet();
        assert_eq!(harness.encoder.refresh(true), Admission::Busy);
        harness.encoder.set_running(true);
        let frame = harness.next();
        assert!(frame.key);
        assert_eq!(frame.capture_us, 5, "the buffer kept while stopped");
        assert_eq!(
            harness.encoder.stats().sessions,
            2,
            "stopping released the session"
        );
    }

    #[test]
    fn size_change_opens_a_new_session_whose_first_output_is_an_idr() {
        let harness = Harness::new();
        let small = Buffer::new(640, 400);
        harness.start(&small, 1);
        small.fill(0, 0, 8, 8, INK);
        small.submit_to(&harness.encoder, 2);
        assert!(!harness.next().key);
        let large = Buffer::new(800, 480);
        large.submit_to(&harness.encoder, 3);
        let frame = harness.next();
        assert!(frame.key);
        assert_eq!((frame.width, frame.height), (800, 480));
        assert_eq!(&frame.nal_types()[..2], &[7, 8]);
        assert_eq!(decode(&frame, Codec::H264).0, 800);
        assert_eq!(harness.encoder.stats().sessions, 2);
    }

    /// docs/direct.md §8.1: an encoder that was asked for the companion session has one beside each encoding
    /// session it opens, the one after a size change and the one after a stop too, and the frames come as they
    /// do without it. Its stats still say so once the encoding session has closed. An encoder that was not
    /// asked has none.
    #[test]
    fn the_companion_session_comes_with_every_encoding_session_and_only_when_asked_for() {
        for companion in [false, true] {
            let harness = Harness::with(EncoderSettings {
                companion,
                ..settings()
            });
            assert!(!harness.encoder.stats().companion, "no session yet");
            let small = Buffer::new(640, 400);
            harness.start(&small, 1);
            small.fill(0, 0, 8, 8, INK);
            small.submit_to(&harness.encoder, 2);
            assert!(!harness.next().key, "companion {companion}");
            assert_eq!(harness.encoder.stats().companion, companion);

            let large = Buffer::new(800, 480);
            large.submit_to(&harness.encoder, 3);
            let frame = harness.next();
            assert!(frame.key, "companion {companion}");
            assert_eq!(decode(&frame, Codec::H264).0, 800, "companion {companion}");
            assert_eq!(harness.encoder.stats().companion, companion);

            harness.encoder.set_running(false);
            assert_eq!(harness.encoder.stats().companion, companion, "stopped");
            harness.encoder.set_running(true);
            assert!(harness.next().key, "companion {companion}");
            let stats = harness.encoder.stats();
            assert_eq!((stats.sessions, stats.companion), (3, companion));
            assert_eq!(stats.failures, 0, "companion {companion}");
        }
    }

    /// docs/direct.md §8.1: an encoder that was asked for CAVLC opens every session with it, the one after a size
    /// change too, and its key frames' PPS says so; one that was not asked codes CABAC. Either decodes.
    #[test]
    fn cavlc_is_the_entropy_coding_of_every_session_and_only_when_asked_for() {
        for cavlc in [false, true] {
            let harness = Harness::with(EncoderSettings {
                cavlc,
                ..settings()
            });
            assert!(!harness.encoder.stats().cavlc, "no session yet");
            let small = Buffer::new(640, 400);
            let first = harness.start(&small, 1);
            assert_eq!(first.pps_cabac(), !cavlc, "cavlc {cavlc}");
            assert_eq!(harness.encoder.stats().cavlc, cavlc);

            let large = Buffer::new(800, 480);
            large.fill(0, 0, 100, 100, INK);
            large.submit_to(&harness.encoder, 2);
            let frame = harness.next();
            assert!(frame.key, "cavlc {cavlc}");
            assert_eq!(frame.pps_cabac(), !cavlc, "cavlc {cavlc}");
            assert_eq!(decode(&frame, Codec::H264).0, 800, "cavlc {cavlc}");
            let stats = harness.encoder.stats();
            assert_eq!((stats.sessions, stats.cavlc), (2, cavlc));
            assert_eq!(stats.failures, 0, "cavlc {cavlc}");
        }
    }

    #[test]
    fn cavlc_is_on_for_a_peerless_session_without_a_preference() {
        assert!(cavlc_from(-1));
        assert!(cavlc_from(1));
        assert!(!cavlc_from(0));
    }

    #[test]
    fn the_companion_session_is_on_for_a_peerless_session_without_a_preference() {
        assert!(companion_from(-1));
        assert!(companion_from(1));
        assert!(!companion_from(0));
    }

    /// The display-switch design, section 5, switch step 1: the buffer kept while the encoder is stopped is dropped
    /// when a switch closes the feed, so neither a resume frame nor the next start is made of the display left.
    #[test]
    fn a_dropped_newest_buffer_is_neither_copied_nor_encoded_again() {
        let harness = Harness::new();
        let buffer = Buffer::new(640, 400);
        harness.start(&buffer, 1);
        harness.encoder.set_running(false);
        harness.encoder.drop_newest();
        assert!(harness.encoder.copy_newest().is_none(), "no resume frame");
        harness.encoder.set_running(true);
        harness.assert_quiet();
        let next = Buffer::new(640, 400);
        next.submit_to(&harness.encoder, 9);
        let frame = harness.next();
        assert!(frame.key, "the start's key frame waited for a buffer");
        assert_eq!(frame.capture_us, 9);
    }

    #[test]
    fn copy_newest_returns_tightly_packed_bgra() {
        let harness = Harness::new();
        assert!(harness.encoder.copy_newest().is_none());
        let buffer = Buffer::new(66, 48);
        buffer.fill(1, 2, 1, 1, 0x102030);
        buffer.submit_to(&harness.encoder, 77);
        let newest = harness.encoder.copy_newest().expect("the newest buffer");
        assert_eq!(
            (newest.width, newest.height, newest.capture_us),
            (66, 48, 77)
        );
        assert_eq!(newest.bgra.len(), 66 * 48 * 4);
        let pixel = (2 * 66 + 1) * 4;
        assert_eq!(&newest.bgra[pixel..pixel + 4], &[0x30, 0x20, 0x10, 0xff]);
        assert_eq!(&newest.bgra[0..4], &[0xff, 0xff, 0xff, 0xff]);
    }

    /// docs/direct.md §8.1: a session without a WebRTC peer feeds 420v straight from capture. Such a buffer is
    /// encoded, its colour patches decode within ±2 code values of their source (no colour matching), and no
    /// resume frame is made of it, since only BGRA can become one.
    #[test]
    fn an_nv12_capture_is_encoded_with_its_colours_and_makes_no_resume_frame() {
        const PATCHES: [[u8; 3]; 6] = [
            [0, 0, 0],
            [255, 255, 255],
            [255, 0, 0],
            [0, 255, 0],
            [0, 0, 255],
            [128, 128, 128],
        ];
        let (width, height) = (768u32, 192u32);
        let mut bgra = vec![0u8; width as usize * height as usize * 4];
        for (at, pixel) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let [r, g, b] = PATCHES[at % width as usize * 6 / width as usize];
            *pixel = [b, g, r, 255];
        }
        let harness = Harness::new();
        let buffer = Buffer::nv12(width, height, &bgra);
        let frame = harness.start(&buffer, 5);
        assert_eq!((frame.width, frame.height, frame.capture_us), (768, 192, 5));
        let (_, _, decoded) = decode(&frame, Codec::H264);
        let row = height as usize / 2 * width as usize;
        for (index, rgb) in PATCHES.iter().enumerate() {
            let at = (row + (2 * index + 1) * width as usize / 12) * 4;
            let got = [decoded[at + 2], decoded[at + 1], decoded[at]];
            let error = (0..3)
                .map(|c| (i32::from(got[c]) - i32::from(rgb[c])).abs())
                .max();
            assert!(error <= Some(2), "patch {rgb:?} decoded as {got:?}");
        }
        assert!(
            harness.encoder.stats().nv12,
            "the stats say the input was 420v"
        );
        assert!(harness.encoder.copy_newest().is_none(), "no resume frame");
    }

    #[test]
    fn stats_count_submissions_outputs_and_encode_time() {
        let harness = Harness::new();
        let buffer = Buffer::new(640, 400);
        harness.start(&buffer, 1);
        for index in 0..5 {
            buffer.fill(index * 10, 0, 5, 5, INK);
            buffer.submit_to(&harness.encoder, 2 + i64::from(index));
            harness.next();
        }
        assert_eq!(harness.encoder.refresh(false), Admission::Accepted);
        harness.next();
        let stats = harness.encoder.stats();
        assert_eq!(stats.submitted, 6);
        assert_eq!(stats.encoded, 7);
        assert_eq!(stats.key_frames, 1);
        assert_eq!(stats.refreshes, 1);
        assert_eq!(stats.sessions, 1);
        assert_eq!(stats.failures, 0);
        assert!(!stats.nv12, "BGRA input");
        assert!(stats.encode_p50_us > 0);
        assert!(stats.encode_p50_us <= stats.encode_p90_us);
        assert!(stats.encode_p90_us <= stats.encode_max_us);
        assert!(
            stats.encode_p50_us.is_multiple_of(250) || stats.encode_p50_us == stats.encode_max_us,
            "250 µs buckets"
        );
    }

    #[test]
    fn no_callback_runs_after_drop() {
        require_h264();
        let dropped = Arc::new(AtomicBool::new(false));
        let late = Arc::new(AtomicU64::new(0));
        let outputs = Arc::new(AtomicU64::new(0));
        let (output_dropped, output_late, output_count) =
            (dropped.clone(), late.clone(), outputs.clone());
        let (admission_dropped, admission_late) = (dropped.clone(), late.clone());
        let encoder = DirectEncoder::new(
            settings(),
            Box::new(move |_| {
                output_count.fetch_add(1, Ordering::SeqCst);
                // Keep the queue busy so outputs are still pending when Drop starts.
                std::thread::sleep(Duration::from_millis(2));
                if output_dropped.load(Ordering::SeqCst) {
                    output_late.fetch_add(1, Ordering::SeqCst);
                }
            }),
            Box::new(|_| {}),
            Box::new(move || {
                if admission_dropped.load(Ordering::SeqCst) {
                    admission_late.fetch_add(1, Ordering::SeqCst);
                }
                true
            }),
        )
        .expect("encoder");
        let buffers: Vec<Buffer> = (0..4).map(|_| Buffer::new(1280, 828)).collect();
        buffers[0].submit_to(&encoder, 1);
        encoder.set_running(true);
        let deadline = Instant::now() + OUTPUT_WAIT;
        while outputs.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        for round in 1..40 {
            let buffer = &buffers[round % buffers.len()];
            buffer.fill(round as u32 * 20, 0, 20, 20, INK);
            buffer.submit_to(&encoder, round as i64 + 1);
            encoder.refresh(false);
        }
        let stop = Instant::now();
        drop(encoder);
        assert!(
            stop.elapsed() < Duration::from_secs(2),
            "drop blocked on codec work"
        );
        dropped.store(true, Ordering::SeqCst);
        std::thread::sleep(QUIET);
        assert!(outputs.load(Ordering::SeqCst) > 0);
        assert_eq!(late.load(Ordering::SeqCst), 0);
    }

    /// Sets its flag when the callback closure that owns it is freed.
    struct FreedFlag(Arc<AtomicBool>);

    impl Drop for FreedFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    type Slot = Arc<std::sync::Mutex<Option<DirectEncoder>>>;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum DropFrom {
        Output,
        OutputAfterRefresh,
        Failure,
    }

    /// Drops the encoder inside one of its own callbacks and reports whether the callbacks were already freed
    /// while that callback was still running. Only stack locals are used after the drop.
    fn drop_encoder_inside(
        slot: &Slot,
        freed: &Arc<AtomicBool>,
        sender: &mpsc::Sender<bool>,
        refresh_first: bool,
    ) {
        let (freed, sender) = (freed.clone(), sender.clone());
        let Some(encoder) = slot.lock().expect("slot").take() else {
            return;
        };
        if refresh_first {
            // Runs inline and calls the admission callback nested inside this one.
            encoder.refresh(false);
        }
        drop(encoder);
        let _ = sender.send(freed.load(Ordering::SeqCst));
    }

    fn assert_drop_inside_callback_keeps_the_callbacks_until_it_returns(from: DropFrom) {
        require_h264();
        let slot: Slot = Arc::new(std::sync::Mutex::new(None));
        let freed = Arc::new(AtomicBool::new(false));
        let (sender, freed_at_drop) = mpsc::channel();
        let (output_guard, failure_guard, admission_guard) = (
            FreedFlag(freed.clone()),
            FreedFlag(freed.clone()),
            FreedFlag(freed.clone()),
        );
        let (output_slot, output_freed, output_sender) =
            (slot.clone(), freed.clone(), sender.clone());
        let (failure_slot, failure_freed) = (slot.clone(), freed.clone());
        let (first_output, outputs) = mpsc::channel();
        let encoder = DirectEncoder::new(
            settings(),
            Box::new(move |_| {
                let _owned = &output_guard;
                let _ = first_output.send(());
                if from != DropFrom::Failure {
                    let refresh_first = from == DropFrom::OutputAfterRefresh;
                    drop_encoder_inside(&output_slot, &output_freed, &output_sender, refresh_first);
                }
            }),
            Box::new(move |_| {
                let _owned = &failure_guard;
                drop_encoder_inside(&failure_slot, &failure_freed, &sender, false);
            }),
            Box::new(move || {
                let _owned = &admission_guard;
                true
            }),
        )
        .expect("encoder");
        let buffer = Buffer::new(640, 400);
        buffer.submit_to(&encoder, 1);
        if from == DropFrom::Failure {
            encoder.set_running(true);
            outputs
                .recv_timeout(OUTPUT_WAIT)
                .expect("the first key frame");
            encoder.inject_stall();
            buffer.fill(0, 0, 50, 50, INK);
            buffer.submit_to(&encoder, 2);
            *slot.lock().expect("slot") = Some(encoder);
        } else {
            let mut guard = slot.lock().expect("slot");
            guard.insert(encoder).set_running(true);
        }
        let freed_during_callback = freed_at_drop
            .recv_timeout(OUTPUT_WAIT)
            .expect("the callback dropped the encoder");
        assert!(
            !freed_during_callback,
            "the callbacks were freed while the callback that dropped the encoder was running"
        );
        let deadline = Instant::now() + OUTPUT_WAIT;
        while !freed.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            freed.load(Ordering::SeqCst),
            "the callbacks are freed once the callback returns"
        );
    }

    #[test]
    fn dropping_the_encoder_inside_its_output_callback_frees_the_callbacks_after_it_returns() {
        assert_drop_inside_callback_keeps_the_callbacks_until_it_returns(DropFrom::Output);
    }

    #[test]
    fn dropping_the_encoder_after_a_nested_admission_call_frees_the_callbacks_after_it_returns() {
        assert_drop_inside_callback_keeps_the_callbacks_until_it_returns(
            DropFrom::OutputAfterRefresh,
        );
    }

    /// Regression guard: dipping bitrate across 8 Mbps mid-session must not tear down an active
    /// H.264 CAVLC session or force an IDR during congestion, whereas opening a session already
    /// constrained (<= 8 Mbps) selects CABAC immediately.
    #[test]
    fn bitrate_dip_across_8_mbps_keeps_active_h264_session_without_reopen() {
        let harness = Harness::with(EncoderSettings {
            cavlc: true,
            ..settings()
        });
        let buffer = Buffer::new(640, 400);
        let first = harness.start(&buffer, 100_000);
        assert!(first.key && first.recovery);
        assert!(!first.pps_cabac(), "25 Mbps start picks CAVLC");

        harness.encoder.set_rate(5_000_000, 60, 44);
        buffer.fill(10, 10, 40, 40, INK);
        buffer.submit_to(&harness.encoder, 116_667);
        let dipped = harness.next();
        assert!(
            !dipped.key && !dipped.recovery,
            "no forced IDR on 8 Mbps dip"
        );

        harness.encoder.set_rate(12_000_000, 60, 36);
        buffer.fill(60, 10, 40, 40, INK);
        buffer.submit_to(&harness.encoder, 133_333);
        let recovered = harness.next();
        assert!(!recovered.key && !recovered.recovery);
        let stats = harness.encoder.stats();
        assert_eq!(
            (stats.sessions, stats.key_frames, stats.failures),
            (1, 1, 0)
        );

        // Starting a fresh session at <= 8 Mbps selects CABAC immediately.
        let constrained = Harness::with(EncoderSettings {
            bitrate_bps: 4_000_000,
            cavlc: true,
            ..settings()
        });
        let constrained_first = constrained.start(&buffer, 200_000);
        assert!(constrained_first.key && constrained_first.pps_cabac());
        assert!(!constrained.encoder.stats().cavlc);
    }

    /// Regression guard: `invalidate_after` triggers an immediate recovery frame (marking
    /// `recovery = true`, either non-IDR LTR recovery P-frame on Apple Silicon or clean IDR
    /// fallback) even when the screen is idle, and normal follow-up frames clear `recovery`.
    #[test]
    fn invalidate_after_emits_recovery_frame_on_idle_screen() {
        let harness = Harness::new();
        let buffer = Buffer::new(640, 400);
        let first = harness.start(&buffer, 100_000);
        assert!(first.key && first.recovery);

        for i in 1..=3i64 {
            buffer.fill((i * 20) as u32, 10, 20, 20, INK);
            buffer.submit_to(&harness.encoder, 100_000 + i * 16_667);
            let p = harness.next();
            assert!(!p.key && !p.recovery, "normal P-frame {i}");
        }

        // Screen is now idle; invalidating after the initial frame must emit a recovery frame
        // that decodes cleanly from `first` even though all three intermediate P-frames were lost.
        harness.encoder.invalidate_after(100_000);
        let recovered = harness.next();
        assert!(
            recovered.recovery,
            "invalidated frame must carry recovery=true"
        );
        assert_eq!(decode_sequence(&[&first, &recovered], Codec::H264).0, 640);

        // Next normal frame must not carry recovery=true.
        buffer.fill(120, 10, 20, 20, INK);
        buffer.submit_to(&harness.encoder, 200_000);
        let next_p = harness.next();
        assert!(!next_p.key && !next_p.recovery);
        assert_eq!(harness.encoder.stats().failures, 0);
    }

    #[test]
    fn dropping_the_encoder_inside_its_failure_callback_frees_the_callbacks_after_it_returns() {
        assert_drop_inside_callback_keeps_the_callbacks_until_it_returns(DropFrom::Failure);
    }
}
