//! Session-shared viewer microphone state and dedicated non-RT Opus encoder worker.
//!
//! Real-time capture callbacks push 48 kHz mono `f32` into [`MicInputPort`] without locks,
//! allocations, or syscalls. When the host confirms `MIC_STATE::Active` and the user wants the
//! microphone on, [`MicEncoderWorker`] reads 20 ms (or negotiated 10 ms) blocks off the RT
//! thread, optionally runs in-core software AEC (`AecProcessor`), encodes 32 kbps CBR mono Opus
//! with LBRR FEC and adaptive cellular DTX (`MicEncoder`), and sends encrypted `0x31` frames
//! over [`MicSendHandle::send_mic_audio`].
//!
//! Audio samples and Opus bytes are never logged, journaled, or formatted in `Debug`.

use crate::facade::{MicEvents, MicInputError, MicMode, MicUiState};
use crate::mic_port::MicInputPort;
use rdx_direct_audio::body::BODY_MAX_LEN;
use rdx_direct_audio::{
    AecProcessor, MicCodec, MicEncoder, MicNoiseSuppressor, MIC_FRAME_LEN,
    MIC_PACKET_LOSS_DEFAULT_PERC, MIC_PACKET_LOSS_MAX_PERC, MIC_PACKET_LOSS_MIN_PERC,
};
use rdx_direct_media::viewer::MicSendHandle;
use rdx_input::mic::{MicHostState, MicRequest, MicRequestFlags, MicRequestState, MicState};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

/// Sleep interval while the encoder thread waits for the next 20 ms / 10 ms capture block.
/// Stopping unparks the thread immediately so mute / PTT release never waits on this timeout.
const ENCODER_WAIT: Duration = Duration::from_millis(2);

/// Sticky local reason that explains why the microphone is currently OFF until the user next
/// attempts to enable it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StickyReason {
    PermissionDenied,
    NoInputDevice,
    TurnedOffReconnect,
    TurnedOffInterrupted,
}

impl From<StickyReason> for MicUiState {
    fn from(reason: StickyReason) -> Self {
        match reason {
            StickyReason::PermissionDenied => Self::PermissionDenied,
            StickyReason::NoInputDevice => Self::NoInputDevice,
            StickyReason::TurnedOffReconnect => Self::TurnedOffReconnect,
            StickyReason::TurnedOffInterrupted => Self::TurnedOffInterrupted,
        }
    }
}

/// Snapshot of user-controlled microphone preferences read by the session thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Desired {
    pub wanted: bool,
    pub mode: MicMode,
    pub aec_active: bool,
    pub prefer_10ms: bool,
    pub sticky: Option<StickyReason>,
}

impl Desired {
    /// Builds the `MIC_REQUEST` wire message corresponding to this desired state.
    pub(crate) fn request(self) -> MicRequest {
        let state = if !self.wanted {
            MicRequestState::Off
        } else {
            match self.mode {
                MicMode::Toggle => MicRequestState::Active,
                MicMode::HoldToTalk => MicRequestState::PushToTalk,
            }
        };
        MicRequest {
            state,
            flags: MicRequestFlags {
                viewer_aec_active: self.aec_active,
                prefer_10ms: self.prefer_10ms,
            },
        }
    }
}

struct Cell {
    wanted: bool,
    mode: MicMode,
    hardware_aec: bool,
    software_aec: bool,
    prefer_10ms: bool,
    sticky: Option<StickyReason>,
    state: MicUiState,
    watchers: Vec<Arc<dyn MicEvents>>,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            wanted: false,
            mode: MicMode::Toggle,
            hardware_aec: false,
            software_aec: false,
            prefer_10ms: false,
            sticky: None,
            state: MicUiState::Unavailable,
            watchers: Vec::new(),
        }
    }
}

