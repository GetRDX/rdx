//! The C audio input interface (`include/rdx_audio_input.h`): lock-free, allocation-free capture
//! push from platform real-time microphone callbacks (iOS/macOS `VoiceProcessingIO`, Windows
//! WASAPI, Linux PipeWire/PulseAudio) into a bounded 48 kHz mono SPSC ring, atomic input level
//! metering, and optional off-RT software acoustic echo cancellation (`AecProcessor`).
//!
//! Port numbers live in `[1 << 49, 1 << 50)`, disjoint from both `frame_sink` presenter ports
//! (`1..1 << 48`) and `audio_port` playback ports (`1 << 48..1 << 49`). Passing a port to the
//! wrong interface finds no matching slot and is a safe no-op.

use crate::audio_port::PlaybackRefTap;
use crate::clock;
use crate::facade::ViewerSession;
use crate::frame_sink::RdxViewerSession;
use rdx_direct_audio::{AecProcessor, MicNoiseSuppressor, MIC_10MS_FRAME_LEN, MIC_FRAME_LEN};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::null_mut;
use std::sync::atomic::{fence, AtomicBool, AtomicI64, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// `RDX_AUDIO_INPUT_SAMPLE_RATE` of the header: 48 kHz mono capture.
pub const RDX_AUDIO_INPUT_SAMPLE_RATE: u32 = rdx_direct_audio::SAMPLE_RATE;
/// `RDX_AUDIO_INPUT_CHANNELS` of the header: mono (1 channel).
pub const RDX_AUDIO_INPUT_CHANNELS: u32 = rdx_direct_audio::MIC_CHANNELS as u32;

/// Bounded capture ring capacity (16,384 mono samples ≈ 341 ms at 48 kHz; power of two).
const CAPTURE_RING_CAPACITY: usize = 1 << 14;
const CAPTURE_RING_MASK: usize = CAPTURE_RING_CAPACITY - 1;
/// Level meter attack/release smoothing coefficients and zero-snap noise floor.
const LEVEL_ATTACK: f32 = 0.55;
const LEVEL_RELEASE: f32 = 0.18;
const LEVEL_ZERO_FLOOR: f32 = 0.002;

/// Bounded lock-free SPSC capture port between a platform real-time audio callback (producer)
/// and the viewer core's non-RT microphone encoder thread (consumer).
///
/// Audio samples never leave this port into logs, diagnostics, or `Debug` output.
pub struct MicInputPort {
    samples: Box<[AtomicU32]>,
    write: AtomicU64,
    read: AtomicU64,
    drain_requested: AtomicBool,
    overruns: AtomicU64,
    /// Wait-free single-writer seqlock anchor mapping sample counter -> `capture_time_us`.
    anchor_seq: AtomicU64,
    anchor_sample: AtomicU64,
    anchor_time_us: AtomicI64,
    /// Smoothed input meter level in `[0.0, 1.0]` stored as `f32::to_bits`.
    level_bits: AtomicU32,
    /// When true, [`Self::pop_frame_with_dsp`] cancels speaker echo using [`PlaybackRefTap`] and
    /// `rdx_direct_audio::AecProcessor` on the non-RT encoder thread. Off on iOS/macOS where
    /// hardware VPIO runs AEC.
    software_aec: AtomicBool,
    /// When true, [`Self::pop_frame_with_dsp`] runs client-side noise suppression (85 Hz wind
    /// high-pass + RNNoise with anti-voice-eating floor) on the non-RT encoder thread after AEC.
    noise_suppression: AtomicBool,
    /// Optional playback-reference tap; NEVER touched on the real-time capture thread.
    playback_ref: Mutex<Option<Arc<PlaybackRefTap>>>,
}

enum PopOutcome {
    Frame(i64),
    Drained,
    Empty,
}

impl MicInputPort {
    pub fn new() -> Self {
        Self {
            samples: (0..CAPTURE_RING_CAPACITY)
                .map(|_| AtomicU32::new(0))
                .collect(),
            write: AtomicU64::new(0),
            read: AtomicU64::new(0),
            drain_requested: AtomicBool::new(false),
            overruns: AtomicU64::new(0),
            anchor_seq: AtomicU64::new(0),
            anchor_sample: AtomicU64::new(0),
            anchor_time_us: AtomicI64::new(0),
            level_bits: AtomicU32::new(0.0f32.to_bits()),
            software_aec: AtomicBool::new(false),
            noise_suppression: AtomicBool::new(false),
            playback_ref: Mutex::new(None),
        }
    }

    /// Attaches the session's playback-reference tap for optional in-core software AEC.
    /// Called off the real-time thread.
    pub fn attach_playback_ref(&self, tap: Arc<PlaybackRefTap>) {
        let enabled = self.software_aec.load(Ordering::Acquire);
        tap.set_active(enabled);
        if !enabled {
            tap.request_drain();
        }
        let mut slot = self
            .playback_ref
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *slot = Some(tap);
    }

    /// Enables or disables in-core software AEC on the microphone encoder thread.
    ///
    /// On iOS and macOS (hardware `VoiceProcessingIO`), keep this `false` so zero playback
    /// reference work runs and no `AecProcessor` is allocated.
    pub fn process_with_software_aec(&self, enabled: bool) {
        self.software_aec.store(enabled, Ordering::Release);
        let tap = self
            .playback_ref
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(tap) = tap {
            tap.set_active(enabled);
            if !enabled {
                tap.request_drain();
            }
        }
    }

    pub fn is_software_aec_enabled(&self) -> bool {
        self.software_aec.load(Ordering::Acquire)
    }

    /// Enables or disables off-RT client-side microphone noise suppression (85 Hz wind high-pass +
    /// RNNoise with anti-voice-eating floor). Can be toggled live mid-session; turning it off
    /// drops the suppressor state immediately on the next frame with zero CPU overhead.
    pub fn process_with_noise_suppression(&self, enabled: bool) {
        self.noise_suppression.store(enabled, Ordering::Release);
    }

    pub fn is_noise_suppression_enabled(&self) -> bool {
        self.noise_suppression.load(Ordering::Acquire)
    }

    /// Real-time capture callback side: pushes 48 kHz mono `f32` samples into the bounded ring
    /// and updates the atomic input level meter without locks, allocations, or syscalls.
    /// Returns the number of frames accepted.
    pub fn push(&self, pcm: &[f32], capture_time_us: i64) -> usize {
        if pcm.is_empty() {
            return 0;
        }
        let mut sum_sq = 0.0f32;
        let mut peak = 0.0f32;
        let write = self.write.load(Ordering::Relaxed);
        let read = self.read.load(Ordering::Acquire);
        let used = write.saturating_sub(read) as usize;
        let free = CAPTURE_RING_CAPACITY.saturating_sub(used);
        let take = pcm.len().min(free);
        if take < pcm.len() {
            self.overruns.fetch_add(1, Ordering::Relaxed);
        }
        for (i, &raw) in pcm.iter().enumerate() {
            let sample = if raw.is_finite() {
                raw.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            sum_sq += sample * sample;
            let abs = sample.abs();
            if abs > peak {
                peak = abs;
            }
            if i < take {
                let slot = ((write + i as u64) as usize) & CAPTURE_RING_MASK;
                self.samples[slot].store(sample.to_bits(), Ordering::Relaxed);
            }
        }
        if take > 0 {
            if capture_time_us != 0 {
                let seq = self.anchor_seq.load(Ordering::Relaxed);
                self.anchor_seq
                    .store(seq.wrapping_add(1), Ordering::Relaxed);
                fence(Ordering::Release);
                self.anchor_sample.store(write, Ordering::Relaxed);
                self.anchor_time_us
                    .store(capture_time_us, Ordering::Relaxed);
                self.anchor_seq
                    .store(seq.wrapping_add(2), Ordering::Release);
            }
            self.write.store(write + take as u64, Ordering::Release);
        }
        let rms = (sum_sq / pcm.len() as f32).sqrt();
        let instant = (rms * 2.5).max(peak * 0.65).clamp(0.0, 1.0);
        let prev = f32::from_bits(self.level_bits.load(Ordering::Relaxed));
        let alpha = if instant >= prev {
            LEVEL_ATTACK
        } else {
            LEVEL_RELEASE
        };
        let next = prev + alpha * (instant - prev);
        let clamped = if next.is_finite() && next >= LEVEL_ZERO_FLOOR {
            next.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.level_bits.store(clamped.to_bits(), Ordering::Relaxed);
        take
    }

    /// Lock-free atomic input meter level in `[0.0, 1.0]`.
    pub fn level(&self) -> f32 {
        let value = f32::from_bits(self.level_bits.load(Ordering::Relaxed));
        if value.is_finite() {
            value.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// Resets the input level meter to `0.0` (e.g. on mute, pause, disconnect, or interruption).
    pub fn reset_level(&self) {
        self.level_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
    }

    /// Number of captured mono samples currently queued for encoding.
    pub fn available(&self) -> usize {
        if self.drain_requested.load(Ordering::Acquire) {
            return 0;
        }
        let write = self.write.load(Ordering::Acquire);
        let read = self.read.load(Ordering::Relaxed);
        write.saturating_sub(read) as usize
    }

    /// Number of capture pushes that overflowed the bounded ring.
    pub fn overruns(&self) -> u64 {
        self.overruns.load(Ordering::Relaxed)
    }

    /// Requests that the single consumer thread discard all buffered capture samples and stale
    /// playback reference on its next read. Safe to call from any thread without racing SPSC
    /// `read`.
    pub fn request_drain(&self) {
        self.drain_requested.store(true, Ordering::Release);
        let tap = self
            .playback_ref
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(tap) = tap {
            tap.request_drain();
        }
    }

    /// Wait-free O(1) consumer-side reset: discards all buffered capture samples and stale playback
    /// reference so no pre-mute or pre-active audio leaks onto the next active stream.
    ///
    /// Must ONLY be called by the single consumer thread or when no consumer thread is running.
    /// Other threads must call [`Self::request_drain`] instead.
    pub fn drain_all(&self) {
        self.drain_requested.store(false, Ordering::Release);
        let write = self.write.load(Ordering::Acquire);
        self.read.store(write, Ordering::Release);
        let tap = self
            .playback_ref
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(tap) = tap {
            tap.drain_all();
        }
    }

    /// Non-RT mic encoder thread side: pops exactly `out.len()` mono samples if available,
    /// returning the estimated `capture_time_us` of the first sample in `out`.
    pub fn pop_frame(&self, out: &mut [f32]) -> Option<i64> {
        match self.pop_frame_outcome(out) {
            PopOutcome::Frame(ts) => Some(ts),
            PopOutcome::Drained | PopOutcome::Empty => None,
        }
    }

    fn pop_frame_outcome(&self, out: &mut [f32]) -> PopOutcome {
        if self.drain_requested.swap(false, Ordering::AcqRel) {
            let write = self.write.load(Ordering::Acquire);
            self.read.store(write, Ordering::Release);
            return PopOutcome::Drained;
        }
        if out.is_empty() {
            return PopOutcome::Empty;
        }
        let read = self.read.load(Ordering::Relaxed);
        let write = self.write.load(Ordering::Acquire);
        if (write.saturating_sub(read) as usize) < out.len() {
            return PopOutcome::Empty;
        }
        for (i, dst) in out.iter_mut().enumerate() {
            let slot = ((read + i as u64) as usize) & CAPTURE_RING_MASK;
            *dst = f32::from_bits(self.samples[slot].load(Ordering::Relaxed));
        }
        self.read.store(read + out.len() as u64, Ordering::Release);
        PopOutcome::Frame(self.estimate_capture_time_us(read))
    }

    /// Non-RT mic encoder thread side: pops `out.len()` (480 or 960) mono samples and runs
    /// optional linear software AEC (`AecProcessor`) followed by optional noise suppression
    /// (`MicNoiseSuppressor`) before Opus encoding.
    ///
    /// AEC always executes BEFORE nonlinear noise suppression so echo paths stay linear. When
    /// either stage is disabled, its processor is dropped immediately (zero allocation / CPU).
    /// On a pending `request_drain()`, both stateful DSP processors are reset so pre-drain audio
    /// cannot bleed into subsequent frames.
    pub fn pop_frame_with_dsp(
        &self,
        out: &mut [f32],
        aec: &mut Option<AecProcessor>,
        denoiser: &mut Option<MicNoiseSuppressor>,
    ) -> Option<i64> {
        let capture_us = match self.pop_frame_outcome(out) {
            PopOutcome::Frame(ts) => ts,
            PopOutcome::Drained => {
                if let Some(processor) = aec.as_mut() {
                    processor.reset();
                }
                if let Some(suppressor) = denoiser.as_mut() {
                    suppressor.reset();
                }
                return None;
            }
            PopOutcome::Empty => return None,
        };
        let valid_len = out.len() == MIC_FRAME_LEN || out.len() == MIC_10MS_FRAME_LEN;
        if self.software_aec.load(Ordering::Acquire) && valid_len {
            let tap = self
                .playback_ref
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            let mut far = [0.0f32; MIC_FRAME_LEN];
            if let Some(tap) = tap {
                let _ = tap.pop_mono(&mut far[..out.len()]);
            }
            let processor = aec.get_or_insert_with(AecProcessor::new);
            let _ = processor.process_in_place(&far[..out.len()], out);
        } else if aec.is_some() {
            *aec = None;
        }
        if self.noise_suppression.load(Ordering::Acquire) && valid_len {
            let suppressor = denoiser.get_or_insert_with(MicNoiseSuppressor::new);
            let _ = suppressor.process_in_place(out);
        } else if denoiser.is_some() {
            *denoiser = None;
        }
        Some(capture_us)
    }

    fn estimate_capture_time_us(&self, sample_index: u64) -> i64 {
        for _ in 0..4 {
            let s1 = self.anchor_seq.load(Ordering::Acquire);
            if s1 == 0 || (s1 & 1) == 1 {
                continue;
            }
            let anchor_sample = self.anchor_sample.load(Ordering::Relaxed);
            let anchor_time = self.anchor_time_us.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            let s2 = self.anchor_seq.load(Ordering::Relaxed);
            if s1 == s2 {
                let delta_samples = i128::from(sample_index) - i128::from(anchor_sample);
                let delta_us =
                    (delta_samples * 1_000_000) / i128::from(RDX_AUDIO_INPUT_SAMPLE_RATE);
                return anchor_time.saturating_add(delta_us as i64);
            }
        }
        clock::now_us()
    }
}

impl Default for MicInputPort {
    fn default() -> Self {
        Self::new()
    }
}

// A port is a number of 50 bits or more, passed to C as a pointer: a 32-bit target would cut
// it short, so none builds.
const _: () = assert!(usize::BITS >= 64);

/// Audio input ports count up from here; presenter ports (`1..1<<48`) and audio output ports
/// (`1<<48..1<<49`) never reach it.
const FIRST_PORT: u64 = 1 << 49;
/// How many audio input ports may be retained at once in a process.
const SLOT_COUNT: usize = 64;

const _: () = assert!(FIRST_PORT.is_multiple_of(SLOT_COUNT as u64));

enum Held {
    Session(Arc<ViewerSession>),
    Port(Arc<MicInputPort>),
}

impl Held {
    fn input(&self) -> &MicInputPort {
        match self {
            Self::Session(session) => session.mic().input(),
            Self::Port(input) => input,
        }
    }
}

struct Slot {
    port: AtomicU64,
    held: AtomicPtr<Held>,
}

static SLOTS: [Slot; SLOT_COUNT] = [const {
    Slot {
        port: AtomicU64::new(0),
        held: AtomicPtr::new(null_mut()),
    }
}; SLOT_COUNT];

static REGISTRY: Mutex<u64> = Mutex::new(0);

fn registry() -> MutexGuard<'static, u64> {
    REGISTRY.lock().unwrap_or_else(PoisonError::into_inner)
}

fn slot_of(port: u64) -> Option<&'static Slot> {
    let offset = port.checked_sub(FIRST_PORT)?;
    SLOTS.get((offset % SLOT_COUNT as u64) as usize)
}

/// Retains a new audio input port for `session`, holding a reference of its own; returns 0 if
/// every slot is taken.
pub(crate) fn retain(session: &Arc<ViewerSession>) -> u64 {
    retain_held(Held::Session(Arc::clone(session)))
}

/// Retains a new audio input port directly for a [`MicInputPort`] (used by `GuestSession` and
/// unit tests).
pub(crate) fn retain_port(input: &Arc<MicInputPort>) -> u64 {
    retain_held(Held::Port(Arc::clone(input)))
}

fn retain_held(held: Held) -> u64 {
    let mut serial = registry();
    let free = SLOTS
        .iter()
        .enumerate()
        .find(|(_, slot)| slot.port.load(Ordering::Acquire) == 0);
    let Some((at, slot)) = free else {
        return 0;
    };
    let Some(next) = serial.checked_add(1) else {
        return 0;
    };
    let port = next
        .checked_mul(SLOT_COUNT as u64)
        .and_then(|base| base.checked_add(FIRST_PORT + at as u64));
    let Some(port) = port else {
        return 0;
    };
    *serial = next;
    let held = Box::into_raw(Box::new(held));
    // The reference is in place before the port number that publishes it.
    slot.held.store(held, Ordering::Release);
    slot.port.store(port, Ordering::Release);
    port
}

/// Looks up the retained `Held` reference for `port`.
///
/// # Safety
///
/// The caller must guarantee `port` cannot be released concurrently for the lifetime `'a` —
/// either by holding [`registry()`] across the lifetime of the returned reference, or via the
/// C ABI stop-before-release contract of `rdx_viewer_audio_capture`.
unsafe fn retained<'a>(port: u64) -> Option<&'a Held> {
    let slot = slot_of(port)?;
    if slot.port.load(Ordering::Acquire) != port {
        return None;
    }
    let held = slot.held.load(Ordering::Acquire);
    // SAFETY: caller guarantees `port` is not released concurrently while `'a` is live.
    unsafe { held.cast_const().as_ref() }
}

/// `rdx_viewer_audio_capture` of `include/rdx_audio_input.h`: real-time capture callback entry
/// point. Takes no lock, allocates and frees nothing, makes no syscalls, and never waits.
///
/// # Safety
///
/// `pcm` is null or points to `frames` readable `f32` samples (48 kHz mono), and `session` is a
/// port returned by `ViewerSession::mic_port_handle` (or `GuestSession::mic_port_handle`) that is
/// not released while this call runs.
#[no_mangle]
pub unsafe extern "C" fn rdx_viewer_audio_capture(
    session: *mut RdxViewerSession,
    pcm: *const f32,
    frames: u32,
    capture_time_us: i64,
) -> u32 {
    if pcm.is_null() || frames == 0 {
        return 0;
    }
    let port = session as usize as u64;
    let len = frames as usize * RDX_AUDIO_INPUT_CHANNELS as usize;
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: caller guarantees `pcm` points to `frames * 1` readable floats and `session`
        // is not released while this capture callback runs.
        let samples = unsafe { std::slice::from_raw_parts(pcm, len) };
        match unsafe { retained(port) } {
            Some(held) => held.input().push(samples, capture_time_us) as u32,
            None => 0,
        }
    }))
    .unwrap_or(0)
}

