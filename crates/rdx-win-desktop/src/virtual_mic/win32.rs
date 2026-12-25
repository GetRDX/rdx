//! Windows native implementation of the host virtual microphone:
//! - Primary ACX driver (`rdx_virtmic.sys`) MMCSS `"Pro Audio"` feeder speaking `public_ioctl.h`.
//! - Interim opt-in BYO VB-Cable WASAPI shared render feeder (`CABLE Input`).
//! - Read-only `CM_Get_Device_Interface_ListW` + `IMMDeviceEnumerator` probe (never holds the
//!   exclusive ACX control handle during `probe()`).
//! - Best-effort COM `IPolicyConfig::SetDefaultEndpoint` + crash-recovery journal integration.

use super::abi::{
    validate_driver_info, RdxVirtMicInfo, RdxVirtMicState, RdxVirtMicWritePcmResult,
    RDX_VIRTMIC_FRAME_10MS, RDX_VIRTMIC_SAMPLE_RATE, RDX_VIRTMIC_STATE_FLAG_FLUSH,
    RDX_VIRTMIC_STATE_FLAG_NONE,
};
use super::journal::{
    default_channel_dir, load_journal, remove_journal, restore_and_clear_with, save_journal,
    AudioRole, DefaultCaptureRoles, DefaultEndpointOps, DefaultMicJournal,
};
use super::vbcable::{
    classify_windows_availability, find_acx_capture_endpoint, probe_vbcable_endpoints,
    DefaultRenderRoles, EndpointInfo, VbCablePair, VbCableProbe,
};
use super::{
    sanitize_sample, VirtualMicAvailability, VirtualMicConfig, VirtualMicError, VirtualMicKind,
    VirtualMicSinkStats, VirtualMicSource, FADE_RAMP_SAMPLES,
};
use std::ffi::{c_char, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows_sys::Win32::System::Threading::{SetEvent, WaitForSingleObject};

const ACX_OPEN_OK: i32 = 0;
const ACX_OPEN_NOT_FOUND: i32 = 1;
const ACX_OPEN_ACCESS_DENIED: i32 = 2;
const ACX_OPEN_ABI_MISMATCH: i32 = 3;

const WASAPI_WRITE_OK: i32 = 1;
const WASAPI_WRITE_TIMEOUT: i32 = 0;
const WASAPI_WRITE_STOPPED: i32 = 2;
const WAIT_OBJECT_0: u32 = 0;
const E_INVALIDARG: i32 = -2147024809;

const FRAME_10MS: usize = RDX_VIRTMIC_FRAME_10MS as usize;
const BLOCK_DURATION_US: i64 = 10_000;
const INFO_POLL_INTERVAL_BLOCKS: u64 = 20; // ~200 ms
const VBCABLE_GUARD_INTERVAL: Duration = Duration::from_millis(500);
const ENDPOINT_APPEAR_WAIT: Duration = Duration::from_millis(250);
const FADE_DRAIN_WAIT: Duration = Duration::from_millis(10);
const SET_ACTIVE_TIMEOUT: Duration = Duration::from_secs(3);
const SET_INACTIVE_TIMEOUT: Duration = Duration::from_millis(500);
const VBCABLE_GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_millis(150);

type EndpointVisitor = unsafe extern "C" fn(*const c_char, *const c_char, *mut c_void);

unsafe extern "C" {
    fn rdx_virtmic_acx_probe() -> i32;
    fn rdx_virtmic_acx_open(
        out_handle: *mut HANDLE,
        out_info: *mut RdxVirtMicInfo,
        out_win32_error: *mut u32,
    ) -> i32;
    fn rdx_virtmic_acx_get_info(
        handle: HANDLE,
        out_info: *mut RdxVirtMicInfo,
        out_win32_error: *mut u32,
    ) -> i32;
    fn rdx_virtmic_acx_set_state(
        handle: HANDLE,
        state: *const RdxVirtMicState,
        out_win32_error: *mut u32,
    ) -> i32;
    fn rdx_virtmic_acx_write_pcm_f32(
        handle: HANDLE,
        samples: *const f32,
        frame_count: u32,
        sequence: u32,
        out_result: *mut RdxVirtMicWritePcmResult,
        out_win32_error: *mut u32,
    ) -> i32;
    fn rdx_virtmic_acx_close(handle: HANDLE);
    fn rdx_virtmic_mmcss_enter_pro_audio() -> HANDLE;
    fn rdx_virtmic_mmcss_leave(mmcss_handle: HANDLE);
    fn rdx_virtmic_enum_endpoints(
        data_flow: u32,
        visitor: EndpointVisitor,
        user_data: *mut c_void,
    ) -> i32;
    fn rdx_virtmic_get_default_endpoint_ids(
        data_flow: u32,
        out_console: *mut c_char,
        out_multimedia: *mut c_char,
        out_comms: *mut c_char,
        capacity: u32,
    ) -> i32;
    fn rdx_virtmic_set_default_endpoint(endpoint_id_utf8: *const c_char, role: u32) -> i32;
    fn rdx_virtmic_current_process_creation_time() -> u64;
    fn rdx_virtmic_is_pid_alive(pid: u32, expected_creation_time: u64) -> i32;
    fn rdx_virtmic_wasapi_open(
        render_endpoint_id_utf8: *const c_char,
        stop_event: HANDLE,
        out_stream: *mut *mut c_void,
        out_hresult: *mut i32,
    ) -> i32;
    fn rdx_virtmic_wasapi_write_f32(
        stream: *mut c_void,
        samples: *const f32,
        frame_count: u32,
        timeout_ms: u32,
        out_hresult: *mut i32,
    ) -> i32;
    fn rdx_virtmic_wasapi_close(stream: *mut c_void);
    fn rdx_virtmic_stop_event() -> HANDLE;
}

struct StopEvent(HANDLE);

// SAFETY: Win32 event handles can be signaled and waited on across threads.
unsafe impl Send for StopEvent {}
unsafe impl Sync for StopEvent {}

impl StopEvent {
    fn new() -> Result<Self, VirtualMicError> {
        // SAFETY: allocates an unnamed manual-reset Win32 event owned by `Self`.
        let handle = unsafe { rdx_virtmic_stop_event() };
        if handle.is_null() {
            return Err(VirtualMicError::System("CreateEventW failed"));
        }
        Ok(Self(handle))
    }

    fn signal(&self) {
        // SAFETY: valid event handle owned by `Self`.
        unsafe {
            SetEvent(self.0);
        }
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for StopEvent {
    fn drop(&mut self) {
        // SAFETY: closed exactly once when `StopEvent` drops.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

struct MmcssProAudioGuard(HANDLE);

impl MmcssProAudioGuard {
    fn enter() -> Self {
        // SAFETY: boosts current feeder thread into the Windows MMCSS "Pro Audio" class
        // via dynamically loaded `avrt.dll`; returns null if unavailable (non-fatal).
        Self(unsafe { rdx_virtmic_mmcss_enter_pro_audio() })
    }
}

impl Drop for MmcssProAudioGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: matches handle returned by `rdx_virtmic_mmcss_enter_pro_audio`.
            unsafe { rdx_virtmic_mmcss_leave(self.0) };
        }
    }
}

fn qpc_now_us() -> i64 {
    let mut freq: i64 = 0;
    let mut counter: i64 = 0;
    // SAFETY: valid out pointers for Win32 QPC.
    unsafe {
        QueryPerformanceFrequency(&mut freq);
        QueryPerformanceCounter(&mut counter);
    }
    if freq <= 0 {
        return 0;
    }
    ((i128::from(counter) * 1_000_000) / i128::from(freq)) as i64
}

fn enum_endpoints(data_flow: u32) -> Vec<EndpointInfo> {
    let mut list = Vec::<EndpointInfo>::new();
    unsafe extern "C" fn visit(id: *const c_char, name: *const c_char, ud: *mut c_void) {
        if ud.is_null() || id.is_null() {
            return;
        }
        let out = &mut *(ud as *mut Vec<EndpointInfo>);
        let id_str = CStr::from_ptr(id).to_string_lossy().into_owned();
        let name_str = if name.is_null() {
            String::new()
        } else {
            CStr::from_ptr(name).to_string_lossy().into_owned()
        };
        out.push(EndpointInfo {
            id: id_str,
            friendly_name: name_str,
        });
    }
    // SAFETY: `list` lives for the synchronous callback invocation.
    let _ = unsafe {
        rdx_virtmic_enum_endpoints(
            data_flow,
            visit,
            (&mut list as *mut Vec<EndpointInfo>).cast(),
        )
    };
    list
}

fn parse_c_buf(buf: &[u8]) -> Option<String> {
    let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let s = std::str::from_utf8(&buf[..nul]).ok()?;
    (!s.is_empty()).then(|| s.to_string())
}

fn get_default_endpoint_roles(data_flow: u32) -> (Option<String>, Option<String>, Option<String>) {
    let mut console = [0u8; 1024];
    let mut multimedia = [0u8; 1024];
    let mut comms = [0u8; 1024];
    // SAFETY: three writable NUL-terminated UTF-8 buffers of identical `capacity`.
    let hr = unsafe {
        rdx_virtmic_get_default_endpoint_ids(
            data_flow,
            console.as_mut_ptr().cast::<c_char>(),
            multimedia.as_mut_ptr().cast::<c_char>(),
            comms.as_mut_ptr().cast::<c_char>(),
            console.len() as u32,
        )
    };
    if hr < 0 {
        return (None, None, None);
    }
    (
        parse_c_buf(&console),
        parse_c_buf(&multimedia),
        parse_c_buf(&comms),
    )
}

fn default_render_roles() -> DefaultRenderRoles {
    let (console, multimedia, comms) = get_default_endpoint_roles(0);
    DefaultRenderRoles {
        console,
        multimedia,
        comms,
    }
}

fn current_process_creation_time() -> Option<u64> {
    // SAFETY: reads the current process's creation FILETIME via `GetProcessTimes`.
    let ct = unsafe { rdx_virtmic_current_process_creation_time() };
    (ct != 0).then_some(ct)
}

/// Real Win32 COM implementation of [`DefaultEndpointOps`] backed by `IMMDeviceEnumerator`,
/// best-effort `IPolicyConfig::SetDefaultEndpoint`, and `OpenProcess` + `WaitForSingleObject` /
/// `GetProcessTimes`.
pub(super) struct Win32DefaultEndpointOps;

impl Win32DefaultEndpointOps {
    pub(super) fn new() -> Self {
        Self
    }
}

impl DefaultEndpointOps for Win32DefaultEndpointOps {
    fn current_capture_defaults(&mut self) -> DefaultCaptureRoles {
        let (console, multimedia, comms) = get_default_endpoint_roles(1);
        DefaultCaptureRoles {
            console,
            multimedia,
            comms,
        }
    }

    fn set_default_capture(&mut self, role: AudioRole, endpoint_id: &str) -> Result<(), i32> {
        let c_id = CString::new(endpoint_id).map_err(|_| E_INVALIDARG)?;
        // SAFETY: NUL-terminated UTF-8 endpoint ID and valid ERole (0..=2).
        let hr = unsafe { rdx_virtmic_set_default_endpoint(c_id.as_ptr(), role as u32) };
        if hr >= 0 {
            Ok(())
        } else {
            Err(hr)
        }
    }

    fn is_pid_alive(&self, pid: u32, expected_creation_time: Option<u64>) -> bool {
        // SAFETY: pure Win32 process status + creation-time/image check.
        unsafe { rdx_virtmic_is_pid_alive(pid, expected_creation_time.unwrap_or(0)) != 0 }
    }
}

/// Strictly read-only, non-prompting Windows virtual microphone probe.
///
/// Uses `CM_Get_Device_Interface_ListW` for `GUID_DEVINTERFACE_RDX_VIRTMIC_CONTROL` (NEVER opening
/// the exclusive control handle so `rdx doctor` never blocks `rdx-host.exe`!), plus read-only
/// WASAPI endpoint enumeration to detect optional user-installed VB-Cable.
pub(super) fn probe_windows() -> VirtualMicAvailability {
    // SAFETY: read-only PnP interface list query via dynamically loaded `cfgmgr32.dll`.
    let acx_present = unsafe { rdx_virtmic_acx_probe() == 1 };
    if acx_present {
        return classify_windows_availability(true, &VbCableProbe::Absent);
    }
    let render = enum_endpoints(0);
    let capture = enum_endpoints(1);
    let defaults = default_render_roles();
    let vbcable = probe_vbcable_endpoints(&render, &capture, &defaults);
    classify_windows_availability(false, &vbcable)
}

#[derive(Default)]
struct SharedTelemetry {
    frames_written: AtomicU64,
    ring_fill_frames: AtomicU32,
    ring_capacity_frames: AtomicU32,
    wavert_position_frames: AtomicU64,
    underruns: AtomicU64,
    overruns: AtomicU64,
    active_readers: AtomicU32,
    default_switched: AtomicBool,
}

impl SharedTelemetry {
    fn snapshot(&self) -> VirtualMicSinkStats {
        VirtualMicSinkStats {
            frames_written: self.frames_written.load(Ordering::Relaxed),
            ring_fill_frames: self.ring_fill_frames.load(Ordering::Relaxed),
            ring_capacity_frames: self.ring_capacity_frames.load(Ordering::Relaxed),
            wavert_position_frames: self.wavert_position_frames.load(Ordering::Relaxed),
            underruns: self.underruns.load(Ordering::Relaxed),
            overruns: self.overruns.load(Ordering::Relaxed),
            active_readers: self.active_readers.load(Ordering::Relaxed),
            default_switched: self.default_switched.load(Ordering::Acquire),
        }
    }
}

/// Switches all three Windows capture roles to `target_id` after atomically persisting a
/// crash-recovery journal. Refuses to switch if `channel_dir` is `None` (no crash-recovery path),
/// preserves prior endpoint IDs from an existing journal when a role already points to `target_id`,
/// and degrades gracefully if `IPolicyConfig` fails.
fn switch_default_capture_with_journal(
    channel_dir: Option<&Path>,
    target_id: &str,
    ops: &mut Win32DefaultEndpointOps,
) -> (Option<DefaultMicJournal>, bool) {
    let Some(dir) = channel_dir else {
        return (None, false);
    };
    let current = ops.current_capture_defaults();
    let existing = load_journal(dir).ok().flatten();
    let journal = DefaultMicJournal::for_switch(
        current,
        existing.as_ref(),
        target_id,
        std::process::id(),
        current_process_creation_time(),
    );
    if save_journal(dir, &journal).is_err() {
        return (None, false);
    }
    let mut any_switched = false;
    for role in AudioRole::ALL {
        if ops.set_default_capture(role, target_id).is_ok() {
            any_switched = true;
        }
    }
    if !any_switched {
        let _ = remove_journal(dir);
        return (None, false);
    }
    (Some(journal), true)
}

fn resolve_channel_dir(config: &VirtualMicConfig) -> Option<PathBuf> {
    config
        .channel_dir
        .clone()
        .or_else(|| default_channel_dir(&config.channel))
}

// ---- Primary ACX Feeder & Interim BYO VB-Cable Feeder ----

enum FeederCommand {
    SetActive {
        active: bool,
        reply: mpsc::SyncSender<Result<(), VirtualMicError>>,
    },
}

fn store_worker_error(slot: &Mutex<Option<VirtualMicError>>, err: VirtualMicError) {
    if let Ok(mut guard) = slot.lock() {
        if guard.is_none() {
            *guard = Some(err);
        }
    }
}

fn last_worker_error(slot: &Mutex<Option<VirtualMicError>>) -> VirtualMicError {
    slot.lock()
        .ok()
        .and_then(|guard| guard.clone())
        .unwrap_or(VirtualMicError::System("virtual microphone feeder exited"))
}

struct FeederController {
    desired_active: Arc<AtomicBool>,
    graceful_stop: Arc<AtomicBool>,
    stop: Arc<StopEvent>,
    cmd_tx: mpsc::Sender<FeederCommand>,
    worker_error: Arc<Mutex<Option<VirtualMicError>>>,
    telemetry: Arc<SharedTelemetry>,
    opened_rx: mpsc::Receiver<Result<(), VirtualMicError>>,
}

struct FeederSync {
    desired_active: Arc<AtomicBool>,
    graceful_stop: Arc<AtomicBool>,
    stop: Arc<StopEvent>,
    cmd_rx: mpsc::Receiver<FeederCommand>,
    worker_error: Arc<Mutex<Option<VirtualMicError>>>,
    telemetry: Arc<SharedTelemetry>,
    opened: mpsc::SyncSender<Result<(), VirtualMicError>>,
}

impl FeederSync {
    fn channel_pair() -> Result<(FeederController, Self), VirtualMicError> {
        let stop = Arc::new(StopEvent::new()?);
        let desired_active = Arc::new(AtomicBool::new(false));
        let graceful_stop = Arc::new(AtomicBool::new(false));
        let telemetry = Arc::new(SharedTelemetry::default());
        let worker_error = Arc::new(Mutex::new(None));
        let (opened_tx, opened_rx) = mpsc::sync_channel::<Result<(), VirtualMicError>>(1);
        let (cmd_tx, cmd_rx) = mpsc::channel::<FeederCommand>();
        let controller = FeederController {
            desired_active: Arc::clone(&desired_active),
            graceful_stop: Arc::clone(&graceful_stop),
            stop: Arc::clone(&stop),
            cmd_tx,
            worker_error: Arc::clone(&worker_error),
            telemetry: Arc::clone(&telemetry),
            opened_rx,
        };
        let sync = Self {
            desired_active,
            graceful_stop,
            stop,
            cmd_rx,
            worker_error,
            telemetry,
            opened: opened_tx,
        };
        Ok((controller, sync))
    }
}

pub(super) struct WindowsMicHandle {
    kind: VirtualMicKind,
    desired_active: Arc<AtomicBool>,
    graceful_stop: Arc<AtomicBool>,
    stop: Arc<StopEvent>,
    cmd_tx: mpsc::Sender<FeederCommand>,
    worker_error: Arc<Mutex<Option<VirtualMicError>>>,
    fade_done_rx: Option<mpsc::Receiver<()>>,
    telemetry: Arc<SharedTelemetry>,
    thread: Option<JoinHandle<()>>,
}

enum AcxOpenOutcome {
    Opened(WindowsMicHandle),
    NotInstalled(Box<dyn VirtualMicSource>, VirtualMicConfig),
    Failed(VirtualMicError),
}

impl WindowsMicHandle {
    pub(super) fn open(
        source: Box<dyn VirtualMicSource>,
        config: VirtualMicConfig,
    ) -> Result<Self, VirtualMicError> {
        // Attempt primary first-party ACX driver first.
        match Self::open_acx(source, config) {
            AcxOpenOutcome::Opened(handle) => Ok(handle),
            AcxOpenOutcome::NotInstalled(source, config) => {
                if !config.allow_third_party_cable {
                    return Err(VirtualMicError::DriverMissing);
                }
                Self::open_vbcable(source, config)
            }
            AcxOpenOutcome::Failed(err) => Err(err),
        }
    }

    fn finish_open(
        kind: VirtualMicKind,
        ctrl: FeederController,
        fade_done_rx: Option<mpsc::Receiver<()>>,
        thread: JoinHandle<()>,
    ) -> Result<Self, VirtualMicError> {
        match ctrl.opened_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                kind,
                desired_active: ctrl.desired_active,
                graceful_stop: ctrl.graceful_stop,
                stop: ctrl.stop,
                cmd_tx: ctrl.cmd_tx,
                worker_error: ctrl.worker_error,
                fade_done_rx,
                telemetry: ctrl.telemetry,
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                ctrl.graceful_stop.store(true, Ordering::Release);
                ctrl.stop.signal();
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                ctrl.graceful_stop.store(true, Ordering::Release);
                ctrl.stop.signal();
                let _ = thread.join();
                Err(VirtualMicError::Timeout)
            }
        }
    }

    fn open_acx(source: Box<dyn VirtualMicSource>, config: VirtualMicConfig) -> AcxOpenOutcome {
        let (ctrl, sync) = match FeederSync::channel_pair() {
            Ok(pair) => pair,
            Err(err) => return AcxOpenOutcome::Failed(err),
        };
        let channel_dir = resolve_channel_dir(&config);
        let auto_switch = config.auto_switch_default;

        // Open the exclusive ACX handle BEFORE spawning so we can hand `source` cleanly to the
        // opt-in VB-Cable fallback if the ACX driver is not installed.
        let mut raw_handle: HANDLE = INVALID_HANDLE_VALUE;
        let mut info = RdxVirtMicInfo::default();
        let mut win32_err: u32 = 0;
        let open_rc = unsafe { rdx_virtmic_acx_open(&mut raw_handle, &mut info, &mut win32_err) };
        match open_rc {
            ACX_OPEN_OK => {
                if let Err(reason) = validate_driver_info(&info) {
                    unsafe { rdx_virtmic_acx_close(raw_handle) };
                    return AcxOpenOutcome::Failed(VirtualMicError::DriverUnusable(reason));
                }
            }
            ACX_OPEN_NOT_FOUND => {
                return AcxOpenOutcome::NotInstalled(source, config);
            }
            ACX_OPEN_ACCESS_DENIED => {
                return AcxOpenOutcome::Failed(VirtualMicError::DriverUnusable(
                    "RDX virtual microphone control handle is already in use or denied",
                ));
            }
            ACX_OPEN_ABI_MISMATCH => {
                return AcxOpenOutcome::Failed(VirtualMicError::DriverUnusable(
                    "RDX virtual microphone driver ABI version mismatch",
                ));
            }
            _ => {
                return AcxOpenOutcome::Failed(VirtualMicError::IoControl {
                    operation: "open/GET_INFO",
                    win32_error: win32_err,
                });
            }
        }

        // Transfer exclusive control handle ownership to the MMCSS "Pro Audio" feeder thread.
        let handle_addr = raw_handle as usize;
        let thread = match thread::Builder::new()
            .name("rdx-virtmic-acx".into())
            .spawn(move || {
                run_acx_feeder(
                    handle_addr as HANDLE,
                    source,
                    auto_switch,
                    channel_dir,
                    sync,
                );
            }) {
            Ok(t) => t,
            Err(_) => {
                unsafe { rdx_virtmic_acx_close(raw_handle) };
                return AcxOpenOutcome::Failed(VirtualMicError::ThreadFailed);
            }
        };

        match Self::finish_open(VirtualMicKind::WindowsAcx, ctrl, None, thread) {
            Ok(handle) => AcxOpenOutcome::Opened(handle),
            Err(err) => AcxOpenOutcome::Failed(err),
        }
    }

    fn open_vbcable(
        source: Box<dyn VirtualMicSource>,
        config: VirtualMicConfig,
    ) -> Result<Self, VirtualMicError> {
        let render = enum_endpoints(0);
        let capture = enum_endpoints(1);
        let defaults = default_render_roles();
        let pair = match probe_vbcable_endpoints(&render, &capture, &defaults) {
            VbCableProbe::Ready(pair) => pair,
            VbCableProbe::RefusedDefaultRender { .. } => {
                return Err(VirtualMicError::CableIsDefaultRender);
            }
            VbCableProbe::Absent => return Err(VirtualMicError::DriverMissing),
        };

        let (ctrl, sync) = FeederSync::channel_pair()?;
        let (fade_done_tx, fade_done_rx) = mpsc::sync_channel::<()>(1);
        let channel_dir = resolve_channel_dir(&config);
        let auto_switch = config.auto_switch_default;

        let thread = thread::Builder::new()
            .name("rdx-virtmic-cable".into())
            .spawn(move || {
                run_vbcable_feeder(pair, source, auto_switch, channel_dir, sync, fade_done_tx);
            })
            .map_err(|_| VirtualMicError::ThreadFailed)?;

        Self::finish_open(
            VirtualMicKind::WindowsWasapiCable,
            ctrl,
            Some(fade_done_rx),
            thread,
        )
    }

    pub(super) fn kind(&self) -> VirtualMicKind {
        self.kind
    }

    pub(super) fn set_active(&mut self, active: bool) -> Result<(), VirtualMicError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if !active {
            // Clear active flag immediately so the feeder stops emitting audio at once.
            self.desired_active.store(false, Ordering::Release);
            if self
                .cmd_tx
                .send(FeederCommand::SetActive {
                    active: false,
                    reply: reply_tx,
                })
                .is_ok()
            {
                let _ = reply_rx.recv_timeout(SET_INACTIVE_TIMEOUT);
            }
            return Ok(());
        }

        if self
            .cmd_tx
            .send(FeederCommand::SetActive {
                active: true,
                reply: reply_tx,
            })
            .is_err()
        {
            return Err(last_worker_error(&self.worker_error));
        }
        match reply_rx.recv_timeout(SET_ACTIVE_TIMEOUT) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(last_worker_error(&self.worker_error)),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(VirtualMicError::Timeout),
        }
    }

    pub(super) fn stats(&self) -> VirtualMicSinkStats {
        self.telemetry.snapshot()
    }

    pub(super) fn close(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.desired_active.store(false, Ordering::Release);
        self.graceful_stop.store(true, Ordering::Release);
        if let Some(fade_done_rx) = self.fade_done_rx.take() {
            // Let VB-Cable complete its 5 ms fade-to-zero BEFORE signaling `stop` (which makes
            // `rdx_virtmic_wasapi_write_f32` abort immediately with rc = 2).
            let _ = fade_done_rx.recv_timeout(VBCABLE_GRACEFUL_STOP_TIMEOUT);
        }
        self.stop.signal();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WindowsMicHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn run_acx_feeder(
    handle: HANDLE,
    mut source: Box<dyn VirtualMicSource>,
    auto_switch_default: bool,
    channel_dir: Option<PathBuf>,
    sync: FeederSync,
) {
    let _mmcss = MmcssProAudioGuard::enter();

    // Start in muted/unplugged standby with a clean kernel ring buffer.
    let standby = RdxVirtMicState {
        armed: 0,
        jack_connected: 0,
        sample_rate: RDX_VIRTMIC_SAMPLE_RATE,
        flags: RDX_VIRTMIC_STATE_FLAG_FLUSH,
    };
    let mut win32_err: u32 = 0;
    if unsafe { rdx_virtmic_acx_set_state(handle, &standby, &mut win32_err) } == 0 {
        unsafe { rdx_virtmic_acx_close(handle) };
        let _ = sync.opened.send(Err(VirtualMicError::IoControl {
            operation: "SET_STATE(standby)",
            win32_error: win32_err,
        }));
        return;
    }

    let _ = sync.opened.send(Ok(()));

    let mut ops = Win32DefaultEndpointOps::new();
    let mut saved_journal: Option<DefaultMicJournal> = None;
    let mut is_armed = false;
    let mut jack_plugged = false;
    let mut last_disarm_at: Option<Instant> = None;
    let mut seq: u32 = 0;
    let mut block_count: u64 = 0;
    let mut pcm = [0.0f32; FRAME_10MS];
    let mut next_tick_us = qpc_now_us();

    'acx: loop {
        if sync.graceful_stop.load(Ordering::Acquire)
            || unsafe { WaitForSingleObject(sync.stop.raw(), 0) } == WAIT_OBJECT_0
        {
            break;
        }

        // Process synchronous activation/deactivation commands so `set_active(true)` returns
        // strictly AFTER `SET_STATE(armed=1, jack_connected=1)` + endpoint appear + default switch.
        while let Ok(cmd) = sync.cmd_rx.try_recv() {
            match cmd {
                FeederCommand::SetActive {
                    active: true,
                    reply,
                } => {
                    if !is_armed {
                        let arm_state = RdxVirtMicState {
                            armed: 1,
                            jack_connected: 1,
                            sample_rate: RDX_VIRTMIC_SAMPLE_RATE,
                            flags: RDX_VIRTMIC_STATE_FLAG_NONE,
                        };
                        if unsafe { rdx_virtmic_acx_set_state(handle, &arm_state, &mut win32_err) }
                            == 0
                        {
                            let err = VirtualMicError::IoControl {
                                operation: "SET_STATE(arm)",
                                win32_error: win32_err,
                            };
                            store_worker_error(&sync.worker_error, err.clone());
                            let _ = reply.send(Err(err));
                            break 'acx;
                        }
                        is_armed = true;
                        jack_plugged = true;
                        last_disarm_at = None;

                        if auto_switch_default && saved_journal.is_none() {
                            // Allow AudioEndpointBuilder a brief bounded window to expose
                            // "RDX Microphone" after `AcxJackChangeStateNotification(TRUE)`.
                            let deadline = Instant::now() + ENDPOINT_APPEAR_WAIT;
                            let mut found_id: Option<String> = None;
                            while Instant::now() <= deadline {
                                let capture = enum_endpoints(1);
                                if let Some(ep) = find_acx_capture_endpoint(&capture) {
                                    found_id = Some(ep.id.clone());
                                    break;
                                }
                                if sync.graceful_stop.load(Ordering::Acquire)
                                    || unsafe { WaitForSingleObject(sync.stop.raw(), 20) }
                                        == WAIT_OBJECT_0
                                {
                                    break;
                                }
                            }
                            if sync.graceful_stop.load(Ordering::Acquire)
                                || unsafe { WaitForSingleObject(sync.stop.raw(), 0) }
                                    == WAIT_OBJECT_0
                            {
                                let _ = reply.send(Err(VirtualMicError::System(
                                    "virtual microphone closed",
                                )));
                                break 'acx;
                            }
                            if let Some(target_id) = found_id {
                                let (j, switched) = switch_default_capture_with_journal(
                                    channel_dir.as_deref(),
                                    &target_id,
                                    &mut ops,
                                );
                                saved_journal = j;
                                sync.telemetry
                                    .default_switched
                                    .store(switched, Ordering::Release);
                            }
                        }
                        next_tick_us = qpc_now_us();
                    }
                    sync.desired_active.store(true, Ordering::Release);
                    let _ = reply.send(Ok(()));
                }
                FeederCommand::SetActive {
                    active: false,
                    reply,
                } => {
                    sync.desired_active.store(false, Ordering::Release);
                    if is_armed {
                        // Keep jack plugged during PTT/mute so capture apps do not stall, while
                        // disarming and flushing (triggers kernel's 5 ms linear fade + ring scrub).
                        let disarm_state = RdxVirtMicState {
                            armed: 0,
                            jack_connected: 1,
                            sample_rate: RDX_VIRTMIC_SAMPLE_RATE,
                            flags: RDX_VIRTMIC_STATE_FLAG_FLUSH,
                        };
                        if unsafe {
                            rdx_virtmic_acx_set_state(handle, &disarm_state, &mut win32_err)
                        } == 0
                        {
                            let err = VirtualMicError::IoControl {
                                operation: "SET_STATE(disarm)",
                                win32_error: win32_err,
                            };
                            store_worker_error(&sync.worker_error, err.clone());
                            is_armed = false;
                            let _ = reply.send(Err(err));
                            break 'acx;
                        }
                        is_armed = false;
                        last_disarm_at = Some(Instant::now());
                    }
                    let _ = reply.send(Ok(()));
                }
            }
        }

        let now_us = qpc_now_us();
        if is_armed && sync.desired_active.load(Ordering::Acquire) {
            source.render_f32(&mut pcm, now_us);
            for s in &mut pcm {
                *s = sanitize_sample(*s);
            }
            let mut result = RdxVirtMicWritePcmResult::default();
            let ok = unsafe {
                rdx_virtmic_acx_write_pcm_f32(
                    handle,
                    pcm.as_ptr(),
                    RDX_VIRTMIC_FRAME_10MS,
                    seq,
                    &mut result,
                    &mut win32_err,
                )
            };
            if ok == 0 {
                store_worker_error(
                    &sync.worker_error,
                    VirtualMicError::IoControl {
                        operation: "WRITE_PCM",
                        win32_error: win32_err,
                    },
                );
                break;
            }
            seq = seq.wrapping_add(1);
            block_count = block_count.wrapping_add(1);
            sync.telemetry
                .frames_written
                .fetch_add(u64::from(RDX_VIRTMIC_FRAME_10MS), Ordering::Relaxed);
            sync.telemetry
                .ring_fill_frames
                .store(result.ring_fill_frames, Ordering::Relaxed);
            sync.telemetry
                .ring_capacity_frames
                .store(result.ring_capacity_frames, Ordering::Relaxed);
            sync.telemetry
                .wavert_position_frames
                .store(result.wavert_position_frames, Ordering::Relaxed);
            sync.telemetry
                .underruns
                .store(result.underruns, Ordering::Relaxed);
            sync.telemetry
                .overruns
                .store(result.overruns, Ordering::Relaxed);

            if block_count.is_multiple_of(INFO_POLL_INTERVAL_BLOCKS) {
                let mut info = RdxVirtMicInfo::default();
                if unsafe { rdx_virtmic_acx_get_info(handle, &mut info, &mut win32_err) } != 0 {
                    sync.telemetry
                        .active_readers
                        .store(info.active_readers, Ordering::Relaxed);
                }
            }
        } else {
            source.drain_suspended(now_us);
        }

        // Advance QPC-anchored 10 ms deadline, capping lag if the machine slept.
        next_tick_us = next_tick_us.saturating_add(BLOCK_DURATION_US);
        let after_us = qpc_now_us();
        if after_us.saturating_sub(next_tick_us) > 50_000 {
            next_tick_us = after_us;
        }
        let wait_us = next_tick_us.saturating_sub(after_us);
        let wait_ms = ((wait_us + 999) / 1000).clamp(1, 10) as u32;
        if unsafe { WaitForSingleObject(sync.stop.raw(), wait_ms) } == WAIT_OBJECT_0 {
            break;
        }
    }

    // Drop `cmd_rx` strictly AFTER any `store_worker_error` so waiting callers see the exact error.
    drop(sync.cmd_rx);

    // Disarm/close sequence: SET_STATE(armed=0, flush) -> 5 ms zero ramp drain -> restore default
    // -> close exclusive handle (`EvtFileCleanup` hard-zeroes ring buffer & unplugs ACXJACK).
    if is_armed || jack_plugged {
        let disarm = RdxVirtMicState {
            armed: 0,
            jack_connected: 1,
            sample_rate: RDX_VIRTMIC_SAMPLE_RATE,
            flags: RDX_VIRTMIC_STATE_FLAG_FLUSH,
        };
        let _ = unsafe { rdx_virtmic_acx_set_state(handle, &disarm, &mut win32_err) };
        if is_armed {
            thread::sleep(FADE_DRAIN_WAIT);
        } else if let Some(at) = last_disarm_at {
            if let Some(remaining) = FADE_DRAIN_WAIT.checked_sub(at.elapsed()) {
                thread::sleep(remaining);
            }
        }
    }

    if let Some(journal) = saved_journal.take() {
        let _ = restore_and_clear_with(channel_dir.as_deref(), &journal, &mut ops);
        sync.telemetry
            .default_switched
            .store(false, Ordering::Release);
    }

    // Closing the handle invokes `EvtFileCleanup`/`EvtFileClose` -> `AcxJackChangeStateNotification(FALSE)`.
    unsafe { rdx_virtmic_acx_close(handle) };
}

