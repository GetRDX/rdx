//! Viewer-to-host microphone capture on Linux: async `pa_stream` record over
//! `pa_threaded_mainloop` (`libpulse.so.0`, runtime-`dlopen`ed, zero compile-time LGPL linking).
//!
//! Enables Wave 2's in-process software AEC (`rdx_direct_audio::AecProcessor` against `sound.rs`'s
//! playback reference) by default, and automatically bypasses software AEC when an existing
//! PipeWire or PulseAudio `echo_cancel` source is selected or resolved.
//!
//! Captured 48 kHz mono `f32` samples cross ONLY `rdx_viewer_audio_capture` and are never logged
//! or written to disk. The retained C input port is released strictly after
//! `pa_threaded_mainloop_stop` joins the PulseAudio thread.

use std::ffi::{c_int, c_void, CStr};
use std::ptr;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use rdx_viewer_core::facade::MicInputError;
use rdx_viewer_core::frame_sink::{now_us, RdxViewerSession};
use rdx_viewer_core::mic_port::{
    rdx_viewer_audio_capture, rdx_viewer_session_release_audio_input_port,
    RDX_AUDIO_INPUT_CHANNELS, RDX_AUDIO_INPUT_SAMPLE_RATE,
};

use super::inbox::{Mailbox, Message};
use super::pulse::{
    context_state_cb, enumerate_input_sources, opt_device_cstring, stream_state_cb, BufferAttr,
    ContextCbData, PulseApi, SampleSpec, StateWait, StreamCbData, PA_CONTEXT_FAILED,
    PA_CONTEXT_READY, PA_CONTEXT_TERMINATED, PA_SAMPLE_FLOAT32LE, PA_STREAM_ADJUST_LATENCY,
    PA_STREAM_AUTO_TIMING_UPDATE, PA_STREAM_FAILED, PA_STREAM_INTERPOLATE_TIMING, PA_STREAM_READY,
    PA_STREAM_TERMINATED,
};
use crate::audio::{decide_linux_aec, InputSource, AUDIO_SAMPLE_RATE, CAPTURE_CHANNELS};

const _: () = assert!(AUDIO_SAMPLE_RATE == RDX_AUDIO_INPUT_SAMPLE_RATE);
const _: () = assert!(CAPTURE_CHANNELS as u32 == RDX_AUDIO_INPUT_CHANNELS);

/// 10 ms capture fragment at 48 kHz mono `f32` (480 samples × 4 bytes = 1920 bytes).
const CAPTURE_FRAG_FRAMES: usize = RDX_AUDIO_INPUT_SAMPLE_RATE as usize / 100;
const BYTES_PER_SAMPLE: usize = std::mem::size_of::<f32>();
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Retained C audio input port, released strictly after `pa_threaded_mainloop_stop`.
struct HeldMicPort(u64);

impl Drop for HeldMicPort {
    fn drop(&mut self) {
        let _ =
            rdx_viewer_session_release_audio_input_port(self.0 as usize as *mut RdxViewerSession);
    }
}

/// Active Linux microphone capture handle. Dropping or calling [`Self::stop`] wakes the worker
/// thread immediately without blocking the GTK UI thread.
pub struct MicCapture {
    wait: Arc<StateWait>,
    worker: Option<JoinHandle<()>>,
}

impl MicCapture {
    pub fn start(
        generation: u64,
        port: u64,
        selected_source: Option<String>,
        known_sources: Vec<InputSource>,
        mailbox: Arc<Mailbox>,
    ) -> std::io::Result<Self> {
        let port = HeldMicPort(port);
        let wait = Arc::new(StateWait::default());
        let theirs = Arc::clone(&wait);
        let worker = std::thread::Builder::new()
            .name("rdx-mic".into())
            .spawn(move || {
                run(
                    generation,
                    port,
                    selected_source,
                    known_sources,
                    theirs,
                    &mailbox,
                )
            })?;
        Ok(Self {
            wait,
            worker: Some(worker),
        })
    }

    pub fn stop(&self) {
        self.wait.stop();
    }

    pub fn is_stopped(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }
}

impl Drop for MicCapture {
    fn drop(&mut self) {
        self.stop();
        drop(self.worker.take());
    }
}

/// Enumerates non-monitor Linux capture sources via `libpulse.so.0`. Safe to call off the UI
/// thread.
pub fn enumerate_sources() -> Vec<InputSource> {
    enumerate_input_sources()
}

struct ReadCbData {
    api: Arc<PulseApi>,
    port: u64,
}

