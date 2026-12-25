//! Native PipeWire 0.3 virtual microphone backend loaded at run time via `dlopen`.
//!
//! Creates a client-owned `pw_stream` (`PW_DIRECTION_OUTPUT`, `media.class = "Audio/Source"`,
//! `node.virtual = "true"`, without `PW_STREAM_FLAG_AUTOCONNECT`). On disconnect or `SIGKILL`,
//! PipeWire immediately purges the node and WirePlumber reverts to a physical microphone.

use super::{
    clear_default_source_state, current_proc_start_time_ticks, decide_default_restore,
    format_pw_metadata_node_json, parse_negotiated_audio_format, parse_pw_metadata_node_json,
    pipewire_stream_properties, pipewire_version_supports_buffer_requested,
    read_default_source_state, resolve_runtime_dir, write_default_source_state, DefaultSourceState,
    PipeWireSampleFormat, RestoreDecision, RtAudioGate, RtAudioShared, SpaAudioEnumFormatPod,
    SuspendedDrainTracker, VirtualMicBackendKind, VirtualMicConfig, VirtualMicError,
    VirtualMicSinkStats, VirtualMicSource, FRAME_10MS_SAMPLES, PW_DIRECTION_OUTPUT,
    PW_METADATA_DEFAULT_SOURCE_KEY, PW_VIRTUAL_MIC_STREAM_FLAGS, SPA_PARAM_FORMAT,
    VIRTUAL_MIC_NODE_NAME,
};
use std::cell::UnsafeCell;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const PW_ID_CORE: u32 = 0;
const PW_ID_ANY: u32 = 0xffff_ffff;
const PW_VERSION_CORE_EVENTS: u32 = 1;
const PW_VERSION_REGISTRY: u32 = 3;
const PW_VERSION_REGISTRY_EVENTS: u32 = 0;
const PW_VERSION_METADATA: u32 = 3;
const PW_VERSION_METADATA_EVENTS: u32 = 0;
const PW_VERSION_STREAM_EVENTS: u32 = 2;

const PW_STREAM_STATE_ERROR: c_int = -1;
const PW_STREAM_STATE_STREAMING: c_int = 3;

const PW_TYPE_INTERFACE_METADATA: &CStr = c"PipeWire:Interface:Metadata";
const SPA_TYPE_STRING_JSON: &CStr = c"Spa:String:JSON";
const PW_SYNC_TIMEOUT_SECS: c_int = 2;
const DRAIN_POLL_INTERVAL: Duration = Duration::from_millis(10);

const FMT_F32_LE: u8 = 0;
const FMT_S16_LE: u8 = 1;

// ---- Minimal PipeWire 0.3 / SPA C ABI definitions ----

#[repr(C)]
struct SpaList {
    next: *mut SpaList,
    prev: *mut SpaList,
}

#[repr(C)]
struct SpaCallbacks {
    funcs: *const c_void,
    data: *mut c_void,
}

#[repr(C)]
struct SpaInterface {
    iface_type: *const c_char,
    version: u32,
    cb: SpaCallbacks,
}

#[repr(C)]
struct SpaHook {
    link: SpaList,
    cb: SpaCallbacks,
    removed: Option<unsafe extern "C" fn(*mut SpaHook)>,
    priv_data: *mut c_void,
}

impl SpaHook {
    const fn zeroed() -> Self {
        Self {
            link: SpaList {
                next: ptr::null_mut(),
                prev: ptr::null_mut(),
            },
            cb: SpaCallbacks {
                funcs: ptr::null(),
                data: ptr::null_mut(),
            },
            removed: None,
            priv_data: ptr::null_mut(),
        }
    }

    /// Equivalent to inline `spa_hook_remove` from `<spa/utils/hook.h>`.
    unsafe fn remove(&mut self) {
        if !self.link.next.is_null() && !self.link.prev.is_null() {
            (*self.link.prev).next = self.link.next;
            (*self.link.next).prev = self.link.prev;
            self.link.next = ptr::null_mut();
            self.link.prev = ptr::null_mut();
        }
        if let Some(removed) = self.removed.take() {
            removed(self);
        }
    }
}

#[repr(C)]
struct SpaDictItem {
    key: *const c_char,
    value: *const c_char,
}

#[repr(C)]
struct SpaDict {
    flags: u32,
    n_items: u32,
    items: *const SpaDictItem,
}

#[repr(C)]
struct SpaChunk {
    offset: u32,
    size: u32,
    stride: i32,
    flags: i32,
}

#[repr(C)]
struct SpaData {
    data_type: u32,
    flags: u32,
    fd: i64,
    mapoffset: u32,
    maxsize: u32,
    data: *mut c_void,
    chunk: *mut SpaChunk,
}

#[repr(C)]
struct SpaBuffer {
    n_metas: u32,
    n_datas: u32,
    metas: *mut c_void,
    datas: *mut SpaData,
}

/// Upstream `<pipewire/stream.h>` `struct pw_buffer`.
///
/// `requested` was added at offset 24 (on 64-bit) in PipeWire 0.3.50; `time` was added later at
/// offset 32. Never read `requested` unless `PwApi::supports_buffer_requested` is `true`
/// (`pw_get_library_version() >= 0.3.50`), because PipeWire 0.3.48 allocates only 24 bytes.
#[repr(C)]
struct PwBuffer {
    buffer: *mut SpaBuffer,
    user_data: *mut c_void,
    size: u64,
    requested: u64,
    time: u64,
}

const _: () = {
    assert!(std::mem::offset_of!(PwBuffer, requested) < std::mem::offset_of!(PwBuffer, time));
    #[cfg(target_pointer_width = "64")]
    {
        assert!(std::mem::offset_of!(PwBuffer, buffer) == 0);
        assert!(std::mem::offset_of!(PwBuffer, user_data) == 8);
        assert!(std::mem::offset_of!(PwBuffer, size) == 16);
        assert!(std::mem::offset_of!(PwBuffer, requested) == 24);
        assert!(std::mem::offset_of!(PwBuffer, time) == 32);
    }
};

#[repr(C)]
struct PwCoreEvents {
    version: u32,
    info: Option<unsafe extern "C" fn(*mut c_void, *const c_void)>,
    done: Option<unsafe extern "C" fn(*mut c_void, u32, c_int)>,
    ping: Option<unsafe extern "C" fn(*mut c_void, u32, c_int)>,
    error: Option<unsafe extern "C" fn(*mut c_void, u32, c_int, c_int, *const c_char)>,
    remove_id: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    bound_id: Option<unsafe extern "C" fn(*mut c_void, u32, u32)>,
    add_mem: Option<unsafe extern "C" fn(*mut c_void, u32, u32, c_int, u32)>,
    remove_mem: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    bound_props: Option<unsafe extern "C" fn(*mut c_void, u32, u32, *const SpaDict)>,
}

