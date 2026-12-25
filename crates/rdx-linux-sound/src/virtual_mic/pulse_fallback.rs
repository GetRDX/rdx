//! Pure-PulseAudio fallback virtual microphone (`dlopen("libpulse.so.0")`).
//!
//! Used only on legacy Linux desktops without PipeWire. Loads `module-null-sink`
//! (`priority.session=0`) + `module-remap-source` (`master=<sink>.monitor`) so apps that filter
//! `.monitor` sources still see `"RDX Microphone"`. Sweeps stale `rdx_mic_*` modules on startup,
//! enforces an explicit loopback guard refusing injection if `@DEFAULT_SINK@` ever resolves to
//! the null sink, and restores the saved default source on clean close only if it is still ours.

use super::{
    check_pulse_loopback_guard, clear_default_source_state, current_proc_start_time_ticks,
    decide_default_restore, is_live_linux_host, read_default_source_state, resolve_runtime_dir,
    should_sweep_rdx_pulse_module, write_default_source_state, DefaultSourceState, PulseModulePlan,
    RestoreDecision, RtAudioGate, RtAudioShared, SuspendedDrainTracker, VirtualMicBackendKind,
    VirtualMicConfig, VirtualMicError, VirtualMicSinkStats, VirtualMicSource, FRAME_10MS_SAMPLES,
};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const TURN_US: c_int = 10_000;
const PROBE_LIMIT: Duration = Duration::from_millis(1_500);
const OPEN_LIMIT: Duration = Duration::from_secs(5);
const OP_LIMIT: Duration = Duration::from_secs(2);
const LOOPBACK_CHECK_INTERVAL: Duration = Duration::from_millis(500);

const PA_CONTEXT_NOAUTOSPAWN: c_int = 0x0001;
const PA_CONTEXT_READY: c_int = 4;
const PA_CONTEXT_FAILED: c_int = 5;
const PA_CONTEXT_TERMINATED: c_int = 6;

const PA_STREAM_READY: c_int = 2;
const PA_STREAM_FAILED: c_int = 3;
const PA_STREAM_TERMINATED: c_int = 4;
const PA_STREAM_ADJUST_LATENCY: c_int = 0x2000;

const PA_SAMPLE_S16LE: c_int = 3;
const PA_SEEK_RELATIVE: c_int = 0;
const PA_OPERATION_RUNNING: c_int = 0;
const PA_OPERATION_DONE: c_int = 1;
const PA_INVALID_INDEX: u32 = u32::MAX;

#[repr(C)]
struct SampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct BufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

#[repr(C)]
struct ServerInfo {
    user_name: *const c_char,
    host_name: *const c_char,
    server_version: *const c_char,
    server_name: *const c_char,
    sample_spec: SampleSpec,
    default_sink_name: *const c_char,
    default_source_name: *const c_char,
}

#[repr(C)]
struct ModuleInfo {
    index: u32,
    name: *const c_char,
    argument: *const c_char,
    n_used: u32,
    auto_unload: c_int,
    proplist: *mut c_void,
}

type ServerInfoCb = unsafe extern "C" fn(*mut c_void, *const ServerInfo, *mut c_void);
type ModuleInfoCb = unsafe extern "C" fn(*mut c_void, *const ModuleInfo, c_int, *mut c_void);
type IndexCb = unsafe extern "C" fn(*mut c_void, u32, *mut c_void);
type SuccessCb = unsafe extern "C" fn(*mut c_void, c_int, *mut c_void);

type MainloopNew = unsafe extern "C" fn() -> *mut c_void;
type MainloopGetApi = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type MainloopPrepare = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type MainloopStep = unsafe extern "C" fn(*mut c_void) -> c_int;
type MainloopFree = unsafe extern "C" fn(*mut c_void);
type ContextNew = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
type ContextConnect =
    unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *const c_void) -> c_int;
type ContextState = unsafe extern "C" fn(*mut c_void) -> c_int;
type Release = unsafe extern "C" fn(*mut c_void);
type ContextGetServerInfo =
    unsafe extern "C" fn(*mut c_void, ServerInfoCb, *mut c_void) -> *mut c_void;
type ContextGetModuleInfoList =
    unsafe extern "C" fn(*mut c_void, ModuleInfoCb, *mut c_void) -> *mut c_void;
