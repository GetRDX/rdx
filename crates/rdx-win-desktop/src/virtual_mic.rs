//! Windows host preliminary virtual microphone (`docs/superpowers/specs/2026-12-17-microphone-forwarding-design.md` §6.3).
//!
//! - **Primary ACX driver (`rdx_virtmic.sys`):** Speaks the frozen `METHOD_BUFFERED` IOCTL ABI in
//!   `native/windows/virtmic/public_ioctl.h` (`GUID_DEVINTERFACE_RDX_VIRTMIC_CONTROL`, ABI v1),
//!   running an MMCSS `"Pro Audio"` feeder thread pushing 10 ms 48 kHz mono blocks.
//! - **Interim opt-in BYO VB-Cable fallback:** Detects user-installed `CABLE Input` + `CABLE Output`
//!   (`ThirdPartyAvailable`), refuses injection if `CABLE Input` is any default render endpoint,
//!   and renders via WASAPI shared event-driven mode (excluded from `audio_loopback.cpp` via
//!   `PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE`).
//! - **Crash-recovery journal & default switching:** Pure-Rust [`journal`] module persists
//!   `virtmic-default.json` under `%LOCALAPPDATA%\RDX\<channel>\` before best-effort COM
//!   `IPolicyConfig::SetDefaultEndpoint` and exposes [`reconcile_orphaned_default_mic`] for
//!   `rdx-startup.exe` and `rdx-host.exe` startup recovery.
//! - **PE Import Allowlist:** All `cfgmgr32.dll`, `mmdevapi.dll`, `avrt.dll`, and `ole32.dll`
//!   symbols are loaded dynamically via `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` in
//!   `native/virtual_mic.cpp`.

pub mod abi;
pub mod journal;
pub mod vbcable;
#[cfg(windows)]
mod win32;

pub use abi::{
    RdxVirtMicInfo, RdxVirtMicState, RdxVirtMicWritePcmHeader, RdxVirtMicWritePcmResult,
    GUID_DEVINTERFACE_RDX_VIRTMIC_CONTROL, IOCTL_RDX_VIRTMIC_GET_INFO, IOCTL_RDX_VIRTMIC_SET_STATE,
    IOCTL_RDX_VIRTMIC_WRITE_PCM, RDX_VIRTMIC_ABI_VERSION, RDX_VIRTMIC_CHANNELS,
    RDX_VIRTMIC_ENDPOINT_NAME, RDX_VIRTMIC_FADE_FRAMES, RDX_VIRTMIC_FRAME_10MS,
    RDX_VIRTMIC_HARDWARE_ID, RDX_VIRTMIC_SAMPLE_RATE,
};
pub use journal::{
    default_channel_dir, reconcile_orphaned_default_mic, reconcile_orphaned_default_mic_with,
    AudioRole, DefaultCaptureRoles, DefaultEndpointOps, DefaultMicJournal, JournalError,
    ReconcileOutcome, JOURNAL_FILENAME,
};
pub use vbcable::{
    classify_windows_availability, find_acx_capture_endpoint, probe_vbcable_endpoints,
    DefaultRenderRoles, EndpointInfo, VbCablePair, VbCableProbe,
};

use std::fmt;
use std::path::PathBuf;

/// 5 ms linear fade-to-zero ramp length at 48 kHz (240 samples).
pub const FADE_RAMP_SAMPLES: usize = RDX_VIRTMIC_FADE_FRAMES as usize;

/// Which Windows virtual microphone mechanism is available or active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VirtualMicKind {
    WindowsAcx,
    WindowsWasapiCable,
}

/// Strictly read-only, non-prompting capability status for `rdx doctor` and host startup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VirtualMicAvailability {
    Available {
        kind: VirtualMicKind,
        device_name: String,
    },
    /// User-installed third-party virtual cable (strictly opt-in; never bundled).
    ThirdPartyAvailable {
        kind: VirtualMicKind,
        device_name: String,
    },
    DriverMissing,
    DriverUnusable {
        reason: &'static str,
    },
    Unsupported,
}

/// Configuration for opening a Windows virtual microphone feeder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VirtualMicConfig {
    /// Must be `48_000`.
    pub sample_rate: u32,
    /// Must be `1` (mono).
    pub channels: u8,
    /// Whether arming switches Windows default capture roles via best-effort `IPolicyConfig`
    /// with crash-recovery journal persistence.
    pub auto_switch_default: bool,
    /// Explicit opt-in for user-installed VB-Cable fallback when `rdx_virtmic.sys` is absent.
    pub allow_third_party_cable: bool,
    /// Optional explicit channel directory for `virtmic-default.json`. When `None`, resolves
    /// `%LOCALAPPDATA%\RDX\<channel>`.
    pub channel_dir: Option<PathBuf>,
    /// RDX channel name (`"development"` or `"release"`) used when `channel_dir` is `None`.
    pub channel: String,
}