#[repr(C)]
struct PwCoreMethods {
    version: u32,
    add_listener: Option<
        unsafe extern "C" fn(*mut c_void, *mut SpaHook, *const PwCoreEvents, *mut c_void) -> c_int,
    >,
    hello: Option<unsafe extern "C" fn(*mut c_void, u32) -> c_int>,
    sync: Option<unsafe extern "C" fn(*mut c_void, u32, c_int) -> c_int>,
    pong: Option<unsafe extern "C" fn(*mut c_void, u32, c_int) -> c_int>,
    error: Option<unsafe extern "C" fn(*mut c_void, u32, c_int, c_int, *const c_char) -> c_int>,
    get_registry: Option<unsafe extern "C" fn(*mut c_void, u32, usize) -> *mut c_void>,
    create_object: Option<
        unsafe extern "C" fn(
            *mut c_void,
            *const c_char,
            *const c_char,
            u32,
            *const SpaDict,
            usize,
        ) -> *mut c_void,
    >,
    destroy: Option<unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int>,
}

#[repr(C)]
struct PwRegistryEvents {
    version: u32,
    global: Option<unsafe extern "C" fn(*mut c_void, u32, u32, *const c_char, u32, *const SpaDict)>,
    global_remove: Option<unsafe extern "C" fn(*mut c_void, u32)>,
}

#[repr(C)]
struct PwRegistryMethods {
    version: u32,
    add_listener: Option<
        unsafe extern "C" fn(
            *mut c_void,
            *mut SpaHook,
            *const PwRegistryEvents,
            *mut c_void,
        ) -> c_int,
    >,
    bind: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_char, u32, usize) -> *mut c_void>,
    destroy: Option<unsafe extern "C" fn(*mut c_void, u32) -> c_int>,
}

#[repr(C)]
struct PwMetadataEvents {
    version: u32,
    property: Option<
        unsafe extern "C" fn(
            *mut c_void,
            u32,
            *const c_char,
            *const c_char,
            *const c_char,
        ) -> c_int,
    >,
}

#[repr(C)]
struct PwMetadataMethods {
    version: u32,
    add_listener: Option<
        unsafe extern "C" fn(
            *mut c_void,
            *mut SpaHook,
            *const PwMetadataEvents,
            *mut c_void,
        ) -> c_int,
    >,
    set_property: Option<
        unsafe extern "C" fn(
            *mut c_void,
            u32,
            *const c_char,
            *const c_char,
            *const c_char,
        ) -> c_int,
    >,
    clear: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
}

#[repr(C)]
struct PwStreamEvents {
    version: u32,
    destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    control_info: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    io_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *mut c_void, u32)>,
    param_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    add_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    remove_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    process: Option<unsafe extern "C" fn(*mut c_void)>,
    drained: Option<unsafe extern "C" fn(*mut c_void)>,
    command: Option<unsafe extern "C" fn(*mut c_void, *const c_void)>,
    trigger_done: Option<unsafe extern "C" fn(*mut c_void)>,
}

type PwInit = unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char);
type PwGetLibraryVersion = unsafe extern "C" fn() -> *const c_char;
type PwThreadLoopNew = unsafe extern "C" fn(*const c_char, *const SpaDict) -> *mut c_void;
type PwThreadLoopGetLoop = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type PwThreadLoopStart = unsafe extern "C" fn(*mut c_void) -> c_int;
type PwThreadLoopVoid = unsafe extern "C" fn(*mut c_void);
type PwThreadLoopSignal = unsafe extern "C" fn(*mut c_void, bool);
type PwThreadLoopTimedWait = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type PwContextNew = unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void;
type PwContextConnect = unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void;
type PwContextDestroy = unsafe extern "C" fn(*mut c_void);
type PwCoreDisconnect = unsafe extern "C" fn(*mut c_void) -> c_int;
type PwProxyDestroy = unsafe extern "C" fn(*mut c_void);
type PwPropertiesNewDict = unsafe extern "C" fn(*const SpaDict) -> *mut c_void;
type PwStreamNew = unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void) -> *mut c_void;
type PwStreamAddListener =
    unsafe extern "C" fn(*mut c_void, *mut SpaHook, *const PwStreamEvents, *mut c_void);
type PwStreamConnect =
    unsafe extern "C" fn(*mut c_void, u32, u32, u32, *mut *const c_void, u32) -> c_int;
type PwStreamDisconnect = unsafe extern "C" fn(*mut c_void) -> c_int;
type PwStreamDestroy = unsafe extern "C" fn(*mut c_void);
type PwStreamDequeueBuffer = unsafe extern "C" fn(*mut c_void) -> *mut PwBuffer;
type PwStreamQueueBuffer = unsafe extern "C" fn(*mut c_void, *mut PwBuffer) -> c_int;

struct PwApi {
    _handle: *mut c_void,
    supports_buffer_requested: bool,
    init: PwInit,
    thread_loop_new: PwThreadLoopNew,
    thread_loop_get_loop: PwThreadLoopGetLoop,
    thread_loop_start: PwThreadLoopStart,
    thread_loop_stop: PwThreadLoopVoid,
    thread_loop_lock: PwThreadLoopVoid,
    thread_loop_unlock: PwThreadLoopVoid,
    thread_loop_signal: PwThreadLoopSignal,
    thread_loop_timed_wait: PwThreadLoopTimedWait,
    thread_loop_destroy: PwThreadLoopVoid,
    context_new: PwContextNew,
    context_connect: PwContextConnect,
    context_destroy: PwContextDestroy,
    core_disconnect: PwCoreDisconnect,
    proxy_destroy: PwProxyDestroy,
    properties_new_dict: PwPropertiesNewDict,
    stream_new: PwStreamNew,
    stream_add_listener: PwStreamAddListener,
    stream_connect: PwStreamConnect,
    stream_disconnect: PwStreamDisconnect,
    stream_destroy: PwStreamDestroy,
    stream_dequeue_buffer: PwStreamDequeueBuffer,
    stream_queue_buffer: PwStreamQueueBuffer,
}

// SAFETY: `PwApi` contains immutable function pointers resolved from a process-lifetime `dlopen`
// handle initialized once via `pw_init`.
unsafe impl Send for PwApi {}
unsafe impl Sync for PwApi {}

static PW_API: OnceLock<Result<PwApi, &'static str>> = OnceLock::new();

impl PwApi {
    fn get() -> Result<&'static Self, &'static str> {
        PW_API.get_or_init(Self::load).as_ref().map_err(|&msg| msg)
    }

