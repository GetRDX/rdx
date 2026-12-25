//! Guest / Web Connect viewer-to-host microphone forwarding
//! (`docs/superpowers/specs/2026-12-17-microphone-forwarding-design.md`).
//!
//! Shares [`crate::mic::Mic`] and [`crate::mic_port::MicInputPort`] with Direct v2 sessions so
//! platform capture units use the exact same lock-free C ABI (`include/rdx_audio_input.h`).
//! When the host offers `OFFERS_EXT_MICROPHONE` and confirms `MicState::Active`, a dedicated
//! non-RT thread encodes 48 kHz mono Opus frames (20 ms default, optional 10 ms) with optional
//! in-core software AEC and hands them to `guest::Connection`, which seals them over datagram
//! `0x31` when `can_send_datagram_mic()` or falls back to Noise stream tag `38` (`Media::MicAudio`).

use crate::audio_port::PlaybackRefTap;
use crate::clock;
use crate::facade::{MicEvents, MicInputError, MicMode, MicUiState};
use crate::mic::{self, Mic, StickyReason};
use crate::mic_port::MicInputPort;
use rdx_direct_audio::body::PRIMARY_MAX_LEN;
use rdx_direct_audio::{
    AecProcessor, MicCodec, MicEncoder, MicNoiseSuppressor, MIC_FRAME_LEN, MIC_FRAME_SAMPLES,
    MIC_PAUSE_PACKETS,
};
use rdx_guest::{
    MicAudio, MicHostState, MicRequest, MicState, MAX_MIC_AUDIO, MIC_CODEC_OPUS_MONO_10MS,
    MIC_CODEC_OPUS_MONO_20MS,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::sync::{mpsc, Notify};

const ENCODER_WAIT: Duration = Duration::from_millis(2);
const OUT_CHANNEL_CAPACITY: usize = 16;

/// Facade-shared microphone state for one guest connection attempt.
pub(crate) struct GuestMic {
    mic: Mic,
    metered: AtomicBool,
    /// Wakes the connection task when facade microphone controls change.
    pub(super) wake: Notify,
}

impl GuestMic {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            mic: Mic::new(),
            metered: AtomicBool::new(false),
            wake: Notify::new(),
        })
    }

    pub(crate) fn watch(&self, events: Arc<dyn MicEvents>) {
        self.mic.add_watcher(events);
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        if self.mic.set_enabled(enabled) {
            self.wake.notify_one();
        }
    }

    pub(crate) fn set_mode(&self, mode: MicMode) {
        if self.mic.set_mode(mode) {
            self.wake.notify_one();
        }
    }

    pub(crate) fn set_hardware_aec(&self, active: bool) {
        if self.mic.set_hardware_aec(active) {
            self.wake.notify_one();
        }
    }

    pub(crate) fn set_software_aec(&self, enabled: bool, tap: Option<Arc<PlaybackRefTap>>) {
        if let Some(tap) = tap {
            self.mic.input().attach_playback_ref(tap);
        }
        if self.mic.set_software_aec(enabled) {
            self.wake.notify_one();
        }
    }

    pub(crate) fn set_noise_suppression(&self, enabled: bool) {
        self.mic.set_noise_suppression(enabled);
    }

    pub(crate) fn is_noise_suppression_enabled(&self) -> bool {
        self.mic.is_noise_suppression_enabled()
    }

    pub(crate) fn set_metered(&self, metered: bool) {
        if self.metered.swap(metered, Ordering::AcqRel) != metered {
            self.wake.notify_one();
        }
    }

    pub(crate) fn interrupted(&self) {
        if self.mic.interrupted() {
            self.wake.notify_one();
        }
    }

    pub(crate) fn set_input_error(&self, error: MicInputError) {
        if self.mic.set_input_error(error) {
            self.wake.notify_one();
        }
    }

    pub(crate) fn mark_turned_off_reconnect(&self) {
        self.mic.set_sticky_off(StickyReason::TurnedOffReconnect);
    }

    pub(crate) fn state(&self) -> MicUiState {
        self.mic.state()
    }

    pub(crate) fn level(&self) -> f32 {
        self.mic.level()
    }

    pub(crate) fn was_on(&self) -> bool {
        let desired = self.mic.desired();
        desired.wanted || matches!(self.mic.state(), MicUiState::Starting | MicUiState::Active)
    }

    pub(crate) fn port(&self) -> u64 {
        crate::mic_port::retain_port(self.mic.input())
    }

    fn is_metered(&self) -> bool {
        self.metered.load(Ordering::Acquire)
    }

    fn tell(&self, next: MicUiState) {
        if let Some(watchers) = self.mic.set_state(next) {
            mic::notify_watchers(&watchers, next);
        }
    }

    /// Ends the attempt's microphone state. Returns whether the microphone had been on/starting
    /// before this attempt ended.
    pub(super) fn end(&self, is_reconnecting: bool) -> bool {
        let was_on = self.was_on();
        self.mic
            .force_off(is_reconnecting.then_some(StickyReason::TurnedOffReconnect));
        let next = if is_reconnecting && was_on {
            MicUiState::TurnedOffReconnect
        } else {
            MicUiState::Unavailable
        };
        self.tell(next);
        was_on
    }
}