fn frames_to_us(frames: usize) -> i64 {
    i64::try_from(frames).unwrap_or(0).saturating_mul(1_000_000)
        / i64::from(RDX_AUDIO_INPUT_SAMPLE_RATE)
}

fn capture_base_us(now: i64, total_frames: usize, latency: Option<(u64, bool)>) -> i64 {
    match latency {
        Some((latency_us, negative)) => {
            let us = i64::try_from(latency_us).unwrap_or(0);
            let lat_signed = if negative { -us } else { us };
            now.saturating_sub(lat_signed)
        }
        None => now.saturating_sub(frames_to_us(total_frames)),
    }
}

unsafe extern "C" fn capture_read_cb(stream: *mut c_void, _nbytes: usize, userdata: *mut c_void) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if stream.is_null() || userdata.is_null() {
            return;
        }
        // SAFETY: `ReadCbData` and `HeldMicPort` outlive `pa_threaded_mainloop_stop`.
        let data = unsafe { &*(userdata as *const ReadCbData) };
        // Lock-free, zero-allocation aligned stack chunk buffer (10 ms at 48 kHz mono f32).
        let mut chunk = [0.0_f32; CAPTURE_FRAG_FRAMES];

        loop {
            let mut ptr_data: *const c_void = ptr::null();
            let mut nbytes: usize = 0;
            // SAFETY: `stream` is valid inside its own mainloop callback.
            if unsafe { (data.api.stream_peek)(stream, &mut ptr_data, &mut nbytes) } < 0 {
                break;
            }
            if nbytes == 0 {
                break;
            }
            let total_frames = nbytes / BYTES_PER_SAMPLE;
            if total_frames > 0 {
                let mut latency_us: u64 = 0;
                let mut negative: c_int = 0;
                let lat_ok = unsafe {
                    (data.api.stream_get_latency)(stream, &mut latency_us, &mut negative)
                } == 0;
                let base_us = capture_base_us(
                    now_us(),
                    total_frames,
                    lat_ok.then_some((latency_us, negative != 0)),
                );
                let mut offset_frames = 0usize;
                while offset_frames < total_frames {
                    let count = (total_frames - offset_frames).min(CAPTURE_FRAG_FRAMES);
                    if ptr_data.is_null() {
                        // Hole in capture stream: fill zeros to keep capture timestamps continuous.
                        chunk[..count].fill(0.0);
                    } else {
                        // Safe bytewise copy into aligned `f32` stack chunk (handles any alignment).
                        // SAFETY: `(offset_frames + count) * BYTES_PER_SAMPLE <= nbytes` and
                        // `ptr_data` stays readable until `stream_drop`.
                        unsafe {
                            ptr::copy_nonoverlapping(
                                ptr_data.cast::<u8>().add(offset_frames * BYTES_PER_SAMPLE),
                                chunk.as_mut_ptr().cast::<u8>(),
                                count * BYTES_PER_SAMPLE,
                            );
                        }
                    }
                    let capture_us = base_us.saturating_add(frames_to_us(offset_frames));
                    // SAFETY: `chunk[..count]` is valid 48 kHz mono `f32` and `data.port` stays
                    // retained until after `pa_threaded_mainloop_stop`.
                    unsafe {
                        rdx_viewer_audio_capture(
                            data.port as usize as *mut RdxViewerSession,
                            chunk.as_ptr(),
                            u32::try_from(count).unwrap_or(u32::MAX),
                            capture_us,
                        );
                    }
                    offset_frames += count;
                }
            }
            // Always drop the peeked fragment (including holes where `ptr_data` is null).
            if unsafe { (data.api.stream_drop)(stream) } < 0 {
                break;
            }
        }
    }));
}

