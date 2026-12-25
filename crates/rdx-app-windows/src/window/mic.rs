//! Portable microphone capture, two-tier AEC selection, privacy error classification, device
//! mapping, active-indicator geometry, and keyboard chord rules for the Windows viewer.
//!
//! Everything here is plain Rust that compiles and tests on every platform; the Win32 / WASAPI
//! edge lives in `win::mic`.

use std::collections::HashSet;
use std::f32::consts::TAU;

use rdx_app_chrome::model::MicInputDevice;
use rdx_app_windows::kit::{Metrics, Rect};

/// Target capture format expected by `rdx-viewer-core` (`RDX_AUDIO_INPUT_SAMPLE_RATE`).
pub const MIC_SAMPLE_RATE: u32 = 48_000;
/// Target mono channel count expected by `rdx-viewer-core` (`RDX_AUDIO_INPUT_CHANNELS`).
pub const MIC_CHANNELS: u16 = 1;

/// Supported shared-mode capture mix-format bounds.
pub const MIN_CAPTURE_RATE: u32 = 8_000;
pub const MAX_CAPTURE_RATE: u32 = 192_000;
pub const MAX_CAPTURE_CHANNELS: u16 = 8;

/// Standard Windows HRESULT codes mapped to microphone capture errors.
pub const HRESULT_ACCESS_DENIED: i32 = 0x8007_0005_u32 as i32;
pub const HRESULT_NOT_FOUND: i32 = 0x8007_0490_u32 as i32;
pub const HRESULT_DEVICE_INVALIDATED: i32 = 0x8889_0004_u32 as i32;
pub const HRESULT_SERVICE_NOT_RUNNING: i32 = 0x8889_0010_u32 as i32;

/// GUID (`u128`) for `AUDIO_EFFECT_TYPE_ACOUSTIC_ECHO_CANCELLATION`
/// (`{6f64adbe-8211-11e2-8c70-2c27d7f001fa}`).
pub const AEC_EFFECT_GUID_U128: u128 = 0x6f64adbe_8211_11e2_8c70_2c27d7f001fa;

/// Persistent live-microphone indicator size and offset beside the top-edge pill anchor.
pub const MIC_INDICATOR_SIZE: f32 = Metrics::STATUS_DOT + 4.0;
pub const MIC_INDICATOR_GAP: f32 = 6.0;
const MIC_PULSE_PERIOD_MS: u64 = 1_600;

/// Supported PCM sample encodings from WASAPI shared-mode capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureSampleEncoding {
    Float32,
    Int16,
}

/// Validated shared-mode capture device mix format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureMixFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub encoding: CaptureSampleEncoding,
}

impl CaptureMixFormat {
    pub const NATIVE: Self = Self {
        sample_rate: MIC_SAMPLE_RATE,
        channels: MIC_CHANNELS,
        encoding: CaptureSampleEncoding::Float32,
    };

    pub fn is_valid(&self) -> bool {
        (MIN_CAPTURE_RATE..=MAX_CAPTURE_RATE).contains(&self.sample_rate)
            && (1..=MAX_CAPTURE_CHANNELS).contains(&self.channels)
    }

    pub fn bytes_per_sample(&self) -> usize {
        match self.encoding {
            CaptureSampleEncoding::Float32 => 4,
            CaptureSampleEncoding::Int16 => 2,
        }
    }

    pub fn bytes_per_frame(&self) -> usize {
        usize::from(self.channels) * self.bytes_per_sample()
    }
}

/// Zero-allocation steady-state converter from a WASAPI shared-mode capture mix format
/// (any supported sample rate, 1..=8 channels, `f32` or `i16`) to 48 kHz mono `f32`.
///
/// Mirrors `win::sound::OutputAdapter`'s 4-tap cubic Hermite resampling so non-48 kHz
/// headsets and multichannel microphones work cleanly without per-packet heap allocations.
pub struct CaptureAdapter {
    mix: CaptureMixFormat,
    /// Source device frames per 48 kHz output frame.
    step: f64,
    /// Fractional read position into `history` (index 0 is the 1-frame lookbehind tap).
    phase: f64,
    /// Mono downmixed source samples waiting to be resampled.
    history: Vec<f32>,
    /// Reusable 48 kHz mono `f32` output buffer.
    output: Vec<f32>,
}

impl CaptureAdapter {
    pub fn new(mix: CaptureMixFormat, max_device_frames: u32) -> Self {
        let rate = mix.sample_rate.max(1);
        let step = f64::from(rate) / f64::from(MIC_SAMPLE_RATE);
        let max_in = usize::try_from(max_device_frames).unwrap_or(0).max(960);
        let max_out = ((max_in as f64 / step).ceil() as usize).saturating_add(16);
        let mut history = Vec::with_capacity(if mix.sample_rate == MIC_SAMPLE_RATE {
            0
        } else {
            max_in.saturating_add(16)
        });
        if mix.sample_rate != MIC_SAMPLE_RATE {
            // Seed 1 lookbehind sample + 1 initial sample so 4-tap cubic Hermite always has
            // valid taps [base, base+1, base+2, base+3] starting at phase = 0.0.
            history.resize(2, 0.0);
        }
        Self {
            mix,
            step,
            phase: 0.0,
            history,
            output: Vec::with_capacity(max_out),
        }
    }