struct WorkerControl {
    stop: AtomicBool,
    emit_pause: AtomicBool,
    dtx: AtomicBool,
}

struct GuestMicWorker {
    control: Arc<WorkerControl>,
    codec: MicCodec,
    handle: Option<JoinHandle<Vec<MicAudio>>>,
}

impl GuestMicWorker {
    fn spawn(
        input: Arc<MicInputPort>,
        tx: mpsc::Sender<MicAudio>,
        codec: MicCodec,
        dtx: bool,
    ) -> Result<Self, ()> {
        // Construct Opus before spawning so init errors fail closed instead of leaving Active
        // with a dead worker thread.
        let mut encoder = MicEncoder::with_codec(codec).map_err(|_| ())?;
        let _ = encoder.set_dtx(dtx);
        input.drain_all();
        let control = Arc::new(WorkerControl {
            stop: AtomicBool::new(false),
            emit_pause: AtomicBool::new(false),
            dtx: AtomicBool::new(dtx),
        });
        let worker_control = Arc::clone(&control);
        let handle = std::thread::Builder::new()
            .name("rdx-guest-mic".into())
            .spawn(move || guest_encoder_loop(input, tx, worker_control, encoder, codec, dtx))
            .map_err(|_| ())?;
        Ok(Self {
            control,
            codec,
            handle: Some(handle),
        })
    }

    fn set_dtx(&self, enabled: bool) {
        self.control.dtx.store(enabled, Ordering::Release);
    }

    fn stop(mut self, emit_pause: bool) -> Vec<MicAudio> {
        self.control.emit_pause.store(emit_pause, Ordering::Release);
        self.control.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            handle.thread().unpark();
            return handle.join().unwrap_or_default();
        }
        Vec::new()
    }
}