/// Atomic counters shared between the non-RT microphone encoder thread and the session stats
/// sampler.
#[derive(Default)]
pub(crate) struct MicStatsCounters {
    pub packets_sent: AtomicU64,
    pub packets_dropped: AtomicU64,
    pub bytes_sent: AtomicU64,
    pub aec_active: AtomicBool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MicStatsSnapshot {
    pub packets_sent: u64,
    pub packets_dropped: u64,
    pub bytes_sent: u64,
    pub aec_active: bool,
}

impl MicStatsCounters {
    pub(crate) fn snapshot(&self) -> MicStatsSnapshot {
        MicStatsSnapshot {
            packets_sent: self.packets_sent.load(Ordering::Relaxed),
            packets_dropped: self.packets_dropped.load(Ordering::Relaxed),
            bytes_sent: self.bytes_sent.load(Ordering::Relaxed),
            aec_active: self.aec_active.load(Ordering::Relaxed),
        }
    }
}

/// Session-shared microphone state (inside `Shared::mic`).
pub(crate) struct Mic {
    input: Arc<MicInputPort>,
    cell: Mutex<Cell>,
    stats: Arc<MicStatsCounters>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Mic {
    pub(crate) fn new() -> Self {
        Self {
            input: Arc::new(MicInputPort::new()),
            cell: Mutex::new(Cell::default()),
            stats: Arc::new(MicStatsCounters::default()),
        }
    }

    pub(crate) fn input(&self) -> &Arc<MicInputPort> {
        &self.input
    }

    pub(crate) fn stats(&self) -> &Arc<MicStatsCounters> {
        &self.stats
    }

    pub(crate) fn state(&self) -> MicUiState {
        locked(&self.cell).state
    }

    pub(crate) fn mode(&self) -> MicMode {
        locked(&self.cell).mode
    }

    pub(crate) fn level(&self) -> f32 {
        self.input.level()
    }

    pub(crate) fn desired(&self) -> Desired {
        let cell = locked(&self.cell);
        Desired {
            wanted: cell.wanted,
            mode: cell.mode,
            aec_active: cell.hardware_aec || cell.software_aec,
            prefer_10ms: cell.prefer_10ms,
            sticky: cell.sticky,
        }
    }

    /// Enables or disables microphone forwarding. Returns `true` when the session thread must
    /// wake to update `MIC_REQUEST` / encoder state.
    pub(crate) fn set_enabled(&self, enabled: bool) -> bool {
        let mut cell = locked(&self.cell);
        let changed = cell.wanted != enabled || (enabled && cell.sticky.is_some());
        cell.wanted = enabled;
        if enabled {
            cell.sticky = None;
        } else {
            self.input.reset_level();
        }
        changed
    }

    pub(crate) fn set_mode(&self, mode: MicMode) -> bool {
        let mut cell = locked(&self.cell);
        if cell.mode == mode {
            return false;
        }
        cell.mode = mode;
        cell.wanted
    }

    pub(crate) fn set_hardware_aec(&self, active: bool) -> bool {
        let mut cell = locked(&self.cell);
        if cell.hardware_aec == active {
            return false;
        }
        cell.hardware_aec = active;
        let combined = cell.hardware_aec || cell.software_aec;
        self.stats.aec_active.store(combined, Ordering::Relaxed);
        true
    }

    pub(crate) fn set_software_aec(&self, enabled: bool) -> bool {
        self.input.process_with_software_aec(enabled);
        let mut cell = locked(&self.cell);
        if cell.software_aec == enabled {
            return false;
        }
        cell.software_aec = enabled;
        let combined = cell.hardware_aec || cell.software_aec;
        self.stats.aec_active.store(combined, Ordering::Relaxed);
        true
    }

    pub(crate) fn set_noise_suppression(&self, enabled: bool) {
        self.input.process_with_noise_suppression(enabled);
    }

    pub(crate) fn is_noise_suppression_enabled(&self) -> bool {
        self.input.is_noise_suppression_enabled()
    }

    /// OS audio interruption (iOS phone call, Siri, route reset): turns mic OFF immediately and
    /// sets `TurnedOffInterrupted` if the mic was wanted or active.
    pub(crate) fn interrupted(&self) -> bool {
        self.input.reset_level();
        self.input.request_drain();
        let mut cell = locked(&self.cell);
        let was_active =
            cell.wanted || matches!(cell.state, MicUiState::Starting | MicUiState::Active);
        cell.wanted = false;
        if was_active {
            cell.sticky = Some(StickyReason::TurnedOffInterrupted);
        }
        was_active
    }

    /// Shell-reported local capture failure (permission denied or missing input device).
    pub(crate) fn set_input_error(&self, error: MicInputError) -> bool {
        self.input.reset_level();
        self.input.request_drain();
        let reason = match error {
            MicInputError::PermissionDenied => StickyReason::PermissionDenied,
            MicInputError::NoInputDevice => StickyReason::NoInputDevice,
        };
        let mut cell = locked(&self.cell);
        let changed = cell.wanted || cell.sticky != Some(reason);
        cell.wanted = false;
        cell.sticky = Some(reason);
        changed
    }

    /// Forces microphone OFF on reconnect, display switch, or host refusal/pause.
    /// When `reason_if_was_on` is `Some`, records it only if the mic was previously wanted or
    /// active so an already-OFF mic stays cleanly `Off` (and preserves an existing sticky
    /// reconnect/interruption notice across follow-up display restores while already OFF).
    pub(crate) fn force_off(&self, reason_if_was_on: Option<StickyReason>) {
        self.input.reset_level();
        self.input.request_drain();
        let mut cell = locked(&self.cell);
        let was_on = cell.wanted || matches!(cell.state, MicUiState::Starting | MicUiState::Active);
        cell.wanted = false;
        if was_on {
            cell.sticky = reason_if_was_on;
        }
    }

    /// Unconditionally forces microphone OFF and records `reason` as the sticky notice (used to
    /// carry `TurnedOffReconnect` onto a freshly constructed guest attempt after reconnect).
    pub(crate) fn set_sticky_off(&self, reason: StickyReason) {
        self.input.reset_level();
        self.input.request_drain();
        let mut cell = locked(&self.cell);
        cell.wanted = false;
        cell.sticky = Some(reason);
    }

    pub(crate) fn add_watcher(&self, events: Arc<dyn MicEvents>) {
        locked(&self.cell).watchers.push(events);
    }

    /// Updates the published [`MicUiState`]. Returns `Some(watchers)` when the state changed so
    /// the caller notifies watchers outside the mutex.
    pub(crate) fn set_state(&self, next: MicUiState) -> Option<Vec<Arc<dyn MicEvents>>> {
        let mut cell = locked(&self.cell);
        if cell.state == next {
            return None;
        }
        cell.state = next;
        if !matches!(next, MicUiState::Starting | MicUiState::Active) {
            self.input.reset_level();
        }
        Some(cell.watchers.clone())
    }
}

/// Computes the externally observable [`MicUiState`] from settled capability, latest host
/// `MIC_STATE`, and desired viewer state.
pub(crate) fn ui_state_of(
    is_settled: bool,
    host: Option<MicState>,
    desired: Desired,
) -> MicUiState {
    if !is_settled {
        return MicUiState::Unavailable;
    }
    match host.map(|h| h.state) {
        Some(MicHostState::HostOff) => MicUiState::HostOff,
        Some(MicHostState::DriverMissing) => MicUiState::DriverMissing,
        Some(MicHostState::DriverError | MicHostState::Paused) if desired.wanted => {
            MicUiState::Starting
        }
        Some(MicHostState::DriverError) => MicUiState::DriverError,
        Some(MicHostState::Disallowed) => MicUiState::Disallowed,
        Some(MicHostState::Paused) => MicUiState::Paused,
        Some(MicHostState::Active) => {
            if desired.wanted {
                MicUiState::Active
            } else {
                desired.sticky.map_or(MicUiState::Off, MicUiState::from)
            }
        }
        Some(MicHostState::Ready) | None => {
            if desired.wanted {
                MicUiState::Starting
            } else {
                desired.sticky.map_or(MicUiState::Off, MicUiState::from)
            }
        }
    }
}

/// Fixed lowercase word for logs and development journals (never carries audio or names).
pub(crate) fn word(state: MicUiState) -> &'static str {
    match state {
        MicUiState::Unavailable => "unavailable",
        MicUiState::Off => "off",
        MicUiState::Starting => "starting",
        MicUiState::Active => "active",
        MicUiState::HostOff => "host_off",
        MicUiState::DriverMissing => "driver_missing",
        MicUiState::DriverError => "driver_error",
        MicUiState::Paused => "paused",
        MicUiState::Disallowed => "disallowed",
        MicUiState::PermissionDenied => "permission_denied",
        MicUiState::NoInputDevice => "no_input_device",
        MicUiState::TurnedOffReconnect => "turned_off_reconnect",
        MicUiState::TurnedOffInterrupted => "turned_off_interrupted",
    }
}

/// Notifies registered [`MicEvents`] watchers outside any lock, catching panics from shells.
pub(crate) fn notify_watchers(watchers: &[Arc<dyn MicEvents>], state: MicUiState) {
    for watcher in watchers {
        let _ = catch_unwind(AssertUnwindSafe(|| watcher.on_mic_state(state)));
    }
}

/// Lock-free runtime knobs shared with [`MicEncoderWorker`].
struct WorkerControl {
    stop: AtomicBool,
    emit_pause: AtomicBool,
    dtx: AtomicBool,
    /// Smoothed link loss in thousandths (0..=1000).
    loss_milli: AtomicU32,
}

/// Dedicated non-RT thread reading captured mono PCM from [`MicInputPort`], running optional
/// software AEC (`AecProcessor`), encoding 32 kbps CBR mono Opus with LBRR FEC and adaptive
/// cellular DTX (`MicEncoder`), and sending `0x31` packets via [`MicSendHandle`].
pub(crate) struct MicEncoderWorker {
    control: Arc<WorkerControl>,
    codec: MicCodec,
    handle: Option<JoinHandle<()>>,
}

impl MicEncoderWorker {
    pub(crate) fn spawn(
        input: Arc<MicInputPort>,
        sender: MicSendHandle,
        stats: Arc<MicStatsCounters>,
        codec: MicCodec,
        dtx: bool,
        loss_fraction: f64,
    ) -> Result<Self, ()> {
        // Initialize Opus before spawning so codec init errors fail closed immediately instead of
        // leaving MicUiState::Active with a dead worker thread.
        let mut encoder = MicEncoder::with_codec(codec).map_err(|_| ())?;
        let _ = encoder.set_dtx(dtx);
        // Discard any pre-active captured audio so no stale syllables leak when unmuting.
        input.drain_all();
        let control = Arc::new(WorkerControl {
            stop: AtomicBool::new(false),
            emit_pause: AtomicBool::new(false),
            dtx: AtomicBool::new(dtx),
            loss_milli: AtomicU32::new(loss_to_milli(loss_fraction)),
        });
        let worker_control = Arc::clone(&control);
        let handle = std::thread::Builder::new()
            .name("rdx-viewer-mic".into())
            .spawn(move || {
                encoder_loop(input, sender, stats, worker_control, encoder, codec, dtx);
            })
            .map_err(|_| ())?;
        Ok(Self {
            control,
            codec,
            handle: Some(handle),
        })
    }