type ContextLoadModule = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *const c_char,
    IndexCb,
    *mut c_void,
) -> *mut c_void;
type ContextUnloadModule =
    unsafe extern "C" fn(*mut c_void, u32, SuccessCb, *mut c_void) -> *mut c_void;
type ContextSetDefaultSource =
    unsafe extern "C" fn(*mut c_void, *const c_char, SuccessCb, *mut c_void) -> *mut c_void;
type OperationState = unsafe extern "C" fn(*mut c_void) -> c_int;
type StreamNew = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *const SampleSpec,
    *const c_void,
) -> *mut c_void;
type StreamConnectPlayback = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *const BufferAttr,
    c_int,
    *const c_void,
    *mut c_void,
) -> c_int;
type StreamState = unsafe extern "C" fn(*mut c_void) -> c_int;
type StreamWritableSize = unsafe extern "C" fn(*mut c_void) -> usize;
type StreamWrite = unsafe extern "C" fn(
    *mut c_void,
    *const c_void,
    usize,
    Option<unsafe extern "C" fn(*mut c_void)>,
    i64,
    c_int,
) -> c_int;
type StreamDisconnect = unsafe extern "C" fn(*mut c_void) -> c_int;

struct PulseApi {
    handle: *mut c_void,
    mainloop_new: MainloopNew,
    mainloop_get_api: MainloopGetApi,
    mainloop_prepare: MainloopPrepare,
    mainloop_poll: MainloopStep,
    mainloop_dispatch: MainloopStep,
    mainloop_free: MainloopFree,
    context_new: ContextNew,
    context_connect: ContextConnect,
    context_get_state: ContextState,
    context_disconnect: Release,
    context_unref: Release,
    context_get_server_info: ContextGetServerInfo,
    context_get_module_info_list: ContextGetModuleInfoList,
    context_load_module: ContextLoadModule,
    context_unload_module: ContextUnloadModule,
    context_set_default_source: ContextSetDefaultSource,
    operation_get_state: OperationState,
    operation_cancel: Release,
    operation_unref: Release,
    stream_new: StreamNew,
    stream_connect_playback: StreamConnectPlayback,
    stream_get_state: StreamState,
    stream_writable_size: StreamWritableSize,
    stream_write: StreamWrite,
    stream_disconnect: StreamDisconnect,
    stream_unref: Release,
}

impl PulseApi {
    fn open() -> Result<Self, &'static str> {
        // SAFETY: NUL-terminated library name with RTLD_LOCAL symbol isolation.
        let handle =
            unsafe { libc::dlopen(c"libpulse.so.0".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            return Err("libpulse.so.0 could not be loaded");
        }
        let symbol = |name: &CStr| -> Result<*mut c_void, &'static str> {
            // SAFETY: open handle and NUL-terminated symbol name.
            let addr = unsafe { libc::dlsym(handle, name.as_ptr()) };
            (!addr.is_null())
                .then_some(addr)
                .ok_or("libpulse.so.0 missing required symbol")
        };
        macro_rules! take {
            ($name:literal, $ty:ty) => {
                // SAFETY: non-null function pointer matching libpulse C ABI.
                unsafe { std::mem::transmute::<*mut c_void, $ty>(symbol($name)?) }
            };
        }
        let api = (|| {
            Ok(Self {
                handle,
                mainloop_new: take!(c"pa_mainloop_new", MainloopNew),
                mainloop_get_api: take!(c"pa_mainloop_get_api", MainloopGetApi),
                mainloop_prepare: take!(c"pa_mainloop_prepare", MainloopPrepare),
                mainloop_poll: take!(c"pa_mainloop_poll", MainloopStep),
                mainloop_dispatch: take!(c"pa_mainloop_dispatch", MainloopStep),
                mainloop_free: take!(c"pa_mainloop_free", MainloopFree),
                context_new: take!(c"pa_context_new", ContextNew),
                context_connect: take!(c"pa_context_connect", ContextConnect),
                context_get_state: take!(c"pa_context_get_state", ContextState),
                context_disconnect: take!(c"pa_context_disconnect", Release),
                context_unref: take!(c"pa_context_unref", Release),
                context_get_server_info: take!(c"pa_context_get_server_info", ContextGetServerInfo),
                context_get_module_info_list: take!(
                    c"pa_context_get_module_info_list",
                    ContextGetModuleInfoList
                ),
                context_load_module: take!(c"pa_context_load_module", ContextLoadModule),
                context_unload_module: take!(c"pa_context_unload_module", ContextUnloadModule),
                context_set_default_source: take!(
                    c"pa_context_set_default_source",
                    ContextSetDefaultSource
                ),
                operation_get_state: take!(c"pa_operation_get_state", OperationState),
                operation_cancel: take!(c"pa_operation_cancel", Release),
                operation_unref: take!(c"pa_operation_unref", Release),
                stream_new: take!(c"pa_stream_new", StreamNew),
                stream_connect_playback: take!(
                    c"pa_stream_connect_playback",
                    StreamConnectPlayback
                ),
                stream_get_state: take!(c"pa_stream_get_state", StreamState),
                stream_writable_size: take!(c"pa_stream_writable_size", StreamWritableSize),
                stream_write: take!(c"pa_stream_write", StreamWrite),
                stream_disconnect: take!(c"pa_stream_disconnect", StreamDisconnect),
                stream_unref: take!(c"pa_stream_unref", Release),
            })
        })();
        if api.is_err() {
            // SAFETY: handle opened above, no symbols retained.
            unsafe { libc::dlclose(handle) };
        }
        api
    }
}

