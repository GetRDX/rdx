//! Viewer-to-host microphone forwarding controls and state
//! (`docs/superpowers/specs/2026-12-17-microphone-forwarding-design.md`).
//!
//! Captured 48 kHz mono float samples cross ONLY the lock-free C ABI in
//! `include/rdx_audio_input.h` (`rdx_viewer_audio_capture`), never this facade or any log.
//!
//! Invariant: microphone forwarding ALWAYS defaults OFF on connect, reconnect, display switch,
//! host refusal/pause, or OS audio interruption. The core never auto-enables the microphone
//! without an explicit user action.

#[cfg(feature = "media")]
use super::session::ViewerSession;
#[cfg(feature = "media")]
use super::SessionState;
#[cfg(feature = "media")]
use std::sync::Arc;

/// How the user activates microphone forwarding from the toolbar or shortcut.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MicMode {
    /// Click or press shortcut once to turn mic on, again to turn it off.
    #[default]
    Toggle,
    /// Hold to talk; releasing immediately mutes and emits pause markers.
    HoldToTalk,
}

/// Where the session's microphone forwarding stands.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MicUiState {
    /// The host did not settle `microphone` (Direct) / `OFFERS_EXT_MICROPHONE` (Guest), or the
    /// session has ended.
    #[default]
    Unavailable,
    /// Microphone forwarding is supported by the host and currently off (default on every
    /// connect, reconnect, display switch, or interruption).
    Off,
    /// The viewer requested mic activation (`MIC_REQUEST::Active` or `PushToTalk`) and is
    /// waiting for the host to confirm `MIC_STATE::Active`.
    Starting,
    /// The host has confirmed `MIC_STATE::Active` and the viewer is streaming microphone audio.
    /// Voice-command shortcuts (such as Skydive 1-tap `⌃Space`) MUST wait for this state.
    Active,
    /// The host owner turned microphone forwarding off in host settings (`MIC_STATE::HostOff`).
    HostOff,
    /// The host has no virtual microphone driver installed (`MIC_STATE::DriverMissing`). The
    /// toolbar control remains visible with the setup note.
    DriverMissing,
    /// The host's virtual microphone driver failed (`MIC_STATE::DriverError`).
    DriverError,
    /// The host paused microphone audio under severe network pressure (`MIC_STATE::Paused`).
    Paused,
    /// The host disallowed microphone forwarding for this session (`MIC_STATE::Disallowed`).
    Disallowed,
    /// This device has not granted microphone permission to RDX.
    PermissionDenied,
    /// This device has no microphone input available.
    NoInputDevice,
    /// Microphone was turned off automatically when the session reconnected.
    TurnedOffReconnect,
    /// Microphone was turned off automatically due to an OS audio interruption (e.g. phone call).
    TurnedOffInterrupted,
}

/// Local viewer-side microphone failure reported by a platform shell.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicInputError {
    /// OS microphone permission was denied or restricted.
    PermissionDenied,
    /// No local microphone capture device is available or capture failed to start.
    NoInputDevice,
}

/// Callback interface notified whenever [`MicUiState`] changes on a `ViewerSession` or
/// `GuestSession`. Called on the core's threads with no lock held; an implementation hands off
/// and returns.
#[cfg_attr(feature = "bindings", uniffi::export(foreign))]
pub trait MicEvents: Send + Sync {
    fn on_mic_state(&self, state: MicUiState);
}

/// Skydive 1-tap `⌃Space` race guard: returns `true` ONLY when the host has definitively
/// confirmed `MIC_STATE::Active` so host dictation never starts while the mic is still
/// `Starting`.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn is_mic_ready_for_voice_command(state: MicUiState) -> bool {
    state == MicUiState::Active
}

#[cfg(feature = "media")]
#[cfg_attr(feature = "bindings", uniffi::export)]
impl ViewerSession {
    /// Requests microphone forwarding on (`true`) or off (`false`). Turning off immediately stops
    /// capture streaming, emits 3× `FLAG_PAUSE` packets, resets the input meter, and sends
    /// `MIC_REQUEST::Off`. Local to this session and never persisted.
    pub fn set_mic_enabled(&self, enabled: bool) {
        self.guarded((), |shared| {
            if enabled && shared.state() != SessionState::Presenting {
                return;
            }
            if shared.mic.set_enabled(enabled) {
                shared.wake.notify_one();
            }
        });
    }

    /// Selects Toggle or Hold-to-Talk activation mode for this session.
    pub fn set_mic_mode(&self, mode: MicMode) {
        self.guarded((), |shared| {
            if shared.mic.set_mode(mode) {
                shared.wake.notify_one();
            }
        });
    }

