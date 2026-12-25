//! The session's sound output on Linux: an async `pa_stream` over `pa_threaded_mainloop`
//! (`libpulse.so.0`, runtime-`dlopen`ed, zero compile-time LGPL linking), working cleanly on
//! both `pipewire-pulse` and PulseAudio.
//!
//! The `write_cb` renders directly into PulseAudio's `pa_stream_begin_write` buffer via
//! `rdx_viewer_audio_render` (zero allocations, lock-free) stamped with the interpolated stream
//! latency (`pa_stream_get_latency`). The retained C audio port is released strictly after
//! `pa_threaded_mainloop_stop` joins the PulseAudio thread, guaranteeing zero render-after-release.

use std::ffi::{c_int, c_void};
use std::ptr;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use rdx_viewer_core::audio_port::{
    rdx_viewer_audio_render, rdx_viewer_session_release_audio_port, RDX_AUDIO_CHANNELS,
    RDX_AUDIO_SAMPLE_RATE,
};
use rdx_viewer_core::facade::AudioOutputState;
use rdx_viewer_core::frame_sink::{now_us, RdxViewerSession};

use super::pulse::{
    context_state_cb, stream_state_cb, BufferAttr, ContextCbData, PulseApi, SampleSpec, StateWait,
    StreamCbData, PA_CONTEXT_FAILED, PA_CONTEXT_READY, PA_CONTEXT_TERMINATED, PA_SAMPLE_FLOAT32LE,
    PA_SEEK_RELATIVE, PA_STREAM_ADJUST_LATENCY, PA_STREAM_AUTO_TIMING_UPDATE, PA_STREAM_FAILED,
    PA_STREAM_INTERPOLATE_TIMING, PA_STREAM_READY, PA_STREAM_TERMINATED,
};

/// Minimum request chunk: 5 ms (matches tight PipeWire/PulseAudio quantum).
const CHUNK_FRAMES: usize = RDX_AUDIO_SAMPLE_RATE as usize / 200;
/// Target server buffer: 15 ms so playout delay remains owned by `rdx-viewer-core`.
const TARGET_FRAMES: usize = RDX_AUDIO_SAMPLE_RATE as usize * 15 / 1000;
const BYTES_PER_FRAME: usize = RDX_AUDIO_CHANNELS as usize * std::mem::size_of::<f32>();
/// How long the controller thread waits before reconnecting after a sound server failure.
const RETRY_AFTER: Duration = Duration::from_secs(2);
/// Bounded timeout for connecting to the PulseAudio / PipeWire-Pulse server.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The session's audio output port as owned by the sound thread, released strictly after
/// `pa_threaded_mainloop_stop` guarantees no `write_cb` can run again.
struct HeldPort(u64);

impl Drop for HeldPort {
    fn drop(&mut self) {
        let _ = rdx_viewer_session_release_audio_port(self.0 as usize as *mut RdxViewerSession);
    }
}

/// Running async `libpulse.so.0` sound output. Dropping or calling [`Self::stop`] wakes the
/// controller thread immediately without blocking the GTK UI thread.
pub struct SoundOutput {
    wait: Arc<StateWait>,
    worker: Option<JoinHandle<()>>,
}

impl SoundOutput {
    pub fn start(
        port: u64,
        said: impl Fn(AudioOutputState) + Send + 'static,
    ) -> std::io::Result<SoundOutput> {
        let port = HeldPort(port);
        let wait = Arc::new(StateWait::default());
        let theirs = Arc::clone(&wait);
        let worker = std::thread::Builder::new()
            .name("rdx-sound".into())
            .spawn(move || run(port, theirs, &said))?;
        Ok(SoundOutput {
            wait,
            worker: Some(worker),
        })
    }

    pub fn stop(&self) {
        self.wait.stop();
    }
}

impl Drop for SoundOutput {
    fn drop(&mut self) {
        self.stop();
        // Do not join on the GTK UI thread; the controller thread tears down and releases `port`.
        drop(self.worker.take());
    }
}

struct WriteCbData {
    api: Arc<PulseApi>,
    port: u64,
}