    fn load() -> Result<Self, &'static str> {
        // SAFETY: NUL-terminated library name; RTLD_LOCAL keeps symbols private.
        let handle = unsafe {
            libc::dlopen(
                c"libpipewire-0.3.so.0".as_ptr(),
                libc::RTLD_NOW | libc::RTLD_LOCAL,
            )
        };
        if handle.is_null() {
            return Err("libpipewire-0.3.so.0 could not be loaded");
        }
        let symbol = |name: &CStr| -> Result<*mut c_void, &'static str> {
            // SAFETY: valid dlopen handle and NUL-terminated symbol name.
            let addr = unsafe { libc::dlsym(handle, name.as_ptr()) };
            (!addr.is_null())
                .then_some(addr)
                .ok_or("libpipewire-0.3.so.0 missing required symbol")
        };
        macro_rules! take {
            ($name:literal, $ty:ty) => {
                // SAFETY: non-null symbol address matching its PipeWire C ABI signature.
                unsafe { std::mem::transmute::<*mut c_void, $ty>(symbol($name)?) }
            };
        }
        let loaded = (|| {
            Ok(Self {
                _handle: handle,
                supports_buffer_requested: false,
                init: take!(c"pw_init", PwInit),
                thread_loop_new: take!(c"pw_thread_loop_new", PwThreadLoopNew),
                thread_loop_get_loop: take!(c"pw_thread_loop_get_loop", PwThreadLoopGetLoop),
                thread_loop_start: take!(c"pw_thread_loop_start", PwThreadLoopStart),
                thread_loop_stop: take!(c"pw_thread_loop_stop", PwThreadLoopVoid),
                thread_loop_lock: take!(c"pw_thread_loop_lock", PwThreadLoopVoid),
                thread_loop_unlock: take!(c"pw_thread_loop_unlock", PwThreadLoopVoid),
                thread_loop_signal: take!(c"pw_thread_loop_signal", PwThreadLoopSignal),
                thread_loop_timed_wait: take!(c"pw_thread_loop_timed_wait", PwThreadLoopTimedWait),
                thread_loop_destroy: take!(c"pw_thread_loop_destroy", PwThreadLoopVoid),
                context_new: take!(c"pw_context_new", PwContextNew),
                context_connect: take!(c"pw_context_connect", PwContextConnect),
                context_destroy: take!(c"pw_context_destroy", PwContextDestroy),
                core_disconnect: take!(c"pw_core_disconnect", PwCoreDisconnect),
                proxy_destroy: take!(c"pw_proxy_destroy", PwProxyDestroy),
                properties_new_dict: take!(c"pw_properties_new_dict", PwPropertiesNewDict),
                stream_new: take!(c"pw_stream_new", PwStreamNew),
                stream_add_listener: take!(c"pw_stream_add_listener", PwStreamAddListener),
                stream_connect: take!(c"pw_stream_connect", PwStreamConnect),
                stream_disconnect: take!(c"pw_stream_disconnect", PwStreamDisconnect),
                stream_destroy: take!(c"pw_stream_destroy", PwStreamDestroy),
                stream_dequeue_buffer: take!(c"pw_stream_dequeue_buffer", PwStreamDequeueBuffer),
                stream_queue_buffer: take!(c"pw_stream_queue_buffer", PwStreamQueueBuffer),
            })
        })();
        match loaded {
            Ok(mut api) => {
                // SAFETY: `pw_init(NULL, NULL)` initializes PipeWire once per process; the handle
                // is intentionally retained for process lifetime so TLS/plugins are never unmapped.
                unsafe {
                    (api.init)(ptr::null_mut(), ptr::null_mut());
                    let ver_sym = libc::dlsym(handle, c"pw_get_library_version".as_ptr());
                    if !ver_sym.is_null() {
                        let get_ver =
                            std::mem::transmute::<*mut c_void, PwGetLibraryVersion>(ver_sym);
                        let ptr = get_ver();
                        if !ptr.is_null() {
                            api.supports_buffer_requested = CStr::from_ptr(ptr)
                                .to_str()
                                .is_ok_and(pipewire_version_supports_buffer_requested);
                        }
                    }
                }
                Ok(api)
            }
            Err(err) => {
                // SAFETY: `pw_init` was never called; closing failed handle is safe.
                unsafe { libc::dlclose(handle) };
                Err(err)
            }
        }
    }
}

// ---- SPA interface method dispatch helpers (equivalent to PipeWire inline wrappers) ----

unsafe fn pw_core_add_listener(
    core: *mut c_void,
    hook: *mut SpaHook,
    events: *const PwCoreEvents,
    data: *mut c_void,
) -> c_int {
    let iface = &*(core as *const SpaInterface);
    let funcs = iface.cb.funcs as *const PwCoreMethods;
    if let Some(f) = (!funcs.is_null()).then(|| (*funcs).add_listener).flatten() {
        f(iface.cb.data, hook, events, data)
    } else {
        -libc::ENOTSUP
    }
}

unsafe fn pw_core_sync(core: *mut c_void, id: u32, seq: c_int) -> c_int {
    let iface = &*(core as *const SpaInterface);
    let funcs = iface.cb.funcs as *const PwCoreMethods;
    if let Some(f) = (!funcs.is_null()).then(|| (*funcs).sync).flatten() {
        f(iface.cb.data, id, seq)
    } else {
        -libc::ENOTSUP
    }
}

unsafe fn pw_core_get_registry(core: *mut c_void) -> *mut c_void {
    let iface = &*(core as *const SpaInterface);
    let funcs = iface.cb.funcs as *const PwCoreMethods;
    if let Some(f) = (!funcs.is_null()).then(|| (*funcs).get_registry).flatten() {
        f(iface.cb.data, PW_VERSION_REGISTRY, 0)
    } else {
        ptr::null_mut()
    }
}

unsafe fn pw_registry_add_listener(
    registry: *mut c_void,
    hook: *mut SpaHook,
    events: *const PwRegistryEvents,
    data: *mut c_void,
) -> c_int {
    let iface = &*(registry as *const SpaInterface);
    let funcs = iface.cb.funcs as *const PwRegistryMethods;
    if let Some(f) = (!funcs.is_null()).then(|| (*funcs).add_listener).flatten() {
        f(iface.cb.data, hook, events, data)
    } else {
        -libc::ENOTSUP
    }
}

unsafe fn pw_registry_bind(
    registry: *mut c_void,
    id: u32,
    iface_type: *const c_char,
    version: u32,
) -> *mut c_void {
    let iface = &*(registry as *const SpaInterface);
    let funcs = iface.cb.funcs as *const PwRegistryMethods;
    if let Some(f) = (!funcs.is_null()).then(|| (*funcs).bind).flatten() {
        f(iface.cb.data, id, iface_type, version, 0)
    } else {
        ptr::null_mut()
    }
}

