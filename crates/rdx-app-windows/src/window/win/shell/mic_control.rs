//! The session window's viewer-to-host microphone controller (`win::mic` + `ViewerSession` +
//! `SessionChrome`).
//!
//! Runs entirely on the window's thread. Microphone forwarding ALWAYS starts OFF on connect,
//! reconnect, interruption, or display switch, and is never persisted across sessions.

use std::sync::Arc;

use rdx_app_chrome::model::{MicInputDevice, Popover};
use rdx_viewer_core::facade::{MicInputError, MicMode, MicUiState, ViewerSession};

use super::{now_ms, Shell};
use crate::window::mic::{
    reconcile_selected_device, AecDecision, MicActivationMode, MicChordAction,
};
use crate::window::win::bridge::{debug_line, Event, MicReports};
use crate::window::win::mic::{enumerate_capture_devices, MicCapture};

fn to_activation_mode(mode: MicMode) -> MicActivationMode {
    match mode {
        MicMode::Toggle => MicActivationMode::Toggle,
        MicMode::HoldToTalk => MicActivationMode::HoldToTalk,
    }
}

fn can_toggle(state: MicUiState) -> bool {
    !matches!(
        state,
        MicUiState::Unavailable
            | MicUiState::HostOff
            | MicUiState::DriverMissing
            | MicUiState::Disallowed
    )
}

impl Shell {
    /// Registers the microphone watcher on a newly adopted session and seeds initial state
    /// (always OFF) plus non-blocking capture device enumeration.
    pub(super) fn watch_mic(&self, session: &Arc<ViewerSession>) {
        session.watch_mic(Arc::new(MicReports(Arc::clone(&self.inbox))));
        let state = session.mic_state();
        let mode = session.mic_mode();
        let noise_suppression = session.is_mic_noise_suppression_enabled();
        self.chrome.with_model(|model| {
            model.mic_mode = mode;
            model.mic_noise_suppression = noise_suppression;
            model.set_mic_state(state);
        });
        self.refresh_mic_devices_async();
    }

    /// Enumerates active capture endpoints on a background thread so opening the Microphone
    /// popover never blocks the window thread on COM/WASAPI queries.
    pub(super) fn refresh_mic_devices_async(&self) {
        let inbox = Arc::clone(&self.inbox);
        let _ = std::thread::Builder::new()
            .name("rdx-mic-enum".into())
            .spawn(move || {
                let devices = enumerate_capture_devices();
                inbox.push(Event::MicDevices(devices));
            });
    }

    /// Applies a `MicUiState` change from `rdx-viewer-core`: updates the chrome model and
    /// starts or stops the local WASAPI capture thread accordingly.
    pub(super) fn mic_state_changed(&self, state: MicUiState) {
        self.chrome.with_model(|model| model.set_mic_state(state));
        if matches!(state, MicUiState::Starting | MicUiState::Active) && self.is_live() {
            self.mic.borrow_mut().set_wanted(true);
            if !self.mic.borrow().is_active() {
                self.start_mic_capture();
            }
        } else {
            self.mic.borrow_mut().set_wanted(false);
            self.stop_mic_capture();
            self.mic_chord.borrow_mut().reset();
        }
        self.wake_chrome();
    }

    /// Applies the capture thread's two-tier AEC probe result (Tier 1 Win11 OS/APO AEC or
    /// Tier 2 pure-Rust software AEC fallback inside `rdx-viewer-core`), ignoring stale worker
    /// generations.
    pub(super) fn mic_aec_decided(&self, generation: u64, decision: AecDecision) {
        if !self.mic.borrow().is_current(generation) {
            return;
        }
        if let Some(session) = self.session() {
            session.set_mic_software_aec(decision.software_aec);
            session.set_mic_aec_active(decision.viewer_aec_active);
        }
    }

    /// Applies a local capture failure (`PermissionDenied` or `NoInputDevice`) reported by the
    /// active capture thread, turning microphone forwarding OFF and updating `mic_note`.
    pub(super) fn mic_error_reported(&self, generation: u64, error: MicInputError) {
        if !self.mic.borrow().is_current(generation) {
            return;
        }
        self.mic.borrow_mut().set_wanted(false);
        self.stop_mic_capture();
        self.mic_chord.borrow_mut().reset();
        if let Some(session) = self.session() {
            session.set_mic_input_error(error);
        }
    }

