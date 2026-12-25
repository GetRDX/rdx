//! Cross-platform host virtual microphone abstraction and platform backends.
//!
//! Each platform backend implements [`VirtualMicBackend`] (`probe` + `open`) and returns a live
//! [`VirtualMicHandle`] (`set_active` + `sink_telemetry` + `close`):
//! - macOS: CoreAudio HAL plugin backend (`probe()` is strictly read-only and never touches
//!   Microphone TCC).
//! - Linux (`direct-audio`): thin adapter over `rdx-linux-sound` (PipeWire primary, PulseAudio
//!   fallback, plus startup orphan reconciliation).
//! - Windows: host virtual microphone forwarding is disabled for now (`StubBackend` returning
//!   `Unsupported`, startup orphan reconciliation is a no-op). Dormant `rdx-win-desktop` virtual
//!   microphone code remains untouched.

use std::ffi::c_void;
use std::sync::Arc;

/// Availability of this computer's virtual microphone sink, mapped 1:1 to
/// `rdx_words::mic::doctor::DoctorState` and `rdx_control::app_bridge::VirtualMicDoctorState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum VirtualMicAvailability {
    Ready,
    RestartRequired,
    Outdated,
    NotInstalled,
    NotVerified,
    Unsupported,
    ThirdPartyAvailable,
}

impl VirtualMicAvailability {
    #[cfg(any(
        feature = "public-session",
        feature = "guest-links",
        feature = "windows-owned-session"
    ))]
    #[allow(dead_code)]
    pub(crate) const fn to_doctor_state(self) -> rdx_words::mic::doctor::DoctorState {
        use rdx_words::mic::doctor::DoctorState;
        match self {
            Self::Ready => DoctorState::Ready,
            Self::RestartRequired => DoctorState::RestartRequired,
            Self::Outdated => DoctorState::Outdated,
            Self::NotInstalled => DoctorState::NotInstalled,
            Self::NotVerified => DoctorState::NotVerified,
            Self::Unsupported => DoctorState::Unsupported,
            Self::ThirdPartyAvailable => DoctorState::ThirdPartyAvailable,
        }
    }

    #[cfg(any(
        feature = "public-session",
        feature = "development-session",
        feature = "windows-foreground-control",
        feature = "windows-owned-session"
    ))]
    #[allow(dead_code)]
    pub(crate) const fn to_bridge_state(self) -> rdx_control::app_bridge::VirtualMicDoctorState {
        use rdx_control::app_bridge::VirtualMicDoctorState;
        match self {
            Self::Ready => VirtualMicDoctorState::Ready,
            Self::RestartRequired => VirtualMicDoctorState::RestartRequired,
            Self::Outdated => VirtualMicDoctorState::Outdated,
            Self::NotInstalled => VirtualMicDoctorState::NotInstalled,
            Self::NotVerified => VirtualMicDoctorState::NotVerified,
            Self::Unsupported => VirtualMicDoctorState::Unsupported,
            Self::ThirdPartyAvailable => VirtualMicDoctorState::ThirdPartyAvailable,
        }
    }

    #[allow(dead_code)]
    pub(crate) const fn word(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::RestartRequired => "restart_required",
            Self::Outdated => "outdated",
            Self::NotInstalled => "not_installed",
            Self::NotVerified => "not_verified",
            Self::Unsupported => "unsupported",
            Self::ThirdPartyAvailable => "third_party_available",
        }
    }
}

/// Platform implementation backing the virtual microphone sink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum VirtualMicKind {
    CoreAudioHal,
    PipeWire,
    PulseFallback,
    WindowsAcx,
    WindowsVbCable,
    Stub,
}

/// Result of a read-only [`VirtualMicBackend::probe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VirtualMicProbe {
    pub(crate) availability: VirtualMicAvailability,
    #[allow(dead_code)]
    pub(crate) kind: VirtualMicKind,
    pub(crate) driver_version: Option<String>,
}

/// Non-sensitive scalar telemetry reported by an open [`VirtualMicHandle`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct VirtualMicTelemetry {
    pub(crate) io_callbacks: u64,
    pub(crate) frames_rendered: u64,
    pub(crate) driver_frames_written: u64,
    pub(crate) driver_frames_read: u64,
    pub(crate) driver_overrun_frames: u64,
    pub(crate) driver_underrun_frames: u64,
    pub(crate) ring_buffered_frames: u32,
    pub(crate) device_a_published: bool,
    pub(crate) armed: bool,
    pub(crate) last_auth_result: u32,
}

/// Failure opening or driving a virtual microphone sink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum VirtualMicError {
    DriverMissing,
    NotVerified,
    Unsupported,
    OpenFailed,
    DeviceUnpublished,
    DefaultSwitchFailed,
    IoFailed,
}

/// Real-time callback signature invoked on the OS audio thread to fill 48 kHz mono `f32` PCM.
/// Must be strictly lock-free, allocation-free, and ObjC/Swift-free.
pub(crate) type RenderCallback =
    unsafe extern "C" fn(ctx: *mut c_void, mono_out: *mut f32, frames: u32, output_time_us: i64);

/// Owned real-time PCM render source handed to [`VirtualMicBackend::open`].
///
/// The handle owns `ctx` and invokes `drop_ctx` only after the OS audio callback has been
/// synchronously stopped and destroyed.
pub(crate) struct MicRenderSource {
    #[allow(dead_code)]
    render: RenderCallback,
    ctx: *mut c_void,
    drop_ctx: unsafe fn(*mut c_void),
}