impl Default for VirtualMicConfig {
    fn default() -> Self {
        Self {
            sample_rate: RDX_VIRTMIC_SAMPLE_RATE,
            channels: RDX_VIRTMIC_CHANNELS as u8,
            auto_switch_default: true,
            allow_third_party_cable: false,
            channel_dir: None,
            channel: "release".into(),
        }
    }
}

impl VirtualMicConfig {
    pub fn validate(&self) -> Result<(), VirtualMicError> {
        if self.sample_rate != RDX_VIRTMIC_SAMPLE_RATE {
            return Err(VirtualMicError::InvalidConfig(
                "Windows virtual microphone requires 48000 Hz sample rate",
            ));
        }
        if self.channels != RDX_VIRTMIC_CHANNELS as u8 {
            return Err(VirtualMicError::InvalidConfig(
                "Windows virtual microphone requires 1 channel (mono)",
            ));
        }
        if self.channel_dir.is_none()
            && (self.channel.is_empty()
                || !self
                    .channel
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
        {
            return Err(VirtualMicError::InvalidConfig(
                "channel name must be non-empty ASCII alphanumeric, '-' or '_'",
            ));
        }
        Ok(())
    }
}

/// Scalars-only sink telemetry returned by the feeder (never contains audio samples).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VirtualMicSinkStats {
    pub frames_written: u64,
    pub ring_fill_frames: u32,
    pub ring_capacity_frames: u32,
    pub wavert_position_frames: u64,
    pub underruns: u64,
    pub overruns: u64,
    pub active_readers: u32,
    pub default_switched: bool,
}

/// Errors returned when opening or operating the Windows virtual microphone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VirtualMicError {
    InvalidConfig(&'static str),
    DriverMissing,
    DriverUnusable(&'static str),
    CableIsDefaultRender,
    IoControl {
        operation: &'static str,
        win32_error: u32,
    },
    Wasapi {
        hresult: i32,
    },
    System(&'static str),
    ThreadFailed,
    Timeout,
    UnsupportedPlatform,
}

impl fmt::Display for VirtualMicError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "invalid virtual microphone config: {msg}"),
            Self::DriverMissing => f.write_str("RDX virtual microphone driver is not installed"),
            Self::DriverUnusable(msg) => write!(f, "RDX virtual microphone driver unusable: {msg}"),
            Self::CableIsDefaultRender => f.write_str(
                "refused VB-Cable injection because CABLE Input is set as a Windows default playback device",
            ),
            Self::IoControl {
                operation,
                win32_error,
            } => write!(
                f,
                "RDX virtual microphone IOCTL {operation} failed (win32 error {win32_error})"
            ),
            Self::Wasapi { hresult } => {
                write!(f, "WASAPI virtual cable stream failed (0x{hresult:08x})")
            }
            Self::System(msg) => write!(f, "Windows virtual microphone system error: {msg}"),
            Self::ThreadFailed => f.write_str("virtual microphone feeder thread failed to start"),
            Self::Timeout => f.write_str("virtual microphone did not open within its timeout"),
            Self::UnsupportedPlatform => {
                f.write_str("Windows virtual microphone is only supported on Windows")
            }
        }
    }
}

impl std::error::Error for VirtualMicError {}

/// Real-time audio pull source invoked on the MMCSS `"Pro Audio"` feeder thread.
pub trait VirtualMicSource: Send + 'static {
    /// Fill `out` with 48 kHz mono `f32` samples in `[-1.0, 1.0]` for the given QPC timestamp
    /// in microseconds.
    fn render_f32(&mut self, out: &mut [f32], output_time_us: i64);

    /// Drain stale buffered frames while the feeder is disarmed/standby so arming mid-session
    /// never replays stale speech.
    fn drain_suspended(&mut self, now_us: i64) {
        let mut discard = [0.0f32; RDX_VIRTMIC_FRAME_10MS as usize];
        self.render_f32(&mut discard, now_us);
    }
}

/// Closure adapter implementing [`VirtualMicSource`] (e.g. wrapping `MicBuffer::render_into`).
pub struct ClosureMicSource<F> {
    render: F,
}

impl<F> ClosureMicSource<F>
where
    F: FnMut(&mut [f32], i64) + Send + 'static,
{
    pub fn new(render: F) -> Self {
        Self { render }
    }
}