    pub(crate) fn codec(&self) -> MicCodec {
        self.codec
    }

    pub(crate) fn set_dtx(&self, enabled: bool) {
        self.control.dtx.store(enabled, Ordering::Release);
    }

    pub(crate) fn set_loss_fraction(&self, loss_fraction: f64) {
        self.control
            .loss_milli
            .store(loss_to_milli(loss_fraction), Ordering::Release);
    }

    /// Stops the encoder thread cleanly. When `emit_pause` is `true` (normal mute / PTT release
    /// on a live attempt), the worker immediately emits 3× `FLAG_PAUSE` packets before draining
    /// the capture ring and exiting. Must NEVER be called while holding a lock.
    pub(crate) fn stop(mut self, emit_pause: bool) {
        self.control.emit_pause.store(emit_pause, Ordering::Release);
        self.control.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}

impl Drop for MicEncoderWorker {
    fn drop(&mut self) {
        self.control.emit_pause.store(false, Ordering::Release);
        self.control.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}

fn loss_to_milli(loss_fraction: f64) -> u32 {
    if !loss_fraction.is_finite() || loss_fraction <= 0.0 {
        0
    } else {
        (loss_fraction.clamp(0.0, 1.0) * 1000.0).round() as u32
    }
}

fn encoder_loop(
    input: Arc<MicInputPort>,
    sender: MicSendHandle,
    stats: Arc<MicStatsCounters>,
    control: Arc<WorkerControl>,
    mut encoder: MicEncoder,
    codec: MicCodec,
    mut current_dtx: bool,
) {
    let mut current_loss_perc = MIC_PACKET_LOSS_DEFAULT_PERC;

    let frame_len = codec.frame_len();
    let mut pcm = [0.0f32; MIC_FRAME_LEN];
    let mut out = [0u8; BODY_MAX_LEN];
    let mut aec: Option<AecProcessor> = None;
    let mut denoiser: Option<MicNoiseSuppressor> = None;

    while !control.stop.load(Ordering::Acquire) {
        let want_dtx = control.dtx.load(Ordering::Acquire);
        if want_dtx != current_dtx && encoder.set_dtx(want_dtx).is_ok() {
            current_dtx = want_dtx;
        }
        let loss_milli = control.loss_milli.load(Ordering::Acquire);
        let p_level = f64::from(loss_milli) / 1000.0;
        let target_loss_perc =
            ((loss_milli / 10) as i32).clamp(MIC_PACKET_LOSS_MIN_PERC, MIC_PACKET_LOSS_MAX_PERC);
        if target_loss_perc != current_loss_perc
            && encoder.set_packet_loss_perc(target_loss_perc).is_ok()
        {
            current_loss_perc = target_loss_perc;
        }

        let Some(capture_us) =
            input.pop_frame_with_dsp(&mut pcm[..frame_len], &mut aec, &mut denoiser)
        else {
            std::thread::park_timeout(ENCODER_WAIT);
            continue;
        };
        match encoder.encode_packet_f32(&pcm[..frame_len], capture_us, p_level, &mut out) {
            Ok(Some(len)) => match sender.send_mic_audio(&out[..len]) {
                Ok(()) => {
                    stats.packets_sent.fetch_add(1, Ordering::Relaxed);
                    stats.bytes_sent.fetch_add(len as u64, Ordering::Relaxed);
                }
                Err(_) => {
                    encoder.note_send_failed();
                    stats.packets_dropped.fetch_add(1, Ordering::Relaxed);
                }
            },
            Ok(None) => {}
            Err(_) => {
                stats.packets_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    // Mute / Push-to-Talk release: immediately emit 3× FLAG_PAUSE packets so the host ramps out
    // cleanly over 5 ms to digital zero and flushes its playout buffer.
    if control.emit_pause.load(Ordering::Acquire) && sender.is_ready() {
        encoder.set_paused(true);
        let silence = [0.0f32; MIC_FRAME_LEN];
        let mut capture_us = crate::clock::now_us();
        while let Ok(Some(len)) =
            encoder.encode_packet_f32(&silence[..frame_len], capture_us, 0.0, &mut out)
        {
            match sender.send_mic_audio(&out[..len]) {
                Ok(()) => {
                    stats.packets_sent.fetch_add(1, Ordering::Relaxed);
                    stats.bytes_sent.fetch_add(len as u64, Ordering::Relaxed);
                }
                Err(_) => {
                    stats.packets_dropped.fetch_add(1, Ordering::Relaxed);
                    break;
                }
            }
            capture_us = capture_us.saturating_add(codec.frame_us());
        }
    }
    input.drain_all();
}
