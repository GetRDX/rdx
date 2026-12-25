//! Portable GTK 4 session pill and microphone UI rules: icon selection, live/amber CSS class
//! mapping, persistent hidden-pill active-mic indicator visibility, level quantization, and
//! Toggle vs Hold-to-Talk keyboard chord transitions.

/// Activation mode mirror for portable Linux tests (`rdx-viewer-core` is Linux-only in
/// `rdx-app-linux/Cargo.toml`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinuxMicMode {
    Toggle,
    HoldToTalk,
}

/// Action requested by `ShortcutKeys + M` or Hold-to-Talk key release / focus loss.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinuxMicChordAction {
    Enable,
    Disable,
}

/// Symbolic freedesktop icon name for the microphone pill button.
pub fn mic_icon_name(is_live: bool) -> &'static str {
    if is_live {
        "audio-input-microphone-symbolic"
    } else {
        "microphone-sensitivity-muted-symbolic"
    }
}

/// Whether the persistent pulsing red microphone indicator dot should be visible at the top
/// edge of the session window: shown whenever the microphone is live and the session pill is
/// hidden so an active microphone is never invisible.
pub fn show_persistent_mic_indicator(mic_active_indicator: bool, pill_visible: bool) -> bool {
    mic_active_indicator && !pill_visible
}

/// Quantizes a normalized `[0.0, 1.0]` atomic meter level into `0..=100` for `gtk::LevelBar`,
/// clamping NaN/Inf/out-of-range values safely.
pub fn level_to_percent(level: f32) -> u32 {
    if !level.is_finite() {
        return 0;
    }
    (level.clamp(0.0, 1.0) * 100.0).round() as u32
}

/// CSS accent class for a pill button (`is_live` red takes precedence over `is_amber` warning).
pub fn pill_accent_class(is_live: bool, is_amber: bool) -> Option<&'static str> {
    if is_live {
        Some("rdx-live")
    } else if is_amber {
        Some("rdx-amber")
    } else {
        None
    }
}

/// Local Toggle / Hold-to-Talk keyboard chord controller for `ShortcutKeys + M`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinuxMicChordController {
    ptt_held: bool,
}

impl LinuxMicChordController {
    pub fn on_chord_down(
        &mut self,
        mode: LinuxMicMode,
        is_currently_on: bool,
    ) -> Option<LinuxMicChordAction> {
        match mode {
            LinuxMicMode::Toggle => {
                self.ptt_held = false;
                Some(if is_currently_on {
                    LinuxMicChordAction::Disable
                } else {
                    LinuxMicChordAction::Enable
                })
            }
            LinuxMicMode::HoldToTalk => {
                if self.ptt_held {
                    return None;
                }
                self.ptt_held = true;
                (!is_currently_on).then_some(LinuxMicChordAction::Enable)
            }
        }
    }

    pub fn on_key_up(&mut self, mode: LinuxMicMode) -> Option<LinuxMicChordAction> {
        if !std::mem::take(&mut self.ptt_held) {
            return None;
        }
        (mode == LinuxMicMode::HoldToTalk).then_some(LinuxMicChordAction::Disable)
    }

    pub fn on_focus_lost(&mut self) -> Option<LinuxMicChordAction> {
        std::mem::take(&mut self.ptt_held).then_some(LinuxMicChordAction::Disable)
    }

    pub fn on_mode_changed(&mut self, new_mode: LinuxMicMode) -> Option<LinuxMicChordAction> {
        if new_mode != LinuxMicMode::HoldToTalk && std::mem::take(&mut self.ptt_held) {
            return Some(LinuxMicChordAction::Disable);
        }
        None
    }

    pub fn reset(&mut self) {
        self.ptt_held = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The persistent active-mic dot appears whenever the microphone is active and the pill is
    /// hidden, and never appears while the mic is off; live red styling overrides amber warning.
    #[test]
    fn pill_indicator_icons_and_level_quantization_follow_mic_state() {
        assert_eq!(mic_icon_name(true), "audio-input-microphone-symbolic");
        assert_eq!(
            mic_icon_name(false),
            "microphone-sensitivity-muted-symbolic"
        );

        assert!(show_persistent_mic_indicator(true, false));
        assert!(!show_persistent_mic_indicator(true, true));
        assert!(!show_persistent_mic_indicator(false, false));
        assert!(!show_persistent_mic_indicator(false, true));

        assert_eq!(pill_accent_class(true, false), Some("rdx-live"));
        assert_eq!(pill_accent_class(true, true), Some("rdx-live"));
        assert_eq!(pill_accent_class(false, true), Some("rdx-amber"));
        assert_eq!(pill_accent_class(false, false), None);

        assert_eq!(level_to_percent(0.0), 0);
        assert_eq!(level_to_percent(0.635), 64);
        assert_eq!(level_to_percent(1.5), 100);
        assert_eq!(level_to_percent(-0.2), 0);
        assert_eq!(level_to_percent(f32::NAN), 0);
        assert_eq!(level_to_percent(f32::INFINITY), 0);
    }

    /// Hold-to-Talk suppresses repeat presses and always disarms on key release, focus loss, or
    /// switching back to Continuous mode.
    #[test]
    fn linux_mic_chord_controller_handles_toggle_ptt_and_focus_loss() {
        let mut ctrl = LinuxMicChordController::default();
        assert_eq!(
            ctrl.on_chord_down(LinuxMicMode::Toggle, false),
            Some(LinuxMicChordAction::Enable)
        );
        assert_eq!(
            ctrl.on_chord_down(LinuxMicMode::Toggle, true),
            Some(LinuxMicChordAction::Disable)
        );

        assert_eq!(
            ctrl.on_chord_down(LinuxMicMode::HoldToTalk, false),
            Some(LinuxMicChordAction::Enable)
        );
        assert_eq!(
            ctrl.on_chord_down(LinuxMicMode::HoldToTalk, true),
            None,
            "held repeat ignored"
        );
        assert_eq!(
            ctrl.on_key_up(LinuxMicMode::HoldToTalk),
            Some(LinuxMicChordAction::Disable)
        );

        assert_eq!(
            ctrl.on_chord_down(LinuxMicMode::HoldToTalk, false),
            Some(LinuxMicChordAction::Enable)
        );
        assert_eq!(ctrl.on_focus_lost(), Some(LinuxMicChordAction::Disable));
        assert_eq!(ctrl.on_focus_lost(), None);
    }
}