impl Drop for PulseApi {
    fn drop(&mut self) {
        // SAFETY: closes handle opened in `Self::open` after all PA objects are freed.
        unsafe { libc::dlclose(self.handle) };
    }
}

struct PulseClient {
    api: PulseApi,
    mainloop: *mut c_void,
    context: *mut c_void,
}

impl PulseClient {
    fn connect(flags: c_int, limit: Duration) -> Result<Self, VirtualMicError> {
        let api = PulseApi::open().map_err(VirtualMicError::LibraryUnavailable)?;
        // SAFETY: libpulse mainloop and context lifecycle managed solely on this thread.
        let mainloop = unsafe { (api.mainloop_new)() };
        if mainloop.is_null() {
            return Err(VirtualMicError::ServerUnavailable("pa_mainloop_new failed"));
        }
        let mut client = Self {
            api,
            mainloop,
            context: ptr::null_mut(),
        };
        let context = unsafe {
            (client.api.context_new)(
                (client.api.mainloop_get_api)(client.mainloop),
                c"RDX Microphone".as_ptr(),
            )
        };
        if context.is_null() {
            return Err(VirtualMicError::ServerUnavailable("pa_context_new failed"));
        }
        client.context = context;
        if unsafe { (client.api.context_connect)(context, ptr::null(), flags, ptr::null()) } < 0 {
            return Err(VirtualMicError::ServerUnavailable(
                "pa_context_connect failed",
            ));
        }
        let deadline = Instant::now() + limit;
        loop {
            match unsafe { (client.api.context_get_state)(context) } {
                PA_CONTEXT_READY => return Ok(client),
                PA_CONTEXT_FAILED | PA_CONTEXT_TERMINATED => {
                    return Err(VirtualMicError::ServerUnavailable(
                        "PulseAudio server refused connection",
                    ));
                }
                _ if Instant::now() >= deadline => return Err(VirtualMicError::Timeout),
                _ => client.turn()?,
            }
        }
    }

    fn turn(&mut self) -> Result<(), VirtualMicError> {
        // SAFETY: mainloop lives on this thread only.
        unsafe {
            if (self.api.mainloop_prepare)(self.mainloop, TURN_US) < 0
                || (self.api.mainloop_poll)(self.mainloop) < 0
                || (self.api.mainloop_dispatch)(self.mainloop) < 0
            {
                return Err(VirtualMicError::StreamFailed("PulseAudio mainloop error"));
            }
        }
        Ok(())
    }

    fn wait_op(&mut self, op: *mut c_void) -> Result<(), VirtualMicError> {
        if op.is_null() {
            return Err(VirtualMicError::StreamFailed("PulseAudio operation null"));
        }
        let deadline = Instant::now() + OP_LIMIT;
        let result = loop {
            let state = unsafe { (self.api.operation_get_state)(op) };
            if state == PA_OPERATION_DONE {
                break Ok(());
            }
            if state != PA_OPERATION_RUNNING {
                break Err(VirtualMicError::StreamFailed(
                    "PulseAudio operation cancelled",
                ));
            }
            if Instant::now() >= deadline {
                break Err(VirtualMicError::Timeout);
            }
            if let Err(err) = self.turn() {
                break Err(err);
            }
        };
        // SAFETY: always cancel any still-running operation before unreffing so libpulse cannot
        // invoke its callback into popped stack userdata on a subsequent mainloop turn.
        unsafe {
            if (self.api.operation_get_state)(op) == PA_OPERATION_RUNNING {
                (self.api.operation_cancel)(op);
            }
            (self.api.operation_unref)(op);
        }
        result
    }