impl Drop for GuestMicWorker {
    fn drop(&mut self) {
        self.control.emit_pause.store(false, Ordering::Release);
        self.control.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}

fn guest_encoder_loop(
    input: Arc<MicInputPort>,
    tx: mpsc::Sender<MicAudio>,
    control: Arc<WorkerControl>,
    mut encoder: MicEncoder,
    codec: MicCodec,
    mut current_dtx: bool,
) -> Vec<MicAudio> {
    let frame_len = codec.frame_len();
    let wire_codec = match codec {
        MicCodec::OpusMono20ms => MIC_CODEC_OPUS_MONO_20MS,
        MicCodec::OpusMono10ms => MIC_CODEC_OPUS_MONO_10MS,
    };
    let mut pcm_f32 = [0.0f32; MIC_FRAME_LEN];
    let mut pcm_i16 = [0i16; MIC_FRAME_SAMPLES];
    let mut opus_buf = [0u8; PRIMARY_MAX_LEN];
    let mut aec: Option<AecProcessor> = None;
    let mut denoiser: Option<MicNoiseSuppressor> = None;
    let mut seq: u32 = 0;
    let mut needs_reset = true;

    while !control.stop.load(Ordering::Acquire) {
        let want_dtx = control.dtx.load(Ordering::Acquire);
        if want_dtx != current_dtx && encoder.set_dtx(want_dtx).is_ok() {
            current_dtx = want_dtx;
        }
        let Some(capture_us) =
            input.pop_frame_with_dsp(&mut pcm_f32[..frame_len], &mut aec, &mut denoiser)
        else {
            std::thread::park_timeout(ENCODER_WAIT);
            continue;
        };
        for (dst, &src) in pcm_i16[..frame_len].iter_mut().zip(&pcm_f32[..frame_len]) {
            let clamped = if src.is_finite() {
                src.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            *dst = (clamped * 32767.0).round() as i16;
        }
        if needs_reset {
            let _ = encoder.reset();
        }
        let Ok(len) = encoder.encode_raw(&pcm_i16[..frame_len], &mut opus_buf) else {
            continue;
        };
        if len == 0 || len > MAX_MIC_AUDIO {
            continue;
        }
        let packet = MicAudio {
            seq,
            capture_us: capture_us.max(0) as u64,
            codec: wire_codec,
            reset: std::mem::take(&mut needs_reset),
            pause: false,
            opus: opus_buf[..len].to_vec(),
        };
        seq = seq.wrapping_add(1);
        let _ = tx.try_send(packet);
    }

    let mut pause_packets = Vec::new();
    if control.emit_pause.load(Ordering::Acquire) {
        let silence = [0i16; MIC_FRAME_SAMPLES];
        let mut capture_us = clock::now_us().max(0) as u64;
        for _ in 0..MIC_PAUSE_PACKETS {
            let Ok(len) = encoder.encode_raw(&silence[..frame_len], &mut opus_buf) else {
                break;
            };
            if len == 0 || len > MAX_MIC_AUDIO {
                break;
            }
            pause_packets.push(MicAudio {
                seq,
                capture_us,
                codec: wire_codec,
                reset: false,
                pause: true,
                opus: opus_buf[..len].to_vec(),
            });
            seq = seq.wrapping_add(1);
            capture_us = capture_us.saturating_add(codec.frame_us().max(0) as u64);
        }
    }
    input.drain_all();
    pause_packets
}

/// Connection-thread side of guest microphone forwarding.
pub(super) struct Lane {
    pub(super) shared: Arc<GuestMic>,
    is_offered: bool,
    host: Option<MicState>,
    last_sent: Option<MicRequest>,
    worker: Option<GuestMicWorker>,
    out_tx: mpsc::Sender<MicAudio>,
    pub(super) out_rx: mpsc::Receiver<MicAudio>,
}

impl Lane {
    pub(super) fn new(shared: Arc<GuestMic>) -> Self {
        let (out_tx, out_rx) = mpsc::channel(OUT_CHANNEL_CAPACITY);
        Self {
            shared,
            is_offered: false,
            host: None,
            last_sent: None,
            worker: None,
            out_tx,
            out_rx,
        }
    }

    /// Host offered `OFFERS_EXT_MICROPHONE` via `Media::OfferExt`.
    pub(super) fn offered(&mut self) {
        self.is_offered = true;
        self.tell();
    }

    /// Handles `Media::MicState` (tag 37) from the host. Returns `Err(())` if the host sent
    /// `MicState` without first offering `OFFERS_EXT_MICROPHONE`.
    pub(super) fn on_host_state(&mut self, state: MicState) -> Result<(), ()> {
        if !self.is_offered {
            return Err(());
        }
        self.host = Some(state);
        if matches!(
            state.state,
            MicHostState::HostOff
                | MicHostState::DriverMissing
                | MicHostState::DriverError
                | MicHostState::Paused
                | MicHostState::Disallowed
        ) {
            let had_worker = self.worker.is_some();
            self.stop_worker(had_worker);
            self.shared.mic.force_off(None);
            self.last_sent = Some(self.shared.mic.desired().request());
        }
        self.sync_worker();
        self.tell();
        Ok(())
    }

    /// Processes facade updates (enable/disable, mode, AEC, metered, interruption).
    pub(super) fn due(&mut self) {
        if !self.is_offered {
            return;
        }
        self.sync_worker();
        self.tell();
    }

    /// Returns the next `MicRequest` (tag 36) to send on the Noise stream if desired state
    /// changed since `last_sent`. Waits for any queued pause packets to drain before sending
    /// `MicRequest::Off` so the host receives the smooth ramp-out markers first.
    pub(super) fn take_due_request(&mut self) -> Option<MicRequest> {
        if !self.is_offered {
            return None;
        }
        self.sync_worker();
        let desired = self.shared.mic.desired();
        let request = desired.request();
        let should_send = match self.last_sent {
            None => desired.wanted,
            Some(prev) => prev != request,
        };
        if !should_send {
            return None;
        }
        if !desired.wanted && !self.out_rx.is_empty() {
            return None;
        }
        self.last_sent = Some(request);
        self.tell();
        Some(request)
    }

    pub(super) fn stop(&mut self, emit_pause: bool) {
        self.stop_worker(emit_pause);
        if !emit_pause {
            while self.out_rx.try_recv().is_ok() {}
        }
    }

    fn stop_worker(&mut self, emit_pause: bool) {
        if let Some(worker) = self.worker.take() {
            let pause_packets = worker.stop(emit_pause);
            // Drain stale active frames before enqueuing 3× FLAG_PAUSE so a backed-up channel
            // never drops pause markers and no pre-mute audio leaks after mute.
            while self.out_rx.try_recv().is_ok() {}
            if emit_pause {
                for packet in pause_packets {
                    let _ = self.out_tx.try_send(packet);
                }
            }
        }
    }

    fn sync_worker(&mut self) {
        let desired = self.shared.mic.desired();
        let host_active = self
            .host
            .is_some_and(|host| host.state == MicHostState::Active);
        if !(self.is_offered && desired.wanted && host_active) {
            let had_worker = self.worker.is_some();
            self.stop_worker(had_worker);
            return;
        }
        let codec = if desired.prefer_10ms && self.host.is_some_and(|host| host.flags.accepts_10ms)
        {
            MicCodec::OpusMono10ms
        } else {
            MicCodec::OpusMono20ms
        };
        let dtx = self.shared.is_metered();
        if let Some(worker) = &self.worker {
            if worker.codec == codec {
                worker.set_dtx(dtx);
                return;
            }
            self.stop_worker(false);
        }
        if let Ok(worker) = GuestMicWorker::spawn(
            self.shared.mic.input().clone(),
            self.out_tx.clone(),
            codec,
            dtx,
        ) {
            self.worker = Some(worker);
        } else {
            self.shared.mic.force_off(None);
        }
    }

    fn tell(&self) {
        let state = mic::ui_state_of(self.is_offered, self.host, self.shared.mic.desired());
        self.shared.tell(state);
    }
}

impl Drop for Lane {
    fn drop(&mut self) {
        self.stop_worker(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_guest::MicStateFlags;

    /// Backed-up guest WS channel contract: muting while `out_rx` is completely full of stale
    /// active frames MUST drain stale active frames first and deliver all 3 `pause: true` frames
    /// without dropping them.
    ///
    /// Regressions caught:
    /// - `tx.try_send(pause_pkt)` silently dropping pause markers when `OUT_CHANNEL_CAPACITY` (16)
    ///   is filled by backed-up active frames.
    #[test]
    fn mute_drains_backed_up_active_frames_and_delivers_all_pause_markers() {
        let shared = GuestMic::new();
        let mut lane = Lane::new(Arc::clone(&shared));
        lane.offered();
        shared.set_enabled(true);
        lane.on_host_state(MicState {
            state: MicHostState::Active,
            flags: MicStateFlags {
                accepts_10ms: false,
            },
        })
        .expect("offered");

        // Saturate the 16-slot outbound channel with active frames.
        let frame = vec![0.25f32; MIC_FRAME_LEN];
        for i in 0..24 {
            shared.mic.input().push(&frame, (i as i64 + 1) * 20_000);
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while lane.out_rx.len() < OUT_CHANNEL_CAPACITY {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out filling guest mic out_rx (len={})",
                lane.out_rx.len()
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        // Mute: stale active frames must be drained so all 3 FLAG_PAUSE markers fit cleanly.
        shared.set_enabled(false);
        lane.due();

        let mut packets = Vec::new();
        while let Ok(pkt) = lane.out_rx.try_recv() {
            packets.push(pkt);
        }
        assert_eq!(
            packets.len(),
            MIC_PAUSE_PACKETS as usize,
            "stale active frames must be drained before pushing {MIC_PAUSE_PACKETS} pause packets"
        );
        assert!(
            packets.iter().all(|pkt| pkt.pause),
            "every queued packet after mute must carry pause=true"
        );
    }
}