unsafe fn pw_metadata_add_listener(
    metadata: *mut c_void,
    hook: *mut SpaHook,
    events: *const PwMetadataEvents,
    data: *mut c_void,
) -> c_int {
    let iface = &*(metadata as *const SpaInterface);
    let funcs = iface.cb.funcs as *const PwMetadataMethods;
    if let Some(f) = (!funcs.is_null()).then(|| (*funcs).add_listener).flatten() {
        f(iface.cb.data, hook, events, data)
    } else {
        -libc::ENOTSUP
    }
}

unsafe fn pw_metadata_set_property(
    metadata: *mut c_void,
    subject: u32,
    key: *const c_char,
    val_type: *const c_char,
    value: *const c_char,
) -> c_int {
    let iface = &*(metadata as *const SpaInterface);
    let funcs = iface.cb.funcs as *const PwMetadataMethods;
    if let Some(f) = (!funcs.is_null()).then(|| (*funcs).set_property).flatten() {
        f(iface.cb.data, subject, key, val_type, value)
    } else {
        -libc::ENOTSUP
    }
}

unsafe fn spa_dict_lookup<'a>(dict: *const SpaDict, key: &CStr) -> Option<&'a CStr> {
    if dict.is_null() {
        return None;
    }
    let dict = &*dict;
    if dict.items.is_null() || dict.n_items == 0 {
        return None;
    }
    let items = std::slice::from_raw_parts(dict.items, dict.n_items as usize);
    for item in items {
        if !item.key.is_null() && !item.value.is_null() && CStr::from_ptr(item.key) == key {
            return Some(CStr::from_ptr(item.value));
        }
    }
    None
}

fn monotonic_us() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `CLOCK_MONOTONIC` and valid `timespec` out pointer (vDSO, lock-free).
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec
        .saturating_mul(1_000_000)
        .saturating_add(ts.tv_nsec / 1_000)
}

/// Strictly read-only, non-prompting PipeWire daemon availability probe.
pub(super) fn probe_pipewire() -> Result<(), &'static str> {
    let api = PwApi::get()?;
    // SAFETY: creates a temporary PipeWire thread loop & context to test daemon socket
    // connectivity without creating any node, stream, or metadata mutation.
    unsafe {
        let tloop = (api.thread_loop_new)(c"rdx-pw-probe".as_ptr(), ptr::null());
        if tloop.is_null() {
            return Err("failed to create PipeWire thread loop");
        }
        let ctx = (api.context_new)((api.thread_loop_get_loop)(tloop), ptr::null_mut(), 0);
        if ctx.is_null() {
            (api.thread_loop_destroy)(tloop);
            return Err("failed to create PipeWire context");
        }
        let core = (api.context_connect)(ctx, ptr::null_mut(), 0);
        if core.is_null() {
            (api.context_destroy)(ctx);
            (api.thread_loop_destroy)(tloop);
            return Err("PipeWire daemon is not running");
        }
        let _ = (api.core_disconnect)(core);
        (api.context_destroy)(ctx);
        (api.thread_loop_destroy)(tloop);
    }
    Ok(())
}

/// Reconciles an orphaned PipeWire `default.audio.source` entry left behind by a crashed host.
pub(super) fn reconcile_default_source(saved: &DefaultSourceState) {
    let Ok(api) = PwApi::get() else {
        return;
    };
    // SAFETY: short-lived connection to inspect & selectively restore runtime metadata.
    unsafe {
        let tloop = (api.thread_loop_new)(c"rdx-pw-reconcile".as_ptr(), ptr::null());
        if tloop.is_null() {
            return;
        }
        (api.thread_loop_lock)(tloop);
        if (api.thread_loop_start)(tloop) < 0 {
            (api.thread_loop_unlock)(tloop);
            (api.thread_loop_destroy)(tloop);
            return;
        }
        let ctx = (api.context_new)((api.thread_loop_get_loop)(tloop), ptr::null_mut(), 0);
        if ctx.is_null() {
            (api.thread_loop_unlock)(tloop);
            (api.thread_loop_stop)(tloop);
            (api.thread_loop_destroy)(tloop);
            return;
        }
        let core = (api.context_connect)(ctx, ptr::null_mut(), 0);
        if core.is_null() {
            (api.context_destroy)(ctx);
            (api.thread_loop_unlock)(tloop);
            (api.thread_loop_stop)(tloop);
            (api.thread_loop_destroy)(tloop);
            return;
        }

        let meta_state = Box::new(MetadataWatcher::new(api, tloop));
        let meta_ptr = Box::into_raw(meta_state);
        let registry = pw_core_get_registry(core);
        if !registry.is_null() {
            (*meta_ptr).registry = registry;
            let _ = pw_core_add_listener(
                core,
                (*meta_ptr).core_hook.get(),
                &RECONCILE_CORE_EVENTS,
                meta_ptr.cast(),
            );
            let _ = pw_registry_add_listener(
                registry,
                (*meta_ptr).registry_hook.get(),
                &RECONCILE_REGISTRY_EVENTS,
                meta_ptr.cast(),
            );
            // Two sync rounds: first discovers the `default` metadata global, second receives
            // all its initial properties.
            (*meta_ptr).sync_locked(core);
            (*meta_ptr).sync_locked(core);

            let current = (*meta_ptr).current_default_source();
            match decide_default_restore(
                saved.previous_default_source.as_deref(),
                &saved.virtual_source_name,
                current.as_deref(),
            ) {
                RestoreDecision::RestoreTo(prev) => {
                    if let Some(json) = format_pw_metadata_node_json(&prev) {
                        (*meta_ptr).set_default_source_locked(Some(&json));
                        (*meta_ptr).sync_locked(core);
                    }
                }
                RestoreDecision::ClearOverride => {
                    (*meta_ptr).set_default_source_locked(None);
                    (*meta_ptr).sync_locked(core);
                }
                RestoreDecision::KeepCurrent => {}
            }

            (*meta_ptr).cleanup_locked();
        }

        let _ = (api.core_disconnect)(core);
        (api.context_destroy)(ctx);
        (api.thread_loop_unlock)(tloop);
        (api.thread_loop_stop)(tloop);
        (api.thread_loop_destroy)(tloop);
        drop(Box::from_raw(meta_ptr));
    }
}

/// Tracks PipeWire's `"default"` metadata object and `default.audio.source` key (subject 0).
struct MetadataWatcher {
    api: &'static PwApi,
    tloop: *mut c_void,
    registry: *mut c_void,
    metadata: AtomicPtr<c_void>,
    metadata_global_id: AtomicU32,
    core_hook: UnsafeCell<SpaHook>,
    registry_hook: UnsafeCell<SpaHook>,
    metadata_hook: UnsafeCell<SpaHook>,
    sync_seq: AtomicI32,
    sync_done: AtomicBool,
    current_default: Mutex<Option<String>>,
}