// SAFETY: `ctx` is transferred uniquely into the backend handle and accessed exclusively by the
// single OS real-time audio callback thread until the callback is stopped and destroyed.
unsafe impl Send for MicRenderSource {}

impl MicRenderSource {
    /// Creates a real-time render source backed by a heap-allocated `MicBuffer`.
    #[cfg(feature = "direct-audio")]
    #[allow(dead_code)]
    pub(crate) fn from_mic_buffer(buffer: Box<rdx_direct_audio::mic::MicBuffer>) -> Self {
        unsafe extern "C" fn render_mic_buffer(
            ctx: *mut c_void,
            mono_out: *mut f32,
            frames: u32,
            output_time_us: i64,
        ) {
            if ctx.is_null() || mono_out.is_null() || frames == 0 {
                return;
            }
            // SAFETY: `ctx` is a valid boxed `MicBuffer` exclusively owned by this RT thread
            // while the CoreAudio IOProc is active, and `mono_out` holds `frames` floats.
            let buffer = unsafe { &mut *ctx.cast::<rdx_direct_audio::mic::MicBuffer>() };
            let out = unsafe { std::slice::from_raw_parts_mut(mono_out, frames as usize) };
            let _ = rdx_direct_audio::mic::render_mic(buffer, out, output_time_us);
        }

        unsafe fn drop_mic_buffer(ctx: *mut c_void) {
            if !ctx.is_null() {
                // SAFETY: `ctx` was produced by `Box::into_raw` below and IO has already stopped.
                drop(unsafe { Box::from_raw(ctx.cast::<rdx_direct_audio::mic::MicBuffer>()) });
            }
        }

        Self {
            render: render_mic_buffer,
            ctx: Box::into_raw(buffer).cast(),
            drop_ctx: drop_mic_buffer,
        }
    }

    /// Creates a silence-only render source (used when `direct-audio` is disabled or in tests).
    #[allow(dead_code)]
    pub(crate) fn silence() -> Self {
        unsafe extern "C" fn render_silence(
            _ctx: *mut c_void,
            mono_out: *mut f32,
            frames: u32,
            _output_time_us: i64,
        ) {
            if !mono_out.is_null() && frames > 0 {
                // SAFETY: caller provides `frames` writable `f32` elements.
                let out = unsafe { std::slice::from_raw_parts_mut(mono_out, frames as usize) };
                out.fill(0.0);
            }
        }

        unsafe fn drop_noop(_ctx: *mut c_void) {}

        Self {
            render: render_silence,
            ctx: std::ptr::null_mut(),
            drop_ctx: drop_noop,
        }
    }

    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn parts(&self) -> (RenderCallback, *mut c_void) {
        (self.render, self.ctx)
    }

    /// Invokes the underlying real-time render callback to fill `out` with 48 kHz mono `f32` PCM.
    ///
    /// Strictly lock-free and allocation-free, safe to call from OS real-time audio threads.
    #[cfg(any(all(target_os = "linux", feature = "direct-audio"), test))]
    pub(crate) fn render_into(&mut self, out: &mut [f32], output_time_us: i64) {
        if out.is_empty() {
            return;
        }
        let frames = u32::try_from(out.len()).unwrap_or(u32::MAX);
        // SAFETY: `&mut self` grants exclusive access to `self.ctx`, `out` holds at least
        // `frames` writable `f32` samples, and `self.render` expects `(ctx, out, frames, time_us)`.
        unsafe { (self.render)(self.ctx, out.as_mut_ptr(), frames, output_time_us) };
    }
}

impl Drop for MicRenderSource {
    fn drop(&mut self) {
        let ctx = std::mem::replace(&mut self.ctx, std::ptr::null_mut());
        if !ctx.is_null() {
            // SAFETY: invoked at most once after any OS callback using `ctx` has stopped.
            unsafe { (self.drop_ctx)(ctx) };
        }
    }
}

/// Live virtual microphone sink handle.
///
/// Dropping a handle must perform clean teardown (disarm, restore previous default input if still
/// our virtual mic, release lease, stop IO) if [`VirtualMicHandle::close`] was not called first.
#[allow(dead_code)]
pub(crate) trait VirtualMicHandle: Send {
    /// Arms (`active = true`) or disarms (`active = false`, streaming exact zeros while keeping
    /// the virtual input device published).
    fn set_active(&self, active: bool) -> Result<(), VirtualMicError>;

    /// Reads non-sensitive scalar sink telemetry off the real-time audio thread.
    fn sink_telemetry(&self) -> VirtualMicTelemetry;

    /// Cleanly tears down the virtual microphone sink and restores the previous default input
    /// device if it is still RDX's virtual microphone.
    fn close(self: Box<Self>);
}

/// Cross-platform host virtual microphone backend.
#[allow(dead_code)]
pub(crate) trait VirtualMicBackend: Send + Sync {
    /// Read-only probe of virtual microphone readiness. Never prompts and never triggers TCC.
    fn probe(&self) -> VirtualMicProbe;

    /// Opens the virtual microphone sink and attaches `source` for real-time audio rendering.
    /// May block on OS audio driver setup; callers MUST run this off the Tokio / UI event loops.
    fn open(&self, source: MicRenderSource) -> Result<Box<dyn VirtualMicHandle>, VirtualMicError>;
}

