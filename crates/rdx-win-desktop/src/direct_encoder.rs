//! The Direct media encoder of the Windows host (docs/direct.md §8.6): the hardware H.264 or
//! HEVC Media Foundation transform fed with GPU textures, or Microsoft's software H.264 transform
//! fed with the same pictures read back from the GPU ([`Backend`]), shaped like the macOS wrapper
//! (§13.3).
//!
//! At most one frame is in flight; a texture that cannot start becomes the pending one,
//! replacing an older pending one. The admission gate is asked before every encode and a
//! [`DirectEncoder::kick`] retries once it opens. Output is Annex-B with the parameter sets
//! before every key frame (SPS and PPS before an H.264 IDR, VPS, SPS and PPS before an HEVC
//! IRAP picture); key frames come only at start, on a size change, on a codec change and on
//! request. Encode starts are
//! held to the frame-rate cap [`DirectEncoder::set_max_fps`] sets, none until set, and to the
//! rate H.264 level 6.2 allows the encoded size (`capture_level.h`).

use crate::annexb;
pub use crate::annexb::Codec;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Status passed to the failure callback by the watchdog: an encode without output for
/// 500 ms (§8.7), or a transform session that asked for no input for 500 ms while a frame waited,
/// twice in a row with nothing encoded between. Media Foundation failures are negative HRESULTs.
pub const STATUS_STALLED: i32 = 1;
/// Status passed to the failure callback for a key frame without its parameter sets, which no
/// viewer could decode on its own.
pub const STATUS_MALFORMED: i32 = 2;

/// Capability bit: Direct NVENC hardware encoder is active.
pub const CAP_NVENC: u32 = 1 << 0;
/// Capability bit: Periodic Intra-Refresh (GDR) is active on the open session.
pub const CAP_GDR: u32 = 1 << 1;
/// Capability bit: Reference Picture Invalidation (RPI) with LTR is active on the open session.
pub const CAP_RPI: u32 = 1 << 2;

/// The encoder's rate control. Which one Direct media uses is measured (§8.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateControl {
    Cbr,
    LowDelayVbr,
}

/// Measured on the NVIDIA H.264 transform: under CBR a new mean bitrate takes effect within
/// a few frames in both directions; under low-delay VBR it is accepted and ignored, so the
/// encoder could not follow Direct media's bitrate control (§7.7).
pub const DEFAULT_RATE_CONTROL: RateControl = RateControl::Cbr;

/// Which Media Foundation transform an encoder opens its sessions with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// The hardware transforms of the vendor of the adapter that drives the primary display:
    /// H.264, and HEVC where [`DirectEncoder::codecs`] names it. Each picture stays on the GPU.
    Hardware,
    /// Microsoft's software H.264 transform (`CLSID_MSH264EncoderMFT`), which codes H.264 alone
    /// and is not Direct3D-aware: each picture, converted to NV12 on the GPU as for hardware, is
    /// read back through a staging texture. Its availability is
    /// [`DirectEncoder::software_available`].
    Software,
}

pub struct EncoderSettings {
    /// 100 000 ..= 200 000 000.
    pub bitrate_bps: u32,
    /// 1 ..= 240, a hint, held to the rate H.264 level 6.2 allows the encoded size.
    pub expected_fps: u32,
    /// 0 for none, else 1 ..= 51.
    pub max_qp: u8,
    pub rate_control: RateControl,
    /// The codec of the first transform session; [`DirectEncoder::set_codec`] changes it.
    pub codec: Codec,
    /// The transform every session of the encoder opens with.
    pub backend: Backend,
}

pub struct EncoderOutput<'a> {
    pub data: &'a [u8],
    /// The codec of the transform session that encoded it.
    pub codec: Codec,
    /// True when this access unit was encoded as HEVC Range Extensions Main 4:4:4 (wire id 5).
    pub is_hevc444: bool,
    pub key: bool,
    /// True when this access unit is a key frame or a non-IDR RPI/LTR recovery P-frame.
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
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
    /// Transform sessions that asked for no input for 500 ms while a frame waited. The first is
    /// replaced by a new session, which starts with a key frame; a replacement that starves too
    /// before anything comes out is a stall.
    pub starved: u64,
    pub encode_p50_us: u32,
    pub encode_p90_us: u32,
    pub encode_max_us: u32,
    /// Transform sessions that never gave back a frame they held when closed (a stall, or a
    /// transform that failed): each is left open for the life of the process, since its own work
    /// may still run, and keeps its memory and one of the driver's encoding sessions.
    pub leaked_sessions: u32,
}

/// The native statistics layout.
#[derive(Default)]
#[repr(C)]
struct NativeStats {
    counts: [u64; 10],
    encode_us: [u32; 3],
    leaked_sessions: u32,
}

#[repr(C)]
struct NativeConfig {
    bitrate_bps: u32,
    expected_fps: u32,
    max_qp: u32,
    flags: u32,
    output_width: u32,
    output_height: u32,
    codec: u32,
}

const FLAG_CBR: u32 = 1;
const FLAG_SOFTWARE: u32 = 2;
// Bit 0 (`kOutputFlagKey`) is advisory only; bitstream IDR/IRAP NAL or AV1 key frame headers are
// authoritative for `key`. Bit 1 carries non-key RPI recovery.
const OUTPUT_FLAG_RECOVERY: i32 = 2;
/// The native encoder numbers its codecs as the wire does (docs/direct.md §3.3).
const CODEC_H264: u32 = 1;
const CODEC_HEVC: u32 = 2;
const CODEC_AV1: u32 = 3;
const CODEC_HEVC444: u32 = 5;
const STATUS_OK: u32 = 0;
const STATUS_INVALID: u32 = 1;
const STATUS_UNAVAILABLE: u32 = 2;
const STATUS_BUSY: u32 = 3;

type OutputFn = unsafe extern "C" fn(
    *mut c_void,
    *const u8,
    usize,
    i32,
    *const u8,
    usize,
    i64,
    i64,
    u32,
    u32,
    u32,
);
type FailureFn = unsafe extern "C" fn(*mut c_void, i32);
type AdmissionFn = unsafe extern "C" fn(*mut c_void) -> i32;

unsafe extern "C" {
    fn rdx_win_host_time_us() -> i64;
    fn rdx_win_encoder_available() -> i32;
    fn rdx_win_encoder_codecs() -> u32;
    fn rdx_win_encoder_software_available() -> i32;
    fn rdx_win_encoder_vendor() -> u32;
    fn rdx_win_encoder_nvenc_available() -> i32;
    fn rdx_win_encoder_codec_dynamic_bitrate(codec: u32) -> i32;
    fn rdx_win_encoder_is_nvenc(encoder: *const c_void) -> i32;
    fn rdx_win_encoder_is_decoupled(encoder: *const c_void) -> i32;
    fn rdx_win_encoder_set_force_mft(force_mft: i32);
    fn rdx_win_enc_invalidate_after(encoder: *mut c_void, acked_capture_us: i64) -> u32;
    fn rdx_win_enc_capabilities(encoder: *const c_void, caps_out: *mut u32);
    fn rdx_win_encoder_create(
        config: *const NativeConfig,
        output: OutputFn,
        failure: FailureFn,
        admission: AdmissionFn,
        context: *mut c_void,
        encoder: *mut *mut c_void,
    ) -> u32;
    fn rdx_win_encoder_submit_texture(
        encoder: *mut c_void,
        texture: *mut c_void,
        capture_us: i64,
    ) -> u32;
    fn rdx_win_encoder_kick(encoder: *mut c_void) -> u32;
    fn rdx_win_encoder_set_running(encoder: *mut c_void, running: i32) -> u32;
    fn rdx_win_encoder_refresh(encoder: *mut c_void, force_key: i32) -> u32;
    fn rdx_win_encoder_set_rate(
        encoder: *mut c_void,
        bitrate_bps: u32,
        expected_fps: u32,
        max_qp: u32,
    ) -> u32;
    fn rdx_win_encoder_rate_waiting(encoder: *mut c_void) -> i32;
    fn rdx_win_encoder_set_output_size(encoder: *mut c_void, width: u32, height: u32) -> u32;
    fn rdx_win_encoder_set_max_fps(encoder: *mut c_void, max_fps: u32) -> u32;
    fn rdx_win_encoder_set_codec(encoder: *mut c_void, codec: u32) -> u32;
    fn rdx_win_encoder_copy_newest(
        encoder: *mut c_void,
        out: *mut u8,
        capacity: usize,
        width: *mut u32,
        height: *mut u32,
        capture_us: *mut i64,
    ) -> u32;
    fn rdx_win_encoder_inject_stall(encoder: *mut c_void) -> u32;
    fn rdx_win_encoder_inject_starve(encoder: *mut c_void) -> u32;
    fn rdx_win_encoder_read_stats(encoder: *mut c_void, stats: *mut NativeStats) -> u32;
    fn rdx_win_encoder_submitted(encoder: *mut c_void) -> u64;
    fn rdx_win_encoder_join(encoder: *mut c_void) -> u32;
    fn rdx_win_encoder_destroy(encoder: *mut c_void);
}

fn codec_id(codec: Codec) -> u32 {
    match codec {
        Codec::H264 => CODEC_H264,
        Codec::Hevc => CODEC_HEVC,
        Codec::Av1 => CODEC_AV1,
    }
}

fn codec_of(id: u32) -> Option<Codec> {
    match id {
        CODEC_H264 => Some(Codec::H264),
        CODEC_HEVC => Some(Codec::Hevc),
        CODEC_AV1 => Some(Codec::Av1),
        _ => None,
    }
}

/// Whether an open session of `backend` and `codec` follows a new bitrate mid-stream,
/// so that a change needs no key frame. When Direct NVENC is active, `nvEncReconfigureEncoder`
/// updates bitrate and QP live for every codec (H.264, HEVC, AV1) with zero key frames and zero
/// session reopens. On hardware Media Foundation transforms, H.264 always follows mid-stream, and
/// HEVC/AV1 follow mid-stream when the transform reports `CODECAPI_AVEncCommonMeanBitRate` as
/// modifiable (falling back safely to a session reopen + IDR if `SetValue` fails at runtime).
/// The software transform keeps the bitrate it was created with.
pub fn bitrate_follows_mid_stream(backend: Backend, codec: Codec) -> bool {
    match (backend, codec) {
        (Backend::Hardware, Codec::H264) => true,
        (Backend::Hardware, _) => {
            DirectEncoder::nvenc_available()
                || unsafe { rdx_win_encoder_codec_dynamic_bitrate(codec_id(codec)) != 0 }
        }
        (Backend::Software, _) => false,
    }
}

/// This machine's monotonic clock in microseconds (QueryPerformanceCounter), the clock of
/// every capture and encode time here.
pub fn host_time_us() -> i64 {
    // SAFETY: reads the performance counter only.
    unsafe { rdx_win_host_time_us() }
}