    fn server_defaults(&mut self) -> Result<(Option<String>, Option<String>), VirtualMicError> {
        #[derive(Default)]
        struct Answer {
            sink: Option<String>,
            source: Option<String>,
            done: bool,
        }
        unsafe extern "C" fn cb(_ctx: *mut c_void, info: *const ServerInfo, ud: *mut c_void) {
            if ud.is_null() {
                return;
            }
            let ans = &mut *(ud as *mut Answer);
            if !info.is_null() {
                if !(*info).default_sink_name.is_null() {
                    ans.sink = CStr::from_ptr((*info).default_sink_name)
                        .to_str()
                        .ok()
                        .map(str::to_string);
                }
                if !(*info).default_source_name.is_null() {
                    ans.source = CStr::from_ptr((*info).default_source_name)
                        .to_str()
                        .ok()
                        .map(str::to_string);
                }
            }
            ans.done = true;
        }
        let mut ans = Answer::default();
        let op = unsafe {
            (self.api.context_get_server_info)(self.context, cb, (&mut ans as *mut Answer).cast())
        };
        self.wait_op(op)?;
        if !ans.done {
            return Err(VirtualMicError::StreamFailed(
                "PulseAudio server info incomplete",
            ));
        }
        Ok((ans.sink, ans.source))
    }

    fn sweep_stale_modules(&mut self, known_dead_pid: Option<u32>) {
        struct SweepCtx {
            stale_ids: Vec<u32>,
            known_dead_pid: Option<u32>,
        }
        let mut ctx = SweepCtx {
            stale_ids: Vec::new(),
            known_dead_pid,
        };
        unsafe extern "C" fn cb(
            _ctx: *mut c_void,
            info: *const ModuleInfo,
            eol: c_int,
            ud: *mut c_void,
        ) {
            if eol != 0 || info.is_null() || ud.is_null() {
                return;
            }
            let ctx = &mut *(ud as *mut SweepCtx);
            let name = if (*info).name.is_null() {
                ""
            } else {
                CStr::from_ptr((*info).name).to_str().unwrap_or("")
            };
            let arg = if (*info).argument.is_null() {
                ""
            } else {
                CStr::from_ptr((*info).argument).to_str().unwrap_or("")
            };
            if should_sweep_rdx_pulse_module(name, arg, |pid| {
                ctx.known_dead_pid != Some(pid) && is_live_linux_host(pid, None)
            }) {
                ctx.stale_ids.push((*info).index);
            }
        }
        let op = unsafe {
            (self.api.context_get_module_info_list)(
                self.context,
                cb,
                (&mut ctx as *mut SweepCtx).cast(),
            )
        };
        if self.wait_op(op).is_err() {
            return;
        }
        // Unload in reverse order so remap-source unloads before its master null-sink.
        for idx in ctx.stale_ids.into_iter().rev() {
            let _ = self.unload_module(idx);
        }
    }

    fn load_module(&mut self, name: &CStr, args: &str) -> Result<u32, VirtualMicError> {
        let c_args = CString::new(args)
            .map_err(|_| VirtualMicError::InvalidConfig("NUL in PulseAudio module args"))?;
        let mut module_idx: u32 = PA_INVALID_INDEX;
        unsafe extern "C" fn cb(_ctx: *mut c_void, idx: u32, ud: *mut c_void) {
            if !ud.is_null() {
                *(ud as *mut u32) = idx;
            }
        }
        let op = unsafe {
            (self.api.context_load_module)(
                self.context,
                name.as_ptr(),
                c_args.as_ptr(),
                cb,
                (&mut module_idx as *mut u32).cast(),
            )
        };
        self.wait_op(op)?;
        if module_idx == PA_INVALID_INDEX {
            return Err(VirtualMicError::StreamFailed(
                "PulseAudio refused to load virtual mic module",
            ));
        }
        Ok(module_idx)
    }

    fn unload_module(&mut self, idx: u32) -> Result<(), VirtualMicError> {
        unsafe extern "C" fn cb(_ctx: *mut c_void, _success: c_int, _ud: *mut c_void) {}
        let op =
            unsafe { (self.api.context_unload_module)(self.context, idx, cb, ptr::null_mut()) };
        self.wait_op(op)
    }