fn run_vbcable_feeder(
    pair: VbCablePair,
    mut source: Box<dyn VirtualMicSource>,
    auto_switch_default: bool,
    channel_dir: Option<PathBuf>,
    sync: FeederSync,
    fade_done_tx: mpsc::SyncSender<()>,
) {
    let _mmcss = MmcssProAudioGuard::enter();

    let Ok(c_render_id) = CString::new(pair.render_input_id.as_str()) else {
        let _ = sync.opened.send(Err(VirtualMicError::InvalidConfig(
            "invalid VB-Cable render endpoint ID",
        )));
        return;
    };
    let mut raw_stream: *mut c_void = ptr::null_mut();
    let mut hresult: i32 = 0;
    if unsafe {
        rdx_virtmic_wasapi_open(
            c_render_id.as_ptr(),
            sync.stop.raw(),
            &mut raw_stream,
            &mut hresult,
        )
    } == 0
        || raw_stream.is_null()
    {
        let _ = sync.opened.send(Err(VirtualMicError::Wasapi { hresult }));
        return;
    }

    let _ = sync.opened.send(Ok(()));

    let mut ops = Win32DefaultEndpointOps::new();
    let mut saved_journal: Option<DefaultMicJournal> = None;
    let mut active = false;
    let mut was_active = false;
    let mut fade_remaining: usize = 0;
    let mut last_sample: f32 = 0.0;
    let mut pcm = [0.0f32; FRAME_10MS];
    let mut last_guard_check = Instant::now();

    enum VbCableExit {
        CleanStop,
        GuardTripped,
        StreamError,
    }

    let exit_reason = 'vbcable: loop {
        if sync.graceful_stop.load(Ordering::Acquire)
            || unsafe { WaitForSingleObject(sync.stop.raw(), 0) } == WAIT_OBJECT_0
        {
            break VbCableExit::CleanStop;
        }

        // Process synchronous activation/deactivation commands (re-verifying default-render guard
        // and applying best-effort default switch BEFORE acknowledging `set_active(true)`).
        while let Ok(cmd) = sync.cmd_rx.try_recv() {
            match cmd {
                FeederCommand::SetActive {
                    active: true,
                    reply,
                } => {
                    let defaults = default_render_roles();
                    if !defaults.roles_matching(&pair.render_input_id).is_empty() {
                        sync.desired_active.store(false, Ordering::Release);
                        store_worker_error(
                            &sync.worker_error,
                            VirtualMicError::CableIsDefaultRender,
                        );
                        let _ = reply.send(Err(VirtualMicError::CableIsDefaultRender));
                        break 'vbcable VbCableExit::GuardTripped;
                    }
                    if auto_switch_default && saved_journal.is_none() {
                        let (j, switched) = switch_default_capture_with_journal(
                            channel_dir.as_deref(),
                            &pair.capture_output_id,
                            &mut ops,
                        );
                        saved_journal = j;
                        sync.telemetry
                            .default_switched
                            .store(switched, Ordering::Release);
                    }
                    active = true;
                    sync.desired_active.store(true, Ordering::Release);
                    last_guard_check = Instant::now();
                    let _ = reply.send(Ok(()));
                }
                FeederCommand::SetActive {
                    active: false,
                    reply,
                } => {
                    active = false;
                    sync.desired_active.store(false, Ordering::Release);
                    let _ = reply.send(Ok(()));
                }
            }
        }

        // Re-check periodically that `CABLE Input` has not become a default render endpoint.
        if last_guard_check.elapsed() >= VBCABLE_GUARD_INTERVAL {
            last_guard_check = Instant::now();
            let defaults = default_render_roles();
            if !defaults.roles_matching(&pair.render_input_id).is_empty() {
                sync.desired_active.store(false, Ordering::Release);
                store_worker_error(&sync.worker_error, VirtualMicError::CableIsDefaultRender);
                break VbCableExit::GuardTripped;
            }
        }

        let now_us = qpc_now_us();
        source.render_f32(&mut pcm, now_us);
        if active && sync.desired_active.load(Ordering::Acquire) {
            was_active = true;
            fade_remaining = 0;
            for s in &mut pcm {
                let clean = sanitize_sample(*s);
                *s = clean;
                last_sample = clean;
            }
        } else {
            if was_active {
                was_active = false;
                if last_sample != 0.0 {
                    fade_remaining = FADE_RAMP_SAMPLES;
                }
            }
            for s in &mut pcm {
                if fade_remaining > 0 {
                    fade_remaining -= 1;
                    let gain = (fade_remaining as f32) / (FADE_RAMP_SAMPLES as f32);
                    let v = last_sample * gain;
                    *s = if fade_remaining == 0 || !v.is_finite() || v == 0.0 {
                        last_sample = 0.0;
                        0.0
                    } else {
                        v
                    };
                } else {
                    *s = 0.0;
                }
            }
        }

        let rc = unsafe {
            rdx_virtmic_wasapi_write_f32(
                raw_stream,
                pcm.as_ptr(),
                RDX_VIRTMIC_FRAME_10MS,
                30,
                &mut hresult,
            )
        };
        match rc {
            WASAPI_WRITE_OK => {
                sync.telemetry
                    .frames_written
                    .fetch_add(u64::from(RDX_VIRTMIC_FRAME_10MS), Ordering::Relaxed);
            }
            WASAPI_WRITE_TIMEOUT => {}
            WASAPI_WRITE_STOPPED => break VbCableExit::CleanStop,
            _ => {
                store_worker_error(&sync.worker_error, VirtualMicError::Wasapi { hresult });
                break VbCableExit::StreamError;
            }
        }
    };

    // Best-effort 5 ms fade-to-zero ONLY on clean shutdown BEFORE `stop` is signaled.
    // On loopback-guard trip or stream error, skip the fade completely (never inject non-zero PCM
    // into a refused `CABLE Input` sink).
    if matches!(exit_reason, VbCableExit::CleanStop)
        && was_active
        && last_sample != 0.0
        && unsafe { WaitForSingleObject(sync.stop.raw(), 0) } != WAIT_OBJECT_0
    {
        for (i, s) in pcm.iter_mut().enumerate() {
            if i < FADE_RAMP_SAMPLES {
                let gain = ((FADE_RAMP_SAMPLES - 1 - i) as f32) / (FADE_RAMP_SAMPLES as f32);
                *s = last_sample * gain;
            } else {
                *s = 0.0;
            }
        }
        let _ = unsafe {
            rdx_virtmic_wasapi_write_f32(
                raw_stream,
                pcm.as_ptr(),
                RDX_VIRTMIC_FRAME_10MS,
                30,
                &mut hresult,
            )
        };
    }

    // Notify `stop_inner` that graceful fade finished (or was skipped), then drop `cmd_rx`
    // strictly AFTER storing `worker_error`.
    let _ = fade_done_tx.send(());
    drop(sync.cmd_rx);

    unsafe { rdx_virtmic_wasapi_close(raw_stream) };

    if let Some(journal) = saved_journal.take() {
        let _ = restore_and_clear_with(channel_dir.as_deref(), &journal, &mut ops);
        sync.telemetry
            .default_switched
            .store(false, Ordering::Release);
    }
}