impl MetadataWatcher {
    fn new(api: &'static PwApi, tloop: *mut c_void) -> Self {
        Self {
            api,
            tloop,
            registry: ptr::null_mut(),
            metadata: AtomicPtr::new(ptr::null_mut()),
            metadata_global_id: AtomicU32::new(PW_ID_ANY),
            core_hook: UnsafeCell::new(SpaHook::zeroed()),
            registry_hook: UnsafeCell::new(SpaHook::zeroed()),
            metadata_hook: UnsafeCell::new(SpaHook::zeroed()),
            sync_seq: AtomicI32::new(0),
            sync_done: AtomicBool::new(false),
            current_default: Mutex::new(None),
        }
    }

    unsafe fn sync_locked(&self, core: *mut c_void) {
        self.sync_done.store(false, Ordering::Release);
        let prev = self.sync_seq.load(Ordering::Acquire);
        let seq = pw_core_sync(core, PW_ID_CORE, prev);
        if seq < 0 {
            return;
        }
        self.sync_seq.store(seq, Ordering::Release);
        while !self.sync_done.load(Ordering::Acquire) {
            let res = (self.api.thread_loop_timed_wait)(self.tloop, PW_SYNC_TIMEOUT_SECS);
            if res != 0 {
                break;
            }
        }
    }

