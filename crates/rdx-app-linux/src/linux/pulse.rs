//! Runtime-`dlopen`ed async PulseAudio client API (`libpulse.so.0`), working cleanly against
//! both `pipewire-pulse` and PulseAudio without compile-time LGPL linking.
//!
//! Shared by `sound.rs` (async `pa_stream` playback), `mic.rs` (async `pa_stream` capture), and
//! input source enumeration (`pa_context_get_source_info_list`, filtering out `.monitor` sources).

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::ptr;
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use crate::audio::{
    close_dlopen_library, filter_input_sources, try_dlopen_library, InputSource, PulseLoadError,
    RawPulseSource,
};

pub const PA_SAMPLE_FLOAT32LE: c_int = 5;
pub const PA_SEEK_RELATIVE: c_int = 0;

pub const PA_CONTEXT_READY: c_int = 4;
pub const PA_CONTEXT_FAILED: c_int = 5;
pub const PA_CONTEXT_TERMINATED: c_int = 6;

pub const PA_STREAM_READY: c_int = 2;
pub const PA_STREAM_FAILED: c_int = 3;
pub const PA_STREAM_TERMINATED: c_int = 4;

pub const PA_STREAM_INTERPOLATE_TIMING: c_int = 0x0002;
pub const PA_STREAM_AUTO_TIMING_UPDATE: c_int = 0x0008;
pub const PA_STREAM_ADJUST_LATENCY: c_int = 0x2000;

/// Maximum channels frozen in the `libpulse.so.0` C ABI (`PA_CHANNELS_MAX`).
const PA_CHANNELS_MAX: usize = 32;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SampleSpec {
    pub format: c_int,
    pub rate: u32,
    pub channels: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct BufferAttr {
    pub maxlength: u32,
    pub tlength: u32,
    pub prebuf: u32,
    pub minreq: u32,
    pub fragsize: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ChannelMap {
    pub channels: u8,
    pub map: [c_int; PA_CHANNELS_MAX],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CVolume {
    pub channels: u8,
    pub values: [u32; PA_CHANNELS_MAX],
}

/// Leading fields of `pa_source_info` from `<pulse/introspect.h>` (read-only pointer passed by
/// `libpulse.so.0` into `pa_source_info_cb_t`).
#[repr(C)]
pub struct PaSourceInfo {
    pub name: *const c_char,
    pub index: u32,
    pub description: *const c_char,
    pub sample_spec: SampleSpec,
    pub channel_map: ChannelMap,
    pub owner_module: u32,
    pub volume: CVolume,
    pub mute: c_int,
    pub monitor_of_sink: u32,
    pub monitor_of_sink_name: *const c_char,
}

// Compile-time ABI checks against `libpulse.so.0` on 64-bit Linux (`x86_64` / `aarch64`).
const _: () = assert!(std::mem::size_of::<SampleSpec>() == 12);
const _: () = assert!(std::mem::size_of::<ChannelMap>() == 132);
const _: () = assert!(std::mem::size_of::<CVolume>() == 132);
const _: () = assert!(std::mem::offset_of!(PaSourceInfo, monitor_of_sink) == 308);

pub type ContextNotifyCb = unsafe extern "C" fn(*mut c_void, *mut c_void);
pub type StreamNotifyCb = unsafe extern "C" fn(*mut c_void, *mut c_void);
pub type StreamRequestCb = unsafe extern "C" fn(*mut c_void, usize, *mut c_void);
pub type SourceInfoCb = unsafe extern "C" fn(*mut c_void, *const PaSourceInfo, c_int, *mut c_void);

type ThreadedMainloopNew = unsafe extern "C" fn() -> *mut c_void;
type ThreadedMainloopFree = unsafe extern "C" fn(*mut c_void);
type ThreadedMainloopStart = unsafe extern "C" fn(*mut c_void) -> c_int;
type ThreadedMainloopStop = unsafe extern "C" fn(*mut c_void);
type ThreadedMainloopLock = unsafe extern "C" fn(*mut c_void);
type ThreadedMainloopUnlock = unsafe extern "C" fn(*mut c_void);
type ThreadedMainloopGetApi = unsafe extern "C" fn(*mut c_void) -> *mut c_void;

type ContextNew = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
type ContextSetStateCb = unsafe extern "C" fn(*mut c_void, Option<ContextNotifyCb>, *mut c_void);
type ContextConnect =
    unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *const c_void) -> c_int;
type ContextGetState = unsafe extern "C" fn(*mut c_void) -> c_int;
type ContextDisconnect = unsafe extern "C" fn(*mut c_void);
type ContextUnref = unsafe extern "C" fn(*mut c_void);
type ContextGetSourceInfoList =
    unsafe extern "C" fn(*mut c_void, Option<SourceInfoCb>, *mut c_void) -> *mut c_void;

type OperationCancel = unsafe extern "C" fn(*mut c_void);
type OperationUnref = unsafe extern "C" fn(*mut c_void);

type StreamNew = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *const SampleSpec,
    *const c_void,
) -> *mut c_void;
type StreamSetStateCb = unsafe extern "C" fn(*mut c_void, Option<StreamNotifyCb>, *mut c_void);
type StreamSetRequestCb = unsafe extern "C" fn(*mut c_void, Option<StreamRequestCb>, *mut c_void);
type StreamConnectPlayback = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *const BufferAttr,
    c_int,
    *const c_void,
    *mut c_void,
) -> c_int;
type StreamConnectRecord =
    unsafe extern "C" fn(*mut c_void, *const c_char, *const BufferAttr, c_int) -> c_int;