    /// Reports whether the shell's capture device is running hardware or OS acoustic echo
    /// cancellation (e.g. iOS/macOS `VoiceProcessingIO`, Windows AEC APO, PipeWire echo-cancel).
    /// Sets `FLAG_VIEWER_AEC_ACTIVE` in `MIC_REQUEST` so the host does not double-process.
    pub fn set_mic_aec_active(&self, active: bool) {
        self.guarded((), |shared| {
            if shared.mic.set_hardware_aec(active) {
                shared.wake.notify_one();
            }
        });
    }

    /// Enables or disables in-core software acoustic echo cancellation (`PlaybackRefTap` +
    /// `AecProcessor` off the real-time thread) for Windows/Linux viewers without OS/hardware
    /// AEC. Leave `false` (default) on iOS/macOS where hardware VPIO runs AEC with zero overhead.
    pub fn set_mic_software_aec(&self, enabled: bool) {
        self.guarded((), |shared| {
            if let Some(tap) = shared.sound.output.set_software_aec_ref(enabled) {
                shared.mic.input().attach_playback_ref(tap);
            }
            if shared.mic.set_software_aec(enabled) {
                shared.wake.notify_one();
            }
        });
    }

    /// Enables or disables client-side microphone noise suppression (85 Hz wind high-pass +
    /// RNNoise with anti-voice-eating floor) on the encoder thread. Takes effect live mid-call;
    /// turning it off drops the suppressor state immediately with zero CPU cost.
    pub fn set_mic_noise_suppression(&self, enabled: bool) {
        self.guarded((), |shared| {
            shared.mic.set_noise_suppression(enabled);
        });
    }

    /// Whether client-side microphone noise suppression is enabled for this session.
    pub fn is_mic_noise_suppression_enabled(&self) -> bool {
        self.guarded(false, |shared| shared.mic.is_noise_suppression_enabled())
    }

    /// Reports an OS audio interruption (such as an incoming phone call or Siri on iOS).
    /// Immediately turns the microphone OFF, drains buffered samples, resets the input meter,
    /// and transitions to [`MicUiState::TurnedOffInterrupted`]. Never auto-resumes.
    pub fn mic_interrupted(&self) {
        self.guarded((), |shared| {
            if shared.mic.interrupted() {
                shared.wake.notify_one();
            }
        });
    }

    /// Reports a local capture error (permission denied or no input device), turning the
    /// microphone OFF and surfacing the matching [`MicUiState`].
    pub fn set_mic_input_error(&self, error: MicInputError) {
        self.guarded((), |shared| {
            if shared.mic.set_input_error(error) {
                shared.wake.notify_one();
            }
        });
    }

    /// Registers a UniFFI-safe watcher notified on every subsequent [`MicUiState`] change.
    /// Read [`Self::mic_state`] right after registering for the current state.
    pub fn watch_mic(&self, events: Arc<dyn MicEvents>) {
        self.guarded((), |shared| shared.mic.add_watcher(events));
    }

    /// Current microphone UI state.
    pub fn mic_state(&self) -> MicUiState {
        self.guarded(MicUiState::Unavailable, |shared| shared.mic.state())
    }

    /// Current activation mode (`Toggle` or `HoldToTalk`).
    pub fn mic_mode(&self) -> MicMode {
        self.guarded(MicMode::Toggle, |shared| shared.mic.mode())
    }

    /// Definitive Skydive 1-tap `⌃Space` race guard: `true` ONLY once the host has confirmed
    /// `MIC_STATE::Active` for the active stream.
    pub fn is_mic_active(&self) -> bool {
        self.mic_state() == MicUiState::Active
    }

    /// Lock-free atomic input meter level in `[0.0, 1.0]`.
    pub fn mic_level(&self) -> f32 {
        self.guarded(0.0, |shared| shared.mic.level())
    }

    /// Retains the C audio input port handle passed to `rdx_viewer_audio_capture`,
    /// `rdx_viewer_audio_input_level`, and `rdx_viewer_session_release_audio_input_port`.
    /// Release it once after stopping and disposing of the capture unit. Returns `0` while the
    /// session is not `Presenting` or if every port slot is taken.
    pub fn mic_port_handle(self: Arc<Self>) -> u64 {
        let is_presenting =
            self.guarded(false, |shared| shared.state() == SessionState::Presenting);
        if !is_presenting {
            return 0;
        }
        crate::mic_port::retain(&self)
    }
}