    fn current_default_source(&self) -> Option<String> {
        self.current_default
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    unsafe fn set_default_source_locked(&self, json_value: Option<&str>) -> bool {
        let metadata = self.metadata.load(Ordering::Acquire);
        if metadata.is_null() {
            return false;
        }
        let Ok(key) = CString::new(PW_METADATA_DEFAULT_SOURCE_KEY) else {
            return false;
        };
        let rc = match json_value {
            Some(json) => {
                let Ok(val) = CString::new(json) else {
                    return false;
                };
                pw_metadata_set_property(
                    metadata,
                    0,
                    key.as_ptr(),
                    SPA_TYPE_STRING_JSON.as_ptr(),
                    val.as_ptr(),
                )
            }
            None => pw_metadata_set_property(metadata, 0, key.as_ptr(), ptr::null(), ptr::null()),
        };
        rc >= 0
    }

    unsafe fn cleanup_locked(&mut self) {
        self.metadata_global_id.store(PW_ID_ANY, Ordering::Release);
        (*self.metadata_hook.get()).remove();
        (*self.registry_hook.get()).remove();
        (*self.core_hook.get()).remove();
        let metadata = self.metadata.swap(ptr::null_mut(), Ordering::AcqRel);
        if !metadata.is_null() {
            (self.api.proxy_destroy)(metadata);
        }
        if !self.registry.is_null() {
            (self.api.proxy_destroy)(self.registry);
            self.registry = ptr::null_mut();
        }
    }
}

unsafe extern "C" fn on_watcher_core_done(data: *mut c_void, id: u32, seq: c_int) {
    if data.is_null() || id != PW_ID_CORE {
        return;
    }
    let watcher = &*(data as *const MetadataWatcher);
    if seq == watcher.sync_seq.load(Ordering::Acquire) {
        watcher.sync_done.store(true, Ordering::Release);
        (watcher.api.thread_loop_signal)(watcher.tloop, false);
    }
}

unsafe extern "C" fn on_watcher_registry_global(
    data: *mut c_void,
    id: u32,
    _permissions: u32,
    iface_type: *const c_char,
    _version: u32,
    props: *const SpaDict,
) {
    if data.is_null() || iface_type.is_null() {
        return;
    }
    let watcher = &*(data as *const MetadataWatcher);
    if !watcher.metadata.load(Ordering::Acquire).is_null() {
        return;
    }
    if CStr::from_ptr(iface_type) != PW_TYPE_INTERFACE_METADATA {
        return;
    }
    let is_default =
        spa_dict_lookup(props, c"metadata.name").is_some_and(|name| name == c"default");
    if !is_default {
        return;
    }
    let proxy = pw_registry_bind(
        watcher.registry,
        id,
        PW_TYPE_INTERFACE_METADATA.as_ptr(),
        PW_VERSION_METADATA,
    );
    if !proxy.is_null() {
        watcher.metadata_global_id.store(id, Ordering::Release);
        watcher.metadata.store(proxy, Ordering::Release);
        let _ =
            pw_metadata_add_listener(proxy, watcher.metadata_hook.get(), &METADATA_EVENTS, data);
    }
}

unsafe extern "C" fn on_watcher_registry_global_remove(data: *mut c_void, id: u32) {
    if data.is_null() {
        return;
    }
    let watcher = &*(data as *const MetadataWatcher);
    if watcher.metadata_global_id.load(Ordering::Acquire) != id {
        return;
    }
    watcher
        .metadata_global_id
        .store(PW_ID_ANY, Ordering::Release);
    (*watcher.metadata_hook.get()).remove();
    let proxy = watcher.metadata.swap(ptr::null_mut(), Ordering::AcqRel);
    if !proxy.is_null() {
        (watcher.api.proxy_destroy)(proxy);
    }
    if let Ok(mut guard) = watcher.current_default.lock() {
        *guard = None;
    }
}

unsafe extern "C" fn on_watcher_metadata_property(
    data: *mut c_void,
    subject: u32,
    key: *const c_char,
    _val_type: *const c_char,
    value: *const c_char,
) -> c_int {
    if data.is_null() || subject != 0 {
        return 0;
    }
    let watcher = &*(data as *const MetadataWatcher);
    if key.is_null() {
        // PipeWire sends `key == NULL` when all properties for `subject` are cleared.
        if let Ok(mut guard) = watcher.current_default.lock() {
            *guard = None;
        }
        return 0;
    }
    if CStr::from_ptr(key).to_bytes() != PW_METADATA_DEFAULT_SOURCE_KEY.as_bytes() {
        return 0;
    }
    let parsed = if value.is_null() {
        None
    } else {
        CStr::from_ptr(value)
            .to_str()
            .ok()
            .and_then(parse_pw_metadata_node_json)
    };
    if let Ok(mut guard) = watcher.current_default.lock() {
        *guard = parsed;
    }
    0
}

static RECONCILE_CORE_EVENTS: PwCoreEvents = PwCoreEvents {
    version: PW_VERSION_CORE_EVENTS,
    info: None,
    done: Some(on_watcher_core_done),
    ping: None,
    error: None,
    remove_id: None,
    bound_id: None,
    add_mem: None,
    remove_mem: None,
    bound_props: None,
};

static RECONCILE_REGISTRY_EVENTS: PwRegistryEvents = PwRegistryEvents {
    version: PW_VERSION_REGISTRY_EVENTS,
    global: Some(on_watcher_registry_global),
    global_remove: Some(on_watcher_registry_global_remove),
};

static METADATA_EVENTS: PwMetadataEvents = PwMetadataEvents {
    version: PW_VERSION_METADATA_EVENTS,
    property: Some(on_watcher_metadata_property),
};

// ---- RT stream callback state ----

struct RtAudioBox {
    gate: RtAudioGate,
    source: Box<dyn VirtualMicSource>,
}

struct PwStreamState {
    api: &'static PwApi,
    stream: *mut c_void,
    shared: Arc<RtAudioShared>,
    format: AtomicU8,
    stream_error: AtomicBool,
    /// Wait-free atomic trylock guarding `rt_audio` between PipeWire's RT `on_process` callback
    /// and the lightweight suspended-node drain monitor thread. `on_process` NEVER spins or blocks.
    source_busy: AtomicBool,
    rt_audio: UnsafeCell<RtAudioBox>,
    stream_hook: UnsafeCell<SpaHook>,
}

// SAFETY: `rt_audio` is exclusively accessed under wait-free `source_busy` CAS mutual exclusion,
// and `stream` is only used on PipeWire's RT thread inside `on_process`.
unsafe impl Send for PwStreamState {}
unsafe impl Sync for PwStreamState {}

unsafe extern "C" fn on_stream_state_changed(
    data: *mut c_void,
    _old: c_int,
    state: c_int,
    _error: *const c_char,
) {
    if data.is_null() {
        return;
    }
    let st = &*(data as *const PwStreamState);
    if state == PW_STREAM_STATE_ERROR {
        st.stream_error.store(true, Ordering::Release);
        st.shared.set_streaming(false);
    } else {
        st.shared.set_streaming(state == PW_STREAM_STATE_STREAMING);
    }
}

unsafe extern "C" fn on_stream_param_changed(data: *mut c_void, id: u32, param: *const c_void) {
    if data.is_null() || param.is_null() || id != SPA_PARAM_FORMAT {
        return;
    }
    let st = &*(data as *const PwStreamState);
    // Read outer `struct spa_pod { size: u32, type: u32 }` to determine slice length.
    let hdr = std::slice::from_raw_parts(param.cast::<u8>(), 8);
    let pod_size = u32::from_ne_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
    if pod_size > 4096 {
        return;
    }
    let pod_bytes = std::slice::from_raw_parts(param.cast::<u8>(), 8 + pod_size);
    if let Some(fmt) = parse_negotiated_audio_format(pod_bytes) {
        let tag = match fmt {
            PipeWireSampleFormat::F32Le => FMT_F32_LE,
            PipeWireSampleFormat::S16Le => FMT_S16_LE,
        };
        st.format.store(tag, Ordering::Release);
    }
}

/// Real-time PipeWire audio callback (`PW_STREAM_FLAG_RT_PROCESS`).
///
/// Strictly lock-free, allocation-free, and panic-free: pulls exact requested frames from
/// `VirtualMicSource` (or writes exact `0.0f` / `0i16` zeros on mute/underrun/contention).
unsafe extern "C" fn on_stream_process(data: *mut c_void) {
    if data.is_null() {
        return;
    }
    let st = &*(data as *const PwStreamState);
    let stream = st.stream;
    if stream.is_null() {
        return;
    }
    let pw_buf = (st.api.stream_dequeue_buffer)(stream);
    if pw_buf.is_null() {
        return;
    }
    let spa_buf = (*pw_buf).buffer;
    if spa_buf.is_null() || (*spa_buf).n_datas == 0 || (*spa_buf).datas.is_null() {
        let _ = (st.api.stream_queue_buffer)(stream, pw_buf);
        return;
    }
    let spa_data = &mut *(*spa_buf).datas;
    if spa_data.data.is_null() || spa_data.chunk.is_null() || spa_data.maxsize == 0 {
        let _ = (st.api.stream_queue_buffer)(stream, pw_buf);
        return;
    }

    let fmt = match st.format.load(Ordering::Acquire) {
        FMT_S16_LE => PipeWireSampleFormat::S16Le,
        _ => PipeWireSampleFormat::F32Le,
    };
    let bps = fmt.bytes_per_sample();
    let max_frames = (spa_data.maxsize as usize) / bps;
    if max_frames == 0 {
        let _ = (st.api.stream_queue_buffer)(stream, pw_buf);
        return;
    }
    let requested = if st.api.supports_buffer_requested {
        // SAFETY: PipeWire >= 0.3.50 populates `pw_buffer.requested` at offset 24.
        (*pw_buf).requested as usize
    } else {
        0
    };
    let frames = if requested > 0 {
        requested.min(max_frames)
    } else {
        FRAME_10MS_SAMPLES.min(max_frames)
    };
    let now_us = monotonic_us();

    // Wait-free try-acquire: NEVER spin or block on the RT thread.
    let aligned = (spa_data.data as usize).is_multiple_of(bps);
    if aligned
        && st
            .source_busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    {
        let rt_box = &mut *st.rt_audio.get();
        match fmt {
            PipeWireSampleFormat::F32Le => {
                // SAFETY: PipeWire maps `spa_data.data` with at least `frames * 4` writable bytes,
                // verified 4-byte aligned above.
                let out = std::slice::from_raw_parts_mut(spa_data.data.cast::<f32>(), frames);
                rt_box
                    .gate
                    .fill_f32(&st.shared, &mut *rt_box.source, out, now_us);
            }
            PipeWireSampleFormat::S16Le => {
                // SAFETY: PipeWire maps `spa_data.data` with at least `frames * 2` writable bytes,
                // verified 2-byte aligned above.
                let out = std::slice::from_raw_parts_mut(spa_data.data.cast::<i16>(), frames);
                rt_box
                    .gate
                    .fill_s16(&st.shared, &mut *rt_box.source, out, now_us);
            }
        }
        st.source_busy.store(false, Ordering::Release);
    } else {
        // Rare transition while monitor drained a paused node: output exact digital zeros.
        ptr::write_bytes(spa_data.data.cast::<u8>(), 0, frames * bps);
        st.shared.note_underrun();
        st.shared.note_process(now_us, frames as u64);
    }

    let chunk = &mut *spa_data.chunk;
    chunk.offset = 0;
    chunk.stride = bps as i32;
    chunk.size = (frames * bps) as u32;
    chunk.flags = 0;
    (*pw_buf).size = frames as u64;

    let _ = (st.api.stream_queue_buffer)(stream, pw_buf);
}

static STREAM_EVENTS: PwStreamEvents = PwStreamEvents {
    version: PW_VERSION_STREAM_EVENTS,
    destroy: None,
    state_changed: Some(on_stream_state_changed),
    control_info: None,
    io_changed: None,
    param_changed: Some(on_stream_param_changed),
    add_buffer: None,
    remove_buffer: None,
    process: Some(on_stream_process),
    drained: None,
    command: None,
    trigger_done: None,
};

/// Active PipeWire virtual microphone instance.
pub(super) struct PipeWireMic {
    api: &'static PwApi,
    tloop: *mut c_void,
    context: *mut c_void,
    core: *mut c_void,
    stream: *mut c_void,
    watcher: *mut MetadataWatcher,
    stream_state: Arc<PwStreamState>,
    drain_stop: Arc<AtomicBool>,
    drain_thread: Option<JoinHandle<()>>,
    auto_switch_default: bool,
    runtime_dir: PathBuf,
    saved_default: Option<DefaultSourceState>,
}

// SAFETY: `PipeWireMic` controls its PipeWire objects strictly under `pw_thread_loop_lock`,
// and only one owner holds `&mut PipeWireMic` at a time.
unsafe impl Send for PipeWireMic {}

impl PipeWireMic {
    pub(super) fn open(
        source: Box<dyn VirtualMicSource>,
        config: VirtualMicConfig,
    ) -> Result<Self, (Box<dyn VirtualMicSource>, VirtualMicConfig, VirtualMicError)> {
        let api = match PwApi::get() {
            Ok(api) => api,
            Err(msg) => return Err((source, config, VirtualMicError::LibraryUnavailable(msg))),
        };
        let runtime_dir = resolve_runtime_dir(&config);

        // SAFETY: constructs the PipeWire thread loop, context, core, metadata watcher, and
        // Audio/Source stream; cleans up every partial handle on error.
        unsafe {
            let tloop = (api.thread_loop_new)(c"rdx-mic-pw".as_ptr(), ptr::null());
            if tloop.is_null() {
                return Err((source, config, VirtualMicError::ThreadFailed));
            }
            (api.thread_loop_lock)(tloop);
            if (api.thread_loop_start)(tloop) < 0 {
                (api.thread_loop_unlock)(tloop);
                (api.thread_loop_destroy)(tloop);
                return Err((source, config, VirtualMicError::ThreadFailed));
            }
            let context = (api.context_new)((api.thread_loop_get_loop)(tloop), ptr::null_mut(), 0);
            if context.is_null() {
                (api.thread_loop_unlock)(tloop);
                (api.thread_loop_stop)(tloop);
                (api.thread_loop_destroy)(tloop);
                return Err((
                    source,
                    config,
                    VirtualMicError::ServerUnavailable("failed to allocate PipeWire context"),
                ));
            }
            let core = (api.context_connect)(context, ptr::null_mut(), 0);
            if core.is_null() {
                (api.context_destroy)(context);
                (api.thread_loop_unlock)(tloop);
                (api.thread_loop_stop)(tloop);
                (api.thread_loop_destroy)(tloop);
                return Err((
                    source,
                    config,
                    VirtualMicError::ServerUnavailable("PipeWire daemon is not running"),
                ));
            }

            let watcher = Box::into_raw(Box::new(MetadataWatcher::new(api, tloop)));
            let registry = pw_core_get_registry(core);
            if !registry.is_null() {
                (*watcher).registry = registry;
                let _ = pw_core_add_listener(
                    core,
                    (*watcher).core_hook.get(),
                    &RECONCILE_CORE_EVENTS,
                    watcher.cast(),
                );
                let _ = pw_registry_add_listener(
                    registry,
                    (*watcher).registry_hook.get(),
                    &RECONCILE_REGISTRY_EVENTS,
                    watcher.cast(),
                );
                (*watcher).sync_locked(core);
                (*watcher).sync_locked(core);
            }

            // Build `pw_properties` via non-variadic `pw_properties_new_dict`.
            let props_pairs = pipewire_stream_properties(&config);
            let mut c_pairs: Vec<(CString, CString)> = Vec::with_capacity(props_pairs.len());
            for (k, v) in props_pairs {
                if let (Ok(ck), Ok(cv)) = (CString::new(k), CString::new(v)) {
                    c_pairs.push((ck, cv));
                }
            }
            let items: Vec<SpaDictItem> = c_pairs
                .iter()
                .map(|(k, v)| SpaDictItem {
                    key: k.as_ptr(),
                    value: v.as_ptr(),
                })
                .collect();
            let dict = SpaDict {
                flags: 0,
                n_items: items.len() as u32,
                items: items.as_ptr(),
            };
            let props = (api.properties_new_dict)(&dict);
            let stream_name = CString::new(config.description.as_str())
                .unwrap_or_else(|_| c"RDX Microphone".into());
            // `pw_stream_new` takes ownership of `props`.
            let stream = (api.stream_new)(core, stream_name.as_ptr(), props);
            if stream.is_null() {
                (*watcher).cleanup_locked();
                let _ = (api.core_disconnect)(core);
                (api.context_destroy)(context);
                (api.thread_loop_unlock)(tloop);
                (api.thread_loop_stop)(tloop);
                (api.thread_loop_destroy)(tloop);
                drop(Box::from_raw(watcher));
                return Err((
                    source,
                    config,
                    VirtualMicError::StreamFailed("pw_stream_new returned null"),
                ));
            }

            let shared = Arc::new(RtAudioShared::new());
            let stream_state = Arc::new(PwStreamState {
                api,
                stream,
                shared,
                format: AtomicU8::new(FMT_F32_LE),
                stream_error: AtomicBool::new(false),
                source_busy: AtomicBool::new(false),
                rt_audio: UnsafeCell::new(RtAudioBox {
                    gate: RtAudioGate::new(),
                    source,
                }),
                stream_hook: UnsafeCell::new(SpaHook::zeroed()),
            });

            // `stream_state` is heap-allocated behind `Arc` and stays pinned for the entire
            // lifetime of `pw_stream`. Register listener before connecting.
            let state_ptr = Arc::as_ptr(&stream_state) as *mut c_void;
            (api.stream_add_listener)(
                stream,
                stream_state.stream_hook.get(),
                &STREAM_EVENTS,
                state_ptr,
            );

            let format_pod = SpaAudioEnumFormatPod::build(config.sample_rate, config.channels);
            let mut param_ptr = format_pod.as_pod_ptr();
            let rc = (api.stream_connect)(
                stream,
                PW_DIRECTION_OUTPUT,
                PW_ID_ANY,
                PW_VIRTUAL_MIC_STREAM_FLAGS,
                &mut param_ptr,
                1,
            );
            let connect_failed = if rc < 0 {
                Some("pw_stream_connect failed")
            } else {
                (*watcher).sync_locked(core);
                stream_state
                    .stream_error
                    .load(Ordering::Acquire)
                    .then_some("PipeWire stream entered error state during connect")
            };
            if let Some(reason) = connect_failed {
                (*stream_state.stream_hook.get()).remove();
                if rc >= 0 {
                    let _ = (api.stream_disconnect)(stream);
                }
                (api.stream_destroy)(stream);
                (*watcher).cleanup_locked();
                let _ = (api.core_disconnect)(core);
                (api.context_destroy)(context);
                (api.thread_loop_unlock)(tloop);
                (api.thread_loop_stop)(tloop);
                (api.thread_loop_destroy)(tloop);
                drop(Box::from_raw(watcher));
                let recovered = Arc::into_inner(stream_state)
                    .expect("no other threads hold stream_state after thread loop stop")
                    .rt_audio
                    .into_inner()
                    .source;
                return Err((recovered, config, VirtualMicError::StreamFailed(reason)));
            }
            (api.thread_loop_unlock)(tloop);

            // Spawn lightweight suspended-node drain monitor thread.
            let drain_stop = Arc::new(AtomicBool::new(false));
            let monitor_stop = Arc::clone(&drain_stop);
            let monitor_state = Arc::clone(&stream_state);
            let drain_thread = thread::Builder::new()
                .name("rdx-mic-drain".into())
                .spawn(move || run_suspended_drain(&monitor_state, &monitor_stop))
                .ok();

            Ok(Self {
                api,
                tloop,
                context,
                core,
                stream,
                watcher,
                stream_state,
                drain_stop,
                drain_thread,
                auto_switch_default: config.auto_switch_default,
                runtime_dir,
                saved_default: None,
            })
        }
    }