    fn set_default_source(&mut self, name: &str) -> bool {
        let Ok(c_name) = CString::new(name) else {
            return false;
        };
        let mut ok: c_int = 0;
        unsafe extern "C" fn cb(_ctx: *mut c_void, success: c_int, ud: *mut c_void) {
            if !ud.is_null() {
                *(ud as *mut c_int) = success;
            }
        }
        let op = unsafe {
            (self.api.context_set_default_source)(
                self.context,
                c_name.as_ptr(),
                cb,
                (&mut ok as *mut c_int).cast(),
            )
        };
        self.wait_op(op).is_ok() && ok != 0
    }
}

impl Drop for PulseClient {
    fn drop(&mut self) {
        // SAFETY: release context before mainloop.
        unsafe {
            if !self.context.is_null() {
                (self.api.context_disconnect)(self.context);
                (self.api.context_unref)(self.context);
            }
            (self.api.mainloop_free)(self.mainloop);
        }
    }
}

fn monotonic_us() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec
        .saturating_mul(1_000_000)
        .saturating_add(ts.tv_nsec / 1_000)
}

/// Strictly read-only, non-prompting PulseAudio availability probe (never auto-spawns daemon).
pub(super) fn probe_pulse() -> Result<(), &'static str> {
    let mut client =
        PulseClient::connect(PA_CONTEXT_NOAUTOSPAWN, PROBE_LIMIT).map_err(|err| match err {
            VirtualMicError::LibraryUnavailable(m) | VirtualMicError::ServerUnavailable(m) => m,
            VirtualMicError::Timeout => "PulseAudio probe timed out",
            _ => "PulseAudio server unavailable",
        })?;
    client
        .server_defaults()
        .map(|_| ())
        .map_err(|_| "PulseAudio server info query failed")
}

pub(super) fn sweep_stale_modules_best_effort() {
    if let Ok(mut client) = PulseClient::connect(PA_CONTEXT_NOAUTOSPAWN, PROBE_LIMIT) {
        client.sweep_stale_modules(None);
    }
}

pub(super) fn reconcile_and_sweep(saved: &DefaultSourceState) {
    let Ok(mut client) = PulseClient::connect(PA_CONTEXT_NOAUTOSPAWN, PROBE_LIMIT) else {
        return;
    };
    if let Ok((_, current_source)) = client.server_defaults() {
        if let RestoreDecision::RestoreTo(prev) = decide_default_restore(
            saved.previous_default_source.as_deref(),
            &saved.virtual_source_name,
            current_source.as_deref(),
        ) {
            let _ = client.set_default_source(&prev);
        }
    }
    // Caller already verified `saved.host_pid` is no longer a live owner.
    client.sweep_stale_modules(Some(saved.host_pid));
}

enum PulseCommand {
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
        .unwrap_or(VirtualMicError::StreamFailed("PulseAudio worker exited"))
}

/// Active PulseAudio fallback virtual microphone running on its dedicated worker thread.
pub(super) struct PulseFallbackMic {
    shared: Arc<RtAudioShared>,
    stop: Arc<AtomicBool>,
    cmd_tx: mpsc::Sender<PulseCommand>,
    worker_error: Arc<Mutex<Option<VirtualMicError>>>,
    thread: Option<JoinHandle<()>>,
}

