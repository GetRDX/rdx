//! Recording the default output's monitor through `libpulse.so.0`, opened at run time.
//!
//! One thread owns the library's main loop, its context and its stream. It runs the loop in
//! turns of at most 20 ms, so a stop is seen within one turn, takes what the stream holds, and
//! fills silence while a monitor whose output went idle gives nothing.

use crate::blocks::BlockAssembler;
use crate::{SoundError, SoundSink};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How long one turn of the main loop may wait, in microseconds (matches 10 ms capture blocks).
const TURN_US: c_int = 10_000;
/// How long the server has to accept the client and the stream.
const OPEN_LIMIT: Duration = Duration::from_secs(5);
/// The device name the server resolves to its default output's monitor.
const DEFAULT_MONITOR: &CStr = c"@DEFAULT_MONITOR@";

const PA_SAMPLE_S16LE: c_int = 3;
const PA_CONTEXT_READY: c_int = 4;
const PA_CONTEXT_FAILED: c_int = 5;
const PA_CONTEXT_TERMINATED: c_int = 6;
const PA_STREAM_READY: c_int = 2;
const PA_STREAM_FAILED: c_int = 3;
const PA_STREAM_TERMINATED: c_int = 4;
const PA_STREAM_ADJUST_LATENCY: c_int = 0x2000;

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

type MainloopNew = unsafe extern "C" fn() -> *mut c_void;
type MainloopGetApi = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type MainloopStep = unsafe extern "C" fn(*mut c_void) -> c_int;
type MainloopPrepare = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type MainloopFree = unsafe extern "C" fn(*mut c_void);
type ContextNew = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
type ContextConnect =
    unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *const c_void) -> c_int;
type ContextState = unsafe extern "C" fn(*mut c_void) -> c_int;
type Release = unsafe extern "C" fn(*mut c_void);
type StreamNew = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *const SampleSpec,
    *const c_void,
) -> *mut c_void;
type StreamConnectRecord =
    unsafe extern "C" fn(*mut c_void, *const c_char, *const BufferAttr, c_int) -> c_int;
type StreamState = unsafe extern "C" fn(*mut c_void) -> c_int;
type StreamPeek = unsafe extern "C" fn(*mut c_void, *mut *const c_void, *mut usize) -> c_int;
type StreamDrop = unsafe extern "C" fn(*mut c_void) -> c_int;
type StreamDisconnect = unsafe extern "C" fn(*mut c_void) -> c_int;

/// The library's functions capture uses. The library stays open while they are held.
struct Api {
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
    stream_new: StreamNew,
    stream_connect_record: StreamConnectRecord,
    stream_get_state: StreamState,
    stream_peek: StreamPeek,
    stream_drop: StreamDrop,
    stream_disconnect: StreamDisconnect,
    stream_unref: Release,
}

impl Api {
    fn open() -> Result<Self, SoundError> {
        // SAFETY: a NUL-terminated name; RTLD_LOCAL keeps its symbols out of the process's
        // global namespace.
        let handle =
            unsafe { libc::dlopen(c"libpulse.so.0".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            return Err(SoundError::Library);
        }
        let symbol = |name: &CStr| {
            // SAFETY: an open handle and a NUL-terminated name.
            let address = unsafe { libc::dlsym(handle, name.as_ptr()) };
            (!address.is_null())
                .then_some(address)
                .ok_or(SoundError::Library)
        };
        macro_rules! take {
            ($name:literal, $kind:ty) => {
                // SAFETY: a non-null address of the named function, read as the pointer type
                // of its C declaration.
                unsafe { std::mem::transmute::<*mut c_void, $kind>(symbol($name)?) }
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
                stream_new: take!(c"pa_stream_new", StreamNew),
                stream_connect_record: take!(c"pa_stream_connect_record", StreamConnectRecord),
                stream_get_state: take!(c"pa_stream_get_state", StreamState),
                stream_peek: take!(c"pa_stream_peek", StreamPeek),
                stream_drop: take!(c"pa_stream_drop", StreamDrop),
                stream_disconnect: take!(c"pa_stream_disconnect", StreamDisconnect),
                stream_unref: take!(c"pa_stream_unref", Release),
            })
        })();
        if api.is_err() {
            // SAFETY: the handle opened above, of which nothing is kept.
            unsafe { libc::dlclose(handle) };
        }
        api
    }
}

impl Drop for Api {
    fn drop(&mut self) {
        // SAFETY: the handle `open` opened; nothing taken from it outlives the API.
        unsafe { libc::dlclose(self.handle) };
    }
}

/// A connected recording stream with its context and main loop, released in order on drop.
struct Recording {
    api: Api,
    mainloop: *mut c_void,
    context: *mut c_void,
    stream: *mut c_void,
}