#[cfg(any(
    target_os = "macos",
    all(target_os = "linux", feature = "direct-audio")
))]
fn current_channel_name() -> &'static str {
    #[cfg(any(
        feature = "public-session",
        feature = "development-session",
        feature = "windows-foreground-control",
        feature = "windows-owned-session",
        feature = "windows-startup-owner"
    ))]
    {
        rdx_control::CHANNEL
    }
    #[cfg(not(any(
        feature = "public-session",
        feature = "development-session",
        feature = "windows-foreground-control",
        feature = "windows-owned-session",
        feature = "windows-startup-owner"
    )))]
    {
        match option_env!("RDX_BUILD_CHANNEL") {
            Some(channel) if !channel.is_empty() => channel,
            _ => "release",
        }
    }
}

#[cfg(all(target_os = "linux", feature = "direct-audio"))]
fn sanitized_channel_name() -> String {
    let raw = current_channel_name();
    if !raw.is_empty()
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        raw.to_owned()
    } else {
        "release".to_owned()
    }
}

/// Returns the platform's default virtual microphone backend.
pub(crate) fn platform_backend() -> Arc<dyn VirtualMicBackend> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(macos::CoreAudioVirtualMicBackend::for_current_channel())
    }
    #[cfg(all(target_os = "linux", feature = "direct-audio"))]
    {
        Arc::new(linux::LinuxVirtualMicBackend::for_current_channel())
    }
    #[cfg(all(target_os = "linux", not(feature = "direct-audio")))]
    {
        Arc::new(StubBackend::new(VirtualMicKind::PipeWire))
    }
    #[cfg(target_os = "windows")]
    {
        Arc::new(StubBackend::new(VirtualMicKind::WindowsAcx))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Arc::new(StubBackend::new(VirtualMicKind::Stub))
    }
}

/// Best-effort, non-fatal startup reconciliation for any orphaned default-input switch or stale
/// virtual microphone state left behind by a previously crashed or killed host process.
#[allow(dead_code)]
pub(crate) fn reconcile_orphaned_on_startup() {
    #[cfg(all(target_os = "linux", feature = "direct-audio"))]
    linux::reconcile_orphaned();
}

/// Read-only snapshot of this computer's virtual microphone status for `doctor` and app-bridge IPC.
#[cfg(any(
    feature = "public-session",
    feature = "development-session",
    feature = "windows-foreground-control",
    feature = "windows-owned-session"
))]
#[allow(dead_code)]
pub(crate) fn status_snapshot(
    backend: &dyn VirtualMicBackend,
    setting_on: Option<bool>,
    active_session: bool,
) -> rdx_control::app_bridge::VirtualMicStatus {
    let probe = backend.probe();
    rdx_control::app_bridge::VirtualMicStatus {
        state: probe.availability.to_bridge_state(),
        driver_version: probe.driver_version,
        setting_on,
        active_session,
    }
}

#[cfg(not(any(
    target_os = "macos",
    all(target_os = "linux", feature = "direct-audio")
)))]
use stub::StubBackend;

#[cfg(not(any(
    target_os = "macos",
    all(target_os = "linux", feature = "direct-audio")
)))]
mod stub {
    use super::{
        MicRenderSource, VirtualMicAvailability, VirtualMicBackend, VirtualMicError,
        VirtualMicHandle, VirtualMicKind, VirtualMicProbe,
    };

    pub(super) struct StubBackend {
        kind: VirtualMicKind,
    }

    impl StubBackend {
        pub(super) fn new(kind: VirtualMicKind) -> Self {
            Self { kind }
        }
    }

    impl VirtualMicBackend for StubBackend {
        fn probe(&self) -> VirtualMicProbe {
            VirtualMicProbe {
                availability: VirtualMicAvailability::Unsupported,
                kind: self.kind,
                driver_version: None,
            }
        }

        fn open(
            &self,
            _source: MicRenderSource,
        ) -> Result<Box<dyn VirtualMicHandle>, VirtualMicError> {
            Err(VirtualMicError::Unsupported)
        }
    }
}

#[cfg(all(target_os = "linux", feature = "direct-audio"))]
mod linux {
    use super::{
        sanitized_channel_name, MicRenderSource, VirtualMicAvailability, VirtualMicBackend,
        VirtualMicError, VirtualMicHandle, VirtualMicKind, VirtualMicProbe, VirtualMicTelemetry,
    };
    use rdx_linux_sound::virtual_mic::resolve_runtime_dir;
    use rdx_linux_sound::{
        probe_virtual_mic, reconcile_orphaned_virtual_mic, ClosureMicSource, VirtualMic,
        VirtualMicAvailability as LinuxAvailability, VirtualMicBackendKind as LinuxBackendKind,
        VirtualMicConfig, VirtualMicError as LinuxError,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, PoisonError};

    pub(super) struct LinuxVirtualMicBackend {
        channel: String,
    }

    impl LinuxVirtualMicBackend {
        pub(super) fn for_current_channel() -> Self {
            Self {
                channel: sanitized_channel_name(),
            }
        }
    }