impl PulseFallbackMic {
    pub(super) fn open(
        source: Box<dyn VirtualMicSource>,
        config: VirtualMicConfig,
    ) -> Result<Self, VirtualMicError> {
        let shared = Arc::new(RtAudioShared::new());
        let stop = Arc::new(AtomicBool::new(false));
        let worker_error = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::sync_channel::<Result<(), VirtualMicError>>(1);
        let (cmd_tx, cmd_rx) = mpsc::channel::<PulseCommand>();
        let thread_shared = Arc::clone(&shared);
        let thread_stop = Arc::clone(&stop);
        let thread_err = Arc::clone(&worker_error);
        let runtime_dir = resolve_runtime_dir(&config);

        let thread = thread::Builder::new()
            .name("rdx-mic-pulse".into())
            .spawn(move || {
                run_pulse_worker(
                    source,
                    config,
                    runtime_dir,
                    thread_shared,
                    thread_stop,
                    cmd_rx,
                    thread_err,
                    tx,
                )
            })
            .map_err(|_| VirtualMicError::ThreadFailed)?;

        match rx.recv_timeout(OPEN_LIMIT + Duration::from_secs(1)) {
            Ok(Ok(())) => Ok(Self {
                shared,
                stop,
                cmd_tx,
                worker_error,
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                stop.store(true, Ordering::Release);
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                Err(VirtualMicError::Timeout)
            }
        }
    }

    pub(super) fn set_active(&mut self, active: bool) -> Result<(), VirtualMicError> {
        if !active {
            self.shared.set_active(false);
            return Ok(());
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self
            .cmd_tx
            .send(PulseCommand::SetActive {
                active: true,
                reply: reply_tx,
            })
            .is_err()
        {
            return Err(last_worker_error(&self.worker_error));
        }
        match reply_rx.recv_timeout(OP_LIMIT * 2 + Duration::from_secs(1)) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(last_worker_error(&self.worker_error)),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(VirtualMicError::Timeout),
        }
    }

    pub(super) fn stats(&self) -> VirtualMicSinkStats {
        self.shared.stats()
    }

    pub(super) fn close(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.shared.set_active(false);
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for PulseFallbackMic {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

struct PulseSession {
    client: PulseClient,
    stream: *mut c_void,
    null_sink_module: Option<u32>,
    remap_source_module: Option<u32>,
    plan: PulseModulePlan,
    runtime_dir: PathBuf,
    saved_default: Option<DefaultSourceState>,
}

impl PulseSession {
    fn cleanup(&mut self) {
        if !self.stream.is_null() {
            unsafe {
                (self.client.api.stream_disconnect)(self.stream);
                (self.client.api.stream_unref)(self.stream);
            }
            self.stream = ptr::null_mut();
        }
        if let Some(saved) = self.saved_default.take() {
            if let Ok((_, current_source)) = self.client.server_defaults() {
                if let RestoreDecision::RestoreTo(prev) = decide_default_restore(
                    saved.previous_default_source.as_deref(),
                    &saved.virtual_source_name,
                    current_source.as_deref(),
                ) {
                    let _ = self.client.set_default_source(&prev);
                }
            }
            clear_default_source_state(&self.runtime_dir);
        }
        if let Some(id) = self.remap_source_module.take() {
            let _ = self.client.unload_module(id);
        }
        if let Some(id) = self.null_sink_module.take() {
            let _ = self.client.unload_module(id);
        }
    }
}

impl Drop for PulseSession {
    fn drop(&mut self) {
        self.cleanup();
    }
}

#[allow(clippy::too_many_arguments)]
fn run_pulse_worker(
    mut source: Box<dyn VirtualMicSource>,
    config: VirtualMicConfig,
    runtime_dir: PathBuf,
    shared: Arc<RtAudioShared>,
    stop: Arc<AtomicBool>,
    cmd_rx: mpsc::Receiver<PulseCommand>,
    worker_error: Arc<Mutex<Option<VirtualMicError>>>,
    opened: mpsc::SyncSender<Result<(), VirtualMicError>>,
) {
    // Never auto-spawn a leaking `pulseaudio` daemon on headless or PipeWire-failed hosts.
    let mut client = match PulseClient::connect(PA_CONTEXT_NOAUTOSPAWN, OPEN_LIMIT) {
        Ok(c) => c,
        Err(err) => {
            let _ = opened.send(Err(err));
            return;
        }
    };

    // Sweep stale `rdx_mic_*` modules from dead hosts while preserving other live RDX hosts.
    client.sweep_stale_modules(Some(std::process::id()));

    let plan = PulseModulePlan::for_pid(std::process::id(), &config);
    let mut session = PulseSession {
        client,
        stream: ptr::null_mut(),
        null_sink_module: None,
        remap_source_module: None,
        plan,
        runtime_dir,
        saved_default: None,
    };

    let null_id = match session
        .client
        .load_module(c"module-null-sink", &session.plan.null_sink_args.clone())
    {
        Ok(id) => id,
        Err(err) => {
            let _ = opened.send(Err(err));
            return;
        }
    };
    session.null_sink_module = Some(null_id);

    let remap_id = match session.client.load_module(
        c"module-remap-source",
        &session.plan.remap_source_args.clone(),
    ) {
        Ok(id) => id,
        Err(err) => {
            let _ = opened.send(Err(err));
            return;
        }
    };
    session.remap_source_module = Some(remap_id);

    // Explicit digital-loopback guard: refuse injection if `@DEFAULT_SINK@` resolved to our null sink.
    match session.client.server_defaults() {
        Ok((default_sink, _)) => {
            if let Err(err) =
                check_pulse_loopback_guard(default_sink.as_deref(), &session.plan.sink_name)
            {
                let _ = opened.send(Err(err));
                return;
            }
        }
        Err(err) => {
            let _ = opened.send(Err(err));
            return;
        }
    }

    // Connect 48 kHz mono S16LE playback stream into our private null sink.
    let spec = SampleSpec {
        format: PA_SAMPLE_S16LE,
        rate: config.sample_rate,
        channels: config.channels,
    };
    let bytes_10ms = (FRAME_10MS_SAMPLES * 2) as u32;
    let attr = BufferAttr {
        maxlength: bytes_10ms * 4,
        tlength: bytes_10ms * 2,
        prebuf: 0,
        minreq: bytes_10ms,
        fragsize: u32::MAX,
    };
    let Ok(c_sink) = CString::new(session.plan.sink_name.as_str()) else {
        let _ = opened.send(Err(VirtualMicError::InvalidConfig("invalid sink name")));
        return;
    };
    let stream = unsafe {
        (session.client.api.stream_new)(
            session.client.context,
            c"RDX Microphone Feed".as_ptr(),
            &spec,
            ptr::null(),
        )
    };
    if stream.is_null() {
        let _ = opened.send(Err(VirtualMicError::StreamFailed("pa_stream_new failed")));
        return;
    }
    session.stream = stream;
    let connected = unsafe {
        (session.client.api.stream_connect_playback)(
            stream,
            c_sink.as_ptr(),
            &attr,
            PA_STREAM_ADJUST_LATENCY,
            ptr::null(),
            ptr::null_mut(),
        )
    };
    if connected < 0 {
        let _ = opened.send(Err(VirtualMicError::StreamFailed(
            "pa_stream_connect_playback failed",
        )));
        return;
    }
    let deadline = Instant::now() + OPEN_LIMIT;
    loop {
        match unsafe { (session.client.api.stream_get_state)(stream) } {
            PA_STREAM_READY => break,
            PA_STREAM_FAILED | PA_STREAM_TERMINATED => {
                let _ = opened.send(Err(VirtualMicError::StreamFailed(
                    "PulseAudio playback stream failed",
                )));
                return;
            }
            _ if Instant::now() >= deadline => {
                let _ = opened.send(Err(VirtualMicError::Timeout));
                return;
            }
            _ => {
                if let Err(err) = session.client.turn() {
                    let _ = opened.send(Err(err));
                    return;
                }
            }
        }
    }

    shared.set_streaming(true);
    let _ = opened.send(Ok(()));

    let mut gate = RtAudioGate::new();
    let mut drain_tracker = SuspendedDrainTracker::new();
    let mut pcm = [0i16; FRAME_10MS_SAMPLES];
    let mut last_guard_check = Instant::now();

    enum WorkerExit {
        CleanStop,
        Fault(VirtualMicError),
    }
    let mut exit_reason = WorkerExit::CleanStop;

    'worker: while !stop.load(Ordering::Acquire) {
        // Process synchronous activation/deactivation commands before pumping audio.
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                PulseCommand::SetActive {
                    active: false,
                    reply,
                } => {
                    shared.set_active(false);
                    let _ = reply.send(Ok(()));
                }
                PulseCommand::SetActive {
                    active: true,
                    reply,
                } => {
                    let (default_sink, default_source) = match session.client.server_defaults() {
                        Ok(defaults) => defaults,
                        Err(err) => {
                            shared.set_active(false);
                            store_worker_error(&worker_error, err.clone());
                            let _ = reply.send(Err(err.clone()));
                            exit_reason = WorkerExit::Fault(err);
                            break 'worker;
                        }
                    };
                    if let Err(err) =
                        check_pulse_loopback_guard(default_sink.as_deref(), &session.plan.sink_name)
                    {
                        shared.set_active(false);
                        store_worker_error(&worker_error, err.clone());
                        let _ = reply.send(Err(err.clone()));
                        exit_reason = WorkerExit::Fault(err);
                        break 'worker;
                    }
                    if config.auto_switch_default && session.saved_default.is_none() {
                        let prev = default_source
                            .filter(|p| p != &session.plan.source_name)
                            .or_else(|| {
                                read_default_source_state(&session.runtime_dir)
                                    .and_then(|s| s.previous_default_source)
                                    .filter(|p| p != &session.plan.source_name)
                            });
                        let state = DefaultSourceState {
                            backend: VirtualMicBackendKind::PulseFallback,
                            previous_default_source: prev,
                            virtual_source_name: session.plan.source_name.clone(),
                            host_pid: std::process::id(),
                            host_start_time_ticks: current_proc_start_time_ticks(),
                        };
                        if write_default_source_state(&session.runtime_dir, &state).is_ok() {
                            if session.client.set_default_source(&session.plan.source_name) {
                                shared.set_default_switched(true);
                                session.saved_default = Some(state);
                            } else {
                                clear_default_source_state(&session.runtime_dir);
                            }
                        }
                    }
                    shared.set_active(true);
                    last_guard_check = Instant::now();
                    let _ = reply.send(Ok(()));
                }
            }
        }

        if let Err(err) = session.client.turn() {
            exit_reason = WorkerExit::Fault(err);
            break;
        }
        let ctx_ok = unsafe { (session.client.api.context_get_state)(session.client.context) }
            == PA_CONTEXT_READY;
        let stream_ok =
            unsafe { (session.client.api.stream_get_state)(session.stream) } == PA_STREAM_READY;
        if !ctx_ok || !stream_ok {
            exit_reason = WorkerExit::Fault(VirtualMicError::StreamFailed(
                "PulseAudio context or stream disconnected",
            ));
            break;
        }

        // Periodic loopback guard check while running (fails closed on query error).
        if last_guard_check.elapsed() >= LOOPBACK_CHECK_INTERVAL {
            last_guard_check = Instant::now();
            match session.client.server_defaults() {
                Ok((default_sink, _)) => {
                    if let Err(err) =
                        check_pulse_loopback_guard(default_sink.as_deref(), &session.plan.sink_name)
                    {
                        shared.set_active(false);
                        exit_reason = WorkerExit::Fault(err);
                        break;
                    }
                }
                Err(err) => {
                    shared.set_active(false);
                    exit_reason = WorkerExit::Fault(err);
                    break;
                }
            }
        }

        let writable = unsafe { (session.client.api.stream_writable_size)(session.stream) };
        let chunk_bytes = FRAME_10MS_SAMPLES * 2;
        if writable >= chunk_bytes {
            let blocks = (writable / chunk_bytes).min(4);
            for _ in 0..blocks {
                let now_us = monotonic_us();
                gate.fill_s16(&shared, &mut *source, &mut pcm, now_us);
                let rc = unsafe {
                    (session.client.api.stream_write)(
                        session.stream,
                        pcm.as_ptr().cast(),
                        chunk_bytes,
                        None,
                        0,
                        PA_SEEK_RELATIVE,
                    )
                };
                if rc < 0 {
                    exit_reason =
                        WorkerExit::Fault(VirtualMicError::StreamFailed("pa_stream_write failed"));
                    break 'worker;
                }
            }
        } else {
            let now_us = monotonic_us();
            if drain_tracker.should_drain(&shared, now_us) {
                source.drain_suspended(now_us);
                shared.note_suspended_drain();
            }
        }
    }

    shared.set_active(false);
    match exit_reason {
        WorkerExit::CleanStop => {
            // Only emit the 5 ms ramp-to-silence on clean stop while context/stream remain healthy;
            // never inject samples after a loopback-guard refusal or stream failure.
            let ctx_ok = unsafe { (session.client.api.context_get_state)(session.client.context) }
                == PA_CONTEXT_READY;
            let stream_ok =
                unsafe { (session.client.api.stream_get_state)(session.stream) } == PA_STREAM_READY;
            if ctx_ok && stream_ok && gate.has_pending_fade() {
                let now_us = monotonic_us();
                gate.fill_s16(&shared, &mut *source, &mut pcm, now_us);
                let _ = unsafe {
                    (session.client.api.stream_write)(
                        session.stream,
                        pcm.as_ptr().cast(),
                        FRAME_10MS_SAMPLES * 2,
                        None,
                        0,
                        PA_SEEK_RELATIVE,
                    )
                };
            }
        }
        WorkerExit::Fault(err) => {
            store_worker_error(&worker_error, err);
        }
    }
    // Drop `cmd_rx` strictly AFTER storing `worker_error` so any caller waking on `Disconnected`
    // observes the exact worker error.
    drop(cmd_rx);
    shared.set_streaming(false);
    shared.set_default_switched(false);
}