unsafe extern "C" fn playback_write_cb(
    stream: *mut c_void,
    mut nbytes: usize,
    userdata: *mut c_void,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if stream.is_null() || userdata.is_null() {
            return;
        }
        // SAFETY: `WriteCbData` and `HeldPort` outlive `pa_threaded_mainloop_stop`.
        let data = unsafe { &*(userdata as *const WriteCbData) };

        while nbytes >= BYTES_PER_FRAME {
            let mut buf_ptr: *mut c_void = ptr::null_mut();
            let mut writable = nbytes - (nbytes % BYTES_PER_FRAME);
            // SAFETY: `stream` is valid inside its own mainloop callback.
            if unsafe { (data.api.stream_begin_write)(stream, &mut buf_ptr, &mut writable) } < 0
                || buf_ptr.is_null()
            {
                break;
            }
            let frames = writable / BYTES_PER_FRAME;
            if frames == 0 {
                unsafe { (data.api.stream_cancel_write)(stream) };
                break;
            }
            let write_bytes = frames * BYTES_PER_FRAME;

            let mut latency_us: u64 = 0;
            let mut negative: c_int = 0;
            let lat_ok =
                unsafe { (data.api.stream_get_latency)(stream, &mut latency_us, &mut negative) }
                    == 0;
            let lat_signed = if lat_ok {
                let us = i64::try_from(latency_us).unwrap_or(0);
                if negative != 0 {
                    -us
                } else {
                    us
                }
            } else {
                0
            };
            let output_time_us = now_us().saturating_add(lat_signed);

            // SAFETY: `buf_ptr` holds `frames` stereo `f32` frames returned by `pa_stream_begin_write`;
            // `data.port` stays retained until after `pa_threaded_mainloop_stop`.
            unsafe {
                rdx_viewer_audio_render(
                    data.port as usize as *mut RdxViewerSession,
                    buf_ptr.cast::<f32>(),
                    u32::try_from(frames).unwrap_or(u32::MAX),
                    output_time_us,
                );
            }

            let written = unsafe {
                (data.api.stream_write)(
                    stream,
                    buf_ptr.cast_const(),
                    write_bytes,
                    None,
                    0,
                    PA_SEEK_RELATIVE,
                )
            };
            if written < 0 {
                break;
            }
            nbytes = nbytes.saturating_sub(write_bytes);
        }
    }));
}

fn run(port: HeldPort, wait: Arc<StateWait>, said: &dyn Fn(AudioOutputState)) {
    let api = PulseApi::open().ok().map(Arc::new);
    let mut last: Option<AudioOutputState> = None;
    let mut say = |state: AudioOutputState| {
        if last != Some(state) {
            last = Some(state);
            said(state);
        }
    };

    while !wait.is_stopping() {
        let Some(api) = api.as_ref() else {
            say(AudioOutputState::Failed);
            if !wait.sleep_or_stop(RETRY_AFTER) {
                break;
            }
            continue;
        };

        let started = run_playback_session(api, port.0, &wait, &mut say);
        if wait.is_stopping() {
            break;
        }
        say(if started {
            AudioOutputState::Stopped
        } else {
            AudioOutputState::Failed
        });
        if !wait.sleep_or_stop(RETRY_AFTER) {
            break;
        }
    }
    // `port` drops here, strictly after every mainloop has been stopped and freed.
    drop(port);
}