    pub fn frame_bytes(&self) -> usize {
        self.mix.bytes_per_frame()
    }

    /// Converts one WASAPI capture packet (`raw` bytes, `frames` device frames) into 48 kHz
    /// mono `f32` samples stored in the adapter's internal buffer.
    ///
    /// When `is_silent` is true (`AUDCLNT_BUFFERFLAGS_SILENT`), `raw` is ignored and exact
    /// zeros are fed so capture timing stays continuous without reading uninitialized memory.
    pub fn convert_packet(&mut self, raw: &[u8], frames: usize, is_silent: bool) -> &[f32] {
        self.output.clear();
        if frames == 0 {
            return &self.output;
        }
        let frame_bytes = self.mix.bytes_per_frame();
        let usable_frames = if is_silent {
            frames
        } else {
            raw.len()
                .checked_div(frame_bytes)
                .map_or(0, |avail| frames.min(avail))
        };
        if usable_frames == 0 {
            return &self.output;
        }

        if self.mix.sample_rate == MIC_SAMPLE_RATE {
            self.output.reserve(usable_frames);
            if is_silent {
                self.output.resize(usable_frames, 0.0);
            } else {
                downmix_into(raw, usable_frames, self.mix, &mut self.output);
            }
            return &self.output;
        }

        if is_silent {
            let new_len = self.history.len().saturating_add(usable_frames);
            self.history.resize(new_len, 0.0);
        } else {
            downmix_into(raw, usable_frames, self.mix, &mut self.history);
        }

        let hist_len = self.history.len();
        while (self.phase.floor() as usize).saturating_add(3) < hist_len {
            let base = self.phase.floor() as usize;
            let t = (self.phase - base as f64) as f32;
            let sample = cubic_hermite(
                self.history[base],
                self.history[base + 1],
                self.history[base + 2],
                self.history[base + 3],
                t,
            )
            .clamp(-1.0, 1.0);
            self.output.push(sample);
            self.phase += self.step;
        }

        let drop_frames = (self.phase.floor() as usize).min(self.history.len());
        if drop_frames > 0 {
            let remain = self.history.len() - drop_frames;
            if remain > 0 {
                self.history.copy_within(drop_frames.., 0);
            }
            self.history.truncate(remain);
            self.phase -= drop_frames as f64;
        }
        &self.output
    }
}

fn downmix_into(raw: &[u8], frames: usize, mix: CaptureMixFormat, dst: &mut Vec<f32>) {
    let channels = usize::from(mix.channels);
    let inv_channels = 1.0_f32 / (channels as f32);
    match mix.encoding {
        CaptureSampleEncoding::Float32 => {
            let frame_bytes = channels * 4;
            for frame in 0..frames {
                let base = frame * frame_bytes;
                let mut sum = 0.0_f32;
                for ch in 0..channels {
                    let off = base + ch * 4;
                    let sample =
                        f32::from_le_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]]);
                    if sample.is_finite() {
                        sum += sample;
                    }
                }
                dst.push((sum * inv_channels).clamp(-1.0, 1.0));
            }
        }
        CaptureSampleEncoding::Int16 => {
            let frame_bytes = channels * 2;
            for frame in 0..frames {
                let base = frame * frame_bytes;
                let mut sum = 0.0_f32;
                for ch in 0..channels {
                    let off = base + ch * 2;
                    let sample = i16::from_le_bytes([raw[off], raw[off + 1]]);
                    sum += f32::from(sample) / 32_768.0_f32;
                }
                dst.push((sum * inv_channels).clamp(-1.0, 1.0));
            }
        }
    }
}

#[inline]
fn cubic_hermite(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let c0 = y1;
    let c1 = 0.5 * (y2 - y0);
    let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
    ((c3 * t + c2) * t + c1) * t + c0
}

/// Results of probing Windows 11 OS/APO acoustic echo cancellation on an opened capture client.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AecProbe {
    /// `IAudioClient::GetService::<IAcousticEchoCancellationControl>()` succeeded.
    pub has_aec_control: bool,
    /// `SetEchoCancellationRenderEndpoint(active_render_device_id)` succeeded against the
    /// viewer's live render endpoint.
    pub render_endpoint_bound: bool,
    /// `IAudioEffectsManager::GetAudioEffects()` reported
    /// `AUDIO_EFFECT_TYPE_ACOUSTIC_ECHO_CANCELLATION` in `AUDIO_EFFECT_STATE_ON`.
    pub effect_active: bool,
}

/// Active Windows AEC tier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AecTier {
    /// Tier 1: Windows 11 OS/APO AEC bound to `sound.rs`'s render endpoint; software AEC bypassed.
    OsApo,
    /// Tier 2: Pure-Rust software AEC (`rdx_direct_audio::AecProcessor`) inside `rdx-viewer-core`.
    SoftwareFallback,
}

/// Concrete flags passed to `ViewerSession` / `GuestSession` after probing AEC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AecDecision {
    pub tier: AecTier,
    pub software_aec: bool,
    pub viewer_aec_active: bool,
}