type StreamGetState = unsafe extern "C" fn(*mut c_void) -> c_int;
type StreamBeginWrite = unsafe extern "C" fn(*mut c_void, *mut *mut c_void, *mut usize) -> c_int;
type StreamCancelWrite = unsafe extern "C" fn(*mut c_void) -> c_int;
type StreamWrite = unsafe extern "C" fn(
    *mut c_void,
    *const c_void,
    usize,
    Option<unsafe extern "C" fn(*mut c_void)>,
    i64,
    c_int,
) -> c_int;
type StreamPeek = unsafe extern "C" fn(*mut c_void, *mut *const c_void, *mut usize) -> c_int;
type StreamDrop = unsafe extern "C" fn(*mut c_void) -> c_int;
type StreamGetLatency = unsafe extern "C" fn(*mut c_void, *mut u64, *mut c_int) -> c_int;
type StreamGetDeviceName = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type StreamDisconnect = unsafe extern "C" fn(*mut c_void) -> c_int;
type StreamUnref = unsafe extern "C" fn(*mut c_void);

/// Dynamically loaded `libpulse.so.0` function table. Stays open for the lifetime of its users.
pub struct PulseApi {
    handle: *mut c_void,
    pub mainloop_new: ThreadedMainloopNew,
    pub mainloop_free: ThreadedMainloopFree,
    pub mainloop_start: ThreadedMainloopStart,
    pub mainloop_stop: ThreadedMainloopStop,
    pub mainloop_lock: ThreadedMainloopLock,
    pub mainloop_unlock: ThreadedMainloopUnlock,
    pub mainloop_get_api: ThreadedMainloopGetApi,
    pub context_new: ContextNew,
    pub context_set_state_callback: ContextSetStateCb,
    pub context_connect: ContextConnect,
    pub context_get_state: ContextGetState,
    pub context_disconnect: ContextDisconnect,
    pub context_unref: ContextUnref,
    pub context_get_source_info_list: ContextGetSourceInfoList,
    pub operation_cancel: OperationCancel,
    pub operation_unref: OperationUnref,
    pub stream_new: StreamNew,
    pub stream_set_state_callback: StreamSetStateCb,
    pub stream_set_write_callback: StreamSetRequestCb,
    pub stream_set_read_callback: StreamSetRequestCb,
    pub stream_connect_playback: StreamConnectPlayback,
    pub stream_connect_record: StreamConnectRecord,
    pub stream_get_state: StreamGetState,
    pub stream_begin_write: StreamBeginWrite,
    pub stream_cancel_write: StreamCancelWrite,
    pub stream_write: StreamWrite,
    pub stream_peek: StreamPeek,
    pub stream_drop: StreamDrop,
    pub stream_get_latency: StreamGetLatency,
    pub stream_get_device_name: StreamGetDeviceName,
    pub stream_disconnect: StreamDisconnect,
    pub stream_unref: StreamUnref,
}

// SAFETY: `PulseApi` holds only immutable function pointers and a `dlopen` handle whose refcount
// is managed safely by the dynamic linker.
unsafe impl Send for PulseApi {}
unsafe impl Sync for PulseApi {}

static CACHED_PULSE_API: OnceLock<Arc<PulseApi>> = OnceLock::new();

impl PulseApi {
    pub fn shared() -> Result<Arc<Self>, PulseLoadError> {
        if let Some(api) = CACHED_PULSE_API.get() {
            return Ok(Arc::clone(api));
        }
        let opened = Arc::new(Self::open()?);
        let cached = CACHED_PULSE_API.get_or_init(|| Arc::clone(&opened));
        Ok(Arc::clone(cached))
    }

