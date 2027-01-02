//! The words the session window says that neither the core's `card_*`,
//! `pill_*` and `told` functions nor the core's `words` functions have.
//!
//! The sentences are `rdx-words`' (`rdx_words::app`), which the macOS app reads too, so that
//! the two shells cannot word a state apart; this module names the ones this shell uses and
//! holds what only this shell can say: the latched modifiers by the keys of this keyboard.

use rdx_words::app::{self, KeyboardKind, ModifierKey};

use super::send_keys::LatchedModifier;

/// The platform this shell runs on, for the few words that name it.
#[cfg(target_os = "macos")]
pub const PLATFORM: rdx_words::app_shell::Platform = rdx_words::app_shell::Platform::Mac;
#[cfg(windows)]
pub const PLATFORM: rdx_words::app_shell::Platform = rdx_words::app_shell::Platform::Windows;
#[cfg(target_os = "linux")]
pub const PLATFORM: rdx_words::app_shell::Platform = rdx_words::app_shell::Platform::Linux;

pub use rdx_words::app::{
    remote_desktop_of, window_title, ALLOW, AUDIO_DELAY, AUDIO_DELAY_NOTE,
    BITRATE_CEILING_HOSTS_OWN, CLIPBOARD_SYNC, CLIPBOARD_SYNC_NOTE, CLOSE, CODEC, COPY_DIAGNOSTICS,
    DEFAULT_QUALITY, DEFAULT_QUALITY_NOTE, DIAGNOSTICS_COPIED, FRAME_RATE_CAP, FRAME_RATE_CAP_NOTE,
    HOST_DRAWS_ITS_OWN_CURSOR, LATCHED_MODIFIERS_HEADING, MAXIMIZE, MINIMIZE, NAME_SHARING,
    NAME_SHARING_NOTE, PAIR, PRESS, RECONNECT_FOR, RECONNECT_FOR_NOTE, RESTORE, SESSION_WINDOW,
    SESSION_WINDOW_NOTE, SETTINGS_GROUP_CLIPBOARD_AND_PRIVACY, SETTINGS_GROUP_CONNECTION,
    SETTINGS_GROUP_CONTROLS_AND_DISPLAY, SETTINGS_GROUP_QUALITY, SETTINGS_GROUP_SESSIONS,
    SETTINGS_NOT_SAVED, SHORTCUT_KEYS, SHORTCUT_KEYS_NOTE, STAT_UNKNOWN, SYSTEM_SHORTCUTS,
    SYSTEM_SHORTCUTS_NOTE, VIDEO_RETRYING, VIDEO_STOPPED,
};

pub use rdx_words::quality::{
    quality_fps, quality_mbps, quality_percent, DONT_SHOW_AGAIN_FOR_THIS_HOST, HOST_UNSUPPORTED,
    MODE_AUTO, MODE_MANUAL, OPEN_QUALITY_SETTINGS, PRESET_LOW_BANDWIDTH, PRESET_SHARP_TEXT,
    PRESET_SMOOTH_MOTION, PRIORITY_BALANCED, PRIORITY_LEANING_PERFORMANCE,
    PRIORITY_LEANING_QUALITY, PRIORITY_PERFORMANCE, PRIORITY_QUALITY, QUALITY_BITRATE,
    QUALITY_FRAME_RATE, QUALITY_NO_LIMIT, QUALITY_OFF, QUALITY_ON, QUALITY_PRIORITY,
    QUALITY_RESOLUTION, REDUCE_SOUND, SOUND_REDUCED, SWITCH_TO_AUTO,
};
pub use rdx_words::quality::{
    QUALITY_MORE_OPTIONS as MORE_OPTIONS, QUALITY_PREVIOUS_OPTIONS as PREVIOUS_OPTIONS,
};

pub use rdx_words::audio::{MUTE, VOLUME};

pub use rdx_words::mic::{
    MICROPHONE, MIC_CONTINUOUS, MIC_DEFAULT_INPUT, MIC_HOLD_TO_TALK, MIC_HOST_DRIVER_MISSING,
    MIC_INPUT_DEVICE, MIC_LIVE, MIC_MODE, MIC_NOISE_SUPPRESSION, MIC_NOISE_SUPPRESSION_NOTE,
    MIC_OFF, MIC_ON,
};

pub use rdx_words::app_shell::POINTER;

pub use rdx_words::guest::LINK_OPENS_NOTHING;

/// The latched modifiers are named by the keys of this keyboard (Super on Linux, Option and
/// Command on a Mac).
pub fn modifier(modifier: LatchedModifier) -> &'static str {
    let key = match modifier {
        LatchedModifier::Control => ModifierKey::Control,
        LatchedModifier::Shift => ModifierKey::Shift,
        LatchedModifier::Alt => ModifierKey::Alt,
        LatchedModifier::Windows => ModifierKey::Meta,
    };
    #[cfg(target_os = "linux")]
    if key == ModifierKey::Meta {
        return app::SUPER_KEY;
    }
    app::modifier(KEYBOARD, key)
}

#[cfg(target_os = "macos")]
pub(crate) const KEYBOARD: KeyboardKind = KeyboardKind::Apple;
#[cfg(not(target_os = "macos"))]
pub(crate) const KEYBOARD: KeyboardKind = KeyboardKind::Windows;

/// The core words a command for a screen reader with its switch state ("Local pointer,
/// off"); a row shows the state by its box instead, and the words without it.
pub fn visible_text(spoken: &str) -> &str {
    spoken
        .strip_suffix(", on")
        .or_else(|| spoken.strip_suffix(", off"))
        .unwrap_or(spoken)
}

/// The Path control's spoken label carries the path word, which is all the control shows.
pub fn path_label(base: &str, word: &str) -> String {
    format!("{base}, {word}")
}

/// The title of a session window while it is RDX's: the host's name where the window knows
/// one. A window the app's owner opened knows none (no intent carries the host's name) and
/// is titled as the Mac app titles it, by what it is.
pub fn session_title(host: Option<&str>) -> String {
    window_title(host.unwrap_or(app::ADMITTED_NAME))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_the_owner_opened_is_titled_as_the_mac_app_titles_it_and_a_named_one_by_its_host() {
        assert_eq!(
            session_title(None),
            rdx_viewer_core::facade::app_words().admitted_title
        );
        assert_eq!(
            session_title(Some("Studio")),
            rdx_viewer_core::facade::window_title("Studio".to_owned())
        );
    }

    #[test]
    fn the_latched_modifiers_are_named_by_the_keys_of_this_computers_keyboard() {
        let names = LatchedModifier::ALL.map(modifier);
        #[cfg(windows)]
        assert_eq!(names, ["Control", "Shift", "Alt", "Windows"]);
        #[cfg(target_os = "macos")]
        assert_eq!(names, ["Control", "Shift", "Option", "Command"]);
        // A Linux keyboard's logo key is the Super key, whatever is printed on it.
        #[cfg(target_os = "linux")]
        assert_eq!(names, ["Control", "Shift", "Alt", "Super"]);
    }

    #[test]
    fn the_switch_state_stays_out_of_the_visible_text_and_the_path_word_joins_the_label() {
        assert_eq!(
            path_label("Connection path", "Relayed"),
            "Connection path, Relayed"
        );
        assert_eq!(
            visible_text("Swap Control and Command, on"),
            "Swap Control and Command"
        );
        assert_eq!(visible_text("Local pointer, off"), "Local pointer");
        assert_eq!(visible_text("Send Keys"), "Send Keys");
        assert_eq!(visible_text("Fullscreen, on, on"), "Fullscreen, on");
    }
}