    fn map_open_error(err: LinuxError) -> VirtualMicError {
        match err {
            LinuxError::LibraryUnavailable(_) | LinuxError::ServerUnavailable(_) => {
                VirtualMicError::DriverMissing
            }
            LinuxError::UnsupportedPlatform => VirtualMicError::Unsupported,
            LinuxError::InvalidConfig(_)
            | LinuxError::StreamFailed(_)
            | LinuxError::LoopbackGuardRefused
            | LinuxError::ThreadFailed
            | LinuxError::Timeout => VirtualMicError::OpenFailed,
        }
    }

    pub(super) fn reconcile_orphaned() {
        let config = VirtualMicConfig {
            channel: sanitized_channel_name(),
            ..VirtualMicConfig::default()
        };
        let runtime_dir = resolve_runtime_dir(&config);
        reconcile_orphaned_virtual_mic(&runtime_dir);
    }

    impl VirtualMicBackend for LinuxVirtualMicBackend {
        fn probe(&self) -> VirtualMicProbe {
            match probe_virtual_mic() {
                LinuxAvailability::Available { kind, .. } => VirtualMicProbe {
                    availability: VirtualMicAvailability::Ready,
                    kind: match kind {
                        LinuxBackendKind::PipeWire => VirtualMicKind::PipeWire,
                        LinuxBackendKind::PulseFallback => VirtualMicKind::PulseFallback,
                    },
                    driver_version: None,
                },
                LinuxAvailability::BackendUnavailable { .. } => VirtualMicProbe {
                    availability: VirtualMicAvailability::NotInstalled,
                    kind: VirtualMicKind::PipeWire,
                    driver_version: None,
                },
            }
        }

        fn open(
            &self,
            mut source: MicRenderSource,
        ) -> Result<Box<dyn VirtualMicHandle>, VirtualMicError> {
            let config = VirtualMicConfig {
                channel: self.channel.clone(),
                ..VirtualMicConfig::default()
            };
            let pull = ClosureMicSource::new(move |out: &mut [f32], output_time_us: i64| {
                source.render_into(out, output_time_us);
            });
            let mic = VirtualMic::open(pull, config).map_err(map_open_error)?;
            Ok(Box::new(LinuxVirtualMicHandle {
                inner: Mutex::new(Some(mic)),
                armed: AtomicBool::new(false),
            }))
        }
    }

    struct LinuxVirtualMicHandle {
        inner: Mutex<Option<VirtualMic>>,
        armed: AtomicBool,
    }

    impl LinuxVirtualMicHandle {
        fn teardown(&self) {
            self.armed.store(false, Ordering::Release);
            let handle = self
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(mic) = handle {
                mic.close();
            }
        }
    }

    impl VirtualMicHandle for LinuxVirtualMicHandle {
        fn set_active(&self, active: bool) -> Result<(), VirtualMicError> {
            let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(mic) = guard.as_mut() else {
                return Err(VirtualMicError::IoFailed);
            };
            mic.set_active(active)
                .map_err(|_| VirtualMicError::IoFailed)?;
            self.armed.store(active, Ordering::Release);
            Ok(())
        }

        fn sink_telemetry(&self) -> VirtualMicTelemetry {
            let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(mic) = guard.as_ref() else {
                return VirtualMicTelemetry::default();
            };
            let stats = mic.sink_telemetry();
            VirtualMicTelemetry {
                io_callbacks: stats.callbacks,
                frames_rendered: stats.frames_written,
                driver_frames_written: stats.frames_written,
                driver_frames_read: stats.frames_written,
                driver_overrun_frames: 0,
                driver_underrun_frames: stats.underruns,
                ring_buffered_frames: 0,
                device_a_published: stats.streaming || stats.default_switched,
                armed: self.armed.load(Ordering::Acquire),
                last_auth_result: 0,
            }
        }

        fn close(self: Box<Self>) {
            self.teardown();
        }
    }