    /// Applies a local capture interruption (endpoint removed, stalled, or default switched while
    /// live), turning the microphone OFF without auto-re-enabling.
    pub(super) fn mic_interrupted_reported(&self, generation: u64) {
        if !self.mic.borrow().is_current(generation) {
            return;
        }
        self.mic.borrow_mut().set_wanted(false);
        self.stop_mic_capture();
        self.mic_chord.borrow_mut().reset();
        if let Some(session) = self.session() {
            session.mic_interrupted();
        }
    }

    /// Updates the enumerated capture device list for the Microphone popover, reconciling any
    /// unplugged selection back to System Default.
    pub(super) fn mic_devices_updated(&self, devices: Vec<MicInputDevice>) {
        self.chrome.with_model(|model| {
            model.selected_mic_device =
                reconcile_selected_device(model.selected_mic_device.as_deref(), &devices);
            model.mic_devices = devices;
        });
    }

    /// User toggled microphone forwarding from the popover or keyboard shortcut.
    pub(super) fn set_mic_enabled(&self, enabled: bool) {
        let Some(session) = self.session() else {
            return;
        };
        if !enabled {
            self.mic.borrow_mut().set_wanted(false);
            self.stop_mic_capture();
            self.mic_chord.borrow_mut().reset();
            session.set_mic_enabled(false);
            return;
        }
        let allowed = self
            .chrome
            .model_snapshot(|model| model.has_microphone() && can_toggle(model.mic));
        if !allowed || !self.is_live() {
            return;
        }
        // Arm software AEC conservatively before the capture thread finishes probing Tier 1 OS
        // APO AEC; once the thread probes, `mic_aec_decided` bypasses software AEC if Tier 1 is
        // active so we never double-process and never leak unprotected echo on startup.
        session.set_mic_software_aec(true);
        session.set_mic_aec_active(true);
        session.set_mic_enabled(true);
    }

    /// User switched between Continuous (Toggle) and Hold-to-Talk in the Microphone popover.
    pub(super) fn set_mic_mode(&self, mode: MicMode) {
        self.chrome.with_model(|model| model.mic_mode = mode);
        if let Some(session) = self.session() {
            session.set_mic_mode(mode);
        }
        if self
            .mic_chord
            .borrow_mut()
            .on_mode_changed(to_activation_mode(mode))
            == Some(MicChordAction::Disable)
        {
            self.set_mic_enabled(false);
        }
    }

    /// User chose a capture device (`None` = System Default). Restarts capture immediately only
    /// if the microphone is already active/starting.
    pub(super) fn select_mic_device(&self, device_id: Option<String>) {
        let changed = self.chrome.with_model(|model| {
            if model.selected_mic_device == device_id {
                return false;
            }
            model.selected_mic_device = device_id;
            true
        });
        let should_restart = {
            let mic = self.mic.borrow();
            mic.is_active() || mic.is_wanted()
        };
        if changed && should_restart {
            self.stop_mic_capture();
            if self.mic.borrow().is_wanted() && self.is_live() {
                self.start_mic_capture();
            }
        }
    }

    /// Handles `ShortcutKeys + M` key-down (swallowed locally by `KeyTracker`).
    pub(super) fn mic_chord_down(&self) {
        let (allowed, mode, is_on) = self.chrome.model_snapshot(|model| {
            (
                model.has_microphone() && can_toggle(model.mic),
                model.mic_mode,
                matches!(model.mic, MicUiState::Starting | MicUiState::Active),
            )
        });
        if !allowed || !self.is_live() {
            return;
        }
        if let Some(action) = self
            .mic_chord
            .borrow_mut()
            .on_chord_down(to_activation_mode(mode), is_on)
        {
            self.set_mic_enabled(action == MicChordAction::Enable);
            self.refresh_chrome();
        }
    }

    /// Handles `M` key-up to disarm Hold-to-Talk immediately.
    pub(super) fn mic_chord_up(&self) {
        let mode = self.chrome.model_snapshot(|model| model.mic_mode);
        if self
            .mic_chord
            .borrow_mut()
            .on_chord_key_up(to_activation_mode(mode))
            == Some(MicChordAction::Disable)
        {
            self.set_mic_enabled(false);
            self.refresh_chrome();
        }
    }