    pub fn open() -> Result<Self, PulseLoadError> {
        let lib_name = "libpulse.so.0";
        let handle = try_dlopen_library(lib_name)?;

        let symbol = |name: &CStr| -> Result<*mut c_void, PulseLoadError> {
            // SAFETY: `handle` is open and `name` is NUL-terminated.
            let addr = unsafe { libc::dlsym(handle, name.as_ptr()) };
            if addr.is_null() {
                Err(PulseLoadError {
                    library: lib_name.to_owned(),
                    detail: format!("missing symbol {}", name.to_string_lossy()),
                })
            } else {
                Ok(addr)
            }
        };

        macro_rules! load {
            ($name:literal, $ty:ty) => {
                // SAFETY: non-null symbol address matching its documented `libpulse.so.0` C ABI.
                unsafe { std::mem::transmute::<*mut c_void, $ty>(symbol($name)?) }
            };
        }

        let loaded = (|| {
            Ok(Self {
                handle,
                mainloop_new: load!(c"pa_threaded_mainloop_new", ThreadedMainloopNew),
                mainloop_free: load!(c"pa_threaded_mainloop_free", ThreadedMainloopFree),
                mainloop_start: load!(c"pa_threaded_mainloop_start", ThreadedMainloopStart),
                mainloop_stop: load!(c"pa_threaded_mainloop_stop", ThreadedMainloopStop),
                mainloop_lock: load!(c"pa_threaded_mainloop_lock", ThreadedMainloopLock),
                mainloop_unlock: load!(c"pa_threaded_mainloop_unlock", ThreadedMainloopUnlock),
                mainloop_get_api: load!(c"pa_threaded_mainloop_get_api", ThreadedMainloopGetApi),
                context_new: load!(c"pa_context_new", ContextNew),
                context_set_state_callback: load!(
                    c"pa_context_set_state_callback",
                    ContextSetStateCb
                ),
                context_connect: load!(c"pa_context_connect", ContextConnect),
                context_get_state: load!(c"pa_context_get_state", ContextGetState),
                context_disconnect: load!(c"pa_context_disconnect", ContextDisconnect),
                context_unref: load!(c"pa_context_unref", ContextUnref),
                context_get_source_info_list: load!(
                    c"pa_context_get_source_info_list",
                    ContextGetSourceInfoList
                ),
                operation_cancel: load!(c"pa_operation_cancel", OperationCancel),
                operation_unref: load!(c"pa_operation_unref", OperationUnref),
                stream_new: load!(c"pa_stream_new", StreamNew),
                stream_set_state_callback: load!(c"pa_stream_set_state_callback", StreamSetStateCb),
                stream_set_write_callback: load!(
                    c"pa_stream_set_write_callback",
                    StreamSetRequestCb
                ),
                stream_set_read_callback: load!(c"pa_stream_set_read_callback", StreamSetRequestCb),
                stream_connect_playback: load!(
                    c"pa_stream_connect_playback",
                    StreamConnectPlayback
                ),
                stream_connect_record: load!(c"pa_stream_connect_record", StreamConnectRecord),
                stream_get_state: load!(c"pa_stream_get_state", StreamGetState),
                stream_begin_write: load!(c"pa_stream_begin_write", StreamBeginWrite),
                stream_cancel_write: load!(c"pa_stream_cancel_write", StreamCancelWrite),
                stream_write: load!(c"pa_stream_write", StreamWrite),
                stream_peek: load!(c"pa_stream_peek", StreamPeek),
                stream_drop: load!(c"pa_stream_drop", StreamDrop),
                stream_get_latency: load!(c"pa_stream_get_latency", StreamGetLatency),
                stream_get_device_name: load!(c"pa_stream_get_device_name", StreamGetDeviceName),
                stream_disconnect: load!(c"pa_stream_disconnect", StreamDisconnect),
                stream_unref: load!(c"pa_stream_unref", StreamUnref),
            })
        })();

        if loaded.is_err() {
            // SAFETY: closes the handle opened above after failing to resolve a symbol.
            unsafe { close_dlopen_library(handle) };
        }
        loaded
    }
}

impl Drop for PulseApi {
    fn drop(&mut self) {
        // SAFETY: handle opened by `PulseApi::open`, dropped only after all mainloops/streams end.
        unsafe { close_dlopen_library(self.handle) };
    }
}