type Output = Box<dyn Fn(EncoderOutput<'_>) + Send + Sync>;
type Failure = Box<dyn Fn(i32) + Send + Sync>;
type Gate = Box<dyn Fn() -> bool + Send + Sync>;

struct Callbacks {
    output: Output,
    failure: Failure,
    admission: Gate,
}

/// Send + Sync; Drop destroys the native encoder, after which no callback runs.
pub struct DirectEncoder {
    raw: NonNull<c_void>,
    // Boxed so its address, the native context, stays fixed; dropped after `raw`.
    callbacks: Box<Callbacks>,
    /// What the last `set_running` asked for.
    running: AtomicBool,
    /// The frame-rate cap the last accepted `set_max_fps` set, 0 for none.
    max_fps: AtomicU32,
}

// SAFETY: the native encoder serializes its state under its own lock and may be called from
// any thread; the callbacks are Send + Sync.
unsafe impl Send for DirectEncoder {}
// SAFETY: as above.
unsafe impl Sync for DirectEncoder {}

impl DirectEncoder {
    /// Whether the adapter driving the primary display has a hardware H.264 encoder.
    /// Checked once per process.
    pub fn available() -> bool {
        // SAFETY: no arguments; the native side caches its answer.
        unsafe { rdx_win_encoder_available() == 1 }
    }

    /// The codecs the adapter driving the primary display has a hardware encoder transform for,
    /// H.264 first.
    /// Probed once per process: H.264 by enumeration, HEVC and AV1 only when a session of each
    /// opens on that adapter. A codec other than H.264 whose session later fails to open is left
    /// out from then on.
    pub fn codecs() -> Vec<Codec> {
        // SAFETY: no arguments; the native side caches its answer.
        let bits = unsafe { rdx_win_encoder_codecs() };
        [Codec::H264, Codec::Hevc, Codec::Av1]
            .into_iter()
            .filter(|&codec| bits & 1 << (codec_id(codec) - 1) != 0)
            .collect()
    }

    /// Whether an encoder of [`Backend::Software`] can work here: the video processor of the
    /// adapter that drives the primary display converts a BGRA texture to NV12 and reads it back,
    /// and Microsoft's software H.264 transform opens a session the way such an encoder opens one,
    /// short of streaming. Checked once per process. False in a session without a desktop, and
    /// on a Windows N edition without the Media Feature Pack.
    pub fn software_available() -> bool {
        // SAFETY: no arguments; the native side caches its answer.
        unsafe { rdx_win_encoder_software_available() == 1 }
    }

    /// The PCI vendor id of the adapter that drives the primary display, whose transforms
    /// [`Backend::Hardware`] opens; 0 when none is found. Read once per process.
    pub fn hardware_vendor() -> u32 {
        // SAFETY: no arguments; the native side caches its answer.
        unsafe { rdx_win_encoder_vendor() }
    }

    /// Whether Direct NVENC is available and active on the primary adapter (not overridden to MFT).
    pub fn nvenc_available() -> bool {
        // SAFETY: no arguments; the native side caches its probe.
        unsafe { rdx_win_encoder_nvenc_available() != 0 }
    }

    /// Whether the primary adapter supports HEVC 4:4:4 (`NV_ENC_CAPS_SUPPORT_YUV444_ENCODE`)
    /// through Direct NVENC.
    pub fn hevc444_available() -> bool {
        // SAFETY: no arguments; bit 4 corresponds to wire codec id 5 (HEVC 4:4:4).
        unsafe { rdx_win_encoder_codecs() & (1 << 4) != 0 }
    }

    /// Development override (`RDX_DIRECT_MEDIA_ENCODER=mft`): forces Media Foundation transforms
    /// instead of Direct NVENC for A/B testing.
    pub fn set_force_mft(force: bool) {
        // SAFETY: updates a process-wide atomic flag.
        unsafe { rdx_win_encoder_set_force_mft(i32::from(force)) };
    }

    /// Whether this encoder is using Direct NVENC (live bitrate/QP reconfiguration, zero MFT).
    pub fn is_nvenc(&self) -> bool {
        // SAFETY: the encoder pointer is live.
        unsafe { rdx_win_encoder_is_nvenc(self.raw.as_ptr()) != 0 }
    }

    /// Whether this encoder's D3D11 device is decoupled from the capture device via shared
    /// texture handoff (`OpenSharedResource1` + keyed mutex).
    pub fn is_decoupled(&self) -> bool {
        // SAFETY: the encoder pointer is live.
        unsafe { rdx_win_encoder_is_decoupled(self.raw.as_ptr()) != 0 }
    }

    /// Invalidates unacknowledged reference frames captured after `acked_capture_us` when
    /// Direct NVENC Reference Picture Invalidation (RPI) is active. Returns the number of
    /// invalidated reference frames, or `0` when unsupported (MFT/software/AV1) or none matched.
    pub fn invalidate_after(&self, acked_capture_us: i64) -> u32 {
        // SAFETY: the encoder pointer is live.
        unsafe { rdx_win_enc_invalidate_after(self.raw.as_ptr(), acked_capture_us) }
    }

    /// Active encoder capability bitmask ([`CAP_NVENC`], [`CAP_GDR`], [`CAP_RPI`]).
    pub fn capabilities(&self) -> u32 {
        let mut caps = 0u32;
        // SAFETY: the encoder pointer and out pointer are valid.
        unsafe { rdx_win_enc_capabilities(self.raw.as_ptr(), &mut caps) };
        caps
    }

    /// There is no frame-rate cap until [`Self::set_max_fps`] sets one. A codec the backend
    /// does not code here, or a backend this computer does not have, is
    /// `EncoderError::Unavailable`.
    pub fn new(
        settings: EncoderSettings,
        output: Output,
        failure: Failure,
        admission: Gate,
    ) -> Result<Self, EncoderError> {
        let config = NativeConfig {
            bitrate_bps: settings.bitrate_bps,
            expected_fps: settings.expected_fps,
            max_qp: u32::from(settings.max_qp),
            flags: match settings.rate_control {
                RateControl::Cbr => FLAG_CBR,
                RateControl::LowDelayVbr => 0,
            } | match settings.backend {
                Backend::Hardware => 0,
                Backend::Software => FLAG_SOFTWARE,
            },
            output_width: 0,
            output_height: 0,
            codec: codec_id(settings.codec),
        };
        let callbacks = Box::new(Callbacks {
            output,
            failure,
            admission,
        });
        let context = ptr::from_ref::<Callbacks>(&callbacks)
            .cast_mut()
            .cast::<c_void>();
        let mut raw = ptr::null_mut();
        // SAFETY: `config` and `raw` are valid for the call; `context` stays valid until
        // Drop destroys the encoder, which returns only after the last callback.
        let status = unsafe {
            rdx_win_encoder_create(
                &config,
                on_output,
                on_failure,
                on_admission,
                context,
                &mut raw,
            )
        };
        match (status, NonNull::new(raw)) {
            (STATUS_OK, Some(raw)) => Ok(Self {
                raw,
                callbacks,
                running: AtomicBool::new(false),
                max_fps: AtomicU32::new(0),
            }),
            (STATUS_INVALID, _) => Err(EncoderError::Invalid),
            (STATUS_UNAVAILABLE, _) => Err(EncoderError::Unavailable),
            _ => Err(EncoderError::Failed),
        }
    }

    /// Copies a BGRA texture into the encoder's own texture on the texture's device; the
    /// caller may release the texture (for example the duplication frame) right after.
    /// Not running: kept as the newest texture only. Running: encoded now when nothing is in
    /// flight and the gate is open, otherwise pending.
    ///
    /// # Safety
    /// `texture` is a valid `ID3D11Texture2D` for the duration of the call.
    pub unsafe fn submit_texture(&self, texture: *mut c_void, capture_us: i64) -> Admission {
        // SAFETY: the caller guarantees the texture; the encoder pointer is live.
        match unsafe { rdx_win_encoder_submit_texture(self.raw.as_ptr(), texture, capture_us) } {
            STATUS_OK => Admission::Accepted,
            _ => Admission::Busy,
        }
    }

    /// Starts an encode of the pending texture when running, nothing is in flight and the
    /// gate is open. Never blocks.
    pub fn kick(&self) {
        // SAFETY: the encoder pointer is live.
        unsafe { rdx_win_encoder_kick(self.raw.as_ptr()) };
    }

    /// Running starts with a key frame from the newest texture when there is one. Stopping
    /// returns at once and no output follows it: a frame still in flight is dropped, and the
    /// encoder thread releases the transform afterwards. The newest texture is kept.
    pub fn set_running(&self, running: bool) {
        self.running.store(running, Ordering::Release);
        // SAFETY: the encoder pointer is live.
        unsafe { rdx_win_encoder_set_running(self.raw.as_ptr(), i32::from(running)) };
    }

    /// Whether the last `set_running` started the encoder. It stays true after a failure
    /// until the owner stops it.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// Re-encodes the newest texture. Busy while a frame is in flight or pending, while the
    /// gate is closed, within the frame-rate cap's interval (unless `force_key`), when not
    /// running or with no texture. A key frame forced while busy applies to the next encode; one
    /// forced while the cap holds a capture starts that capture at once.
    pub fn refresh(&self, force_key: bool) -> Admission {
        // SAFETY: the encoder pointer is live.
        match unsafe { rdx_win_encoder_refresh(self.raw.as_ptr(), i32::from(force_key)) } {
            STATUS_OK => Admission::Accepted,
            _ => Admission::Busy,
        }
    }

    /// The bitrate applies from the next encode, or from the next key frame (a new transform
    /// session) where the open session refuses a new one mid-stream and always on
    /// [`Backend::Software`], whose transform accepts one mid-stream and keeps coding at the one
    /// it was created with ([`Self::is_rate_waiting`] says when it waits); a new `max_qp` (0 for
    /// none, else 1 ..= 51) from the next key frame, because the transform keeps the cap it was
    /// created with.
    pub fn set_rate(&self, bitrate_bps: u32, expected_fps: u32, max_qp: u8) {
        // SAFETY: the encoder pointer is live.
        unsafe {
            rdx_win_encoder_set_rate(
                self.raw.as_ptr(),
                bitrate_bps,
                expected_fps,
                u32::from(max_qp),
            )
        };
    }

    /// Whether the bitrate set last waits for a new transform session, which only a key frame
    /// opens: the open session refused it mid-stream, or the encoder is of [`Backend::Software`].
    /// False once a session opens at it or it is set back to the one the session codes at, and for
    /// a bitrate a hardware session has not been given yet: the next encode gives it, so a refusal
    /// is known only after that encode started. No hardware transform has been seen to refuse one.
    pub fn is_rate_waiting(&self) -> bool {
        // SAFETY: the encoder pointer is live.
        unsafe { rdx_win_encoder_rate_waiting(self.raw.as_ptr()) != 0 }
    }

    /// The size of the encoded picture from the next encode on, made from a texture of any size
    /// by the video processor in the same blit that converts to NV12; `(0, 0)` encodes at the
    /// texture's own size. A different size opens a new session whose first frame is a key
    /// frame. Odd sizes are cropped to even. A size outside 2 ..= 8192 changes nothing and is
    /// `EncoderError::Invalid`.
    pub fn set_output_size(&self, width: u32, height: u32) -> Result<(), EncoderError> {
        // SAFETY: the encoder pointer is live.
        match unsafe { rdx_win_encoder_set_output_size(self.raw.as_ptr(), width, height) } {
            STATUS_OK => Ok(()),
            STATUS_INVALID => Err(EncoderError::Invalid),
            _ => Err(EncoderError::Failed),
        }
    }

    /// The frame-rate cap (Windows Direct host design §4.4; quality controls, "Host actuators"):
    /// encodes start at most `max_fps` times a second, and a capture that comes earlier waits as
    /// the pending texture, which a newer one replaces, until the interval ends. A refresh within
    /// the interval is busy; a forced key frame is never held. There is none until set; 0 lifts
    /// it. A picture too large for H.264 level 6.2 at the cap is held to the rate the level
    /// allows it, cap or none. A value above 240, the wire's highest, changes nothing and is
    /// `EncoderError::Invalid`.
    pub fn set_max_fps(&self, max_fps: u32) -> Result<(), EncoderError> {
        // SAFETY: the encoder pointer is live.
        match unsafe { rdx_win_encoder_set_max_fps(self.raw.as_ptr(), max_fps) } {
            STATUS_OK => {
                self.max_fps.store(max_fps, Ordering::Release);
                Ok(())
            }
            STATUS_INVALID => Err(EncoderError::Invalid),
            _ => Err(EncoderError::Failed),
        }
    }

    /// The frame-rate cap in force, 0 for none: capture samples no faster for this encoder.
    pub fn max_fps(&self) -> u32 {
        self.max_fps.load(Ordering::Acquire)
    }

    /// The codec of the sessions opened from now on. An open session of another codec closes
    /// before the next encode, whose output is a key frame of the new codec. A codec
    /// [`Self::codecs`] does not name (any more), or any but H.264 on [`Backend::Software`], is
    /// `EncoderError::Unavailable` and changes nothing.
    pub fn set_codec(&self, codec: Codec) -> Result<(), EncoderError> {
        // SAFETY: the encoder pointer is live.
        match unsafe { rdx_win_encoder_set_codec(self.raw.as_ptr(), codec_id(codec)) } {
            STATUS_OK => Ok(()),
            STATUS_UNAVAILABLE => Err(EncoderError::Unavailable),
            STATUS_INVALID => Err(EncoderError::Invalid),
            _ => Err(EncoderError::Failed),
        }
    }

    /// Switches future sessions to HEVC Range Extensions Main 4:4:4 (wire codec id 5, NVENC only).
    pub fn set_codec_hevc444(&self) -> Result<(), EncoderError> {
        // SAFETY: the encoder pointer is live.
        match unsafe { rdx_win_encoder_set_codec(self.raw.as_ptr(), CODEC_HEVC444) } {
            STATUS_OK => Ok(()),
            STATUS_UNAVAILABLE => Err(EncoderError::Unavailable),
            STATUS_INVALID => Err(EncoderError::Invalid),
            _ => Err(EncoderError::Failed),
        }
    }

    /// The width and height of the newest texture and the time the desktop had it
    /// ([`host_time_us`]'s clock), without reading it back; None before the first.
    pub fn newest_size_and_capture_us(&self) -> Option<(u32, u32, i64)> {
        let (mut width, mut height, mut capture_us) = (0u32, 0u32, 0i64);
        // SAFETY: a null buffer only asks for the size and the capture time.
        let status = unsafe {
            rdx_win_encoder_copy_newest(
                self.raw.as_ptr(),
                ptr::null_mut(),
                0,
                &mut width,
                &mut height,
                &mut capture_us,
            )
        };
        (status != STATUS_BUSY && width != 0 && height != 0).then_some((width, height, capture_us))
    }

    /// The newest texture as tightly packed BGRA, for the WebRTC resume frame (§8.5).
    pub fn copy_newest(&self) -> Option<NewestFrame> {
        let (mut width, mut height, mut capture_us) = (0u32, 0u32, 0i64);
        // SAFETY: a null buffer only asks for the size.
        let status = unsafe {
            rdx_win_encoder_copy_newest(
                self.raw.as_ptr(),
                ptr::null_mut(),
                0,
                &mut width,
                &mut height,
                &mut capture_us,
            )
        };
        if status == STATUS_BUSY {
            return None;
        }
        let length = usize::try_from(u64::from(width) * u64::from(height) * 4).ok()?;
        let mut bgra = Vec::new();
        bgra.try_reserve_exact(length).ok()?;
        bgra.resize(length, 0);
        // SAFETY: `bgra` holds `length` writable bytes.
        let status = unsafe {
            rdx_win_encoder_copy_newest(
                self.raw.as_ptr(),
                bgra.as_mut_ptr(),
                bgra.len(),
                &mut width,
                &mut height,
                &mut capture_us,
            )
        };
        (status == STATUS_OK && bgra.len() == width as usize * height as usize * 4).then_some(
            NewestFrame {
                bgra,
                width,
                height,
                capture_us,
            },
        )
    }

    /// Development fault injection only: outputs are discarded until the watchdog fires.
    pub fn inject_stall(&self) {
        // SAFETY: the encoder pointer is live.
        unsafe { rdx_win_encoder_inject_stall(self.raw.as_ptr()) };
    }

    /// Development fault injection only: the open transform session counts as asking for no
    /// input, so the next frame starves and the session is replaced once by a new one, which
    /// starts with a key frame ([`EncoderStats::starved`]). The replacement is not starved.
    pub fn inject_starve(&self) {
        // SAFETY: the encoder pointer is live.
        unsafe { rdx_win_encoder_inject_starve(self.raw.as_ptr()) };
    }

    /// How many textures were submitted, without the statistics' percentiles.
    pub fn submitted(&self) -> u64 {
        // SAFETY: the encoder pointer is live.
        unsafe { rdx_win_encoder_submitted(self.raw.as_ptr()) }
    }

    pub fn stats(&self) -> EncoderStats {
        let mut native = NativeStats::default();
        // SAFETY: `native` is a valid out pointer of the native layout.
        unsafe { rdx_win_encoder_read_stats(self.raw.as_ptr(), &mut native) };
        let [submitted, encoded, key_frames, replaced_pending, refreshes, failures, sessions, gate_closed, stalls, starved] =
            native.counts;
        let [encode_p50_us, encode_p90_us, encode_max_us] = native.encode_us;
        EncoderStats {
            submitted,
            encoded,
            key_frames,
            replaced_pending,
            refreshes,
            failures,
            sessions,
            gate_closed,
            stalls,
            starved,
            encode_p50_us,
            encode_p90_us,
            encode_max_us,
            leaked_sessions: native.leaked_sessions,
        }
    }

    /// Destroys the encoder as dropping it does, and says how that went: its thread is stopped
    /// and waited for, which closes its transform session, and the result is how many of its
    /// transform sessions were left open instead ([`EncoderStats::leaked_sessions`]), 0 when
    /// every one was closed. Waiting may take as long as closing a session does: up to the
    /// watchdog's 500 ms for a frame in flight and 100 ms for the drain, plus the transform's own
    /// calls, which have no bound of RDX's.
    pub fn shut_down(self) -> u32 {
        // SAFETY: the encoder pointer is live; Drop destroys it after, which is all that may follow.
        unsafe { rdx_win_encoder_join(self.raw.as_ptr()) }
    }

    /// The native encoder, for capture to submit duplication textures while it holds them.
    pub(crate) fn raw(&self) -> *mut c_void {
        self.raw.as_ptr()
    }
}

impl Drop for DirectEncoder {
    fn drop(&mut self) {
        // SAFETY: destroyed once; no callback runs after this returns, so `callbacks` may go.
        unsafe { rdx_win_encoder_destroy(self.raw.as_ptr()) };
        let _ = &self.callbacks;
    }
}

/// The access unit as sent: its codec's parameter sets in front of every key frame, taken from
/// the transform's sequence header when the unit lacks them. An AV1 temporal unit is put in the
/// wire's form, and its own first frame header says whether it is a key frame (`crate::obu`).
/// H.264 and HEVC keyness likewise comes strictly from IDR/IRAP NAL units so non-IDR I-frames
/// are never marked `key = true` without IDR/IRAP slices or parameter sets.
fn access_unit<'a>(
    codec: Codec,
    data: &'a [u8],
    header: &[u8],
) -> Result<(std::borrow::Cow<'a, [u8]>, bool), annexb::MalformedAccessUnit> {
    if codec == Codec::Av1 {
        return crate::obu::to_wire(data, header).map_err(|_| annexb::MalformedAccessUnit);
    }
    let key = annexb::is_key(codec, data);
    let unit = annexb::with_parameter_sets(codec, data, header)?;
    Ok((unit, key))
}