/// Selects Tier 1 OS/APO AEC when fully available and verified active, otherwise falls back to
/// Tier 2 pure-Rust software AEC in `rdx-viewer-core`. Never enables both at once.
pub fn select_aec_tier(probe: AecProbe) -> AecDecision {
    if probe.has_aec_control && probe.render_endpoint_bound && probe.effect_active {
        AecDecision {
            tier: AecTier::OsApo,
            software_aec: false,
            viewer_aec_active: true,
        }
    } else {
        AecDecision {
            tier: AecTier::SoftwareFallback,
            software_aec: true,
            viewer_aec_active: true,
        }
    }
}

/// Checks a list of `(effect_guid_u128, is_state_on)` pairs returned by `IAudioEffectsManager`.
pub fn is_aec_effect_on(effects: &[(u128, bool)]) -> bool {
    effects
        .iter()
        .any(|(guid, is_on)| *guid == AEC_EFFECT_GUID_U128 && *is_on)
}

/// Classified local capture error reported by the Windows capture thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureError {
    PermissionDenied,
    NoInputDevice,
    Lost,
    Failed,
}

/// Maps a Win32 / WASAPI HRESULT from capture initialization or capture loop calls.
pub fn classify_capture_hresult(code: i32) -> CaptureError {
    match code {
        HRESULT_ACCESS_DENIED => CaptureError::PermissionDenied,
        HRESULT_NOT_FOUND => CaptureError::NoInputDevice,
        HRESULT_DEVICE_INVALIDATED | HRESULT_SERVICE_NOT_RUNNING => CaptureError::Lost,
        _ => CaptureError::Failed,
    }
}

/// Detects Windows Microphone Privacy silent-denied capture: when desktop app microphone access
/// is disabled in Windows Settings, WASAPI often opens the capture stream without returning
/// `E_ACCESSDENIED` and instead marks every buffer `AUDCLNT_BUFFERFLAGS_SILENT` from frame 0.
///
/// Once any non-silent packet is observed, the stream is known to have OS microphone permission
/// and subsequent silent buffers (e.g., hardware mute switch) are never misclassified.
#[derive(Clone, Debug)]
pub struct SilentDenyDetector {
    threshold_frames: u64,
    silent_frames_at_start: u64,
    seen_non_silent: bool,
    reported: bool,
}

impl SilentDenyDetector {
    /// Creates a detector that triggers after ~1 second of unbroken startup
    /// `AUDCLNT_BUFFERFLAGS_SILENT` packets at `sample_rate` Hz.
    pub fn for_sample_rate(sample_rate: u32) -> Self {
        Self {
            threshold_frames: u64::from(sample_rate.max(MIN_CAPTURE_RATE)),
            silent_frames_at_start: 0,
            seen_non_silent: false,
            reported: false,
        }
    }

    /// Observes one capture packet. Returns `true` exactly once when startup silence crosses the
    /// Windows privacy-denial threshold.
    pub fn observe(&mut self, frames: u32, is_silent_flag: bool) -> bool {
        if frames == 0 || self.reported || self.seen_non_silent {
            return false;
        }
        if !is_silent_flag {
            self.seen_non_silent = true;
            return false;
        }
        self.silent_frames_at_start = self
            .silent_frames_at_start
            .saturating_add(u64::from(frames));
        if self.silent_frames_at_start >= self.threshold_frames {
            self.reported = true;
            true
        } else {
            false
        }
    }
}

/// Raw endpoint metadata read from Windows `IMMDeviceEnumerator`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawCaptureDevice {
    pub id: String,
    pub friendly_name: String,
    pub is_default: bool,
}

/// Normalizes enumerated capture endpoints into deduplicated, stably sorted `MicInputDevice`
/// entries for the Microphone popover (default endpoint first, then alphabetical).
pub fn map_capture_devices(raw: Vec<RawCaptureDevice>) -> Vec<MicInputDevice> {
    let mut seen = HashSet::new();
    let mut filtered: Vec<RawCaptureDevice> = raw
        .into_iter()
        .filter_map(|mut dev| {
            let id = dev.id.trim().to_owned();
            let name = dev.friendly_name.trim().to_owned();
            if id.is_empty() || name.is_empty() || !seen.insert(id.clone()) {
                return None;
            }
            dev.id = id;
            dev.friendly_name = name;
            Some(dev)
        })
        .collect();

    filtered.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| {
                a.friendly_name
                    .to_lowercase()
                    .cmp(&b.friendly_name.to_lowercase())
            })
            .then_with(|| a.id.cmp(&b.id))
    });

    filtered
        .into_iter()
        .map(|dev| MicInputDevice {
            id: dev.id,
            name: dev.friendly_name,
        })
        .collect()
}

/// Keeps the selected capture device id if it still exists in `devices`, otherwise falls back
/// to `None` (System Default).
pub fn reconcile_selected_device(
    selected: Option<&str>,
    devices: &[MicInputDevice],
) -> Option<String> {
    let id = selected?;
    devices
        .iter()
        .any(|dev| dev.id == id)
        .then(|| id.to_owned())
}