/// Runs one async `pa_threaded_mainloop` playback session until stopped or lost.
/// Returns `true` if the stream reached `PA_STREAM_READY` (`AudioOutputState::Started`).
fn run_playback_session(
    api: &Arc<PulseApi>,
    port: u64,
    wait: &Arc<StateWait>,
    say: &mut dyn FnMut(AudioOutputState),
) -> bool {
    wait.reset_connection();
    let ml = unsafe { (api.mainloop_new)() };
    if ml.is_null() {
        return false;
    }
    let ml_api = unsafe { (api.mainloop_get_api)(ml) };
    let ctx = unsafe { (api.context_new)(ml_api, c"RDX".as_ptr()) };
    if ctx.is_null() {
        unsafe { (api.mainloop_free)(ml) };
        return false;
    }

    let ctx_cb = Box::new(ContextCbData {
        api: Arc::clone(api),
        wait: Arc::clone(wait),
    });
    let stream_cb = Box::new(StreamCbData {
        api: Arc::clone(api),
        wait: Arc::clone(wait),
    });
    let write_cb = Box::new(WriteCbData {
        api: Arc::clone(api),
        port,
    });

    unsafe {
        (api.context_set_state_callback)(
            ctx,
            Some(context_state_cb),
            (&*ctx_cb as *const ContextCbData) as *mut c_void,
        );
    }
    if unsafe { (api.mainloop_start)(ml) } < 0 {
        unsafe {
            (api.context_set_state_callback)(ctx, None, ptr::null_mut());
            (api.context_unref)(ctx);
            (api.mainloop_free)(ml);
        }
        return false;
    }

    let mut stream: *mut c_void = ptr::null_mut();
    let mut reached_ready = false;

    unsafe { (api.mainloop_lock)(ml) };
    let ctx_ok = unsafe { (api.context_connect)(ctx, ptr::null(), 0, ptr::null()) } >= 0;
    unsafe { (api.mainloop_unlock)(ml) };

    if ctx_ok {
        let snap = wait.wait_until(CONNECT_TIMEOUT, |s| {
            matches!(
                s.context_state,
                PA_CONTEXT_READY | PA_CONTEXT_FAILED | PA_CONTEXT_TERMINATED
            )
        });
        if !snap.is_stopping && snap.context_state == PA_CONTEXT_READY {
            let spec = SampleSpec {
                format: PA_SAMPLE_FLOAT32LE,
                rate: RDX_AUDIO_SAMPLE_RATE,
                channels: RDX_AUDIO_CHANNELS as u8,
            };
            let chunk_bytes = u32::try_from(CHUNK_FRAMES * BYTES_PER_FRAME).unwrap_or(u32::MAX);
            let target_bytes = u32::try_from(TARGET_FRAMES * BYTES_PER_FRAME).unwrap_or(u32::MAX);
            let attr = BufferAttr {
                maxlength: u32::MAX,
                tlength: target_bytes,
                prebuf: chunk_bytes,
                minreq: chunk_bytes,
                fragsize: u32::MAX,
            };
            let flags = PA_STREAM_INTERPOLATE_TIMING
                | PA_STREAM_AUTO_TIMING_UPDATE
                | PA_STREAM_ADJUST_LATENCY;

            unsafe { (api.mainloop_lock)(ml) };
            stream =
                unsafe { (api.stream_new)(ctx, c"Remote computer".as_ptr(), &spec, ptr::null()) };
            let connected = if !stream.is_null() {
                unsafe {
                    (api.stream_set_state_callback)(
                        stream,
                        Some(stream_state_cb),
                        (&*stream_cb as *const StreamCbData) as *mut c_void,
                    );
                    (api.stream_set_write_callback)(
                        stream,
                        Some(playback_write_cb),
                        (&*write_cb as *const WriteCbData) as *mut c_void,
                    );
                    (api.stream_connect_playback)(
                        stream,
                        ptr::null(),
                        &attr,
                        flags,
                        ptr::null(),
                        ptr::null_mut(),
                    ) >= 0
                }
            } else {
                false
            };
            unsafe { (api.mainloop_unlock)(ml) };

            if connected {
                let s_snap = wait.wait_until(CONNECT_TIMEOUT, |s| {
                    matches!(
                        s.stream_state,
                        PA_STREAM_READY | PA_STREAM_FAILED | PA_STREAM_TERMINATED
                    ) || matches!(s.context_state, PA_CONTEXT_FAILED | PA_CONTEXT_TERMINATED)
                });
                if !s_snap.is_stopping && s_snap.stream_state == PA_STREAM_READY {
                    reached_ready = true;
                    say(AudioOutputState::Started);
                    // Wait until stopped or stream/context drops.
                    loop {
                        let live = wait.wait_until(Duration::from_secs(60), |s| {
                            matches!(s.stream_state, PA_STREAM_FAILED | PA_STREAM_TERMINATED)
                                || matches!(
                                    s.context_state,
                                    PA_CONTEXT_FAILED | PA_CONTEXT_TERMINATED
                                )
                        });
                        if live.is_stopping
                            || matches!(live.stream_state, PA_STREAM_FAILED | PA_STREAM_TERMINATED)
                            || matches!(
                                live.context_state,
                                PA_CONTEXT_FAILED | PA_CONTEXT_TERMINATED
                            )
                        {
                            break;
                        }
                    }
                }
            }
        }
    }

    // Strict teardown order: clear callbacks + disconnect/unref under lock, unlock, stop mainloop
    // (joining PA thread), free mainloop, THEN drop callback boxes.
    unsafe {
        (api.mainloop_lock)(ml);
        if !stream.is_null() {
            (api.stream_set_write_callback)(stream, None, ptr::null_mut());
            (api.stream_set_state_callback)(stream, None, ptr::null_mut());
            let _ = (api.stream_disconnect)(stream);
            (api.stream_unref)(stream);
        }
        (api.context_set_state_callback)(ctx, None, ptr::null_mut());
        (api.context_disconnect)(ctx);
        (api.context_unref)(ctx);
        (api.mainloop_unlock)(ml);
        (api.mainloop_stop)(ml);
        (api.mainloop_free)(ml);
    }
    drop(write_cb);
    drop(stream_cb);
    drop(ctx_cb);
    reached_ready
}