unsafe extern "C" fn on_output(
    context: *mut c_void,
    data: *const u8,
    length: usize,
    key_flags: i32,
    header: *const u8,
    header_length: usize,
    capture_us: i64,
    encoded_us: i64,
    width: u32,
    height: u32,
    codec: u32,
) {
    // SAFETY: `context` is the boxed callbacks, live until the encoder is destroyed.
    let callbacks = unsafe { &*context.cast::<Callbacks>() };
    // The native encoder opens sessions of the codecs it knows only; anything else is no frame a
    // viewer could take.
    let is_hevc444 = codec == CODEC_HEVC444;
    let Some(codec) = (if is_hevc444 {
        Some(Codec::Hevc)
    } else {
        codec_of(codec)
    }) else {
        (callbacks.failure)(STATUS_MALFORMED);
        return;
    };
    if data.is_null() || length == 0 {
        (callbacks.failure)(STATUS_MALFORMED);
        return;
    }
    // SAFETY: the native side passes buffers valid for this call.
    let data = unsafe { std::slice::from_raw_parts(data, length) };
    let header = if header.is_null() {
        &[][..]
    } else {
        // SAFETY: as above.
        unsafe { std::slice::from_raw_parts(header, header_length) }
    };
    let marked_recovery = (key_flags & OUTPUT_FLAG_RECOVERY) != 0;
    match access_unit(codec, data, header) {
        Ok((unit, key)) => (callbacks.output)(EncoderOutput {
            data: &unit,
            codec,
            is_hevc444,
            key,
            recovery: key || marked_recovery,
            capture_us,
            encoded_us,
            width,
            height,
        }),
        Err(annexb::MalformedAccessUnit) => (callbacks.failure)(STATUS_MALFORMED),
    }
}

unsafe extern "C" fn on_failure(context: *mut c_void, status: i32) {
    // SAFETY: `context` is the boxed callbacks, live until the encoder is destroyed.
    let callbacks = unsafe { &*context.cast::<Callbacks>() };
    (callbacks.failure)(status);
}