/// Places the persistent active-microphone indicator dot beside the top-edge anchor so it
/// remains visible even when the session pill is auto-hidden.
pub fn mic_indicator_rect(anchor: Rect, view_width: f32) -> Rect {
    let side = MIC_INDICATOR_SIZE;
    let y = (anchor.y + (anchor.h - side) / 2.0).max(2.0);
    let right_x = anchor.right() + MIC_INDICATOR_GAP;
    let x = if right_x + side <= view_width {
        right_x
    } else {
        (anchor.x - MIC_INDICATOR_GAP - side).max(0.0)
    };
    Rect::new(x, y, side, side)
}

/// Opacity (`0.45..=1.0`) for the pulsing live-microphone dot. Respects Windows Reduced Motion
/// by holding steady full opacity when `is_reduced_motion` is true.
pub fn mic_dot_pulse_alpha(now_ms: u64, is_reduced_motion: bool) -> f32 {
    if is_reduced_motion {
        return 1.0;
    }
    let phase = (now_ms % MIC_PULSE_PERIOD_MS) as f32 / MIC_PULSE_PERIOD_MS as f32;
    0.725 + 0.275 * (phase * TAU).sin()
}

/// Activation mode for the microphone shortcut, named here because `rdx-viewer-core` is a
/// Windows-only direct dependency of this crate (matching [`super::sound::OutputWord`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicActivationMode {
    Toggle,
    HoldToTalk,
}

/// Action requested by the microphone keyboard shortcut (`Ctrl+Alt+Shift+M`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicChordAction {
    Enable,
    Disable,
}

/// Local keyboard chord state machine supporting both Continuous (Toggle) and Hold-to-Talk.
///
/// In Hold-to-Talk mode, key auto-repeats while held are ignored, releasing the chord key or
/// losing window focus always disarms the microphone so it never gets stuck ON.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MicChordController {
    ptt_held: bool,
}

impl MicChordController {
    pub fn on_chord_down(
        &mut self,
        mode: MicActivationMode,
        is_currently_on: bool,
    ) -> Option<MicChordAction> {
        match mode {
            MicActivationMode::Toggle => {
                self.ptt_held = false;
                Some(if is_currently_on {
                    MicChordAction::Disable
                } else {
                    MicChordAction::Enable
                })
            }
            MicActivationMode::HoldToTalk => {
                if self.ptt_held {
                    return None;
                }
                self.ptt_held = true;
                (!is_currently_on).then_some(MicChordAction::Enable)
            }
        }
    }

    pub fn on_chord_key_up(&mut self, mode: MicActivationMode) -> Option<MicChordAction> {
        if !std::mem::take(&mut self.ptt_held) {
            return None;
        }
        (mode == MicActivationMode::HoldToTalk).then_some(MicChordAction::Disable)
    }

    pub fn on_focus_lost(&mut self) -> Option<MicChordAction> {
        std::mem::take(&mut self.ptt_held).then_some(MicChordAction::Disable)
    }

    pub fn on_mode_changed(&mut self, new_mode: MicActivationMode) -> Option<MicChordAction> {
        if new_mode != MicActivationMode::HoldToTalk && std::mem::take(&mut self.ptt_held) {
            return Some(MicChordAction::Disable);
        }
        None
    }

    pub fn reset(&mut self) {
        self.ptt_held = false;
    }
}

/// Outcome of draining queued WASAPI capture packets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrainOutcome {
    Ok,
    PermissionDenied,
    Lost,
}

impl From<CaptureError> for DrainOutcome {
    fn from(error: CaptureError) -> Self {
        match error {
            CaptureError::PermissionDenied => Self::PermissionDenied,
            CaptureError::NoInputDevice | CaptureError::Lost | CaptureError::Failed => Self::Lost,
        }
    }
}

/// One packet acquired from `IAudioCaptureClient::GetBuffer`.
pub struct WasapiPacket<'a> {
    /// Frame count reported by `GetBuffer` (`0` on `AUDCLNT_S_BUFFER_EMPTY`).
    pub frames: u32,
    /// True when `AUDCLNT_BUFFERFLAGS_SILENT` is set or the data pointer is null.
    pub is_silent: bool,
    /// Readable sample bytes for `frames` frames when `frames > 0 && !is_silent`; empty otherwise.
    pub raw: &'a [u8],
}

/// Minimal WASAPI `IAudioCaptureClient` packet boundary so zero-frame handling and
/// `ReleaseBuffer` pairing stay portable and unit-testable off Windows.
pub trait WasapiCaptureClient {
    fn next_packet_size(&mut self) -> Result<u32, CaptureError>;
    fn get_buffer(&mut self) -> Result<WasapiPacket<'_>, CaptureError>;
    fn release_buffer(&mut self, frames: u32) -> Result<(), CaptureError>;
}