impl Recording {
    /// Connects to the server and records its default output's monitor, waiting at most
    /// `OPEN_LIMIT` for both to be ready.
    fn open(api: Api) -> Result<Self, SoundError> {
        // SAFETY: the library's own constructor.
        let mainloop = unsafe { (api.mainloop_new)() };
        if mainloop.is_null() {
            return Err(SoundError::Server);
        }
        let mut recording = Self {
            api,
            mainloop,
            context: ptr::null_mut(),
            stream: ptr::null_mut(),
        };
        let api = &recording.api;
        // SAFETY: a live main loop and a NUL-terminated name.
        let context =
            unsafe { (api.context_new)((api.mainloop_get_api)(mainloop), c"RDX".as_ptr()) };
        if context.is_null() {
            return Err(SoundError::Server);
        }
        recording.context = context;
        // SAFETY: a new context; the default server, no flags, no spawn API.
        if unsafe { (api.context_connect)(context, ptr::null(), 0, ptr::null()) } < 0 {
            return Err(SoundError::Server);
        }
        let deadline = Instant::now() + OPEN_LIMIT;
        loop {
            // SAFETY: a live context.
            match unsafe { (recording.api.context_get_state)(context) } {
                PA_CONTEXT_READY => break,
                PA_CONTEXT_FAILED | PA_CONTEXT_TERMINATED => return Err(SoundError::Server),
                _ if Instant::now() >= deadline => return Err(SoundError::Timeout),
                _ => recording.turn()?,
            }
        }
        let spec = SampleSpec {
            format: PA_SAMPLE_S16LE,
            rate: 48_000,
            channels: 2,
        };
        // 10 ms a fragment (48 kHz * 2 ch * 2 bytes * 0.010 s = 1,920 bytes), so a block is handed
        // on about when it ends.
        let attr = BufferAttr {
            maxlength: u32::MAX,
            tlength: u32::MAX,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: 1_920,
        };
        let api = &recording.api;
        // SAFETY: a ready context, a NUL-terminated name and a valid spec; the default map.
        let stream =
            unsafe { (api.stream_new)(context, c"System sound".as_ptr(), &spec, ptr::null()) };
        if stream.is_null() {
            return Err(SoundError::Stream);
        }
        recording.stream = stream;
        // SAFETY: a new stream, a NUL-terminated device name and a valid attribute record.
        let connected = unsafe {
            (api.stream_connect_record)(
                stream,
                DEFAULT_MONITOR.as_ptr(),
                &attr,
                PA_STREAM_ADJUST_LATENCY,
            )
        };
        if connected < 0 {
            return Err(SoundError::Stream);
        }
        loop {
            // SAFETY: a live stream.
            match unsafe { (recording.api.stream_get_state)(stream) } {
                PA_STREAM_READY => return Ok(recording),
                PA_STREAM_FAILED | PA_STREAM_TERMINATED => return Err(SoundError::Stream),
                _ if Instant::now() >= deadline => return Err(SoundError::Timeout),
                _ => recording.turn()?,
            }
        }
    }

    /// One turn of the main loop: waits at most `TURN_US` for the server, then dispatches.
    fn turn(&mut self) -> Result<(), SoundError> {
        // SAFETY: a live main loop, run only on this thread.
        if unsafe { (self.api.mainloop_prepare)(self.mainloop, TURN_US) } < 0 {
            return Err(SoundError::Lost);
        }
        // SAFETY: as above, after the prepare: waits at most the time it set.
        if unsafe { (self.api.mainloop_poll)(self.mainloop) } < 0 {
            return Err(SoundError::Lost);
        }
        // SAFETY: as above, after the poll.
        let dispatched = unsafe { (self.api.mainloop_dispatch)(self.mainloop) };
        (dispatched >= 0).then_some(()).ok_or(SoundError::Lost)
    }

    /// Whether the context and the stream still run.
    fn is_ready(&self) -> bool {
        // SAFETY: a live context and stream.
        unsafe {
            (self.api.context_get_state)(self.context) == PA_CONTEXT_READY
                && (self.api.stream_get_state)(self.stream) == PA_STREAM_READY
        }
    }