/// `rdx_viewer_audio_input_level` of `include/rdx_audio_input.h`: smoothed input meter level in
/// `[0.0, 1.0]` for UI meters. Acquires the non-RT port registry (never touched by real-time
/// `rdx_viewer_audio_capture`) so concurrent port release cannot free the slot underneath.
/// Returns `0.0` for an unknown or released port.
#[no_mangle]
pub extern "C" fn rdx_viewer_audio_input_level(session: *mut RdxViewerSession) -> f32 {
    let port = session as usize as u64;
    catch_unwind(AssertUnwindSafe(|| {
        let _serial = registry();
        // SAFETY: `_serial` holds the registry mutex, preventing concurrent release of `port`
        // while we read the atomic level and drop the reference before releasing the lock.
        match unsafe { retained(port) } {
            Some(held) => held.input().level(),
            None => 0.0,
        }
    }))
    .unwrap_or(0.0)
}

/// `rdx_viewer_session_release_audio_input_port` of `include/rdx_audio_input.h`.
///
/// Drops the port's reference outside the registry lock so a session drop never runs under the
/// shared registry mutex.
#[no_mangle]
pub extern "C" fn rdx_viewer_session_release_audio_input_port(
    session: *mut RdxViewerSession,
) -> i32 {
    let released = catch_unwind(AssertUnwindSafe(|| {
        let port = session as usize as u64;
        let taken = {
            let _serial = registry();
            let slot = slot_of(port).filter(|slot| slot.port.load(Ordering::Acquire) == port);
            slot.map(|slot| {
                slot.port.store(0, Ordering::Release);
                slot.held.swap(null_mut(), Ordering::AcqRel)
            })
        };
        let Some(held) = taken.filter(|held| !held.is_null()) else {
            return false;
        };
        // SAFETY: the box `retain_held` made with `Box::into_raw`, removed once under lock.
        drop(unsafe { Box::from_raw(held) });
        true
    }));
    i32::from(!matches!(released, Ok(true)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_port::rdx_viewer_audio_render;
    use std::f32::consts::TAU;

    #[test]
    fn capture_abi_pushes_pops_meters_sanitizes_and_releases_safely() {
        let input = Arc::new(MicInputPort::new());
        let port = retain_port(&input);
        assert!(port >= FIRST_PORT);
        let ptr = port as usize as *mut RdxViewerSession;

        // Passing a mic port to the audio OUTPUT interface must render silence (disjoint ranges).
        let mut out_stereo = [1.0f32; 8];
        unsafe {
            assert_eq!(
                rdx_viewer_audio_render(ptr, out_stereo.as_mut_ptr(), 4, 0),
                4
            );
        }
        assert!(out_stereo.iter().all(|&s| s == 0.0));

        // Null pointer and zero frames are safe no-ops.
        unsafe {
            assert_eq!(
                rdx_viewer_audio_capture(ptr, std::ptr::null(), 480, 1_000),
                0
            );
            assert_eq!(
                rdx_viewer_audio_capture(ptr, [0.5f32].as_ptr(), 0, 1_000),
                0
            );
        }

        // Push 20 ms frame including NaN/Inf/out-of-range values: must sanitize & clamp.
        let mut frame = vec![0.25f32; MIC_FRAME_LEN];
        frame[0] = f32::NAN;
        frame[1] = f32::INFINITY;
        frame[2] = -2.5;
        frame[3] = 2.5;
        let accepted =
            unsafe { rdx_viewer_audio_capture(ptr, frame.as_ptr(), frame.len() as u32, 50_000) };
        assert_eq!(accepted as usize, MIC_FRAME_LEN);

        // Atomic level meter must rise above zero and remain bounded in [0, 1].
        let level = rdx_viewer_audio_input_level(ptr);
        assert!(level > 0.0 && level <= 1.0, "unexpected level {level}");

        let mut popped = vec![0.0f32; MIC_FRAME_LEN];
        let ts = input.pop_frame(&mut popped).expect("20 ms frame available");
        assert_eq!(ts, 50_000);
        assert_eq!(popped[0], 0.0);
        assert_eq!(popped[1], 0.0);
        assert_eq!(popped[2], -1.0);
        assert_eq!(popped[3], 1.0);
        assert!((popped[4] - 0.25).abs() < 1e-6);

        // Release succeeds once, second release returns nonzero, and subsequent capture returns 0.
        assert_eq!(rdx_viewer_session_release_audio_input_port(ptr), 0);
        assert_ne!(rdx_viewer_session_release_audio_input_port(ptr), 0);
        assert_eq!(rdx_viewer_audio_input_level(ptr), 0.0);
        unsafe {
            assert_eq!(
                rdx_viewer_audio_capture(ptr, frame.as_ptr(), frame.len() as u32, 70_000),
                0
            );
        }
    }

    #[test]
    fn software_aec_bridge_cancels_playback_echo_and_is_bypassed_when_disabled() {
        let tap = Arc::new(PlaybackRefTap::new());
        let input = Arc::new(MicInputPort::new());
        input.attach_playback_ref(Arc::clone(&tap));

        // Disabled by default (iOS/macOS VPIO path): playback tap stays inactive and AecProcessor
        // is never allocated.
        assert!(!input.is_software_aec_enabled());
        assert!(!tap.is_active());
        let stereo = vec![0.5f32; MIC_FRAME_LEN * 2];
        tap.push_stereo_downmix(&stereo);
        let mut aec = None;
        let mut denoiser = None;
        let near_plain = vec![0.3f32; MIC_FRAME_LEN];
        assert_eq!(input.push(&near_plain, 1_000), MIC_FRAME_LEN);
        let mut out = vec![0.0f32; MIC_FRAME_LEN];
        input
            .pop_frame_with_dsp(&mut out, &mut aec, &mut denoiser)
            .expect("frame popped");
        assert!(
            aec.is_none(),
            "AecProcessor must not be allocated when disabled"
        );
        assert!(
            denoiser.is_none(),
            "MicNoiseSuppressor must not be allocated when disabled"
        );
        assert!((out[0] - 0.3).abs() < 1e-6);

        // Enable software AEC (Windows/Linux path): feed 2 seconds of far-end colored speech-like
        // playback and delayed echo in mic; verify >= 12 dB echo attenuation via the bridge.
        input.process_with_software_aec(true);
        assert!(tap.is_active());

        let total = RDX_AUDIO_INPUT_SAMPLE_RATE as usize * 2;
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let mut far_mono = vec![0.0f32; total];
        let (mut y1, mut y2) = (0.0f32, 0.0f32);
        for (i, dst) in far_mono.iter_mut().enumerate() {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            let white = (((rng >> 40) as u32) as f32 / ((1u32 << 24) as f32) * 2.0 - 1.0) * 0.25;
            let colored = white + 0.6 * y1 - 0.2 * y2;
            y2 = y1;
            y1 = colored;
            let t = i as f32 / RDX_AUDIO_INPUT_SAMPLE_RATE as f32;
            *dst = (colored * (0.65 + 0.35 * (TAU * 3.0 * t).sin())).clamp(-0.9, 0.9);
        }
        // Synthetic 20 ms acoustic delay (960 samples) at gain 0.55.
        let delay = MIC_FRAME_LEN;
        let mut echo_in = vec![0.0f32; total];
        for i in delay..total {
            echo_in[i] = 0.55 * far_mono[i - delay];
        }

        let mut cleaned = vec![0.0f32; total];
        let mut stereo_block = vec![0.0f32; MIC_FRAME_LEN * 2];
        for start in (0..total).step_by(MIC_FRAME_LEN) {
            for i in 0..MIC_FRAME_LEN {
                let s = far_mono[start + i];
                stereo_block[i * 2] = s;
                stereo_block[i * 2 + 1] = s;
            }
            tap.push_stereo_downmix(&stereo_block);
            assert_eq!(
                input.push(&echo_in[start..start + MIC_FRAME_LEN], start as i64 * 20),
                MIC_FRAME_LEN
            );
            input
                .pop_frame_with_dsp(
                    &mut cleaned[start..start + MIC_FRAME_LEN],
                    &mut aec,
                    &mut denoiser,
                )
                .expect("frame popped");
        }
        assert!(aec.is_some());

        let eval = RDX_AUDIO_INPUT_SAMPLE_RATE as usize..total;
        let in_energy: f64 = echo_in[eval.clone()]
            .iter()
            .map(|&s| f64::from(s) * f64::from(s))
            .sum::<f64>();
        let out_energy: f64 = cleaned[eval]
            .iter()
            .map(|&s| f64::from(s) * f64::from(s))
            .sum::<f64>();
        let erle_db = 10.0 * (in_energy / out_energy.max(1e-12)).log10();
        assert!(
            erle_db >= 12.0,
            "software AEC bridge should strongly attenuate speaker echo, got {erle_db:.2} dB"
        );

        // Disabling drops the AecProcessor on the next pop and turns off the tap.
        input.process_with_software_aec(false);
        assert!(!tap.is_active());
        assert_eq!(input.push(&near_plain, 9_000_000), MIC_FRAME_LEN);
        input
            .pop_frame_with_dsp(&mut out, &mut aec, &mut denoiser)
            .expect("frame popped");
        assert!(aec.is_none());
        assert!(denoiser.is_none());

        // Live noise suppression toggle allocates lazily, attenuates constant DC offset, and drops
        // cleanly when turned back off (returning exact raw dry signal).
        input.process_with_noise_suppression(true);
        assert!(input.is_noise_suppression_enabled());
        for frame_idx in 0..3 {
            assert_eq!(
                input.push(&near_plain, 9_020_000 + frame_idx * 20_000),
                MIC_FRAME_LEN
            );
            input
                .pop_frame_with_dsp(&mut out, &mut aec, &mut denoiser)
                .expect("frame popped");
        }
        assert!(denoiser.is_some());
        assert!(out.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        let dc_peak = out.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        assert!(
            dc_peak < 0.05,
            "noise suppressor HPF must attenuate constant 0.3 DC (got peak {dc_peak:.4})"
        );
        input.process_with_noise_suppression(false);
        assert!(!input.is_noise_suppression_enabled());
        assert_eq!(input.push(&near_plain, 9_080_000), MIC_FRAME_LEN);
        input
            .pop_frame_with_dsp(&mut out, &mut aec, &mut denoiser)
            .expect("frame popped");
        assert!(denoiser.is_none());
        assert!((out[0] - 0.3).abs() < 1e-6);
    }

    /// Soundness contract: UI threads may poll `rdx_viewer_audio_input_level` concurrently with
    /// `rdx_viewer_session_release_audio_input_port` and slot reuse without UAF or out-of-range
    /// readings.
    ///
    /// Regressions caught:
    /// - Reading `retained(port)` without `registry()` synchronization while release frees
    ///   `Box<Held>` concurrently.
    #[test]
    fn audio_input_level_is_sound_under_concurrent_port_release_and_reuse() {
        use std::sync::Barrier;

        let shared_port = Arc::new(AtomicU64::new(0));
        let done = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(5));

        let readers: Vec<_> = (0..4)
            .map(|_| {
                let shared_port = Arc::clone(&shared_port);
                let done = Arc::clone(&done);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    let mut reads = 0u64;
                    while !done.load(Ordering::Acquire) {
                        let port = shared_port.load(Ordering::Acquire);
                        if port != 0 {
                            let level = rdx_viewer_audio_input_level(
                                port as usize as *mut RdxViewerSession,
                            );
                            assert!(
                                level.is_finite() && (0.0..=1.0).contains(&level),
                                "level out of range: {level}"
                            );
                            reads += 1;
                        }
                        std::thread::yield_now();
                    }
                    reads
                })
            })
            .collect();

        barrier.wait();
        let frame = [0.4f32; 480];
        for i in 0..400u64 {
            let input = Arc::new(MicInputPort::new());
            let port = retain_port(&input);
            assert_ne!(port, 0);
            let ptr = port as usize as *mut RdxViewerSession;
            // SAFETY: port is retained and not yet released.
            unsafe {
                rdx_viewer_audio_capture(ptr, frame.as_ptr(), frame.len() as u32, i as i64 * 1000);
            }
            shared_port.store(port, Ordering::Release);
            std::thread::yield_now();
            assert_eq!(rdx_viewer_session_release_audio_input_port(ptr), 0);
            // Poll immediately after release too.
            assert_eq!(rdx_viewer_audio_input_level(ptr), 0.0);
        }
        done.store(true, Ordering::Release);
        let total_reads: u64 = readers.into_iter().map(|h| h.join().unwrap()).sum();
        assert!(total_reads > 0);
    }

    /// SPSC single-consumer drain contract: calling `request_drain()` from a non-consumer thread
    /// discards pre-drain capture and playback-reference samples on the consumer thread without
    /// racing or wrapping `read` / `write` indices.
    ///
    /// Regressions caught:
    /// - Cross-thread mutation of SPSC `read` moving `read` backwards or corrupting `write - read`
    ///   while `pop_frame_with_aec` runs.
    #[test]
    fn request_drain_discards_buffered_audio_safely_on_single_consumer() {
        let tap = Arc::new(PlaybackRefTap::new());
        let input = Arc::new(MicInputPort::new());
        input.attach_playback_ref(Arc::clone(&tap));
        input.process_with_software_aec(true);

        let stereo = vec![0.5f32; MIC_FRAME_LEN * 2];
        let pre_drain = vec![0.25f32; MIC_FRAME_LEN];
        let post_drain = vec![0.75f32; MIC_FRAME_LEN];
        tap.push_stereo_downmix(&stereo);
        assert_eq!(input.push(&pre_drain, 1_000), MIC_FRAME_LEN);
        assert_eq!(input.available(), MIC_FRAME_LEN);

        // Non-consumer drain request marks queued samples for discard without touching `read`.
        input.request_drain();
        assert_eq!(input.available(), 0);

        let mut out = vec![0.0f32; MIC_FRAME_LEN];
        let mut aec = None;
        let mut denoiser = None;
        // Consumer's first pop executes the drain and returns None (pre-drain samples dropped).
        assert!(input
            .pop_frame_with_dsp(&mut out, &mut aec, &mut denoiser)
            .is_none());

        // Subsequent samples pushed after the drain pop cleanly, and `tap` drained its stale block.
        assert_eq!(input.push(&post_drain, 20_000), MIC_FRAME_LEN);
        let mut far = vec![1.0f32; MIC_FRAME_LEN];
        assert_eq!(tap.pop_mono(&mut far), 0);
        assert!(far.iter().all(|&s| s == 0.0));
        let ts = input.pop_frame(&mut out).expect("post-drain frame");
        assert_eq!(ts, 20_000);
        assert!((out[0] - 0.75).abs() < 1e-6);

        // Concurrent producer + consumer + cross-thread `request_drain` must never corrupt ring
        // invariants (`read <= write`).
        let stop = Arc::new(AtomicBool::new(false));
        let p_in = Arc::clone(&input);
        let p_tap = Arc::clone(&tap);
        let p_stop = Arc::clone(&stop);
        let producer = std::thread::spawn(move || {
            let block = [0.2f32; 480];
            let ref_block = [0.1f32; 960];
            let mut ts = 1_000i64;
            while !p_stop.load(Ordering::Acquire) {
                p_tap.push_stereo_downmix(&ref_block);
                let _ = p_in.push(&block, ts);
                ts += 10_000;
                std::thread::yield_now();
            }
        });
        let d_in = Arc::clone(&input);
        let d_stop = Arc::clone(&stop);
        let drainer = std::thread::spawn(move || {
            while !d_stop.load(Ordering::Acquire) {
                d_in.request_drain();
                std::thread::yield_now();
            }
        });
        let mut buf = [0.0f32; 480];
        let mut aec_state = None;
        let mut denoiser_state = None;
        for _ in 0..500 {
            let _ = input.pop_frame_with_dsp(&mut buf, &mut aec_state, &mut denoiser_state);
            let read = input.read.load(Ordering::Acquire);
            let write = input.write.load(Ordering::Acquire);
            assert!(read <= write, "SPSC read ({read}) passed write ({write})");
            assert!(
                buf.iter().all(|s| s.is_finite()),
                "AEC output samples must remain finite under concurrent drain"
            );
        }
        stop.store(true, Ordering::Release);
        producer.join().unwrap();
        drainer.join().unwrap();
    }
}