    pub(super) fn set_active(&mut self, active: bool) -> Result<(), VirtualMicError> {
        if active && self.stream_state.stream_error.load(Ordering::Acquire) {
            self.stream_state.shared.set_active(false);
            return Err(VirtualMicError::StreamFailed(
                "PipeWire stream entered error state",
            ));
        }
        self.stream_state.shared.set_active(active);
        if active && self.auto_switch_default && self.saved_default.is_none() {
            // SAFETY: acquires PipeWire thread loop lock while reading/setting runtime metadata.
            unsafe {
                (self.api.thread_loop_lock)(self.tloop);
                let prev = (*self.watcher)
                    .current_default_source()
                    .filter(|p| p != VIRTUAL_MIC_NODE_NAME)
                    .or_else(|| {
                        read_default_source_state(&self.runtime_dir)
                            .and_then(|s| s.previous_default_source)
                            .filter(|p| p != VIRTUAL_MIC_NODE_NAME)
                    });
                let state = DefaultSourceState {
                    backend: VirtualMicBackendKind::PipeWire,
                    previous_default_source: prev,
                    virtual_source_name: VIRTUAL_MIC_NODE_NAME.into(),
                    host_pid: std::process::id(),
                    host_start_time_ticks: current_proc_start_time_ticks(),
                };
                if write_default_source_state(&self.runtime_dir, &state).is_ok() {
                    let switched = format_pw_metadata_node_json(VIRTUAL_MIC_NODE_NAME)
                        .is_some_and(|json| (*self.watcher).set_default_source_locked(Some(&json)));
                    if switched {
                        (*self.watcher).sync_locked(self.core);
                        self.stream_state.shared.set_default_switched(true);
                        self.saved_default = Some(state);
                    } else {
                        clear_default_source_state(&self.runtime_dir);
                    }
                }
                (self.api.thread_loop_unlock)(self.tloop);
            }
        }
        Ok(())
    }