fn run(
    generation: u64,
    port: HeldMicPort,
    selected_source: Option<String>,
    known_sources: Vec<InputSource>,
    wait: Arc<StateWait>,
    mailbox: &Mailbox,
) {
    let Ok(api) = PulseApi::shared() else {
        if !wait.is_stopping() {
            mailbox.post(Message::MicError(generation, MicInputError::NoInputDevice));
        }
        return;
    };

    wait.reset_connection();
    let ml = unsafe { (api.mainloop_new)() };
    if ml.is_null() {
        if !wait.is_stopping() {
            mailbox.post(Message::MicError(generation, MicInputError::NoInputDevice));
        }
        return;
    }
    let ml_api = unsafe { (api.mainloop_get_api)(ml) };
    let ctx = unsafe { (api.context_new)(ml_api, c"RDX".as_ptr()) };
    if ctx.is_null() {
        unsafe { (api.mainloop_free)(ml) };
        if !wait.is_stopping() {
            mailbox.post(Message::MicError(generation, MicInputError::NoInputDevice));
        }
        return;
    }

    let ctx_cb = Box::new(ContextCbData {
        api: Arc::clone(&api),
        wait: Arc::clone(&wait),
    });
    let stream_cb = Box::new(StreamCbData {
        api: Arc::clone(&api),
        wait: Arc::clone(&wait),
    });
    let read_cb = Box::new(ReadCbData {
        api: Arc::clone(&api),
        port: port.0,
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
        if !wait.is_stopping() {
            mailbox.post(Message::MicError(generation, MicInputError::NoInputDevice));
        }
        return;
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
                rate: RDX_AUDIO_INPUT_SAMPLE_RATE,
                channels: CAPTURE_CHANNELS,
            };
            let frag_bytes =
                u32::try_from(CAPTURE_FRAG_FRAMES * BYTES_PER_SAMPLE).unwrap_or(u32::MAX);
            let attr = BufferAttr {
                maxlength: u32::MAX,
                tlength: u32::MAX,
                prebuf: u32::MAX,
                minreq: u32::MAX,
                fragsize: frag_bytes,
            };
            let flags = PA_STREAM_INTERPOLATE_TIMING
                | PA_STREAM_AUTO_TIMING_UPDATE
                | PA_STREAM_ADJUST_LATENCY;
            let dev_cstr = opt_device_cstring(selected_source.as_deref());
            let dev_ptr = dev_cstr.as_ref().map_or(ptr::null(), |s| s.as_ptr());

            unsafe { (api.mainloop_lock)(ml) };
            stream = unsafe { (api.stream_new)(ctx, c"Microphone".as_ptr(), &spec, ptr::null()) };
            let connected = if !stream.is_null() {
                unsafe {
                    (api.stream_set_state_callback)(
                        stream,
                        Some(stream_state_cb),
                        (&*stream_cb as *const StreamCbData) as *mut c_void,
                    );
                    (api.stream_set_read_callback)(
                        stream,
                        Some(capture_read_cb),
                        (&*read_cb as *const ReadCbData) as *mut c_void,
                    );
                    (api.stream_connect_record)(stream, dev_ptr, &attr, flags) >= 0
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
                    // Query actual resolved source name under lock to detect PipeWire/PulseAudio
                    // `echo_cancel` sources even when the user left Device on System Default.
                    unsafe { (api.mainloop_lock)(ml) };
                    let dev_name_ptr = unsafe { (api.stream_get_device_name)(stream) };
                    let resolved_name = if dev_name_ptr.is_null() {
                        None
                    } else {
                        // SAFETY: pointer returned by `pa_stream_get_device_name` while locked.
                        Some(
                            unsafe { CStr::from_ptr(dev_name_ptr) }
                                .to_string_lossy()
                                .into_owned(),
                        )
                    };
                    unsafe { (api.mainloop_unlock)(ml) };

                    let aec = decide_linux_aec(
                        selected_source.as_deref(),
                        resolved_name.as_deref(),
                        &known_sources,
                    );
                    mailbox.post(Message::MicAec(generation, aec));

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

    // Strict teardown order: clear callbacks + disconnect/unref under lock, unlock, stop mainloop,
    // free mainloop, drop callback boxes, THEN `port` drops on function exit.
    unsafe {
        (api.mainloop_lock)(ml);
        if !stream.is_null() {
            (api.stream_set_read_callback)(stream, None, ptr::null_mut());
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
    drop(read_cb);
    drop(stream_cb);
    drop(ctx_cb);

    if !wait.is_stopping() {
        if reached_ready {
            // Active capture source disconnected/failed: turn OFF cleanly (no silent auto-resume).
            mailbox.post(Message::MicInterrupted(generation));
        } else {
            mailbox.post(Message::MicError(generation, MicInputError::NoInputDevice));
        }
    }
    drop(port);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_timestamp_derives_from_stream_latency_or_fragment_duration() {
        let now = 1_000_000i64;
        assert_eq!(capture_base_us(now, 480, Some((22_500, false))), 977_500);
        assert_eq!(capture_base_us(now, 480, Some((1_500, true))), 1_001_500);
        assert_eq!(capture_base_us(now, 480, None), 990_000);
        assert_eq!(capture_base_us(now, 960, None), 980_000);
        assert_eq!(frames_to_us(480), 10_000);
    }
}