/// Bounded-timeout notifier shared between PA mainloop callbacks and a controller thread.
/// Never waited on while holding `pa_threaded_mainloop_lock`.
#[derive(Default)]
pub struct StateWait {
    lock: Mutex<StateSnapshot>,
    cv: Condvar,
}

#[derive(Default, Clone, Copy)]
pub struct StateSnapshot {
    pub context_state: c_int,
    pub stream_state: c_int,
    pub is_stopping: bool,
    pub op_done: bool,
}

impl StateWait {
    pub fn notify_context(&self, state: c_int) {
        let mut s = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        s.context_state = state;
        self.cv.notify_all();
    }

    pub fn notify_stream(&self, state: c_int) {
        let mut s = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        s.stream_state = state;
        self.cv.notify_all();
    }

    pub fn notify_op_done(&self) {
        let mut s = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        s.op_done = true;
        self.cv.notify_all();
    }

    pub fn stop(&self) {
        let mut s = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        s.is_stopping = true;
        self.cv.notify_all();
    }

    pub fn is_stopping(&self) -> bool {
        self.lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_stopping
    }

    pub fn reset_connection(&self) {
        let mut s = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        s.context_state = 0;
        s.stream_state = 0;
        s.op_done = false;
    }

    /// Waits up to `timeout` until `pred(snapshot)` becomes true or `is_stopping` is set.
    pub fn wait_until(
        &self,
        timeout: Duration,
        mut pred: impl FnMut(StateSnapshot) -> bool,
    ) -> StateSnapshot {
        let deadline = Instant::now() + timeout;
        let mut guard = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        while !guard.is_stopping && !pred(*guard) {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (next, _) = self
                .cv
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(PoisonError::into_inner);
            guard = next;
        }
        *guard
    }

    /// Sleeps up to `duration` unless `stop()` is called first. Returns `true` if the full
    /// duration elapsed without stopping.
    pub fn sleep_or_stop(&self, duration: Duration) -> bool {
        let snapshot = self.wait_until(duration, |_| false);
        !snapshot.is_stopping
    }
}

/// Callback userdata for `context_state_cb`.
pub struct ContextCbData {
    pub api: Arc<PulseApi>,
    pub wait: Arc<StateWait>,
}

pub unsafe extern "C" fn context_state_cb(ctx: *mut c_void, userdata: *mut c_void) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if ctx.is_null() || userdata.is_null() {
            return;
        }
        // SAFETY: `userdata` is pinned by the owning controller until `pa_threaded_mainloop_stop`.
        let data = unsafe { &*(userdata as *const ContextCbData) };
        let state = unsafe { (data.api.context_get_state)(ctx) };
        data.wait.notify_context(state);
    }));
}

/// Callback userdata for `stream_state_cb`.
pub struct StreamCbData {
    pub api: Arc<PulseApi>,
    pub wait: Arc<StateWait>,
}

pub unsafe extern "C" fn stream_state_cb(stream: *mut c_void, userdata: *mut c_void) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if stream.is_null() || userdata.is_null() {
            return;
        }
        // SAFETY: `userdata` outlives `pa_threaded_mainloop_stop`.
        let data = unsafe { &*(userdata as *const StreamCbData) };
        let state = unsafe { (data.api.stream_get_state)(stream) };
        data.wait.notify_stream(state);
    }));
}