    /// Disarms Hold-to-Talk if the window loses keyboard focus so the mic can never stick ON.
    pub(super) fn mic_focus_lost(&self) {
        if self.mic_chord.borrow_mut().on_focus_lost() == Some(MicChordAction::Disable) {
            self.set_mic_enabled(false);
            self.refresh_chrome();
        }
    }

    /// Polls the lock-free atomic input meter while the Microphone popover is open and the mic
    /// is starting/active, updating the meter bar in place without rebuilding the popover.
    pub(super) fn poll_mic_level(&self) {
        if self.chrome.open_popover_kind() != Some(Popover::Microphone) {
            return;
        }
        let Some(session) = self.session() else {
            return;
        };
        let is_on = self
            .chrome
            .model_snapshot(|model| matches!(model.mic, MicUiState::Starting | MicUiState::Active));
        if !is_on {
            return;
        }
        let level = session.mic_level();
        let changed = self.chrome.with_model(|model| {
            let prev_pct = (model.mic_level.clamp(0.0, 1.0) * 100.0).round() as u32;
            let next_pct = if level.is_finite() {
                (level.clamp(0.0, 1.0) * 100.0).round() as u32
            } else {
                0
            };
            model.mic_level = if level.is_finite() {
                level.clamp(0.0, 1.0)
            } else {
                0.0
            };
            prev_pct != next_pct
        });
        if changed {
            let now = now_ms();
            let refreshed = self.chrome.refresh(now);
            self.chrome_outcome("refresh", refreshed);
            self.repaint_chrome(now);
        }
    }

    /// Stops microphone capture and resets UI state when a session ends or tears down.
    pub(super) fn stop_mic(&self) {
        self.mic.borrow_mut().set_wanted(false);
        self.stop_mic_capture();
        self.mic_chord.borrow_mut().reset();
        self.chrome
            .with_model(|model| model.set_mic_state(MicUiState::Unavailable));
    }

    /// Polls any retired capture worker and starts a pending replacement strictly after the old
    /// worker thread has exited and released `rdx-viewer-core`'s SPSC `MicInputPort`.
    pub(super) fn poll_retired_mic(&self) {
        if !self.mic.borrow().has_retired() {
            return;
        }
        if !self.reap_retired_mic() {
            return;
        }
        let should_start = {
            let mic = self.mic.borrow();
            mic.is_wanted() && !mic.is_active()
        };
        if should_start
            && self.is_live()
            && !self.is_gone.get()
            && !self.closing.borrow().is_closing()
        {
            self.start_mic_capture();
        }
    }

    fn reap_retired_mic(&self) -> bool {
        let reaped = self.mic.borrow_mut().reap_retired(MicCapture::is_stopped);
        drop(reaped);
        !self.mic.borrow().has_retired()
    }

    fn start_mic_capture(&self) {
        let Some(session) = self.session() else {
            return;
        };
        if !self.reap_retired_mic() {
            self.arm();
            return;
        }
        let Some(generation) = self.mic.borrow_mut().begin_start() else {
            return;
        };
        // Arm software AEC conservatively before the capture thread finishes probing Tier 1 OS
        // APO AEC so device switches never leak unprotected echo on startup.
        session.set_mic_software_aec(true);
        session.set_mic_aec_active(true);
        let port = Arc::clone(&session).mic_port_handle();
        if port == 0 {
            debug_line("mic", "no audio input port was free");
            self.mic.borrow_mut().abort_start();
            session.set_mic_input_error(MicInputError::NoInputDevice);
            return;
        }
        let selected = self
            .chrome
            .model_snapshot(|model| model.selected_mic_device.clone());
        match MicCapture::start(
            generation,
            port,
            selected,
            Arc::clone(&self.render_endpoint),
            Arc::clone(&self.inbox),
        ) {
            Ok(capture) => {
                self.mic.borrow_mut().finish_start(capture);
            }
            Err(error) => {
                debug_line("mic", &format!("microphone capture did not start: {error}"));
                self.mic.borrow_mut().abort_start();
                session.set_mic_input_error(MicInputError::NoInputDevice);
            }
        }
    }

    fn stop_mic_capture(&self) {
        let has_retired = self.mic.borrow_mut().stop(MicCapture::stop);
        if has_retired {
            self.arm();
        }
    }
}