impl<F> VirtualMicSource for ClosureMicSource<F>
where
    F: FnMut(&mut [f32], i64) + Send + 'static,
{
    fn render_f32(&mut self, out: &mut [f32], output_time_us: i64) {
        (self.render)(out, output_time_us);
    }
}

#[cfg(any(windows, test))]
#[inline]
pub(crate) fn sanitize_sample(sample: f32) -> f32 {
    if !sample.is_finite() || sample == 0.0 {
        0.0
    } else {
        sample.clamp(-1.0, 1.0)
    }
}

/// Strictly read-only, non-prompting availability probe for `rdx doctor` and host startup.
///
/// Uses `CM_Get_Device_Interface_ListW` for `GUID_DEVINTERFACE_RDX_VIRTMIC_CONTROL` (never opening
/// the exclusive ACX control handle!) plus read-only WASAPI endpoint enumeration for optional
/// user-installed VB-Cable detection.
pub fn probe() -> VirtualMicAvailability {
    #[cfg(windows)]
    {
        win32::probe_windows()
    }
    #[cfg(not(windows))]
    {
        VirtualMicAvailability::Unsupported
    }
}

/// An open Windows virtual microphone feeder handle (either primary ACX or opt-in VB-Cable).
/// Opens in muted standby; [`Drop`] guarantees bounded disarm, default-mic restoration, and
/// handle close (`EvtFileCleanup` unplugs `ACXJACK`).
pub struct VirtualMic {
    #[cfg(windows)]
    inner: Option<win32::WindowsMicHandle>,
    #[cfg(not(windows))]
    _not_windows: (),
}

impl VirtualMic {
    /// Opens the Windows virtual microphone in muted standby.
    pub fn open<S: VirtualMicSource>(
        source: S,
        config: VirtualMicConfig,
    ) -> Result<Self, VirtualMicError> {
        config.validate()?;
        #[cfg(windows)]
        {
            win32::WindowsMicHandle::open(Box::new(source), config)
                .map(|inner| Self { inner: Some(inner) })
        }
        #[cfg(not(windows))]
        {
            let _ = (source, config);
            Err(VirtualMicError::UnsupportedPlatform)
        }
    }

    pub fn backend_kind(&self) -> VirtualMicKind {
        #[cfg(windows)]
        {
            self.inner
                .as_ref()
                .map_or(VirtualMicKind::WindowsAcx, win32::WindowsMicHandle::kind)
        }
        #[cfg(not(windows))]
        {
            VirtualMicKind::WindowsAcx
        }
    }

    pub fn set_active(&mut self, active: bool) -> Result<(), VirtualMicError> {
        #[cfg(windows)]
        {
            match self.inner.as_mut() {
                Some(h) => h.set_active(active),
                None => Err(VirtualMicError::System("virtual microphone closed")),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = active;
            Err(VirtualMicError::UnsupportedPlatform)
        }
    }

    pub fn sink_telemetry(&self) -> VirtualMicSinkStats {
        #[cfg(windows)]
        {
            self.inner
                .as_ref()
                .map_or_else(VirtualMicSinkStats::default, win32::WindowsMicHandle::stats)
        }
        #[cfg(not(windows))]
        {
            VirtualMicSinkStats::default()
        }
    }

    pub fn close(mut self) {
        self.close_inner();
    }

    fn close_inner(&mut self) {
        #[cfg(windows)]
        if let Some(handle) = self.inner.take() {
            handle.close();
        }
    }
}

impl Drop for VirtualMic {
    fn drop(&mut self) {
        self.close_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Protects sample sanitization (NaN/Inf -> exact 0.0f, clamping to [-1, 1]) and config
    /// validation (rejecting non-48kHz, non-mono, or unsafe channel names).
    #[test]
    fn config_validation_and_sample_sanitization_fail_closed() {
        assert!(VirtualMicConfig::default().validate().is_ok());
        assert!(VirtualMicConfig {
            sample_rate: 44_100,
            ..Default::default()
        }
        .validate()
        .is_err());
        assert!(VirtualMicConfig {
            channels: 2,
            ..Default::default()
        }
        .validate()
        .is_err());
        assert!(VirtualMicConfig {
            channel: "../escape".into(),
            ..Default::default()
        }
        .validate()
        .is_err());

        assert_eq!(sanitize_sample(f32::NAN).to_bits(), 0.0f32.to_bits());
        assert_eq!(sanitize_sample(f32::INFINITY).to_bits(), 0.0f32.to_bits());
        assert_eq!(sanitize_sample(-0.0).to_bits(), 0.0f32.to_bits());
        assert_eq!(sanitize_sample(1.5), 1.0);
        assert_eq!(sanitize_sample(-1.5), -1.0);
    }
}