/// Queries active non-monitor audio input sources via `pa_context_get_source_info_list`,
/// returning an empty list if `libpulse.so.0` or the sound server is unavailable.
pub fn enumerate_input_sources() -> Vec<InputSource> {
    let Ok(api) = PulseApi::shared() else {
        return Vec::new();
    };
    let wait = Arc::new(StateWait::default());
    // SAFETY: creates a short-lived threaded mainloop for source enumeration.
    let ml = unsafe { (api.mainloop_new)() };
    if ml.is_null() {
        return Vec::new();
    }
    let ml_api = unsafe { (api.mainloop_get_api)(ml) };
    let ctx = unsafe { (api.context_new)(ml_api, c"RDX".as_ptr()) };
    if ctx.is_null() {
        unsafe { (api.mainloop_free)(ml) };
        return Vec::new();
    }

    let ctx_cb_data = Box::new(ContextCbData {
        api: Arc::clone(&api),
        wait: Arc::clone(&wait),
    });
    let ctx_cb_ptr = (&*ctx_cb_data as *const ContextCbData) as *mut c_void;

    unsafe {
        (api.context_set_state_callback)(ctx, Some(context_state_cb), ctx_cb_ptr);
    }
    if unsafe { (api.mainloop_start)(ml) } < 0 {
        unsafe {
            (api.context_set_state_callback)(ctx, None, ptr::null_mut());
            (api.context_unref)(ctx);
            (api.mainloop_free)(ml);
        }
        return Vec::new();
    }

    unsafe { (api.mainloop_lock)(ml) };
    let connected = unsafe { (api.context_connect)(ctx, ptr::null(), 0, ptr::null()) };
    unsafe { (api.mainloop_unlock)(ml) };

    let mut raw_sources = Vec::new();
    if connected >= 0 {
        let snap = wait.wait_until(Duration::from_secs(3), |s| {
            matches!(
                s.context_state,
                PA_CONTEXT_READY | PA_CONTEXT_FAILED | PA_CONTEXT_TERMINATED
            )
        });
        if snap.context_state == PA_CONTEXT_READY {
            struct EnumData {
                wait: Arc<StateWait>,
                raw: Mutex<Vec<RawPulseSource>>,
            }
            unsafe extern "C" fn source_cb(
                _ctx: *mut c_void,
                info: *const PaSourceInfo,
                eol: c_int,
                userdata: *mut c_void,
            ) {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if userdata.is_null() {
                        return;
                    }
                    // SAFETY: `EnumData` lives until after `pa_threaded_mainloop_stop`.
                    let data = unsafe { &*(userdata as *const EnumData) };
                    if eol != 0 {
                        data.wait.notify_op_done();
                        return;
                    }
                    if info.is_null() {
                        return;
                    }
                    // SAFETY: `info` is valid for the duration of the callback.
                    let info = unsafe { &*info };
                    let name = if info.name.is_null() {
                        String::new()
                    } else {
                        unsafe { CStr::from_ptr(info.name) }
                            .to_string_lossy()
                            .into_owned()
                    };
                    let description = if info.description.is_null() {
                        String::new()
                    } else {
                        unsafe { CStr::from_ptr(info.description) }
                            .to_string_lossy()
                            .into_owned()
                    };
                    data.raw
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(RawPulseSource {
                            name,
                            description,
                            monitor_of_sink: info.monitor_of_sink,
                        });
                }));
            }

            let enum_data = Box::new(EnumData {
                wait: Arc::clone(&wait),
                raw: Mutex::default(),
            });
            let enum_ptr = (&*enum_data as *const EnumData) as *mut c_void;

            unsafe { (api.mainloop_lock)(ml) };
            let op = unsafe { (api.context_get_source_info_list)(ctx, Some(source_cb), enum_ptr) };
            unsafe { (api.mainloop_unlock)(ml) };

            if !op.is_null() {
                let _ = wait.wait_until(Duration::from_secs(3), |s| {
                    s.op_done
                        || matches!(s.context_state, PA_CONTEXT_FAILED | PA_CONTEXT_TERMINATED)
                });
                unsafe {
                    (api.mainloop_lock)(ml);
                    (api.operation_cancel)(op);
                    (api.operation_unref)(op);
                    (api.mainloop_unlock)(ml);
                }
            }

            // Disconnect and stop mainloop BEFORE reading/dropping `enum_data`.
            unsafe {
                (api.mainloop_lock)(ml);
                (api.context_set_state_callback)(ctx, None, ptr::null_mut());
                (api.context_disconnect)(ctx);
                (api.context_unref)(ctx);
                (api.mainloop_unlock)(ml);
                (api.mainloop_stop)(ml);
                (api.mainloop_free)(ml);
            }
            raw_sources =
                std::mem::take(&mut *enum_data.raw.lock().unwrap_or_else(PoisonError::into_inner));
            drop(enum_data);
            drop(ctx_cb_data);
            return filter_input_sources(raw_sources);
        }
    }

    unsafe {
        (api.mainloop_lock)(ml);
        (api.context_set_state_callback)(ctx, None, ptr::null_mut());
        if connected >= 0 {
            (api.context_disconnect)(ctx);
        }
        (api.context_unref)(ctx);
        (api.mainloop_unlock)(ml);
        (api.mainloop_stop)(ml);
        (api.mainloop_free)(ml);
    }
    drop(ctx_cb_data);
    filter_input_sources(raw_sources)
}

/// Converts an optional Rust device ID into a `CString` safe to pass to `pa_stream_connect_*`.
pub fn opt_device_cstring(id: Option<&str>) -> Option<CString> {
    id.filter(|s| !s.is_empty())
        .and_then(|s| CString::new(s).ok())
}