    impl Drop for LinuxVirtualMicHandle {
        fn drop(&mut self) {
            self.teardown();
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) mod macos {
    use super::*;
    use std::ffi::{c_char, CStr, CString};
    use std::ptr;

    const RDX_VIRTMIC_CH_RELEASE: u32 = 0;
    const RDX_VIRTMIC_CH_DEVELOPMENT: u32 = 1;
    const RDX_VIRTMIC_CH_ADHOC: u32 = 2;

    const RDX_VIRTMIC_PROBE_READY: u32 = 0;
    const RDX_VIRTMIC_PROBE_RESTART_REQUIRED: u32 = 1;
    const RDX_VIRTMIC_PROBE_OUTDATED: u32 = 2;
    const RDX_VIRTMIC_PROBE_NOT_INSTALLED: u32 = 3;
    const RDX_VIRTMIC_PROBE_NOT_VERIFIED: u32 = 4;

    const RDX_VIRTMIC_OPEN_OK: u32 = 0;
    const RDX_VIRTMIC_OPEN_SINK_NOT_FOUND: u32 = 2;
    const RDX_VIRTMIC_OPEN_INPUT_NOT_PUBLISHED: u32 = 5;
    const RDX_VIRTMIC_OPEN_DEFAULT_SWITCH_FAILED: u32 = 6;
    const RDX_VIRTMIC_OPEN_IO_START_FAILED: u32 = 7;
    const RDX_VIRTMIC_OPEN_NOT_VERIFIED: u32 = 8;
    const RDX_VIRTMIC_OPEN_ABI_MISMATCH: u32 = 9;

    const DEVELOPER_ID_CA_OID: &str = "1.2.840.113635.100.6.2.6";
    const DEVELOPER_ID_APPLICATION_OID: &str = "1.2.840.113635.100.6.1.13";
    const RELEASE_TEAM_ID: Option<&str> = option_env!("RDX_RELEASE_TEAM_ID");

    #[repr(C)]
    struct NativeProbeResult {
        state: u32,
        abi_version: u32,
        driver_version: [c_char; 64],
    }

    #[repr(C)]
    #[derive(Default)]
    struct NativeTelemetry {
        io_callbacks: u64,
        frames_rendered: u64,
        driver_frames_written: u64,
        driver_frames_read: u64,
        driver_overrun_frames: u64,
        driver_underrun_frames: u64,
        ring_buffered_frames: u32,
        device_a_published: u32,
        armed: u32,
        last_auth_result: u32,
    }

    extern "C" {
        fn rdx_virtmic_macos_probe(
            channel: u32,
            code_requirement: *const c_char,
            out: *mut NativeProbeResult,
        );
        pub(super) fn rdx_virtmic_macos_open(
            channel: u32,
            code_requirement: *const c_char,
            render_fn: RenderCallback,
            render_ctx: *mut c_void,
            out_handle: *mut *mut c_void,
        ) -> u32;
        fn rdx_virtmic_macos_set_armed(handle: *mut c_void, armed: i32) -> i32;
        fn rdx_virtmic_macos_telemetry(handle: *mut c_void, out: *mut NativeTelemetry);
        fn rdx_virtmic_macos_close(handle: *mut c_void);
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Channel {
        Release,
        Development,
        AdHoc,
    }

    impl Channel {
        pub(crate) fn from_name(name: &str) -> Option<Self> {
            match name {
                "release" => Some(Self::Release),
                "development" => Some(Self::Development),
                "adhoc" => Some(Self::AdHoc),
                _ => None,
            }
        }

        pub(crate) const fn abi_id(self) -> u32 {
            match self {
                Self::Release => RDX_VIRTMIC_CH_RELEASE,
                Self::Development => RDX_VIRTMIC_CH_DEVELOPMENT,
                Self::AdHoc => RDX_VIRTMIC_CH_ADHOC,
            }
        }

        pub(crate) const fn driver_bundle_id(self) -> &'static str {
            match self {
                Self::Release => "dev.panicisreal.rdx.audio.release",
                Self::Development => "dev.panicisreal.rdx.audio.development",
                Self::AdHoc => "dev.panicisreal.rdx.audio.adhoc",
            }
        }

        #[cfg(test)]
        pub(crate) const fn driver_bundle_name(self) -> &'static str {
            match self {
                Self::Release => "RDXMicrophone.driver",
                Self::Development => "RDXMicrophoneDevelopment.driver",
                Self::AdHoc => "RDXMicrophoneAdHoc.driver",
            }
        }
    }

    fn is_valid_team_id(value: &str) -> bool {
        value.len() == 10
            && value
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    }

    fn process_own_team() -> Option<String> {
        #[cfg(any(feature = "public-session", feature = "development-session"))]
        {
            rdx_control::code_signing::own_team()
                .ok()
                .flatten()
                .filter(|team| is_valid_team_id(team))
        }
        #[cfg(not(any(feature = "public-session", feature = "development-session")))]
        {
            None
        }
    }

    /// Builds the macOS Security framework code requirement for the channel's HAL `.driver`
    /// bundle, matching `crates/rdx/src/installed.rs` rules.
    ///
    /// Never emits an identifier-only requirement string:
    /// - `Release` fails closed (`None`) when no valid Apple Team ID is available.
    /// - `Development` always requires `anchor apple generic` (plus `subject.OU` when valid).
    /// - `AdHoc` returns `None`; the native verifier validates the bundle's own designated
    ///   requirement (cdhash) plus exact `kSecCodeInfoIdentifier` equality instead.
    pub(crate) fn driver_code_requirement(
        channel: Channel,
        compiled_release_team: Option<&str>,
        host_own_team: Option<&str>,
    ) -> Option<String> {
        let identifier = channel.driver_bundle_id();
        match channel {
            Channel::Release => {
                let team = compiled_release_team
                    .filter(|t| is_valid_team_id(t))
                    .or_else(|| host_own_team.filter(|t| is_valid_team_id(t)))?;
                Some(format!(
                    "identifier \"{identifier}\" and anchor apple generic and \
                     certificate 1[field.{DEVELOPER_ID_CA_OID}] and \
                     certificate leaf[field.{DEVELOPER_ID_APPLICATION_OID}] and \
                     certificate leaf[subject.OU] = \"{team}\""
                ))
            }
            Channel::Development => {
                if let Some(team) = host_own_team.filter(|t| is_valid_team_id(t)) {
                    Some(format!(
                        "identifier \"{identifier}\" and anchor apple generic and \
                         certificate leaf[subject.OU] = \"{team}\""
                    ))
                } else {
                    Some(format!(
                        "identifier \"{identifier}\" and anchor apple generic"
                    ))
                }
            }
            Channel::AdHoc => None,
        }
    }

    pub(crate) struct CoreAudioVirtualMicBackend {
        channel: Option<Channel>,
    }