/// Drains all currently queued WASAPI packets into `adapter` and `on_pcm`.
///
/// Never substitutes `GetNextPacketSize()` when `GetBuffer` returns `frames == 0`
/// (e.g. `AUDCLNT_S_BUFFER_EMPTY`): calls `release_buffer(0)` and returns [`DrainOutcome::Ok`]
/// immediately so no out-of-bounds read or phantom-silence infinite loop can occur.
pub fn drain_wasapi_packets<C: WasapiCaptureClient>(
    client: &mut C,
    adapter: &mut CaptureAdapter,
    silent_deny: &mut SilentDenyDetector,
    mut on_pcm: impl FnMut(&[f32]),
) -> DrainOutcome {
    loop {
        match client.next_packet_size() {
            Ok(0) => return DrainOutcome::Ok,
            Ok(_) => {}
            Err(err) => return err.into(),
        }
        let packet_action = match client.get_buffer() {
            Ok(packet) => {
                if packet.frames == 0 {
                    None
                } else {
                    let denied = silent_deny.observe(packet.frames, packet.is_silent);
                    if !denied {
                        let pcm = adapter.convert_packet(
                            packet.raw,
                            packet.frames as usize,
                            packet.is_silent,
                        );
                        if !pcm.is_empty() {
                            on_pcm(pcm);
                        }
                    }
                    Some((packet.frames, denied))
                }
            }
            Err(err) => return err.into(),
        };
        match packet_action {
            None => {
                return match client.release_buffer(0) {
                    Ok(()) => DrainOutcome::Ok,
                    Err(err) => err.into(),
                };
            }
            Some((frames, denied)) => {
                if let Err(err) = client.release_buffer(frames) {
                    return err.into();
                }
                if denied {
                    return DrainOutcome::PermissionDenied;
                }
            }
        }
    }
}

/// Enforces single-producer SPSC ownership and monotonic generation isolation across
/// asynchronous microphone capture start/stop and device-switch handoffs.
///
/// At most one capture worker (`active` or `retired`) ever exists at once, so two capture
/// threads can never write concurrently to `rdx-viewer-core`'s SPSC `MicInputPort`, and
/// late worker events carrying an older generation ID are ignored.
pub struct CaptureSlot<T> {
    active: Option<T>,
    retired: Option<T>,
    generation: u64,
    wanted: bool,
}

impl<T> Default for CaptureSlot<T> {
    fn default() -> Self {
        Self {
            active: None,
            retired: None,
            generation: 0,
            wanted: false,
        }
    }
}

impl<T> CaptureSlot<T> {
    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub fn has_retired(&self) -> bool {
        self.retired.is_some()
    }

    pub fn is_wanted(&self) -> bool {
        self.wanted
    }

    pub fn set_wanted(&mut self, wanted: bool) {
        self.wanted = wanted;
    }

    pub fn is_current(&self, generation: u64) -> bool {
        self.active.is_some() && self.generation == generation
    }

    /// Retires any active capture without overwriting a capture that is already retiring,
    /// advancing the generation ID so stale worker events from the retiring capture are
    /// ignored. Returns `true` if a retired capture still needs polling.
    pub fn stop(&mut self, stop_fn: impl FnOnce(&T)) -> bool {
        self.generation = self.generation.wrapping_add(1);
        if let Some(capture) = self.active.take() {
            stop_fn(&capture);
            debug_assert!(self.retired.is_none());
            self.retired = Some(capture);
        }
        self.retired.is_some()
    }

    /// Takes the retired capture once its worker thread has exited so the caller can drop it
    /// outside any cell borrow.
    pub fn reap_retired(&mut self, is_stopped: impl FnOnce(&T) -> bool) -> Option<T> {
        if self.retired.as_ref().is_some_and(is_stopped) {
            self.retired.take()
        } else {
            None
        }
    }