unsafe extern "C" fn on_admission(context: *mut c_void) -> i32 {
    // SAFETY: `context` is the boxed callbacks, live until the encoder is destroyed.
    let callbacks = unsafe { &*context.cast::<Callbacks>() };
    i32::from((callbacks.admission)())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct_support::{Decoder, Pattern, TestSource};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver};
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::time::{Duration, Instant};

    /// Hardware encoders allow few concurrent sessions; the tests take turns, the software
    /// encoder's included, so that its CPU work does not slow a hardware test's timings.
    static HARDWARE: Mutex<()> = Mutex::new(());

    fn hardware() -> MutexGuard<'static, ()> {
        HARDWARE.lock().unwrap_or_else(|error| error.into_inner())
    }

    struct Frame {
        data: Vec<u8>,
        codec: Codec,
        is_hevc444: bool,
        key: bool,
        recovery: bool,
        capture_us: i64,
        encoded_us: i64,
        size: (u32, u32),
        /// When its output callback began.
        delivered: Instant,
    }

    struct Harness {
        encoder: Arc<DirectEncoder>,
        frames: Receiver<Frame>,
        failures: Receiver<i32>,
        gate: Arc<AtomicBool>,
    }

    fn settings(bitrate_bps: u32, max_qp: u8) -> EncoderSettings {
        EncoderSettings {
            bitrate_bps,
            expected_fps: 60,
            max_qp,
            rate_control: DEFAULT_RATE_CONTROL,
            codec: Codec::H264,
            backend: Backend::Hardware,
        }
    }

    fn software(bitrate_bps: u32, max_qp: u8) -> EncoderSettings {
        EncoderSettings {
            backend: Backend::Software,
            ..settings(bitrate_bps, max_qp)
        }
    }

    fn harness(settings: EncoderSettings) -> Harness {
        match settings.backend {
            Backend::Hardware => {
                assert!(DirectEncoder::available(), "the PC has a hardware encoder")
            }
            Backend::Software => assert!(
                DirectEncoder::software_available(),
                "the PC has Microsoft's software H.264 encoder"
            ),
        }
        let (frames_in, frames) = mpsc::channel();
        let (failures_in, failures) = mpsc::channel();
        let frames_in = Mutex::new(frames_in);
        let failures_in = Mutex::new(failures_in);
        let gate = Arc::new(AtomicBool::new(true));
        let open = Arc::clone(&gate);
        let encoder = DirectEncoder::new(
            settings,
            Box::new(move |output| {
                let delivered = Instant::now();
                let _ = frames_in.lock().unwrap().send(Frame {
                    delivered,
                    data: output.data.to_vec(),
                    codec: output.codec,
                    is_hevc444: output.is_hevc444,
                    key: output.key,
                    recovery: output.recovery,
                    capture_us: output.capture_us,
                    encoded_us: output.encoded_us,
                    size: (output.width, output.height),
                });
            }),
            Box::new(move |status| {
                let _ = failures_in.lock().unwrap().send(status);
            }),
            Box::new(move || open.load(Ordering::Acquire)),
        )
        .expect("encoder");
        Harness {
            encoder: Arc::new(encoder),
            frames,
            failures,
            gate,
        }
    }

    const WAIT: Duration = Duration::from_secs(3);

    fn next(harness: &Harness) -> Frame {
        harness.frames.recv_timeout(WAIT).expect("an encoded frame")
    }

    fn submit(harness: &Harness, source: &TestSource, capture_us: i64) {
        // SAFETY: the source's texture lives as long as the source.
        let admitted = unsafe { harness.encoder.submit_texture(source.texture(), capture_us) };
        assert_eq!(admitted, Admission::Accepted);
    }

    fn nal_types(data: &[u8]) -> Vec<u8> {
        annexb::units(data)
            .iter()
            .map(|unit| unit[0] & 0x1f)
            .collect()
    }

    /// A host's capture starts with its session and takes its first look at the screen before
    /// an attempt attaches the Direct encoder, and Desktop Duplication may deliver no frame for
    /// as long as the screen stays still (all three of the PC's outputs: none in 3 s). The
    /// encoder must still get that screen, or the attempt has no key frame to show: the PC's
    /// primary display, which a session starts on, sent no video while the displays a session
    /// switched to did.
    #[test]
    #[ignore = "needs the desktop and the hardware encoder of the interactive desktop session (session 1)"]
    fn an_encoder_attached_after_capture_began_gets_a_key_frame_of_a_still_screen() {
        let _hardware = hardware();
        crate::enable_per_monitor_dpi().expect("DPI awareness");
        let mut capture = crate::Capture::start(30).expect("desktop capture");
        let geometry = capture.geometry();
        capture
            .next(WAIT)
            .expect("capture")
            .expect("the first look, taken with no encoder attached");
        let harness = harness(settings(20_000_000, 36));
        harness.encoder.set_running(true);
        let feed = capture.direct_feed();
        feed.attach_encoder(Some(Arc::clone(&harness.encoder)));
        let first = harness.frames.recv_timeout(WAIT);
        feed.attach_encoder(None);
        capture.stop().expect("capture stop");
        let first = first.expect("a key frame of the still screen");
        assert!(first.key);
        assert_eq!(first.size, (geometry.width & !1, geometry.height & !1));
    }

    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn running_starts_with_a_decodable_key_frame_carrying_sps_and_pps() {
        let _hardware = hardware();
        let harness = harness(settings(20_000_000, 36));
        let mut source = TestSource::new(1280, 720).unwrap();
        source.draw(Pattern::Text).unwrap();
        submit(&harness, &source, 1_000);
        assert!(
            harness
                .frames
                .recv_timeout(Duration::from_millis(300))
                .is_err(),
            "not running: kept as the newest texture only"
        );
        harness.encoder.set_running(true);
        let first = next(&harness);
        assert!(first.key);
        assert_eq!(first.capture_us, 1_000);
        assert!(first.encoded_us > 0);
        assert_eq!(first.size, (1280, 720));
        assert_eq!(&first.data[..4], &[0, 0, 0, 1], "Annex-B start code");
        let types = nal_types(&first.data);
        let idr = types
            .iter()
            .position(|kind| *kind == 5)
            .expect("an IDR slice");
        assert!(
            types[..idr].contains(&7) && types[..idr].contains(&8),
            "{types:?}"
        );
        let mut decoder = Decoder::new().unwrap();
        let decoded = decoder.decode(&first.data, 0).unwrap();
        assert_eq!(decoded.frames, 1);
        assert_eq!((decoded.width, decoded.height), (1280, 720));
        let stats = harness.encoder.stats();
        assert_eq!((stats.encoded, stats.key_frames, stats.sessions), (1, 1, 1));
    }

    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn the_closed_gate_holds_the_newest_texture_until_a_kick() {
        let _hardware = hardware();
        let harness = harness(settings(20_000_000, 36));
        let mut source = TestSource::new(640, 384).unwrap();
        source.draw(Pattern::Text).unwrap();
        harness.gate.store(false, Ordering::Release);
        harness.encoder.set_running(true);
        submit(&harness, &source, 10);
        let deadline = Instant::now() + WAIT;
        while harness.encoder.stats().gate_closed == 0 {
            assert!(Instant::now() < deadline, "the gate was never asked");
            std::thread::sleep(Duration::from_millis(1));
        }
        for capture_us in [20, 30] {
            submit(&harness, &source, capture_us);
        }
        assert!(harness
            .frames
            .recv_timeout(Duration::from_millis(300))
            .is_err());
        // A capture that replaced one the closed gate held waited for the pace, not for the encoder (issue #169).
        assert_eq!(harness.encoder.stats().replaced_pending, 0);
        assert_eq!(harness.encoder.refresh(false), Admission::Busy);
        harness.gate.store(true, Ordering::Release);
        harness.encoder.kick();
        let frame = next(&harness);
        assert!(frame.key);
        assert_eq!(frame.capture_us, 30, "the newest pending texture");
        assert!(harness
            .frames
            .recv_timeout(Duration::from_millis(200))
            .is_err());
        // The encode of capture 30 ended the gate's hold: without the cap, every capture since is encoded or
        // counted as replaced behind the encoder.
        harness.encoder.set_max_fps(0).unwrap();
        for index in 0..60u32 {
            source.draw(Pattern::Typing(index)).unwrap();
            submit(&harness, &source, 100 + i64::from(index));
        }
        frames_until(&harness, 159);
        let stats = harness.encoder.stats();
        assert_eq!(
            stats.encoded + stats.replaced_pending,
            stats.submitted - 2,
            "only captures 10 and 20, replaced at the closed gate, are left out"
        );
    }

    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn one_frame_is_in_flight_and_newer_captures_replace_the_pending_one() {
        let _hardware = hardware();
        let harness = harness(settings(20_000_000, 36));
        let mut source = TestSource::new(1920, 1088).unwrap();
        // Without the frame-rate cap, so every capture that is not encoded replaced a pending one.
        harness.encoder.set_max_fps(0).unwrap();
        harness.encoder.set_running(true);
        for offset in 0..60u32 {
            source.draw(Pattern::Scroll(offset)).unwrap();
            submit(&harness, &source, i64::from(offset) + 1);
        }
        let deadline = Instant::now() + WAIT;
        let mut captures = Vec::new();
        while let Ok(frame) = harness.frames.recv_timeout(Duration::from_millis(300)) {
            captures.push(frame.capture_us);
            if Instant::now() > deadline {
                break;
            }
        }
        assert!(!captures.is_empty());
        assert!(captures.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(
            *captures.last().unwrap(),
            60,
            "the newest capture is encoded"
        );
        let stats = harness.encoder.stats();
        assert_eq!(stats.submitted, 60);
        assert_eq!(stats.encoded, captures.len() as u64);
        assert_eq!(stats.encoded + stats.replaced_pending, 60);
        assert_eq!(stats.key_frames, 1, "no periodic key frames");
    }

    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn key_frames_come_only_on_request() {
        let _hardware = hardware();
        let harness = harness(settings(20_000_000, 36));
        // Without the frame-rate cap, so a refresh right after an output is not held.
        harness.encoder.set_max_fps(0).unwrap();
        let mut source = TestSource::new(1280, 720).unwrap();
        source.draw(Pattern::Text).unwrap();
        submit(&harness, &source, 1);
        harness.encoder.set_running(true);
        assert!(next(&harness).key);
        for round in 0..30 {
            source.draw(Pattern::Typing(round)).unwrap();
            submit(&harness, &source, 2 + i64::from(round));
            assert!(!next(&harness).key, "round {round}");
        }
        assert_eq!(harness.encoder.refresh(false), Admission::Accepted);
        assert!(!next(&harness).key);
        assert_eq!(harness.encoder.refresh(true), Admission::Accepted);
        let forced = next(&harness);
        assert!(forced.key);
        let types = nal_types(&forced.data);
        assert!(types.contains(&7) && types.contains(&8));
        assert_eq!(harness.encoder.stats().refreshes, 2);
    }

    fn mean_size(harness: &Harness, source: &mut TestSource, from: u32) -> usize {
        let mut total = 0;
        for page in from..from + 20 {
            source.draw(Pattern::Page(page)).unwrap();
            submit(harness, source, i64::from(page) + 10);
            total += next(harness).data.len();
        }
        total / 20
    }

    fn settle(harness: &Harness) {
        harness.encoder.refresh(true);
        while harness
            .frames
            .recv_timeout(Duration::from_millis(200))
            .is_ok()
        {}
    }

    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn a_new_qp_cap_applies_from_the_next_key_frame_without_costing_one() {
        let _hardware = hardware();
        let harness = harness(settings(2_000_000, 36));
        let mut source = TestSource::new(1280, 720).unwrap();
        source.draw(Pattern::Page(0)).unwrap();
        submit(&harness, &source, 1);
        harness.encoder.set_running(true);
        assert!(next(&harness).key);
        let capped_36 = mean_size(&harness, &mut source, 1);
        // §7.6 rule 3: the cap rises, a key frame is requested, then the cap is restored.
        harness.encoder.set_rate(2_000_000, 60, 44);
        source.draw(Pattern::Page(21)).unwrap();
        submit(&harness, &source, 100);
        assert!(
            !next(&harness).key,
            "raising the cap costs no key frame of its own"
        );
        assert_eq!(harness.encoder.stats().sessions, 1);
        if harness.encoder.is_nvenc() {
            let capped_44 = mean_size(&harness, &mut source, 30);
            assert!(
                capped_44 * 10 < capped_36 * 7,
                "NVENC live max_qp 44 {capped_44} B against max_qp 36 {capped_36} B"
            );
            harness.encoder.set_rate(2_000_000, 60, 36);
            source.draw(Pattern::Page(60)).unwrap();
            submit(&harness, &source, 200);
            assert!(!next(&harness).key, "restoring the cap costs no key frame");
            let restored = mean_size(&harness, &mut source, 61);
            assert!(
                restored * 10 > capped_44 * 13,
                "{restored} B against {capped_44} B"
            );
            assert_eq!(harness.encoder.stats().sessions, 1);
            return;
        }
        settle(&harness);
        assert_eq!(
            harness.encoder.stats().sessions,
            2,
            "the requested key frame carries it"
        );
        let capped_44 = mean_size(&harness, &mut source, 30);
        assert!(
            capped_44 * 10 < capped_36 * 7,
            "page flips at 2 Mbps: max_qp 44 {capped_44} B against max_qp 36 {capped_36} B"
        );
        harness.encoder.set_rate(2_000_000, 60, 36);
        source.draw(Pattern::Page(60)).unwrap();
        submit(&harness, &source, 200);
        assert!(
            !next(&harness).key,
            "restoring the cap costs no second key frame"
        );
        let stats = harness.encoder.stats();
        assert_eq!((stats.sessions, stats.key_frames), (2, 2));
        settle(&harness);
        let restored = mean_size(&harness, &mut source, 61);
        assert!(
            restored * 10 > capped_44 * 13,
            "{restored} B against {capped_44} B"
        );
        assert_eq!(harness.encoder.stats().sessions, 3);
    }

    /// Mbit/s of each level, 90 frames each: a raise, a fall back, the raise again and a cut to
    /// three quarters, the steps Automatic takes. Every level sits above the QP cap's floor for
    /// page flips at `max_qp` 44 (about 55 KB a frame, 26.6 Mbit/s at 60 fps), which lets no
    /// step show at lower levels.
    const BITRATE_STEPS_MBPS: [u32; 5] = [30, 60, 30, 60, 45];
    const FRAMES_PER_STEP: usize = 90;
    /// Frames 31 to 90 of a level, once its rate control has settled.
    const SETTLED: std::ops::Range<usize> = 30..90;
    /// The capture rate the levels' frame budgets are taken at.
    const CAPTURE_FPS: u64 = 60;
    /// A 60 fps capture's interval.
    const FRAME_INTERVAL: Duration = Duration::from_micros(16_700);
    /// How far a level's settled mean frame may be from its budget, as a fraction of it.
    const BUDGET_TOLERANCE: f64 = 0.25;

    /// What one codec's run of [`bitrate_steps_in`] saw.
    struct StepRun {
        means: Vec<usize>,
        keys: u32,
        key_frames: u64,
        sessions: u64,
        is_waiting: bool,
        is_decoded: bool,
    }

    impl StepRun {
        /// Bytes a frame at each level may spend: its bitrate over the capture rate.
        fn budgets() -> Vec<u64> {
            BITRATE_STEPS_MBPS
                .into_iter()
                .map(|mbps| u64::from(mbps) * 1_000_000 / 8 / CAPTURE_FPS)
                .collect()
        }

        /// Each level's settled mean as a fraction of its budget.
        fn of_budget(&self) -> Vec<f64> {
            let budgets = Self::budgets();
            self.means
                .iter()
                .zip(budgets)
                .map(|(mean, budget)| *mean as f64 / budget as f64)
                .collect()
        }

        fn passes(&self) -> bool {
            self.of_budget()
                .iter()
                .all(|share| (share - 1.0).abs() <= BUDGET_TOLERANCE)
                && (self.keys, self.key_frames, self.sessions) == (1, 1, 1)
                && !self.is_waiting
                && self.is_decoded
        }

        fn describe(&self, codec: Codec) -> String {
            let of_budget: Vec<String> = self
                .of_budget()
                .iter()
                .map(|share| format!("{share:.2}"))
                .collect();
            format!(
                "bitrate_steps codec={codec:?} levels={BITRATE_STEPS_MBPS:?} mean_bytes={:?} \
                 budget_bytes={:?} of_budget=[{}] keys={} key_frames={} sessions={} waiting={} \
                 decoded={} pass={}",
                self.means,
                Self::budgets(),
                of_budget.join(", "),
                self.keys,
                self.key_frames,
                self.sessions,
                self.is_waiting,
                self.is_decoded,
                self.passes()
            )
        }
    }

    /// A guest gives a bitrate-only rate change no key frame in a codec
    /// [`bitrate_follows_mid_stream`] names, so the open session must follow the new bitrate on
    /// its own: each level's settled mean frame lands within [`BUDGET_TOLERANCE`] of the level's
    /// budget, in one key frame and one session. A regression check that the open session
    /// follows a new bitrate; it did not decide which codecs `bitrate_follows_mid_stream` names.
    /// The tolerance was calibrated after the pre-registered form, ratios between levels
    /// (docs/guest-stream-performance.md, "Windows key frames per rate step"), ran on an RTX
    /// 4090, whose ratios suited a 4x step and not these 2x steps. Asserted only for the codecs
    /// the function names; every codec the adapter has is measured and printed (run with
    /// `--nocapture`) for the decision on adding it.
    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn bitrate_steps_take_effect_mid_stream_where_the_guest_skips_the_key_frame() {
        let _hardware = hardware();
        assert!(DirectEncoder::available(), "the PC has a hardware encoder");
        let codecs = DirectEncoder::codecs();
        let mut failures = Vec::new();
        for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
            if !codecs.contains(&codec) {
                println!(
                    "bitrate_steps codec={codec:?} skipped: the adapter has no hardware encoder \
                     transform of it that opens a session"
                );
                continue;
            }
            let run = bitrate_steps_in(codec);
            let line = run.describe(codec);
            println!("{line}");
            if bitrate_follows_mid_stream(Backend::Hardware, codec) && !run.passes() {
                failures.push(line);
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// 1280x720 page flips submitted 16.7 ms apart and stamped with the host clock, at `max_qp`
    /// 44 as a guest in Automatic codes, through [`BITRATE_STEPS_MBPS`] with no key frame asked
    /// for. A frame that does not decode is recorded, not fatal, so every codec still prints.
    fn bitrate_steps_in(codec: Codec) -> StepRun {
        let harness = harness(EncoderSettings {
            codec,
            ..settings(BITRATE_STEPS_MBPS[0] * 1_000_000, 44)
        });
        let mut decoder =
            (codec == Codec::H264).then(|| Decoder::new().expect("the H.264 decoder"));
        let mut source = TestSource::new(1280, 720).unwrap();
        harness.encoder.set_running(true);
        let (mut means, mut keys, mut page) = (Vec::new(), 0u32, 0u32);
        let mut is_decoded = true;
        let start = Instant::now();
        for (step, mbps) in BITRATE_STEPS_MBPS.into_iter().enumerate() {
            if step > 0 {
                harness.encoder.set_rate(mbps * 1_000_000, 60, 44);
            }
            let mut sizes = Vec::with_capacity(FRAMES_PER_STEP);
            for _ in 0..FRAMES_PER_STEP {
                source.draw(Pattern::Page(page)).unwrap();
                let capture_us = host_time_us();
                submit(&harness, &source, capture_us);
                let frame = next(&harness);
                keys += u32::from(frame.key);
                if let Some(decoder) = decoder.as_mut() {
                    is_decoded &= decoder.decode(&frame.data, capture_us).is_some();
                }
                sizes.push(frame.data.len());
                page += 1;
                std::thread::sleep(
                    (start + FRAME_INTERVAL * page).saturating_duration_since(Instant::now()),
                );
            }
            means.push(sizes[SETTLED].iter().sum::<usize>() / SETTLED.len());
        }
        let stats = harness.encoder.stats();
        StepRun {
            means,
            keys,
            key_frames: stats.key_frames,
            sessions: stats.sessions,
            is_waiting: harness.encoder.is_rate_waiting(),
            is_decoded,
        }
    }

    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn a_size_change_starts_a_new_session_with_a_key_frame() {
        let _hardware = hardware();
        let harness = harness(settings(20_000_000, 36));
        let mut small = TestSource::new(640, 384).unwrap();
        let mut large = TestSource::new(1280, 720).unwrap();
        small.draw(Pattern::Text).unwrap();
        large.draw(Pattern::Text).unwrap();
        let mut decoder = Decoder::new().unwrap();
        harness.encoder.set_running(true);
        submit(&harness, &small, 1);
        let first = next(&harness);
        assert_eq!((first.key, first.size), (true, (640, 384)));
        assert_eq!(decoder.decode(&first.data, 1).unwrap().width, 640);
        submit(&harness, &large, 2);
        let second = next(&harness);
        assert_eq!((second.key, second.size), (true, (1280, 720)));
        let decoded = decoder.decode(&second.data, 2).unwrap();
        assert_eq!((decoded.width, decoded.height), (1280, 720));
        assert_eq!(harness.encoder.stats().sessions, 2);
    }

    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn a_requested_output_size_scales_in_the_video_processor_and_native_size_returns_with_a_key_frame(
    ) {
        let _hardware = hardware();
        let harness = harness(settings(20_000_000, 36));
        let mut source = TestSource::new(1280, 720).unwrap();
        source.draw(Pattern::Text).unwrap();
        let mut decoder = Decoder::new().unwrap();
        harness.encoder.set_output_size(640, 360).unwrap();
        harness.encoder.set_running(true);
        submit(&harness, &source, 1);
        let scaled = next(&harness);
        assert_eq!((scaled.key, scaled.size), (true, (640, 360)));
        let decoded = decoder.decode(&scaled.data, 1).unwrap();
        assert_eq!((decoded.width, decoded.height), (640, 360));
        // The next texture of the same size reuses the session and its smaller picture.
        source.draw(Pattern::Typing(3)).unwrap();
        submit(&harness, &source, 2);
        let second = next(&harness);
        assert_eq!((second.key, second.size), (false, (640, 360)));
        assert_eq!(harness.encoder.stats().sessions, 1);
        harness.encoder.set_output_size(0, 0).unwrap();
        submit(&harness, &source, 3);
        let native = next(&harness);
        assert_eq!((native.key, native.size), (true, (1280, 720)));
        // NVENC uses in-place Dynamic Resolution Change (DRC) within native maxEncode bounds;
        // MFT reopens a new transform session on resolution changes.
        let expected_sessions = if harness.encoder.is_nvenc() { 1 } else { 2 };
        assert_eq!(harness.encoder.stats().sessions, expected_sessions);
    }

    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn an_output_size_outside_the_range_is_refused_and_leaves_the_size_alone() {
        let _hardware = hardware();
        let harness = harness(settings(20_000_000, 36));
        for (width, height) in [(1, 360), (640, 1), (8193, 360), (640, 8193), (0, 360)] {
            assert_eq!(
                harness.encoder.set_output_size(width, height),
                Err(EncoderError::Invalid),
                "{width}x{height}"
            );
        }
        let mut source = TestSource::new(1280, 720).unwrap();
        source.draw(Pattern::Text).unwrap();
        harness.encoder.set_running(true);
        submit(&harness, &source, 1);
        assert_eq!(next(&harness).size, (1280, 720));
    }

    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn an_injected_stall_fires_the_watchdog_and_running_again_recovers() {
        let _hardware = hardware();
        injected_stall_fires_the_watchdog_and_running_again_recovers(Codec::H264);
    }

    /// An injected stall ends a transform encoder as stalled after the watchdog's 0.5 s, discards
    /// the stalled output, and running again recovers with a key frame of the newest texture.
    fn injected_stall_fires_the_watchdog_and_running_again_recovers(codec: Codec) {
        let harness = harness(EncoderSettings {
            codec,
            ..settings(20_000_000, 36)
        });
        let mut source = TestSource::new(1280, 720).unwrap();
        source.draw(Pattern::Text).unwrap();
        submit(&harness, &source, 1);
        harness.encoder.set_running(true);
        assert!(next(&harness).key);
        harness.encoder.inject_stall();
        let stalled_at = Instant::now();
        source.draw(Pattern::Typing(1)).unwrap();
        submit(&harness, &source, 2);
        let status = harness.failures.recv_timeout(WAIT).expect("the watchdog");
        let waited = stalled_at.elapsed();
        assert_eq!(status, STATUS_STALLED, "{codec:?}");
        assert!(
            waited >= Duration::from_millis(450) && waited < Duration::from_millis(900),
            "{codec:?}: {waited:?}"
        );
        assert!(
            harness.frames.try_recv().is_err(),
            "the stalled output was discarded"
        );
        let stats = harness.encoder.stats();
        assert_eq!((stats.failures, stats.stalls), (1, 1));
        assert_eq!(harness.encoder.refresh(false), Admission::Busy, "stopped");
        harness.encoder.set_running(true);
        let recovered = next(&harness);
        assert_eq!(
            (recovered.codec, recovered.key, recovered.capture_us),
            (codec, true, 2)
        );
        // The stalled session was closed before its replacement opened, and its transform had
        // given its frame back, so it was released rather than left open.
        assert_eq!(harness.encoder.stats().leaked_sessions, 0);
    }

    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn stopping_ends_output_and_keeps_the_newest_texture_for_the_resume_frame() {
        let _hardware = hardware();
        let harness = harness(settings(20_000_000, 36));
        let mut source = TestSource::new(640, 384).unwrap();
        source.draw(Pattern::Solid(0x10_80_f0)).unwrap();
        submit(&harness, &source, 7);
        assert!(!harness.encoder.is_running());
        harness.encoder.set_running(true);
        assert!(harness.encoder.is_running());
        assert!(next(&harness).key);
        harness.encoder.set_running(false);
        assert!(!harness.encoder.is_running());
        submit(&harness, &source, 8);
        assert_eq!(harness.encoder.refresh(true), Admission::Busy);
        assert!(harness
            .frames
            .recv_timeout(Duration::from_millis(300))
            .is_err());
        let newest = harness.encoder.copy_newest().expect("the newest texture");
        assert_eq!(
            (newest.width, newest.height, newest.capture_us),
            (640, 384, 8)
        );
        assert_eq!(newest.bgra.len(), 640 * 384 * 4);
        assert!(newest
            .bgra
            .chunks(4)
            .all(|pixel| pixel == [0xf0, 0x80, 0x10, 0xff]));
    }

    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn the_newest_texture_gives_its_size_and_capture_time_without_a_read_back() {
        let _hardware = hardware();
        let harness = harness(settings(20_000_000, 36));
        assert_eq!(harness.encoder.newest_size_and_capture_us(), None);
        let mut source = TestSource::new(640, 384).unwrap();
        source.draw(Pattern::Solid(0x10_80_f0)).unwrap();
        submit(&harness, &source, 7);
        assert_eq!(
            harness.encoder.newest_size_and_capture_us(),
            Some((640, 384, 7))
        );
    }

    /// §12.4: a host-detected end stops the encoder on the media thread before the resume
    /// frame reaches WebRTC, so a stop must not wait for the in-flight frame or for the
    /// transform to close.
    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn stopping_returns_at_once_and_nothing_encoded_before_it_follows() {
        let _hardware = hardware();
        stopping_returns_at_once_and_nothing_encoded_before_it_follows_in(Codec::H264);
    }

    fn stopping_returns_at_once_and_nothing_encoded_before_it_follows_in(codec: Codec) {
        const ROUNDS: u32 = 30;
        let harness = harness(EncoderSettings {
            codec,
            ..settings(20_000_000, 36)
        });
        // A cap would hold frames, and the in-flight stop cases would never happen.
        harness.encoder.set_max_fps(0).unwrap();
        let mut source = TestSource::new(2560, 1440).unwrap();
        let mut stops = Vec::new();
        let mut finished_first = 0;
        for round in 0..ROUNDS {
            let capture_us = i64::from(round) * 10;
            source.draw(Pattern::Page(round)).unwrap();
            submit(&harness, &source, capture_us + 1);
            harness.encoder.set_running(true);
            assert!(next(&harness).key);
            source.draw(Pattern::Page(round + 100)).unwrap();
            submit(&harness, &source, capture_us + 2);
            // Stop before the encode starts, while it is in flight, and as it finishes.
            std::thread::sleep(Duration::from_millis(u64::from(round % 3)));
            let asked = Instant::now();
            harness.encoder.set_running(false);
            let stopped = Instant::now();
            stops.push(stopped - asked);
            finished_first += take_outputs_before(&harness, stopped, codec, round);
            if round % 2 == 1 {
                // Running again at once: the next output is a key frame of the newest texture.
                harness.encoder.set_running(true);
                let restarted = next(&harness);
                assert!(
                    restarted.key,
                    "{codec:?} round {round}: a stale frame followed the stop"
                );
                assert_eq!(restarted.capture_us, capture_us + 2);
                harness.encoder.set_running(false);
            }
            assert!(
                harness
                    .frames
                    .recv_timeout(Duration::from_millis(50))
                    .is_err(),
                "{codec:?} round {round}: output after the stop returned"
            );
        }
        stops.sort();
        eprintln!(
            "{codec:?} stop p50 {:?}, p90 {:?}, max {:?}; {finished_first} of {ROUNDS} encodes \
             delivered before their stop returned",
            stops[stops.len() / 2],
            stops[stops.len() * 9 / 10],
            stops[stops.len() - 1]
        );
        assert!(
            stops[stops.len() * 9 / 10] < Duration::from_millis(2),
            "{codec:?} stops: {stops:?}"
        );
        assert!(harness.failures.try_recv().is_err());
    }

    /// Takes the outputs already delivered when a stop returned at `stopped`: a stop waits for a
    /// callback already running, so each of them began before it returned. One that began later
    /// is output after the stop.
    fn take_outputs_before(harness: &Harness, stopped: Instant, codec: Codec, round: u32) -> u32 {
        let mut taken = 0;
        while let Ok(frame) = harness.frames.try_recv() {
            assert!(
                frame.delivered <= stopped,
                "{codec:?} round {round}: output after the stop returned"
            );
            taken += 1;
        }
        taken
    }

    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn decoded_mid_grey_keeps_its_level() {
        let _hardware = hardware();
        let harness = harness(settings(20_000_000, 36));
        let mut source = TestSource::new(640, 384).unwrap();
        source.draw(Pattern::Solid(0x80_80_80)).unwrap();
        submit(&harness, &source, 1);
        harness.encoder.set_running(true);
        let frame = next(&harness);
        let mut decoder = Decoder::new().unwrap();
        assert_eq!(decoder.decode(&frame.data, 0).unwrap().frames, 1);
        // Full-range 128 is 126 in BT.709 limited range.
        let mean = decoder.luma_mean(64, 64, 256, 256).unwrap();
        assert!((mean - 126.0).abs() <= 2.0, "{mean}");
    }

    /// Every frame up to the one of capture time `last`, which the caller submitted last.
    fn frames_until(harness: &Harness, last: i64) -> Vec<Frame> {
        let mut frames = Vec::new();
        loop {
            let frame = next(harness);
            let is_last = frame.capture_us == last;
            frames.push(frame);
            if is_last {
                return frames;
            }
        }
    }

    /// Quality controls, "Host actuators": under a cap, captures that come faster wait as the pending buffer, the
    /// newest replacing the older, and the last one is encoded once the interval ends with nothing else to start
    /// it. A capture the cap held is no sign of a busy encoder, so it is not counted as replaced. 0 lifts the cap.
    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn a_frame_rate_cap_holds_early_captures_pending_and_encodes_the_last_without_key_frames() {
        const CAP_FPS: u32 = 20;
        const CAPTURES: i64 = 60;
        let interval_us = 1_000_000 / i64::from(CAP_FPS);
        let _hardware = hardware();
        let harness = harness(settings(20_000_000, 36));
        let mut source = TestSource::new(640, 384).unwrap();
        source.draw(Pattern::Text).unwrap();
        submit(&harness, &source, 1);
        harness.encoder.set_running(true);
        assert!(next(&harness).key);
        harness.encoder.set_max_fps(CAP_FPS).unwrap();
        let started = host_time_us();
        for index in 0..CAPTURES {
            source.draw(Pattern::Typing(index as u32)).unwrap();
            submit(&harness, &source, 2 + index);
            std::thread::sleep(Duration::from_millis(4));
        }
        let frames = frames_until(&harness, 1 + CAPTURES);
        let elapsed = host_time_us() - started;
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
        let held = CAPTURES - frames.len() as i64;
        assert!(
            (stats.replaced_pending as i64) < held / 2,
            "{} of {held} held captures counted as replaced while the encoder was busy",
            stats.replaced_pending
        );

        harness.encoder.set_max_fps(0).unwrap();
        for index in 0..3 {
            source.draw(Pattern::Typing(100 + index)).unwrap();
            submit(&harness, &source, 100 + i64::from(index));
            assert_eq!(next(&harness).capture_us, 100 + i64::from(index), "no cap");
        }
        assert_eq!(
            harness.encoder.set_max_fps(241),
            Err(EncoderError::Invalid),
            "above the wire's highest max_fps"
        );
    }

    /// Under a cap a refresh waits for the interval like a capture, and says so; a forced key frame does not wait,
    /// since a viewer that asked for one cannot decode until it comes, but it spends the interval; and a capture the
    /// cap holds goes at once as that key frame.
    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn under_a_frame_rate_cap_a_refresh_is_busy_within_the_interval_and_a_forced_key_is_not() {
        let _hardware = hardware();
        let harness = harness(settings(20_000_000, 36));
        let mut source = TestSource::new(640, 384).unwrap();
        source.draw(Pattern::Text).unwrap();
        submit(&harness, &source, 1);
        harness.encoder.set_running(true);
        assert!(next(&harness).key);
        // One frame a second: the forced key frame comes within the start key frame's interval.
        harness.encoder.set_max_fps(1).unwrap();
        let forced = Instant::now();
        assert_eq!(harness.encoder.refresh(true), Admission::Accepted);
        assert!(next(&harness).key, "the forced key frame");
        // Past the start key frame's interval: only the forced key frame's own start holds what follows.
        std::thread::sleep(Duration::from_millis(1_100).saturating_sub(forced.elapsed()));
        assert_eq!(
            harness.encoder.refresh(false),
            Admission::Busy,
            "within the forced key frame's interval"
        );
        source.draw(Pattern::Typing(1)).unwrap();
        submit(&harness, &source, 2);
        assert!(
            harness
                .frames
                .recv_timeout(Duration::from_millis(300))
                .is_err(),
            "the cap holds the capture"
        );
        assert_eq!(
            harness.encoder.stats().refreshes,
            1,
            "a held refresh started nothing"
        );
        harness.encoder.refresh(true);
        let forced = next(&harness);
        assert_eq!(
            (forced.key, forced.capture_us),
            (true, 2),
            "the held capture goes now as the key frame"
        );
    }

    /// A change after a quiet spell is encoded as it arrives, also just after an idle refresh: the refresh
    /// re-encodes a picture the viewer has, so it spends none of the cap's interval. Before, the capture that
    /// followed waited behind it for the cap (half an interval or more: 8 ms under the 60 fps cap of a 60 Hz
    /// viewer). The macOS encoder's test of the same name holds the same rule.
    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn under_a_frame_rate_cap_a_capture_right_after_an_idle_refresh_is_not_held() {
        const CAP_FPS: u32 = 2;
        let interval = Duration::from_micros(1_000_000 / u64::from(CAP_FPS));
        let _hardware = hardware();
        let harness = harness(settings(20_000_000, 36));
        let mut source = TestSource::new(640, 384).unwrap();
        source.draw(Pattern::Text).unwrap();
        submit(&harness, &source, 1);
        harness.encoder.set_running(true);
        assert!(next(&harness).key);
        harness.encoder.set_max_fps(CAP_FPS).unwrap();
        // Quiet for longer than an interval: the cap would let a capture start now.
        std::thread::sleep(interval + Duration::from_millis(50));
        assert_eq!(harness.encoder.refresh(false), Admission::Accepted);
        assert_eq!(next(&harness).capture_us, 1, "the refresh");
        source.draw(Pattern::Typing(1)).unwrap();
        let submitted = Instant::now();
        submit(&harness, &source, 2);
        assert_eq!(next(&harness).capture_us, 2);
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
    /// once and spends the cap's interval like a capture (docs/direct.md §8.3), so the capture that follows it
    /// waits. The macOS encoder's test of the same name holds the same rule.
    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn under_a_frame_rate_cap_a_capture_right_after_an_idle_forced_key_is_held() {
        const CAP_FPS: u32 = 2;
        let interval = Duration::from_micros(1_000_000 / u64::from(CAP_FPS));
        let _hardware = hardware();
        let harness = harness(settings(20_000_000, 36));
        let mut source = TestSource::new(640, 384).unwrap();
        source.draw(Pattern::Text).unwrap();
        submit(&harness, &source, 1);
        harness.encoder.set_running(true);
        assert!(next(&harness).key);
        harness.encoder.set_max_fps(CAP_FPS).unwrap();
        // Quiet for longer than an interval: the cap would let a capture start now.
        std::thread::sleep(interval + Duration::from_millis(50));
        let forced = Instant::now();
        assert_eq!(harness.encoder.refresh(true), Admission::Accepted);
        assert!(next(&harness).key, "the forced key frame");
        source.draw(Pattern::Typing(1)).unwrap();
        submit(&harness, &source, 2);
        assert_eq!(next(&harness).capture_us, 2);
        // The cap starts the next encode no sooner than half an interval after the forced key frame's start.
        let since_forced = forced.elapsed();
        assert!(
            since_forced >= interval / 2,
            "the capture started {since_forced:?} after the forced key frame under a {interval:?} interval"
        );
    }

    /// Windows Direct host design §4.4: a new quantiser cap waits for the next size change or requested key
    /// frame and goes into that one new session; the key frame after it reuses the session, cap and all.
    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn a_waiting_qp_cap_rides_a_size_change_in_one_session() {
        let _hardware = hardware();
        let harness = harness(settings(2_000_000, 36));
        let mut source = TestSource::new(1280, 720).unwrap();
        source.draw(Pattern::Page(0)).unwrap();
        submit(&harness, &source, 1);
        harness.encoder.set_running(true);
        assert!(next(&harness).key);
        harness.encoder.set_rate(2_000_000, 60, 44);
        harness.encoder.set_output_size(640, 360).unwrap();
        source.draw(Pattern::Page(1)).unwrap();
        submit(&harness, &source, 2);
        let resized = next(&harness);
        assert_eq!((resized.key, resized.size), (true, (640, 360)));
        let expected_sessions = if harness.encoder.is_nvenc() { 1 } else { 2 };
        assert_eq!(
            harness.encoder.stats().sessions,
            expected_sessions,
            "DRC keeps NVENC session; MFT opens one new session"
        );
        settle(&harness);
        assert_eq!(
            harness.encoder.stats().sessions,
            expected_sessions,
            "the cap went into the size change, so a key frame needs no extra session"
        );
    }

    /// The first key frame of a fresh encoder comes, every time. Probe P1 once waited more than 3 s for it from an
    /// encoder made right after another was destroyed; an encoder that never starts must neither hang nor stay
    /// silent.
    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn every_fresh_encoder_delivers_its_first_key_frame() {
        const ROUNDS: u32 = 30;
        let _hardware = hardware();
        let mut starved = 0;
        for round in 0..ROUNDS {
            let harness = harness(settings(25_000_000, 36));
            let mut source = TestSource::new(2560, 1440).unwrap();
            source.draw(Pattern::Page(round)).unwrap();
            submit(&harness, &source, 1);
            harness.encoder.set_running(true);
            let first = harness.frames.recv_timeout(WAIT).unwrap_or_else(|_| {
                panic!(
                    "round {round}: no first key frame, failures {:?}, {:?}",
                    harness.failures.try_iter().collect::<Vec<_>>(),
                    harness.encoder.stats()
                )
            });
            assert!(first.key, "round {round}");
            starved += harness.encoder.stats().starved;
        }
        // A soak that reports how often a session starved; the replace-once path itself has no test.
        println!("sessions replaced or reported for starving over {ROUNDS} rounds: {starved}");
    }

    /// The replace-once path of a starved session (§8.7 of docs/direct.md, the development fault
    /// `starve`): a frame waits for a session that asks for no input, that session is replaced,
    /// and the replacement's key frame comes out with no failure.
    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn a_starved_session_is_replaced_once_and_its_replacement_encodes() {
        let _hardware = hardware();
        let harness = harness(settings(20_000_000, 36));
        let mut source = TestSource::new(1280, 720).unwrap();
        source.draw(Pattern::Page(0)).unwrap();
        submit(&harness, &source, 1);
        harness.encoder.set_running(true);
        assert!(next(&harness).key);
        settle(&harness);
        harness.encoder.inject_starve();
        source.draw(Pattern::Page(1)).unwrap();
        submit(&harness, &source, 2);
        let replaced = next(&harness);
        assert_eq!((replaced.key, replaced.capture_us), (true, 2));
        let stats = harness.encoder.stats();
        assert_eq!((stats.starved, stats.sessions, stats.failures), (1, 2, 0));
        assert!(harness.failures.try_recv().is_err());
        source.draw(Pattern::Page(2)).unwrap();
        submit(&harness, &source, 3);
        assert_eq!(
            next(&harness).capture_us,
            3,
            "the replacement is not starved"
        );
        assert_eq!(harness.encoder.stats().starved, 1);
    }

    /// An encoder may be dropped, or stopped and then dropped, at any moment of an encode, as a
    /// host does when a session ends. Released while a frame was still in it, the NVIDIA H.264
    /// transform ran a work item of its own after its destruction and the process died
    /// (0xC0000005 on a Media Foundation work-queue thread, in about one teardown in 30 that had
    /// a frame in flight). The drop comes at a different point of the frame cycle each round.
    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn an_encoder_dropped_at_any_moment_of_an_encode_ends_cleanly() {
        let _hardware = hardware();
        an_encoder_dropped_at_any_moment_of_an_encode_ends_cleanly_in(Codec::H264);
    }

    fn an_encoder_dropped_at_any_moment_of_an_encode_ends_cleanly_in(codec: Codec) {
        const FRAME_US: u32 = 16_000;
        let rounds: u32 = 300;
        let mut drops = Vec::new();
        let mut source = TestSource::new(2560, 1440).unwrap();
        for round in 0..rounds {
            let harness = harness(EncoderSettings {
                codec,
                ..settings(25_000_000, 36)
            });
            harness.encoder.set_max_fps(0).unwrap();
            source.draw(Pattern::Page(round)).unwrap();
            submit(&harness, &source, 1);
            harness.encoder.set_running(true);
            assert!(next(&harness).key, "{codec:?} round {round}");
            for step in 0..4 {
                std::thread::sleep(Duration::from_micros(u64::from(FRAME_US)));
                source.draw(Pattern::Page(round * 8 + step + 1)).unwrap();
                submit(&harness, &source, i64::from(step) + 2);
            }
            // A different fraction of a frame each round, so the drop meets every stage of an
            // encode: queued, in the transform, its output being taken, or none at all.
            let phase = Duration::from_micros(u64::from(round.wrapping_mul(7_919) % FRAME_US));
            let started = Instant::now();
            while started.elapsed() < phase {
                std::hint::spin_loop();
            }
            if round % 2 == 1 {
                harness.encoder.set_running(false);
            }
            let asked = Instant::now();
            drop(harness);
            drops.push(asked.elapsed());
        }
        drops.sort();
        eprintln!(
            "{codec:?} drop p50 {:?}, p90 {:?}, max {:?}",
            drops[drops.len() / 2],
            drops[drops.len() * 9 / 10],
            drops[drops.len() - 1]
        );
    }

    /// HEVC NAL unit types in order (H.265 7.3.1.2: bits 1-6 of the first header byte).
    fn hevc_nal_types(data: &[u8]) -> Vec<u8> {
        annexb::units(data)
            .iter()
            .map(|unit| unit[0] >> 1 & 0x3f)
            .collect()
    }

    /// HEVC types (H.265 table 7-1): VPS 32, SPS 33, PPS 34; IRAP pictures are 16-21.
    const HEVC_PARAMETER_SETS: [u8; 3] = [32, 33, 34];

    fn is_hevc_irap(types: &[u8]) -> bool {
        types.iter().any(|kind| (16..=21).contains(kind))
    }

    fn hevc_harness() -> Harness {
        assert!(
            DirectEncoder::codecs().contains(&Codec::Hevc),
            "the PC's adapter has a hardware HEVC encoder"
        );
        harness(EncoderSettings {
            codec: Codec::Hevc,
            ..settings(20_000_000, 36)
        })
    }

    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn every_hevc_key_frame_leads_with_vps_sps_and_pps() {
        let _hardware = hardware();
        let harness = hevc_harness();
        harness.encoder.set_max_fps(0).unwrap();
        let mut source = TestSource::new(1280, 720).unwrap();
        source.draw(Pattern::Text).unwrap();
        submit(&harness, &source, 1);
        harness.encoder.set_running(true);
        let first = next(&harness);
        assert_eq!(
            (first.codec, first.key, first.size),
            (Codec::Hevc, true, (1280, 720))
        );
        let types = hevc_nal_types(&first.data);
        let irap = types
            .iter()
            .position(|kind| (16..=21).contains(kind))
            .expect("an IRAP slice");
        assert!(
            HEVC_PARAMETER_SETS
                .iter()
                .all(|set| types[..irap].contains(set)),
            "{types:?}"
        );
        source.draw(Pattern::Typing(1)).unwrap();
        submit(&harness, &source, 2);
        let delta = next(&harness);
        assert!(!delta.key);
        let types = hevc_nal_types(&delta.data);
        assert!(!is_hevc_irap(&types), "{types:?}");
        assert!(!types.iter().any(|kind| HEVC_PARAMETER_SETS.contains(kind)));
        assert_eq!(harness.encoder.refresh(true), Admission::Accepted);
        let forced = next(&harness);
        assert!(forced.key);
        let types = hevc_nal_types(&forced.data);
        assert!(is_hevc_irap(&types), "{types:?}");
        assert!(HEVC_PARAMETER_SETS.iter().all(|set| types.contains(set)));
    }

    /// The type of every OBU of a temporal unit in the wire's form (AV1 §5.3.1: bits 3-6 of
    /// the header byte, every OBU with its size field).
    fn obu_types(mut data: &[u8]) -> Vec<u8> {
        let mut types = Vec::new();
        while let Some(&header) = data.first() {
            assert!(header & 0x02 != 0, "an OBU without its size field");
            let start = if header & 0x04 != 0 { 2 } else { 1 };
            let (mut size, mut used) = (0usize, 0usize);
            while data[start + used] & 0x80 != 0 {
                size |= usize::from(data[start + used] & 0x7f) << (7 * used);
                used += 1;
            }
            size |= usize::from(data[start + used]) << (7 * used);
            types.push(header >> 3 & 0x0f);
            data = &data[start + used + 1 + size..];
        }
        types
    }

    /// AV1 OBU types (AV1 §6.2.2): sequence header 1, temporal delimiter 2, padding 15.
    const AV1_SEQUENCE_HEADER: u8 = 1;

    /// docs/direct.md §3.4: an AV1 key frame leaves the host with its sequence header OBU first,
    /// and no frame carries a temporal delimiter or padding.
    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn every_av1_key_frame_leads_with_its_sequence_header() {
        let _hardware = hardware();
        assert!(
            DirectEncoder::codecs().contains(&Codec::Av1),
            "the PC's adapter has a hardware AV1 encoder"
        );
        let harness = harness(EncoderSettings {
            codec: Codec::Av1,
            ..settings(20_000_000, 36)
        });
        harness.encoder.set_max_fps(0).unwrap();
        let mut source = TestSource::new(1280, 720).unwrap();
        source.draw(Pattern::Text).unwrap();
        submit(&harness, &source, 1);
        harness.encoder.set_running(true);
        let first = next(&harness);
        assert_eq!(
            (first.codec, first.key, first.size),
            (Codec::Av1, true, (1280, 720))
        );
        let types = obu_types(&first.data);
        assert_eq!(types.first(), Some(&AV1_SEQUENCE_HEADER), "{types:?}");
        assert!(!types.contains(&2) && !types.contains(&15), "{types:?}");
        source.draw(Pattern::Typing(1)).unwrap();
        submit(&harness, &source, 2);
        let delta = next(&harness);
        assert!(!delta.key);
        let types = obu_types(&delta.data);
        assert!(!types.contains(&2) && !types.contains(&15), "{types:?}");
        assert_eq!(harness.encoder.refresh(true), Admission::Accepted);
        let forced = next(&harness);
        assert!(forced.key);
        assert_eq!(obu_types(&forced.data).first(), Some(&AV1_SEQUENCE_HEADER));
    }

    /// docs/direct.md §5.10: the first frame after a codec change is a key frame of the new codec,
    /// from a new transform session.
    #[test]
    #[ignore = "needs the hardware encoder of the interactive desktop session (session 1)"]
    fn a_codec_change_starts_a_new_session_whose_first_frame_is_a_key_frame_of_that_codec() {
        let _hardware = hardware();
        let harness = harness(settings(20_000_000, 36));
        assert!(
            DirectEncoder::codecs().contains(&Codec::Hevc),
            "the PC's adapter has a hardware HEVC encoder"
        );
        harness.encoder.set_max_fps(0).unwrap();
        let mut source = TestSource::new(1280, 720).unwrap();
        source.draw(Pattern::Text).unwrap();
        submit(&harness, &source, 1);
        harness.encoder.set_running(true);
        assert_eq!(next(&harness).codec, Codec::H264);
        harness.encoder.set_codec(Codec::Hevc).unwrap();
        source.draw(Pattern::Typing(1)).unwrap();
        submit(&harness, &source, 2);
        let switched = next(&harness);
        assert_eq!((switched.codec, switched.key), (Codec::Hevc, true));
        assert!(is_hevc_irap(&hevc_nal_types(&switched.data)));
        assert_eq!(harness.encoder.stats().sessions, 2);
        harness.encoder.set_codec(Codec::Hevc).unwrap();
        source.draw(Pattern::Typing(2)).unwrap();
        submit(&harness, &source, 3);
        let same = next(&harness);
        assert_eq!(
            (same.codec, same.key),
            (Codec::Hevc, false),
            "the same codec again changes nothing"
        );
        harness.encoder.set_codec(Codec::H264).unwrap();
        source.draw(Pattern::Typing(3)).unwrap();
        submit(&harness, &source, 4);
        let back = next(&harness);
        assert_eq!((back.codec, back.key), (Codec::H264, true));
        assert!(nal_types(&back.data).contains(&5));
        let mut decoder = Decoder::new().unwrap();
        assert_eq!(decoder.decode(&back.data, 0).unwrap().frames, 1);
        assert_eq!(harness.encoder.stats().sessions, 3);
    }

    /// docs/direct.md §8.6: the software transform is fed pictures the primary adapter's video
    /// processor converts, so it is offered, and an encoder of it made, only where that adapter
    /// is in reach. Session 0 has no desktop: there a host answers Unavailable rather than
    /// failing every attempt.
    #[test]
    fn the_software_encoder_is_offered_only_where_the_primary_adapter_is_in_reach() {
        let _hardware = hardware();
        let is_in_reach = TestSource::new(64, 64).is_some();
        assert_eq!(DirectEncoder::software_available(), is_in_reach);
        let made = DirectEncoder::new(
            software(20_000_000, 36),
            Box::new(|_| {}),
            Box::new(|_| {}),
            Box::new(|| true),
        );
        assert_eq!(made.is_ok(), is_in_reach);
    }

    /// Microsoft's software transform codes H.264 alone: an encoder of it refuses HEVC at
    /// creation and as a change, so a host on it is never held to a codec it cannot produce.
    #[test]
    #[ignore = "needs the video processor of the primary adapter in the interactive desktop session (session 1)"]
    fn a_software_encoder_codes_h264_alone() {
        let _hardware = hardware();
        let make = |codec| {
            DirectEncoder::new(
                EncoderSettings {
                    codec,
                    ..software(20_000_000, 36)
                },
                Box::new(|_| {}),
                Box::new(|_| {}),
                Box::new(|| true),
            )
        };
        let encoder = make(Codec::H264).expect("a software encoder");
        assert_eq!(
            encoder.set_codec(Codec::Hevc),
            Err(EncoderError::Unavailable)
        );
        assert_eq!(encoder.set_codec(Codec::H264), Ok(()));
        assert!(matches!(make(Codec::Hevc), Err(EncoderError::Unavailable)));
    }

    /// docs/direct.md §8.6: the software transform's output is what the hardware one's is,
    /// Annex-B with SPS and PPS before every IDR, one access unit for each picture and key frames
    /// only at the start and on request: none in 150 frames paced as at 60 fps, more than the
    /// frames or the seconds of a default group of pictures.
    #[test]
    #[ignore = "needs the video processor of the primary adapter in the interactive desktop session (session 1)"]
    fn the_software_encoder_starts_with_a_decodable_key_frame_and_keys_only_on_request() {
        let _hardware = hardware();
        let harness = harness(software(4_000_000, 36));
        harness.encoder.set_max_fps(0).unwrap();
        let mut source = TestSource::new(1280, 720).unwrap();
        source.draw(Pattern::Text).unwrap();
        submit(&harness, &source, 1);
        harness.encoder.set_running(true);
        let first = next(&harness);
        assert_eq!(
            (first.codec, first.key, first.size),
            (Codec::H264, true, (1280, 720))
        );
        assert_eq!(&first.data[..4], &[0, 0, 0, 1], "Annex-B start code");
        let types = nal_types(&first.data);
        let idr = types
            .iter()
            .position(|kind| *kind == 5)
            .expect("an IDR slice");
        assert!(
            types[..idr].contains(&7) && types[..idr].contains(&8),
            "{types:?}"
        );
        let mut decoder = Decoder::new().unwrap();
        let decoded = decoder.decode(&first.data, 0).unwrap();
        assert_eq!(
            (decoded.frames, decoded.width, decoded.height),
            (1, 1280, 720)
        );
        for round in 0..150 {
            std::thread::sleep(Duration::from_millis(16));
            source.draw(Pattern::Typing(round)).unwrap();
            submit(&harness, &source, 2 + i64::from(round));
            let frame = next(&harness);
            assert_eq!(
                (frame.key, frame.capture_us),
                (false, 2 + i64::from(round)),
                "frame {round}"
            );
        }
        assert_eq!(harness.encoder.refresh(true), Admission::Accepted);
        let forced = next(&harness);
        assert!(forced.key);
        let types = nal_types(&forced.data);
        assert!(types.contains(&7) && types.contains(&8), "{types:?}");
        let stats = harness.encoder.stats();
        assert_eq!(
            (stats.key_frames, stats.sessions, stats.failures),
            (2, 1, 0)
        );
    }

    /// The software path reads each NV12 picture back from a staging texture whose rows are
    /// longer than the picture's (1000 pixels wide), after the video processor scaled it: the
    /// new size opens a new session with a key frame of that size, and each half of a picture of
    /// two colours keeps its luma and chroma. Rows read at the wrong pitch would shear the halves
    /// into each other, and a chroma plane read from the wrong place would not keep its colour.
    #[test]
    #[ignore = "needs the video processor of the primary adapter in the interactive desktop session (session 1)"]
    fn the_software_encoder_reads_back_a_scaled_picture_at_its_new_size_with_a_key_frame() {
        const LEFT: u32 = 0xc0_30_30;
        let _hardware = hardware();
        let harness = harness(software(4_000_000, 36));
        let mut source = TestSource::new(1280, 720).unwrap();
        source.draw(Pattern::Halves(LEFT)).unwrap();
        harness.encoder.set_running(true);
        submit(&harness, &source, 1);
        let native = next(&harness);
        assert_eq!((native.key, native.size), (true, (1280, 720)));
        harness.encoder.set_output_size(1000, 562).unwrap();
        submit(&harness, &source, 2);
        let scaled = next(&harness);
        assert_eq!((scaled.key, scaled.size), (true, (1000, 562)));
        let mut decoder = Decoder::new().unwrap();
        let decoded = decoder.decode(&scaled.data, 0).unwrap();
        assert_eq!(
            (decoded.frames, decoded.width, decoded.height),
            (1, 1000, 562)
        );
        // Away from the picture's edges and the edge between the halves, which scaling blurs.
        for (x, colour) in [(40, LEFT), (540, !LEFT & 0xff_ffff)] {
            let (y, cb, cr) = bt709_limited(colour);
            let luma = decoder.luma_mean(x, 40, 420, 482).unwrap();
            let (read_cb, read_cr) = decoder.chroma_mean(x, 40, 420, 482).unwrap();
            assert!(
                (luma - y).abs() <= 3.0
                    && (read_cb - cb).abs() <= 4.0
                    && (read_cr - cr).abs() <= 4.0,
                "0x{colour:06x} at x {x}: Y {luma:.1} Cb {read_cb:.1} Cr {read_cr:.1}, \
                 expected {y:.1} {cb:.1} {cr:.1}"
            );
        }
        assert_eq!(harness.encoder.stats().sessions, 2);
    }

    /// A full-range 0xRRGGBB colour as BT.709 limited-range Y, Cb and Cr, the conversion the
    /// video processor is set to (and the SPS's VUI says).
    fn bt709_limited(colour: u32) -> (f64, f64, f64) {
        let [r, g, b] = [16, 8, 0].map(|shift| f64::from((colour >> shift) & 0xff) / 255.0);
        let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        (
            16.0 + 219.0 * y,
            128.0 + 224.0 * (b - y) / 1.8556,
            128.0 + 224.0 * (r - y) / 1.5748,
        )
    }

    /// docs/direct.md §8.6: a new bitrate on the software transform waits for the next key
    /// frame, and a key frame asked for with it (§7.6 rule 3's recovery with its SetBitrate) is
    /// that key frame: it opens the new session at the new bitrate.
    #[test]
    #[ignore = "needs the video processor of the primary adapter in the interactive desktop session (session 1)"]
    fn the_software_encoder_opens_a_new_bitrate_at_a_key_frame_asked_for_with_it() {
        let _hardware = hardware();
        let harness = harness(software(4_000_000, 36));
        let mut source = TestSource::new(1280, 720).unwrap();
        source.draw(Pattern::Text).unwrap();
        submit(&harness, &source, 1);
        harness.encoder.set_running(true);
        assert!(next(&harness).key);
        harness.encoder.set_rate(1_000_000, 60, 36);
        assert_eq!(harness.encoder.refresh(true), Admission::Accepted);
        assert!(next(&harness).key);
        assert_eq!(harness.encoder.stats().sessions, 2);
    }

    /// The mean size of the last 30 of 90 page flips submitted 33 ms apart and stamped with the
    /// host clock, as a 30 fps capture hands them on: the software transform's rate control
    /// overshoots for the first frames after a start and settles over a second or two.
    fn settled_size(harness: &Harness, source: &mut TestSource, from: u32) -> usize {
        let mut sizes = Vec::new();
        for page in from..from + 90 {
            source.draw(Pattern::Page(page)).unwrap();
            submit(harness, source, host_time_us());
            sizes.push(next(harness).data.len());
            std::thread::sleep(Duration::from_millis(33));
        }
        sizes[60..].iter().sum::<usize>() / 30
    }

    /// The software transform takes a lower bitrate either mid-stream or, where it cannot, in the
    /// session the next key frame opens (docs/direct.md §8.6); the test says which it did. Page
    /// flips at 30 fps need less than 20 Mbps and more than 300 kbps.
    #[test]
    #[ignore = "needs the video processor of the primary adapter in the interactive desktop session (session 1)"]
    fn the_software_encoder_takes_a_lower_bitrate_by_the_next_key_frame_at_the_latest() {
        let _hardware = hardware();
        let harness = harness(EncoderSettings {
            expected_fps: 30,
            ..software(20_000_000, 0)
        });
        let mut source = TestSource::new(1280, 720).unwrap();
        source.draw(Pattern::Page(0)).unwrap();
        submit(&harness, &source, host_time_us());
        harness.encoder.set_running(true);
        assert!(next(&harness).key);
        let high = settled_size(&harness, &mut source, 1);
        harness.encoder.set_rate(300_000, 30, 0);
        let mid_stream = settled_size(&harness, &mut source, 100);
        let sessions = harness.encoder.stats().sessions;
        settle(&harness);
        let after_key = settled_size(&harness, &mut source, 200);
        println!(
            "software bitrate 20 Mbps to 300 kbps: {high} B, then {mid_stream} B mid-stream \
             ({sessions} session(s)), then {after_key} B after a key frame ({} session(s))",
            harness.encoder.stats().sessions
        );
        assert!(
            after_key * 2 < high,
            "300 kbps {after_key} B against 20 Mbps {high} B"
        );
    }

    #[test]
    fn malformed_key_frames_are_refused_and_well_formed_ones_pass() {
        let sps: &[u8] = &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x1f];
        let pps: &[u8] = &[0, 0, 0, 1, 0x68, 0xee, 0x3c, 0x80];
        let idr: &[u8] = &[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21];
        let header = [sps, pps].concat();
        let (unit, key) = access_unit(Codec::H264, idr, &header).unwrap();
        assert!(key, "an IDR is a key frame");
        assert_eq!(nal_types(&unit), vec![7, 8, 5]);
        assert!(access_unit(Codec::H264, idr, &[]).is_err());
        let p_frame: &[u8] = &[0, 0, 0, 1, 0x41, 0x9a, 0x21];
        let (unit, key) = access_unit(Codec::H264, p_frame, &[]).unwrap();
        assert!(!key);
        assert_eq!(&*unit, p_frame);
        // Non-IDR H.264 slice (NAL type 1, e.g. non-IDR I-frame) and non-IRAP HEVC slice
        // (TRAIL_R, NAL type 1) are never reported as key frames even with a sequence header.
        let non_idr_i: &[u8] = &[0, 0, 0, 1, 0x61, 0x88, 0x84, 0x21];
        let (unit, key) = access_unit(Codec::H264, non_idr_i, &header).unwrap();
        assert!(!key, "non-IDR I-frame must not be reported as a key frame");
        assert_eq!(&*unit, non_idr_i);
        let hevc_trail: &[u8] = &[0, 0, 0, 1, 0x02, 0x01, 0xd0, 0x09];
        let hevc_header: &[u8] = &[
            0, 0, 0, 1, 0x40, 0x01, 0x0c, 0x01, 0, 0, 0, 1, 0x42, 0x01, 0x01, 0x01, 0, 0, 0, 1,
            0x44, 0x01, 0xc1, 0x72,
        ];
        let (unit, key) = access_unit(Codec::Hevc, hevc_trail, hevc_header).unwrap();
        assert!(
            !key,
            "non-IRAP HEVC slice must not be reported as a key frame"
        );
        assert_eq!(&*unit, hevc_trail);
    }

    /// Real hardware Direct NVENC verification across H.264, HEVC, and AV1:
    /// verifies zero-copy D3D11 decoupled shared-texture handoff, key/delta bitstream validity,
    /// live mid-stream bitrate + max_qp reconfiguration with zero keyframes and zero session
    /// reopens, forced IDR/intra, and clean teardown (zero leaked sessions).
    /// Skips cleanly on non-NVIDIA hosts or session 0 without an interactive desktop adapter.
    #[test]
    fn direct_nvenc_encodes_codecs_and_reconfigures_rate_and_qp_live() {
        let _hardware = hardware();
        if !DirectEncoder::nvenc_available() {
            eprintln!("skipped: Direct NVENC unavailable on this host");
            return;
        }
        let Some(mut source) = TestSource::new(1280, 720) else {
            eprintln!("skipped: primary display adapter unavailable in this session");
            return;
        };
        let codecs = DirectEncoder::codecs();
        assert!(
            codecs.contains(&Codec::H264) && codecs.contains(&Codec::Hevc),
            "NVENC offers H.264 and HEVC: {codecs:?}"
        );
        for &codec in &codecs {
            assert!(
                bitrate_follows_mid_stream(Backend::Hardware, codec),
                "NVENC follows bitrate mid-stream for {codec:?}"
            );
            let h = harness(EncoderSettings {
                codec,
                ..settings(20_000_000, 36)
            });
            assert!(h.encoder.is_nvenc(), "{codec:?} opened with Direct NVENC");
            h.encoder.set_max_fps(0).unwrap();
            source.draw(Pattern::Text).unwrap();
            submit(&h, &source, 1);
            assert!(
                h.encoder.is_decoupled(),
                "{codec:?} decoupled capture/encode D3D11 device"
            );
            h.encoder.set_running(true);

            let first = next(&h);
            assert_eq!(
                (first.codec, first.key, first.size),
                (codec, true, (1280, 720))
            );
            let mut h264_decoder = (codec == Codec::H264).then(|| Decoder::new().unwrap());
            match codec {
                Codec::H264 => {
                    let types = nal_types(&first.data);
                    let idr = types.iter().position(|&k| k == 5).expect("H.264 IDR");
                    assert!(
                        types[..idr].contains(&7) && types[..idr].contains(&8),
                        "{types:?}"
                    );
                    let decoded = h264_decoder
                        .as_mut()
                        .unwrap()
                        .decode(&first.data, 1)
                        .unwrap();
                    assert_eq!(
                        (decoded.frames, decoded.width, decoded.height),
                        (1, 1280, 720)
                    );
                }
                Codec::Hevc => {
                    let types = hevc_nal_types(&first.data);
                    let irap = types
                        .iter()
                        .position(|k| (16..=21).contains(k))
                        .expect("HEVC IRAP");
                    assert!(
                        HEVC_PARAMETER_SETS
                            .iter()
                            .all(|s| types[..irap].contains(s)),
                        "{types:?}"
                    );
                }
                Codec::Av1 => {
                    let types = obu_types(&first.data);
                    assert_eq!(types.first(), Some(&AV1_SEQUENCE_HEADER), "{types:?}");
                    assert!(!types.contains(&2) && !types.contains(&15), "{types:?}");
                    assert!(crate::obu::is_key(&first.data));
                }
            }

            // Steady delta frame before reconfiguration.
            source.draw(Pattern::Typing(1)).unwrap();
            submit(&h, &source, 2);
            let delta = next(&h);
            assert_eq!((delta.codec, delta.key), (codec, false));
            if let Some(dec) = h264_decoder.as_mut() {
                assert_eq!(dec.decode(&delta.data, 2).unwrap().frames, 1);
            }

            // Live mid-stream bitrate + max_qp reconfiguration: must emit a delta frame with
            // zero keyframes and zero session reopens.
            h.encoder.set_rate(6_000_000, 60, 44);
            source.draw(Pattern::Typing(2)).unwrap();
            submit(&h, &source, 3);
            let reconfigured = next(&h);
            assert!(
                !reconfigured.key,
                "{codec:?}: live bitrate + max_qp reconfigure must not emit a key frame"
            );
            assert!(!h.encoder.is_rate_waiting(), "{codec:?}: rate applied live");
            let stats = h.encoder.stats();
            assert_eq!(
                (stats.sessions, stats.key_frames, stats.failures),
                (1, 1, 0),
                "{codec:?}: zero session reopen on live reconfigure"
            );
            if let Some(dec) = h264_decoder.as_mut() {
                assert_eq!(dec.decode(&reconfigured.data, 3).unwrap().frames, 1);
            }

            // Forced key frame on request without reopening session.
            assert_eq!(h.encoder.refresh(true), Admission::Accepted);
            let forced = next(&h);
            assert!(forced.key, "{codec:?}: forced key frame");
            let stats = h.encoder.stats();
            assert_eq!(
                (stats.sessions, stats.key_frames, stats.leaked_sessions),
                (1, 2, 0)
            );
            assert!(h.failures.try_recv().is_err(), "{codec:?}: no failures");
            eprintln!(
                "NVENC {codec:?} ok: key={}B delta={}B reconf_delta={}B forced_key={}B p50={}us max={}us decoupled={}",
                first.data.len(),
                delta.data.len(),
                reconfigured.data.len(),
                forced.data.len(),
                stats.encode_p50_us,
                stats.encode_max_us,
                h.encoder.is_decoupled()
            );
        }

        // Verify HEVC 4:4:4 (codec id 5, zero-copy BGRA/ARGB) through the public API when supported.
        if DirectEncoder::hevc444_available() {
            let h = harness(settings(20_000_000, 36));
            h.encoder.set_max_fps(0).unwrap();
            h.encoder.set_codec_hevc444().expect("HEVC 4:4:4 supported");
            assert!(h.encoder.is_nvenc());
            source.draw(Pattern::Text).unwrap();
            submit(&h, &source, 1);
            h.encoder.set_running(true);

            let first = next(&h);
            assert!(first.is_hevc444 && first.key);
            let types = hevc_nal_types(&first.data);
            let irap = types
                .iter()
                .position(|k| (16..=21).contains(k))
                .expect("HEVC 4:4:4 IRAP");
            assert!(HEVC_PARAMETER_SETS
                .iter()
                .all(|s| types[..irap].contains(s)));

            h.encoder.set_rate(8_000_000, 60, 44);
            source.draw(Pattern::Typing(1)).unwrap();
            submit(&h, &source, 2);
            let delta = next(&h);
            assert!(
                delta.is_hevc444 && !delta.key,
                "HEVC 4:4:4 live reconfigure emitted delta"
            );
            let stats = h.encoder.stats();
            assert_eq!(
                (stats.sessions, stats.key_frames, stats.leaked_sessions),
                (1, 1, 0)
            );
            assert!(h.failures.try_recv().is_err(), "HEVC 4:4:4 no failures");
            eprintln!(
                "NVENC Hevc444 (BGRA 1:1) ok: key={}B reconf_delta={}B p50={}us",
                first.data.len(),
                delta.data.len(),
                stats.encode_p50_us
            );
        }
    }

    /// Real hardware Direct NVENC verification of Periodic Intra-Refresh (GDR) and Long-Term
    /// Reference (LTR) / Reference Picture Invalidation (RPI) across H.264, HEVC, and AV1:
    /// opens each codec on NVENC, confirms CAP_NVENC | CAP_RPI on H.264/HEVC (and CAP_NVENC |
    /// CAP_GDR on AV1, since NVENC firmware makes GDR and RPI mutually exclusive), encodes
    /// 5 frames, invalidates all reference frames after frame 2 via `nvEncInvalidateRefFrames`
    /// (`>= 2` frames returning NV_ENC_SUCCESS), and encodes another valid Annex-B P-frame with
    /// zero session reopen, zero extra key frame, and zero failures.
    /// Skips cleanly on non-NVIDIA hosts or session 0 without an interactive desktop adapter.
    #[test]
    fn direct_nvenc_gdr_and_rpi_invalidate_references_without_reopen() {
        let _hardware = hardware();
        if !DirectEncoder::nvenc_available() {
            eprintln!("skipped: Direct NVENC unavailable on this host");
            return;
        }
        let Some(mut source) = TestSource::new(1280, 720) else {
            eprintln!("skipped: primary display adapter unavailable in this session");
            return;
        };
        let codecs = DirectEncoder::codecs();
        for codec in [Codec::H264, Codec::Hevc] {
            if !codecs.contains(&codec) {
                continue;
            }
            let h = harness(EncoderSettings {
                codec,
                ..settings(20_000_000, 36)
            });
            h.encoder.set_max_fps(0).unwrap();
            let mut h264_decoder = (codec == Codec::H264).then(|| Decoder::new().unwrap());

            // Encode 5 frames with strictly increasing capture_us timestamps.
            let capture_times = [100_000i64, 116_667, 133_333, 150_000, 166_667];
            source.draw(Pattern::Text).unwrap();
            submit(&h, &source, capture_times[0]);
            h.encoder.set_running(true);

            let first = next(&h);
            assert_eq!(
                (first.codec, first.key, first.capture_us),
                (codec, true, capture_times[0])
            );
            if let Some(dec) = h264_decoder.as_mut() {
                assert_eq!(dec.decode(&first.data, 0).unwrap().frames, 1);
            }

            // Once the NVENC session is open, verify NVENC + RPI/LTR are active on H.264/HEVC
            // (NVENC hardware forbids simultaneous periodic GDR and nvEncInvalidateRefFrames, so
            // H.264/HEVC prioritize LTR+RPI while AV1 uses periodic GDR).
            let caps = h.encoder.capabilities();
            assert_eq!(
                caps & (CAP_NVENC | CAP_RPI),
                CAP_NVENC | CAP_RPI,
                "{codec:?}: expected NVENC + RPI capabilities active, got {caps:#x}"
            );

            for (idx, &ts) in capture_times.iter().enumerate().skip(1) {
                source.draw(Pattern::Typing(idx as u32)).unwrap();
                submit(&h, &source, ts);
                let frame = next(&h);
                assert_eq!(
                    (frame.codec, frame.key, frame.capture_us),
                    (codec, false, ts),
                    "{codec:?} frame {idx}"
                );
                if let Some(dec) = h264_decoder.as_mut() {
                    assert_eq!(dec.decode(&frame.data, idx as i64).unwrap().frames, 1);
                }
            }

            // Invalidate all unacknowledged frames after frame 2 (frames 3, 4, 5). Even on an idle
            // screen with no new capture submitted, handle_invalidate wakes the encoder and emits
            // a non-IDR RPI recovery P-frame carrying `recovery = true`.
            let invalidated = h.encoder.invalidate_after(capture_times[1]);
            assert!(
                invalidated >= 2,
                "{codec:?}: expected >= 2 invalidated reference frames after frame 2, got {invalidated}"
            );

            let rpi_recovery = next(&h);
            assert_eq!(
                (
                    rpi_recovery.codec,
                    rpi_recovery.key,
                    rpi_recovery.recovery,
                    rpi_recovery.capture_us
                ),
                (codec, false, true, capture_times[4]),
                "{codec:?}: idle-screen RPI recovery must emit a non-key recovery P-frame"
            );
            assert_eq!(
                &rpi_recovery.data[..4],
                &[0, 0, 0, 1],
                "{codec:?}: Annex-B start code"
            );
            match codec {
                Codec::H264 => {
                    let types = nal_types(&rpi_recovery.data);
                    assert!(
                        types.contains(&1) && !types.contains(&5),
                        "H.264 RPI recovery non-IDR slice: {types:?}"
                    );
                    assert_eq!(
                        h264_decoder
                            .as_mut()
                            .unwrap()
                            .decode(&rpi_recovery.data, 5)
                            .unwrap()
                            .frames,
                        1
                    );
                }
                Codec::Hevc => {
                    let types = hevc_nal_types(&rpi_recovery.data);
                    assert!(
                        !types.is_empty() && !types.iter().any(|k| (16..=21).contains(k)),
                        "HEVC RPI recovery non-IRAP slice: {types:?}"
                    );
                }
                Codec::Av1 => unreachable!(),
            }

            // Re-invalidating at the latest capture timestamp must be a no-op (nothing newer).
            assert_eq!(
                h.encoder.invalidate_after(capture_times[4]),
                0,
                "{codec:?}: no frames newer than capture_times[4] to invalidate"
            );

            // Encode another normal P-frame cleanly after RPI: `recovery` resets to false.
            source.draw(Pattern::Typing(99)).unwrap();
            submit(&h, &source, 183_333);
            let after_rpi = next(&h);
            assert_eq!(
                (
                    after_rpi.codec,
                    after_rpi.key,
                    after_rpi.recovery,
                    after_rpi.capture_us
                ),
                (codec, false, false, 183_333),
                "{codec:?}: post-RPI normal frame must be a non-recovery P-frame"
            );
            if let Some(dec) = h264_decoder.as_mut() {
                assert_eq!(dec.decode(&after_rpi.data, 6).unwrap().frames, 1);
            }

            let stats = h.encoder.stats();
            assert_eq!(
                (
                    stats.sessions,
                    stats.key_frames,
                    stats.failures,
                    stats.leaked_sessions
                ),
                (1, 1, 0, 0),
                "{codec:?}: zero session reopen, zero extra key frame, zero failures"
            );
            assert!(h.failures.try_recv().is_err(), "{codec:?}: no failures");
            eprintln!(
                "NVENC {codec:?} RPI+LTR ok: caps={caps:#x} invalidated={invalidated} post_rpi_delta={}B sessions={} keys={} p50={}us",
                after_rpi.data.len(),
                stats.sessions,
                stats.key_frames,
                stats.encode_p50_us
            );
        }

        // Verify AV1 enables Periodic Intra-Refresh (GDR) when NVENC offers AV1, and treats
        // invalidate_after as a clean no-op (0) without breaking the stream.
        if codecs.contains(&Codec::Av1) {
            let h = harness(EncoderSettings {
                codec: Codec::Av1,
                ..settings(20_000_000, 36)
            });
            h.encoder.set_max_fps(0).unwrap();
            source.draw(Pattern::Text).unwrap();
            submit(&h, &source, 100_000);
            h.encoder.set_running(true);
            let first = next(&h);
            assert_eq!((first.codec, first.key), (Codec::Av1, true));
            let caps = h.encoder.capabilities();
            assert_eq!(
                caps & (CAP_NVENC | CAP_GDR),
                CAP_NVENC | CAP_GDR,
                "Av1: expected NVENC + GDR active, got {caps:#x}"
            );
            for idx in 1..5u32 {
                source.draw(Pattern::Typing(idx)).unwrap();
                submit(&h, &source, 100_000 + i64::from(idx) * 16_667);
                let frame = next(&h);
                assert_eq!((frame.codec, frame.key), (Codec::Av1, false));
            }
            assert_eq!(h.encoder.invalidate_after(100_000), 0);
            let stats = h.encoder.stats();
            assert_eq!(
                (stats.sessions, stats.key_frames, stats.failures),
                (1, 1, 0)
            );
            eprintln!(
                "NVENC Av1 GDR ok: caps={caps:#x} sessions={} keys={} p50={}us",
                stats.sessions, stats.key_frames, stats.encode_p50_us
            );
        }
    }

    /// Real hardware verification of low-bitrate adaptive NVENC preset (P4 at <8 Mbps, 250 ms
    /// VBV) and dirty-rect `qpDeltaMap` ROI submission via `rdx_win_encoder_submit_texture_dirty`:
    /// verifies H.264/HEVC open on NVENC at 4 Mbps and encode decodable delta frames with partial
    /// dirty rectangles and zero session reopens or failures.
    #[test]
    fn direct_nvenc_adaptive_preset_and_dirty_rect_roi_encode_cleanly() {
        #[repr(C)]
        struct WinRect {
            left: i32,
            top: i32,
            right: i32,
            bottom: i32,
        }
        unsafe extern "C" {
            fn rdx_win_encoder_submit_texture_dirty(
                encoder: *mut c_void,
                texture: *mut c_void,
                capture_us: i64,
                dirty_rects: *const WinRect,
                dirty_count: u32,
            ) -> u32;
        }
        let _hardware = hardware();
        if !DirectEncoder::nvenc_available() {
            eprintln!("skipped: Direct NVENC unavailable on this host");
            return;
        }
        let Some(mut source) = TestSource::new(1280, 720) else {
            eprintln!("skipped: primary display adapter unavailable in this session");
            return;
        };
        let dirty = [
            WinRect {
                left: 64,
                top: 96,
                right: 384,
                bottom: 224,
            },
            WinRect {
                left: 800,
                top: 400,
                right: 1024,
                bottom: 512,
            },
        ];
        for codec in [Codec::H264, Codec::Hevc] {
            if !DirectEncoder::codecs().contains(&codec) {
                continue;
            }
            let h = harness(EncoderSettings {
                codec,
                ..settings(4_000_000, 38)
            });
            h.encoder.set_max_fps(0).unwrap();
            let mut h264_decoder = (codec == Codec::H264).then(|| Decoder::new().unwrap());
            source.draw(Pattern::Text).unwrap();
            let status = unsafe {
                rdx_win_encoder_submit_texture_dirty(
                    h.encoder.raw.as_ptr(),
                    source.texture(),
                    100_000,
                    dirty.as_ptr(),
                    dirty.len() as u32,
                )
            };
            assert_eq!(status, STATUS_OK);
            h.encoder.set_running(true);
            let first = next(&h);
            assert_eq!((first.codec, first.key), (codec, true));
            assert!(
                h.encoder.capabilities() & CAP_NVENC != 0,
                "{codec:?}: 4 Mbps P4 preset must stay on NVENC"
            );
            if let Some(dec) = h264_decoder.as_mut() {
                assert_eq!(dec.decode(&first.data, 0).unwrap().frames, 1);
            }
            source.draw(Pattern::Typing(1)).unwrap();
            let status = unsafe {
                rdx_win_encoder_submit_texture_dirty(
                    h.encoder.raw.as_ptr(),
                    source.texture(),
                    116_667,
                    dirty.as_ptr(),
                    dirty.len() as u32,
                )
            };
            assert_eq!(status, STATUS_OK);
            let delta = next(&h);
            assert_eq!((delta.codec, delta.key), (codec, false));
            if let Some(dec) = h264_decoder.as_mut() {
                assert_eq!(dec.decode(&delta.data, 1).unwrap().frames, 1);
            }
            let stats = h.encoder.stats();
            assert_eq!(
                (stats.sessions, stats.key_frames, stats.failures),
                (1, 1, 0)
            );
            assert!(h.failures.try_recv().is_err());
        }
    }
}