    /// Hands every fragment the stream holds to `take`, and drops it after.
    fn drain(&mut self, mut take: impl FnMut(&[u8])) -> Result<(), SoundError> {
        loop {
            let mut data: *const c_void = ptr::null();
            let mut length: usize = 0;
            // SAFETY: a ready stream and two places for its answer.
            if unsafe { (self.api.stream_peek)(self.stream, &mut data, &mut length) } < 0 {
                return Err(SoundError::Lost);
            }
            if length == 0 {
                return Ok(());
            }
            if !data.is_null() {
                // SAFETY: the server's fragment of `length` bytes, valid until the drop below.
                take(unsafe { std::slice::from_raw_parts(data.cast::<u8>(), length) });
            }
            // A hole (no data, a length) is dropped as a fragment is.
            // SAFETY: a fragment was peeked above.
            if unsafe { (self.api.stream_drop)(self.stream) } < 0 {
                return Err(SoundError::Lost);
            }
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        // SAFETY: each pointer is released once, in the order the library asks: the stream,
        // then the context, then the loop, all on this thread.
        unsafe {
            if !self.stream.is_null() {
                (self.api.stream_disconnect)(self.stream);
                (self.api.stream_unref)(self.stream);
            }
            if !self.context.is_null() {
                (self.api.context_disconnect)(self.context);
                (self.api.context_unref)(self.context);
            }
            (self.api.mainloop_free)(self.mainloop);
        }
    }
}

/// The default output's monitor, recorded on a thread of its own until dropped.
pub struct MonitorCapture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MonitorCapture {
    /// Opens capture and returns once it records, or with why it could not open. `clock` is
    /// the clock blocks are stamped on, in microseconds.
    pub fn start(sink: impl SoundSink, clock: fn() -> i64) -> Result<Self, SoundError> {
        let stop = Arc::new(AtomicBool::new(false));
        let (opened_in, opened) = mpsc::sync_channel(1);
        let thread_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("rdx-sound-capture".into())
            .spawn(move || run(sink, clock, &thread_stop, &opened_in))
            .map_err(|_| SoundError::Thread)?;
        let mut capture = Self {
            stop,
            thread: Some(thread),
        };
        match opened.recv_timeout(OPEN_LIMIT + Duration::from_secs(1)) {
            Ok(Ok(())) => Ok(capture),
            Ok(Err(error)) => {
                capture.stop();
                Err(error)
            }
            Err(_) => {
                capture.stop.store(true, Ordering::Release);
                // A thread still opening is let go of; it ends at its own limit.
                capture.thread = None;
                Err(SoundError::Timeout)
            }
        }
    }

    /// Stops capture and waits for its thread, which sees the stop within one turn.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for MonitorCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run(
    mut sink: impl SoundSink,
    clock: fn() -> i64,
    stop: &AtomicBool,
    opened: &mpsc::SyncSender<Result<(), SoundError>>,
) {
    let recording = Api::open().and_then(Recording::open);
    let mut recording = match recording {
        Ok(recording) => {
            let _ = opened.send(Ok(()));
            recording
        }
        Err(error) => {
            let _ = opened.send(Err(error));
            return;
        }
    };
    let mut assembler = BlockAssembler::default();
    while !stop.load(Ordering::Acquire) {
        let turned = recording.turn().and_then(|()| {
            if !recording.is_ready() {
                return Err(SoundError::Lost);
            }
            let mut heard = false;
            recording.drain(|bytes| {
                heard = true;
                assembler.push(bytes, clock(), |block, at| sink.block(block, at));
            })?;
            if !heard {
                assembler.idle(clock(), |block, at| sink.block(block, at));
            }
            Ok(())
        });
        if let Err(error) = turned {
            if !stop.load(Ordering::Acquire) {
                sink.failed(error);
            }
            return;
        }
    }
}

/// A probe for the host as it starts: whether capture opens here, opened once and let go of.
pub fn can_capture(clock: fn() -> i64) -> bool {
    struct Discard;
    impl SoundSink for Discard {
        fn block(&mut self, _: &[i16; crate::BLOCK_SAMPLES], _: i64) {}
        fn failed(&mut self, _: SoundError) {}
    }
    MonitorCapture::start(Discard, clock).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn now_us() -> i64 {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: a valid clock and place for its answer.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) };
        time.tv_sec * 1_000_000 + time.tv_nsec / 1_000
    }

    #[derive(Clone, Default)]
    struct Kept(Arc<Mutex<(Vec<i64>, Option<SoundError>)>>);

    impl SoundSink for Kept {
        fn block(&mut self, _: &[i16; crate::BLOCK_SAMPLES], at: i64) {
            self.0.lock().unwrap().0.push(at);
        }
        fn failed(&mut self, error: SoundError) {
            self.0.lock().unwrap().1 = Some(error);
        }
    }

    /// Runs only where a sound server answers (`RDX_SOUND_TEST=1`): capture opens, hands on
    /// blocks in increasing time, none ahead of the clock, and stops within a turn.
    #[test]
    fn capture_records_the_monitor_where_a_server_runs() {
        if std::env::var_os("RDX_SOUND_TEST").is_none() {
            return;
        }
        let kept = Kept::default();
        let mut capture = MonitorCapture::start(kept.clone(), now_us).expect("capture opens");
        std::thread::sleep(Duration::from_millis(1000));
        let stopped_at = Instant::now();
        capture.stop();
        assert!(stopped_at.elapsed() < Duration::from_millis(200));
        let (times, failure) = kept.0.lock().unwrap().clone();
        assert_eq!(failure, None);
        assert!(times.windows(2).all(|pair| pair[0] < pair[1]), "{times:?}");
        assert!(times.iter().all(|at| *at <= now_us()));
        eprintln!(
            "blocks: {}, first to last: {} us",
            times.len(),
            times.last().zip(times.first()).map_or(0, |(l, f)| l - f)
        );
    }
}