    /// Reserves the next generation ID to start a new capture when neither an active nor a
    /// retiring capture holds the SPSC port. Returns `None` while a retired worker is still
    /// stopping or a capture is already active.
    pub fn begin_start(&mut self) -> Option<u64> {
        if self.active.is_some() || self.retired.is_some() {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        Some(self.generation)
    }

    pub fn finish_start(&mut self, capture: T) {
        debug_assert!(self.active.is_none() && self.retired.is_none());
        self.active = Some(capture);
    }

    pub fn abort_start(&mut self) {
        self.wanted = false;
        self.generation = self.generation.wrapping_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tier 1 OS/APO AEC disables software AEC only when the APO control interface, active render
    /// endpoint binding, and live OS AEC effect are all verified; any missing prerequisite falls
    /// back to Tier 2 software AEC so echo cancellation is never lost or double-applied.
    #[test]
    fn aec_tier_selection_never_double_processes_and_falls_back_cleanly() {
        let tier1 = select_aec_tier(AecProbe {
            has_aec_control: true,
            render_endpoint_bound: true,
            effect_active: true,
        });
        assert_eq!(
            tier1,
            AecDecision {
                tier: AecTier::OsApo,
                software_aec: false,
                viewer_aec_active: true,
            }
        );

        let fallback_cases = [
            AecProbe {
                has_aec_control: false,
                render_endpoint_bound: true,
                effect_active: true,
            },
            AecProbe {
                has_aec_control: true,
                render_endpoint_bound: false,
                effect_active: true,
            },
            AecProbe {
                has_aec_control: true,
                render_endpoint_bound: true,
                effect_active: false,
            },
            AecProbe::default(),
        ];
        for probe in fallback_cases {
            let decision = select_aec_tier(probe);
            assert_eq!(
                decision,
                AecDecision {
                    tier: AecTier::SoftwareFallback,
                    software_aec: true,
                    viewer_aec_active: true,
                },
                "{probe:?}"
            );
        }

        assert!(is_aec_effect_on(&[
            (0x1234, true),
            (AEC_EFFECT_GUID_U128, true),
        ]));
        assert!(!is_aec_effect_on(&[(AEC_EFFECT_GUID_U128, false)]));
        assert!(!is_aec_effect_on(&[(0x1234, true)]));
    }

    /// Windows microphone privacy blocks either return `E_ACCESSDENIED` immediately or deliver
    /// unbroken `AUDCLNT_BUFFERFLAGS_SILENT` buffers from capture start; a microphone that has
    /// already produced non-silent buffers is never misclassified as permission-denied if muted.
    #[test]
    fn privacy_denial_and_hresult_classification_distinguish_denied_from_quiet_or_missing() {
        assert_eq!(
            classify_capture_hresult(HRESULT_ACCESS_DENIED),
            CaptureError::PermissionDenied
        );
        assert_eq!(
            classify_capture_hresult(HRESULT_NOT_FOUND),
            CaptureError::NoInputDevice
        );
        assert_eq!(
            classify_capture_hresult(HRESULT_DEVICE_INVALIDATED),
            CaptureError::Lost
        );
        assert_eq!(
            classify_capture_hresult(HRESULT_SERVICE_NOT_RUNNING),
            CaptureError::Lost
        );
        assert_eq!(
            classify_capture_hresult(0x8000_4002_u32 as i32),
            CaptureError::Failed
        );

        // Silent-denied from start triggers once after 1 second of silent-flagged frames.
        let mut denied = SilentDenyDetector::for_sample_rate(48_000);
        for _ in 0..99 {
            assert!(!denied.observe(480, true));
        }
        assert!(denied.observe(480, true), "1.0s unbroken silent flag");
        assert!(!denied.observe(480, true), "reported once");

        // Hardware mute after a real non-silent packet must never report PermissionDenied.
        let mut muted_later = SilentDenyDetector::for_sample_rate(48_000);
        assert!(!muted_later.observe(480, false));
        for _ in 0..200 {
            assert!(!muted_later.observe(480, true));
        }
    }

    /// Device mapping removes blank/duplicate endpoints, places the default device first, sorts
    /// remaining devices stably, and reconciles unplugged selections back to System Default.
    #[test]
    fn capture_device_mapping_deduplicates_orders_default_first_and_reconciles_unplug() {
        let mapped = map_capture_devices(vec![
            RawCaptureDevice {
                id: "dev-usb".into(),
                friendly_name: "USB Studio Mic".into(),
                is_default: false,
            },
            RawCaptureDevice {
                id: "dev-array".into(),
                friendly_name: "Array Mic".into(),
                is_default: false,
            },
            RawCaptureDevice {
                id: "dev-headset".into(),
                friendly_name: "  Headset Mic  ".into(),
                is_default: true,
            },
            RawCaptureDevice {
                id: "dev-usb".into(),
                friendly_name: "Duplicate USB".into(),
                is_default: false,
            },
            RawCaptureDevice {
                id: "  ".into(),
                friendly_name: "Nameless ID".into(),
                is_default: false,
            },
            RawCaptureDevice {
                id: "dev-blank".into(),
                friendly_name: "   ".into(),
                is_default: false,
            },
        ]);

        assert_eq!(
            mapped,
            vec![
                MicInputDevice {
                    id: "dev-headset".into(),
                    name: "Headset Mic".into(),
                },
                MicInputDevice {
                    id: "dev-array".into(),
                    name: "Array Mic".into(),
                },
                MicInputDevice {
                    id: "dev-usb".into(),
                    name: "USB Studio Mic".into(),
                },
            ]
        );
        assert_eq!(
            reconcile_selected_device(Some("dev-usb"), &mapped),
            Some("dev-usb".into())
        );
        assert_eq!(
            reconcile_selected_device(Some("dev-removed"), &mapped),
            None
        );
        assert_eq!(reconcile_selected_device(None, &mapped), None);
    }

    /// `CaptureAdapter` converts multichannel `f32`/`i16` and non-48 kHz streams (44.1 kHz and
    /// 192 kHz) to bounded 48 kHz mono `f32`, sanitizes NaN/Inf, and honors `AUDCLNT_BUFFERFLAGS_SILENT`.
    #[test]
    fn capture_adapter_downmixes_resamples_and_handles_silent_packets() {
        // Stereo 48 kHz Float32 with NaN/Inf + silent packet.
        let mut stereo48 = CaptureAdapter::new(
            CaptureMixFormat {
                sample_rate: 48_000,
                channels: 2,
                encoding: CaptureSampleEncoding::Float32,
            },
            480,
        );
        let mut raw = Vec::new();
        for s in [0.5_f32, -0.1, f32::NAN, 0.4, 2.0, 2.0] {
            raw.extend_from_slice(&s.to_le_bytes());
        }
        let out = stereo48.convert_packet(&raw, 3, false);
        assert_eq!(out.len(), 3);
        assert!((out[0] - 0.2).abs() < 1e-6);
        assert!(
            (out[1] - 0.2).abs() < 1e-6,
            "NaN sanitized to 0 before average"
        );
        assert_eq!(out[2], 1.0, "clamped to [-1, 1]");
        assert_eq!(stereo48.convert_packet(&[], 4, true), &[0.0, 0.0, 0.0, 0.0]);

        // 44.1 kHz Int16 mono -> 48 kHz mono preserves steady DC level and approximate frame ratio.
        let mut mono441 = CaptureAdapter::new(
            CaptureMixFormat {
                sample_rate: 44_100,
                channels: 1,
                encoding: CaptureSampleEncoding::Int16,
            },
            441,
        );
        let sample_i16 = 16_384_i16.to_le_bytes(); // +0.5
        let mut raw441 = Vec::with_capacity(4410 * 2);
        for _ in 0..4410 {
            raw441.extend_from_slice(&sample_i16);
        }
        let mut total_out = 0usize;
        let mut last_sample = 0.0_f32;
        for chunk in raw441.chunks(441 * 2) {
            let out = mono441.convert_packet(chunk, chunk.len() / 2, false);
            total_out += out.len();
            if let Some(&s) = out.last() {
                last_sample = s;
            }
        }
        // 100 ms of 44.1 kHz produces ~4800 samples at 48 kHz (within 4 frames of lookahead).
        assert!((4794..=4802).contains(&total_out), "total_out={total_out}");
        assert!((last_sample - 0.5).abs() < 1e-3, "last={last_sample}");

        // 192 kHz (step = 4.0) with tiny 2-frame packets never panics when consume >= history.len().
        let mut hi192 = CaptureAdapter::new(
            CaptureMixFormat {
                sample_rate: 192_000,
                channels: 1,
                encoding: CaptureSampleEncoding::Float32,
            },
            64,
        );
        let tiny: Vec<u8> = [0.25_f32, 0.25]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        let mut out192 = 0usize;
        for _ in 0..20 {
            out192 += hi192.convert_packet(&tiny, 2, false).len();
        }
        assert!((8..=12).contains(&out192), "out192={out192}");
    }

    /// Hold-to-Talk ignores key auto-repeats while held and always disarms on key release, focus
    /// loss, or mode switch; Toggle flips on each chord press.
    #[test]
    fn mic_chord_controller_handles_toggle_ptt_repeat_and_focus_loss() {
        let mut ctrl = MicChordController::default();
        assert_eq!(
            ctrl.on_chord_down(MicActivationMode::Toggle, false),
            Some(MicChordAction::Enable)
        );
        assert_eq!(
            ctrl.on_chord_down(MicActivationMode::Toggle, true),
            Some(MicChordAction::Disable)
        );
        assert_eq!(ctrl.on_chord_key_up(MicActivationMode::Toggle), None);

        assert_eq!(
            ctrl.on_chord_down(MicActivationMode::HoldToTalk, false),
            Some(MicChordAction::Enable)
        );
        assert_eq!(
            ctrl.on_chord_down(MicActivationMode::HoldToTalk, true),
            None,
            "auto-repeat ignored"
        );
        assert_eq!(
            ctrl.on_chord_key_up(MicActivationMode::HoldToTalk),
            Some(MicChordAction::Disable)
        );
        assert_eq!(ctrl.on_chord_key_up(MicActivationMode::HoldToTalk), None);

        assert_eq!(
            ctrl.on_chord_down(MicActivationMode::HoldToTalk, false),
            Some(MicChordAction::Enable)
        );
        assert_eq!(ctrl.on_focus_lost(), Some(MicChordAction::Disable));
        assert_eq!(ctrl.on_focus_lost(), None);
    }

    /// Persistent active-mic dot stays beside the top-edge anchor within view bounds and respects
    /// Reduced Motion by holding full alpha.
    #[test]
    fn mic_indicator_geometry_and_pulse_alpha_respect_bounds_and_reduced_motion() {
        let anchor = Rect::new(480.0, 0.0, 40.0, 14.0);
        let right = mic_indicator_rect(anchor, 1000.0);
        assert!(right.x >= anchor.right());
        assert!(right.right() <= 1000.0);

        let cramped = mic_indicator_rect(Rect::new(970.0, 0.0, 30.0, 14.0), 1000.0);
        assert!(cramped.right() <= 970.0, "flips to left of anchor at edge");

        assert_eq!(mic_dot_pulse_alpha(400, true), 1.0);
        for t in (0..MIC_PULSE_PERIOD_MS).step_by(100) {
            let a = mic_dot_pulse_alpha(t, false);
            assert!((0.44..=1.01).contains(&a), "alpha={a} at t={t}");
        }
    }

    /// When WASAPI `GetNextPacketSize` reports non-zero frames but `GetBuffer` returns `frames == 0`
    /// (`AUDCLNT_S_BUFFER_EMPTY`), `drain_wasapi_packets` never substitutes `packet_frames`, emits
    /// zero PCM, leaves `SilentDenyDetector` untouched, calls `ReleaseBuffer(0)` once, and exits
    /// cleanly without looping.
    #[test]
    fn drain_wasapi_packets_handles_zero_frames_from_get_buffer_without_oob_or_loop() {
        struct ZeroFrameClient {
            is_silent: bool,
            next_calls: usize,
            released: Vec<u32>,
            release_err: Option<CaptureError>,
        }

        impl WasapiCaptureClient for ZeroFrameClient {
            fn next_packet_size(&mut self) -> Result<u32, CaptureError> {
                self.next_calls += 1;
                assert!(self.next_calls <= 2, "must not spin on frames == 0");
                Ok(480)
            }

            fn get_buffer(&mut self) -> Result<WasapiPacket<'_>, CaptureError> {
                Ok(WasapiPacket {
                    frames: 0,
                    is_silent: self.is_silent,
                    raw: &[],
                })
            }

            fn release_buffer(&mut self, frames: u32) -> Result<(), CaptureError> {
                self.released.push(frames);
                match self.release_err {
                    Some(err) => Err(err),
                    None => Ok(()),
                }
            }
        }

        for is_silent in [false, true] {
            let mut client = ZeroFrameClient {
                is_silent,
                next_calls: 0,
                released: Vec::new(),
                release_err: None,
            };
            let mut adapter = CaptureAdapter::new(CaptureMixFormat::NATIVE, 480);
            let mut silent_deny = SilentDenyDetector::for_sample_rate(MIC_SAMPLE_RATE);
            let mut pcm_calls = 0usize;

            let outcome = drain_wasapi_packets(&mut client, &mut adapter, &mut silent_deny, |_| {
                pcm_calls += 1;
            });

            assert_eq!(outcome, DrainOutcome::Ok, "is_silent={is_silent}");
            assert_eq!(client.next_calls, 1, "exits immediately on frames == 0");
            assert_eq!(client.released, vec![0], "releases 0 frames");
            assert_eq!(pcm_calls, 0, "emits no phantom PCM");
            assert!(
                !silent_deny.observe(MIC_SAMPLE_RATE - 1, true),
                "zero-frame packet must not advance startup silent-deny counter"
            );
        }

        // Propagates ReleaseBuffer(0) errors cleanly.
        let mut failing = ZeroFrameClient {
            is_silent: false,
            next_calls: 0,
            released: Vec::new(),
            release_err: Some(CaptureError::Lost),
        };
        let mut adapter = CaptureAdapter::new(CaptureMixFormat::NATIVE, 480);
        let mut silent_deny = SilentDenyDetector::for_sample_rate(MIC_SAMPLE_RATE);
        assert_eq!(
            drain_wasapi_packets(&mut failing, &mut adapter, &mut silent_deny, |_| {}),
            DrainOutcome::Lost
        );
        assert_eq!(failing.released, vec![0]);
    }

    /// `CaptureSlot` prevents concurrent SPSC capture workers during device switches or rapid
    /// off/on toggles and rejects stale worker events from any retired generation.
    #[test]
    fn capture_slot_serializes_retired_handoff_and_drops_stale_generations() {
        struct FakeCapture {
            id: u32,
            stop_called: std::rc::Rc<std::cell::Cell<bool>>,
            finished: std::rc::Rc<std::cell::Cell<bool>>,
        }

        let mut slot = CaptureSlot::<FakeCapture>::default();
        slot.set_wanted(true);
        let gen1 = slot.begin_start().expect("initial capture can start");
        let stop1 = std::rc::Rc::new(std::cell::Cell::new(false));
        let done1 = std::rc::Rc::new(std::cell::Cell::new(false));
        slot.finish_start(FakeCapture {
            id: 1,
            stop_called: std::rc::Rc::clone(&stop1),
            finished: std::rc::Rc::clone(&done1),
        });
        assert!(slot.is_current(gen1));

        // Device switch while live: retires capture 1 and blocks capture 2 until worker 1 exits.
        assert!(slot.stop(|cap| cap.stop_called.set(true)));
        assert!(stop1.get());
        assert!(!slot.is_current(gen1), "retiring worker events are stale");
        assert!(slot.has_retired());
        assert_eq!(
            slot.begin_start(),
            None,
            "cannot start second SPSC producer before retired worker stops"
        );
        assert!(slot.reap_retired(|cap| cap.finished.get()).is_none());

        // Worker 1 finishes -> reaped cleanly, capture 2 can now start on a new generation.
        done1.set(true);
        let reaped = slot
            .reap_retired(|cap| cap.finished.get())
            .expect("finished capture reaped");
        assert_eq!(reaped.id, 1);
        assert!(!slot.has_retired());

        let gen2 = slot.begin_start().expect("second capture can start");
        assert_ne!(gen1, gen2);
        let done2 = std::rc::Rc::new(std::cell::Cell::new(false));
        slot.finish_start(FakeCapture {
            id: 2,
            stop_called: std::rc::Rc::new(std::cell::Cell::new(false)),
            finished: done2,
        });
        assert!(!slot.is_current(gen1), "late event from gen1 ignored");
        assert!(slot.is_current(gen2));
    }
}