    impl CoreAudioVirtualMicBackend {
        pub(crate) fn for_current_channel() -> Self {
            Self::for_channel(Channel::from_name(current_channel_name()))
        }

        pub(crate) fn for_channel(channel: Option<Channel>) -> Self {
            Self { channel }
        }

        fn requirement_cstring(channel: Channel) -> Option<CString> {
            let own_team = process_own_team();
            let req = driver_code_requirement(channel, RELEASE_TEAM_ID, own_team.as_deref())?;
            CString::new(req).ok()
        }
    }

    impl VirtualMicBackend for CoreAudioVirtualMicBackend {
        fn probe(&self) -> VirtualMicProbe {
            let Some(channel) = self.channel else {
                return VirtualMicProbe {
                    availability: VirtualMicAvailability::NotVerified,
                    kind: VirtualMicKind::CoreAudioHal,
                    driver_version: None,
                };
            };
            let req = Self::requirement_cstring(channel);
            let req_ptr = req.as_ref().map_or(ptr::null(), |s| s.as_ptr());
            let mut raw = NativeProbeResult {
                state: RDX_VIRTMIC_PROBE_NOT_INSTALLED,
                abi_version: 0,
                driver_version: [0; 64],
            };
            // SAFETY: `raw` is writable and `req_ptr` is either NULL or NUL-terminated UTF-8.
            unsafe { rdx_virtmic_macos_probe(channel.abi_id(), req_ptr, &mut raw) };
            let availability = match raw.state {
                RDX_VIRTMIC_PROBE_READY => VirtualMicAvailability::Ready,
                RDX_VIRTMIC_PROBE_RESTART_REQUIRED => VirtualMicAvailability::RestartRequired,
                RDX_VIRTMIC_PROBE_OUTDATED => VirtualMicAvailability::Outdated,
                RDX_VIRTMIC_PROBE_NOT_INSTALLED => VirtualMicAvailability::NotInstalled,
                RDX_VIRTMIC_PROBE_NOT_VERIFIED => VirtualMicAvailability::NotVerified,
                _ => VirtualMicAvailability::NotVerified,
            };
            // Ensure NUL termination before reading as CStr.
            raw.driver_version[63] = 0;
            // SAFETY: `driver_version` is NUL-terminated.
            let version_str = unsafe { CStr::from_ptr(raw.driver_version.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            let driver_version = (!version_str.is_empty()).then_some(version_str);
            VirtualMicProbe {
                availability,
                kind: VirtualMicKind::CoreAudioHal,
                driver_version,
            }
        }

        fn open(
            &self,
            source: MicRenderSource,
        ) -> Result<Box<dyn VirtualMicHandle>, VirtualMicError> {
            let Some(channel) = self.channel else {
                return Err(VirtualMicError::NotVerified);
            };
            let req = Self::requirement_cstring(channel);
            if channel != Channel::AdHoc && req.is_none() {
                return Err(VirtualMicError::NotVerified);
            }
            let req_ptr = req.as_ref().map_or(ptr::null(), |s| s.as_ptr());
            let (render_fn, render_ctx) = source.parts();
            let mut handle: *mut c_void = ptr::null_mut();
            // SAFETY: `source` stays alive inside `CoreAudioVirtualMicHandle` until after
            // `rdx_virtmic_macos_close` destroys the IOProc.
            let status = unsafe {
                rdx_virtmic_macos_open(
                    channel.abi_id(),
                    req_ptr,
                    render_fn,
                    render_ctx,
                    &mut handle,
                )
            };
            if status != RDX_VIRTMIC_OPEN_OK || handle.is_null() {
                return Err(match status {
                    RDX_VIRTMIC_OPEN_NOT_VERIFIED | RDX_VIRTMIC_OPEN_ABI_MISMATCH => {
                        VirtualMicError::NotVerified
                    }
                    RDX_VIRTMIC_OPEN_SINK_NOT_FOUND => VirtualMicError::DriverMissing,
                    RDX_VIRTMIC_OPEN_INPUT_NOT_PUBLISHED => VirtualMicError::DeviceUnpublished,
                    RDX_VIRTMIC_OPEN_DEFAULT_SWITCH_FAILED => VirtualMicError::DefaultSwitchFailed,
                    RDX_VIRTMIC_OPEN_IO_START_FAILED => VirtualMicError::IoFailed,
                    _ => VirtualMicError::OpenFailed,
                });
            }
            Ok(Box::new(CoreAudioVirtualMicHandle {
                native: handle,
                _source: source,
            }))
        }
    }

    struct CoreAudioVirtualMicHandle {
        native: *mut c_void,
        // IMPORTANT: field order matters! `Drop` runs `rdx_virtmic_macos_close` (which destroys
        // the CoreAudio IOProc synchronously) BEFORE `_source` drops and frees `render_ctx`.
        _source: MicRenderSource,
    }

    // SAFETY: CoreAudio handle methods are called sequentially by the owning worker / Drop;
    // RT callback synchronization is handled via atomics and `AudioDeviceDestroyIOProcID`.
    unsafe impl Send for CoreAudioVirtualMicHandle {}

    impl CoreAudioVirtualMicHandle {
        fn teardown(&mut self) {
            let native = std::mem::replace(&mut self.native, ptr::null_mut());
            if !native.is_null() {
                // SAFETY: `native` was created by `rdx_virtmic_macos_open` and closed once.
                // `rdx_virtmic_macos_close` synchronously drains and destroys the IOProc so
                // `_source` may safely drop afterward.
                unsafe { rdx_virtmic_macos_close(native) };
            }
        }
    }

    impl VirtualMicHandle for CoreAudioVirtualMicHandle {
        fn set_active(&self, active: bool) -> Result<(), VirtualMicError> {
            if self.native.is_null() {
                return Err(VirtualMicError::IoFailed);
            }
            // SAFETY: `self.native` is live until `teardown`.
            let rc = unsafe { rdx_virtmic_macos_set_armed(self.native, i32::from(active)) };
            if rc == 0 {
                Ok(())
            } else {
                Err(VirtualMicError::IoFailed)
            }
        }

        fn sink_telemetry(&self) -> VirtualMicTelemetry {
            if self.native.is_null() {
                return VirtualMicTelemetry::default();
            }
            let mut raw = NativeTelemetry::default();
            // SAFETY: `self.native` is live until `teardown`.
            unsafe { rdx_virtmic_macos_telemetry(self.native, &mut raw) };
            VirtualMicTelemetry {
                io_callbacks: raw.io_callbacks,
                frames_rendered: raw.frames_rendered,
                driver_frames_written: raw.driver_frames_written,
                driver_frames_read: raw.driver_frames_read,
                driver_overrun_frames: raw.driver_overrun_frames,
                driver_underrun_frames: raw.driver_underrun_frames,
                ring_buffered_frames: raw.ring_buffered_frames,
                device_a_published: raw.device_a_published != 0,
                armed: raw.armed != 0,
                last_auth_result: raw.last_auth_result,
            }
        }

        fn close(mut self: Box<Self>) {
            self.teardown();
        }
    }

    impl Drop for CoreAudioVirtualMicHandle {
        fn drop(&mut self) {
            self.teardown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn availability_maps_one_to_one_to_words_and_bridge_states() {
        let cases = [
            (VirtualMicAvailability::Ready, "ready"),
            (VirtualMicAvailability::RestartRequired, "restart_required"),
            (VirtualMicAvailability::Outdated, "outdated"),
            (VirtualMicAvailability::NotInstalled, "not_installed"),
            (VirtualMicAvailability::NotVerified, "not_verified"),
            (VirtualMicAvailability::Unsupported, "unsupported"),
            (
                VirtualMicAvailability::ThirdPartyAvailable,
                "third_party_available",
            ),
        ];
        for (availability, word) in cases {
            assert_eq!(availability.word(), word);
            #[cfg(any(
                feature = "public-session",
                feature = "guest-links",
                feature = "windows-owned-session"
            ))]
            {
                assert_eq!(availability.to_doctor_state().as_str(), word);
            }
            #[cfg(any(
                feature = "public-session",
                feature = "development-session",
                feature = "windows-foreground-control",
                feature = "windows-owned-session"
            ))]
            {
                let bridge = availability.to_bridge_state();
                assert_eq!(
                    serde_json::to_string(&bridge).unwrap(),
                    format!("\"{word}\"")
                );
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn release_driver_requirement_pins_developer_id_and_fails_closed_without_team() {
        use macos::{driver_code_requirement, Channel};

        // Missing or malformed team fails closed on release so an unsigned or foreign driver is
        // never accepted.
        assert!(driver_code_requirement(Channel::Release, None, None).is_none());
        assert!(driver_code_requirement(Channel::Release, Some("short"), None).is_none());
        assert!(driver_code_requirement(Channel::Release, Some("abcde12345"), None).is_none());

        let req = driver_code_requirement(Channel::Release, Some("ABCDE12345"), None)
            .expect("valid release team");
        assert!(req.contains("identifier \"dev.panicisreal.rdx.audio.release\""));
        assert!(req.contains("anchor apple generic"));
        assert!(req.contains("1.2.840.113635.100.6.2.6"));
        assert!(req.contains("1.2.840.113635.100.6.1.13"));
        assert!(req.contains("certificate leaf[subject.OU] = \"ABCDE12345\""));

        // Compiled release team takes precedence over own team if both exist.
        let pinned =
            driver_code_requirement(Channel::Release, Some("ABCDE12345"), Some("ZZZZZ99999"))
                .unwrap();
        assert!(pinned.contains("ABCDE12345"));
        assert!(!pinned.contains("ZZZZZ99999"));

        // Development always requires `anchor apple generic` (matching `installed.rs`), pinning
        // `subject.OU` when the host carries a valid team ID and never weakening to identifier-only.
        let dev_signed =
            driver_code_requirement(Channel::Development, None, Some("ABCDE12345")).unwrap();
        assert_eq!(
            dev_signed,
            "identifier \"dev.panicisreal.rdx.audio.development\" and anchor apple generic and \
             certificate leaf[subject.OU] = \"ABCDE12345\""
        );
        let dev_without_team = driver_code_requirement(Channel::Development, None, None).unwrap();
        assert_eq!(
            dev_without_team,
            "identifier \"dev.panicisreal.rdx.audio.development\" and anchor apple generic"
        );
        let dev_malformed_team =
            driver_code_requirement(Channel::Development, None, Some("invalid")).unwrap();
        assert_eq!(dev_malformed_team, dev_without_team);

        // AdHoc never emits an identifier-only requirement string; native verification evaluates
        // the bundle's own designated requirement + exact kSecCodeInfoIdentifier equality instead.
        assert!(driver_code_requirement(Channel::AdHoc, None, None).is_none());
        assert!(driver_code_requirement(Channel::AdHoc, None, Some("ABCDE12345")).is_none());

        // Unknown channel names never silently fall back to AdHoc.
        assert_eq!(Channel::from_name("release"), Some(Channel::Release));
        assert_eq!(
            Channel::from_name("development"),
            Some(Channel::Development)
        );
        assert_eq!(Channel::from_name("adhoc"), Some(Channel::AdHoc));
        assert_eq!(Channel::from_name(""), None);
        assert_eq!(Channel::from_name("nightly"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_backend_fails_closed_on_unknown_channel_and_empty_signed_requirements() {
        use macos::{Channel, CoreAudioVirtualMicBackend};
        use std::ffi::CString;
        use std::path::Path;
        use std::ptr;

        // Unknown channel fails closed on both probe and open without touching CoreAudio.
        let unknown = CoreAudioVirtualMicBackend::for_channel(None);
        let probe = unknown.probe();
        assert_eq!(probe.kind, VirtualMicKind::CoreAudioHal);
        assert_eq!(probe.availability, VirtualMicAvailability::NotVerified);
        assert_eq!(probe.driver_version, None);
        assert!(matches!(
            unknown.open(MicRenderSource::silence()),
            Err(VirtualMicError::NotVerified)
        ));

        // Direct FFI guard: signed channels (Release / Development) refuse NULL or empty
        // requirements fail-closed, AdHoc refuses requirement strings, and unknown channel IDs
        // are rejected before touching CoreAudio.
        let source = MicRenderSource::silence();
        let (render_fn, render_ctx) = source.parts();
        let empty = CString::new("").unwrap();
        let bogus_req = CString::new("identifier \"dev.panicisreal.rdx.audio.adhoc\"").unwrap();
        for channel in [Channel::Release, Channel::Development] {
            for req_ptr in [ptr::null(), empty.as_ptr()] {
                let mut handle: *mut c_void = ptr::null_mut();
                // SAFETY: `handle` is writable, `req_ptr` is NULL or valid C string.
                let rc = unsafe {
                    macos::rdx_virtmic_macos_open(
                        channel.abi_id(),
                        req_ptr,
                        render_fn,
                        render_ctx,
                        &mut handle,
                    )
                };
                assert_eq!(rc, 8, "signed channel {channel:?} must fail NotVerified");
                assert!(handle.is_null());
            }
        }
        let mut adhoc_handle: *mut c_void = ptr::null_mut();
        // SAFETY: `adhoc_handle` is writable and `bogus_req` is a valid C string.
        let adhoc_rc = unsafe {
            macos::rdx_virtmic_macos_open(
                Channel::AdHoc.abi_id(),
                bogus_req.as_ptr(),
                render_fn,
                render_ctx,
                &mut adhoc_handle,
            )
        };
        assert_eq!(
            adhoc_rc, 1,
            "AdHoc must reject identifier-only requirement strings"
        );
        assert!(adhoc_handle.is_null());

        let mut bad_ch_handle: *mut c_void = ptr::null_mut();
        // SAFETY: `bad_ch_handle` is writable.
        let bad_ch_rc = unsafe {
            macos::rdx_virtmic_macos_open(
                99,
                ptr::null(),
                render_fn,
                render_ctx,
                &mut bad_ch_handle,
            )
        };
        assert_eq!(bad_ch_rc, 1, "unknown channel ID must fail InvalidArgs");
        assert!(bad_ch_handle.is_null());

        // Probe must match actual disk installation state for every channel: absent bundle ->
        // NotInstalled with no driver_version; installed bundle -> never NotInstalled.
        for channel in [Channel::Release, Channel::Development, Channel::AdHoc] {
            let bundle_path =
                Path::new("/Library/Audio/Plug-Ins/HAL").join(channel.driver_bundle_name());
            let installed_dir =
                std::fs::symlink_metadata(&bundle_path).is_ok_and(|meta| meta.file_type().is_dir());
            let probe = CoreAudioVirtualMicBackend::for_channel(Some(channel)).probe();
            assert_eq!(probe.kind, VirtualMicKind::CoreAudioHal);
            if !installed_dir {
                assert_eq!(probe.availability, VirtualMicAvailability::NotInstalled);
                assert_eq!(probe.driver_version, None);
            } else {
                assert_ne!(probe.availability, VirtualMicAvailability::NotInstalled);
            }
        }
    }

    #[test]
    fn silence_render_source_fills_exact_zeros() {
        let mut source = MicRenderSource::silence();
        let (render, ctx) = source.parts();
        let mut samples = [0.5f32; 240];
        // SAFETY: `samples` has 240 elements and `render` is `MicRenderSource::silence`.
        unsafe { render(ctx, samples.as_mut_ptr(), samples.len() as u32, 12345) };
        assert!(samples.iter().all(|&s| s == 0.0 && s.is_sign_positive()));

        let mut via_render_into = [-0.25f32; 240];
        source.render_into(&mut [], 12345);
        source.render_into(&mut via_render_into, 12345);
        assert!(via_render_into
            .iter()
            .all(|&s| s == 0.0 && s.is_sign_positive()));
    }
}