    pub(super) fn stats(&self) -> VirtualMicSinkStats {
        self.stream_state.shared.stats()
    }

    pub(super) fn close(mut self) {
        self.teardown();
    }

    fn teardown(&mut self) {
        if self.tloop.is_null() {
            return;
        }
        // Ramp to exact 0.0f silence first while streaming if active.
        let was_active = self.stream_state.shared.is_active();
        self.stream_state.shared.set_active(false);
        if was_active && self.stream_state.shared.is_streaming() {
            thread::sleep(Duration::from_millis(15));
        }

        // Stop suspended-node monitor BEFORE tearing down PipeWire (never holds pw_thread_loop_lock).
        self.drain_stop.store(true, Ordering::Release);
        if let Some(handle) = self.drain_thread.take() {
            let _ = handle.join();
        }

        // SAFETY: tears down metadata override, stream, registry, core, context, and thread loop
        // in strict PipeWire order so zero callbacks fire after `stream_state` or `watcher` drops.
        unsafe {
            (self.api.thread_loop_lock)(self.tloop);

            if let Some(saved) = self.saved_default.take() {
                let current = (*self.watcher).current_default_source();
                match decide_default_restore(
                    saved.previous_default_source.as_deref(),
                    &saved.virtual_source_name,
                    current.as_deref(),
                ) {
                    RestoreDecision::RestoreTo(prev) => {
                        if let Some(json) = format_pw_metadata_node_json(&prev) {
                            (*self.watcher).set_default_source_locked(Some(&json));
                            (*self.watcher).sync_locked(self.core);
                        }
                    }
                    RestoreDecision::ClearOverride => {
                        (*self.watcher).set_default_source_locked(None);
                        (*self.watcher).sync_locked(self.core);
                    }
                    RestoreDecision::KeepCurrent => {}
                }
                self.stream_state.shared.set_default_switched(false);
                clear_default_source_state(&self.runtime_dir);
            }

            (*self.stream_state.stream_hook.get()).remove();
            if !self.stream.is_null() {
                let _ = (self.api.stream_disconnect)(self.stream);
                (self.api.stream_destroy)(self.stream);
                self.stream = ptr::null_mut();
            }
            (*self.watcher).cleanup_locked();
            if !self.core.is_null() {
                let _ = (self.api.core_disconnect)(self.core);
                self.core = ptr::null_mut();
            }
            if !self.context.is_null() {
                (self.api.context_destroy)(self.context);
                self.context = ptr::null_mut();
            }
            (self.api.thread_loop_unlock)(self.tloop);
            (self.api.thread_loop_stop)(self.tloop);
            (self.api.thread_loop_destroy)(self.tloop);
            self.tloop = ptr::null_mut();

            if !self.watcher.is_null() {
                drop(Box::from_raw(self.watcher));
                self.watcher = ptr::null_mut();
            }
        }
    }
}

impl Drop for PipeWireMic {
    fn drop(&mut self) {
        self.teardown();
    }
}

/// Non-RT monitor draining stale queued frames while PipeWire has suspended the node (no Linux
/// app recording) so opening an app mid-session never replays stale speech.
fn run_suspended_drain(state: &PwStreamState, stop: &AtomicBool) {
    let mut tracker = SuspendedDrainTracker::new();
    while !stop.load(Ordering::Acquire) {
        thread::sleep(DRAIN_POLL_INTERVAL);
        if stop.load(Ordering::Acquire) {
            break;
        }
        let now_us = monotonic_us();
        if tracker.should_drain(&state.shared, now_us)
            && state
                .source_busy
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
        {
            // SAFETY: exclusive access granted by `source_busy` CAS.
            unsafe {
                let rt_box = &mut *state.rt_audio.get();
                rt_box.source.drain_suspended(now_us);
            }
            state.source_busy.store(false, Ordering::Release);
            state.shared.note_suspended_drain();
        }
    }
}
