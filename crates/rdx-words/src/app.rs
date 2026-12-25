//! The words of the app's two shells, the macOS one and the Windows one: its windows, menus,
//! session chrome and statistics panel. A shell holds none of these itself; it takes them
//! from here, directly or through the core's facade, so the two cannot word a state apart.
//!
//! Where the two differ only by the platform they run on, one function takes the platform
//! ([`modifier`]).

/// The keyboard of the computer the viewer runs on. It names the modifier keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyboardKind {
    Apple,
    Windows,
}

/// A modifier key the person can latch for the next key, in the order of their usages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModifierKey {
    Control,
    Shift,
    Alt,
    /// The key with the Command symbol on an Apple keyboard and the one with the Windows
    /// logo on a Windows one.
    Meta,
}

/// What `modifier` is called on `keyboard`.
pub fn modifier(keyboard: KeyboardKind, modifier: ModifierKey) -> &'static str {
    match (keyboard, modifier) {
        (_, ModifierKey::Control) => "Control",
        (_, ModifierKey::Shift) => "Shift",
        (KeyboardKind::Apple, ModifierKey::Alt) => "Option",
        (KeyboardKind::Windows, ModifierKey::Alt) => "Alt",
        (KeyboardKind::Apple, ModifierKey::Meta) => "Command",
        (KeyboardKind::Windows, ModifierKey::Meta) => "Windows",
    }
}

/// The logo key of a Linux keyboard, which Linux calls Super whatever is printed on it.
pub const SUPER_KEY: &str = "Super";

// The session window.

pub const LOCAL: &str = "Local";
pub const TAILSCALE: &str = "Tailscale";
pub const RELAYED: &str = "Relayed";
pub const DIRECT_P2P: &str = "Direct P2P";
pub const CANCEL: &str = "Cancel";
pub const TRY_AGAIN: &str = "Try Again";
/// The button of a card that says a Tailscale host did not prove the key this computer saved
/// for it: it clears that key, as `rdx devices forget-key` does. Joining again is Try Again.
pub const CLEAR_SAVED_KEY: &str = "Clear Saved Key";
pub const CLOSE: &str = "Close";
pub const MINIMIZE: &str = "Minimize";
pub const MAXIMIZE: &str = "Maximize";
pub const RESTORE: &str = "Restore";
/// What a screen reader says a drawn button does when it is pressed.
pub const PRESS: &str = "Press";
pub const AUTOMATIC_QUALITY: &str = "Automatic";
pub const HOST_DRAWS_ITS_OWN_CURSOR: &str = "This host draws its own cursor";
pub const COPY_DIAGNOSTICS: &str = "Copy Diagnostics";
pub const DIAGNOSTICS_COPIED: &str = "Copied";
pub const FIT_TO_REMOTE_SCREEN: &str = "Fit to Remote Screen";
pub const LATCHED_MODIFIERS_HEADING: &str = "Hold for the next key";

/// What a window the app's owner opened for a CLI calls its host: no intent carries the
/// host's name.
pub const ADMITTED_HOST: &str = "the host";
pub const ADMITTED_NAME: &str = "Remote Desktop";

/// What a Linux session window says, and its hand form prints, where neither the GPU
/// (VA-API) nor the system's openh264 can decode the session's video.
pub const NO_VIDEO_DECODER: &str = "This computer has no H.264 decoder RDX can use. Install Cisco's openh264 (libopenh264-7 on Debian and Ubuntu, openh264 on Fedora and Arch) or a VA-API driver for its GPU.";

/// What the presenter's state card says while it asks for its device again, and once it
/// gave up.
pub const VIDEO_RETRYING: &str = "Restoring video…";
pub const VIDEO_STOPPED: &str = "Video could not be restored";

pub fn window_title(name: &str) -> String {
    format!("{name} — RDX")
}

/// The video's one accessibility element.
pub fn remote_desktop_of(name: &str) -> String {
    format!("Remote desktop of {name}")
}

/// The command that sends this device's clipboard text to the host: the desktop pill's and
/// the phone's remote screen's.
pub const SEND_CLIPBOARD: &str = "Send Clipboard";

/// The command that brings the host's clipboard text to this device, wherever
/// [`SEND_CLIPBOARD`] is.
pub const GET_REMOTE_CLIPBOARD: &str = "Get Remote Clipboard";

// What a clipboard action came to. The text itself is never in any of these.
pub const CLIPBOARD_SENT: &str = "Clipboard sent.";
pub const CLIPBOARD_RECEIVED: &str = "Clipboard received.";
pub const CLIPBOARD_ALLOWED: &str = "Clipboard access is allowed.";
pub const CLIPBOARD_NO_TEXT: &str = "The clipboard holds no text.";
pub const CLIPBOARD_DENIED: &str = "Clipboard access was denied.";
pub const CLIPBOARD_SETUP_REQUIRED: &str = "Clipboard access is needed first.";
/// Said when receiving from the remote host ends with `SetupRequired`: the permission is
/// required on the remote host computer, not on this device.
pub const CLIPBOARD_SETUP_REQUIRED_HOST: &str =
    "Allow clipboard access on the remote computer first.";
pub const CLIPBOARD_TOO_LARGE: &str = "The text is too large to move.";
pub const CLIPBOARD_EXPIRED: &str = "The request ran out of time.";
pub const CLIPBOARD_CANCELLED: &str = "Cancelled.";
pub const CLIPBOARD_FAILED: &str = "The clipboard could not be used just now. Try again.";
pub const CLIPBOARD_UNKNOWN: &str = "It is not known whether the clipboard changed.";
pub const CLIPBOARD_UNCHANGED: &str = "The clipboard was already the same.";
pub const CLIPBOARD_PASTE_DROPPED: &str = "The paste was not sent. The clipboard did not move.";
/// A picture stayed where it was. The sentence names no format.
pub const CLIPBOARD_PICTURE_STAYS: &str = "Pictures stay where they are.";
/// The setting and the session's toggle.
pub const CLIPBOARD_SYNC: &str = "Sync clipboard";
pub const CLIPBOARD_SYNC_NOTE: &str = "Keeps this computer's clipboard and the remote computer's the same, however you copy: the keys, a menu, anything. While it is on, whatever you copy crosses, passwords too. It applies from the next session, and a session's own toggle turns it at once.";
pub const CLIPBOARD_SYNC_SHOW_ON: &str = "Sync clipboard: On for the RDX app's next session.";
pub const CLIPBOARD_SYNC_SHOW_OFF: &str = "Sync clipboard: Off for the RDX app's next session.";
pub const CLIPBOARD_SYNC_SAVED_ON: &str =
    "Saved: the clipboard syncs. This holds from the next session.";
pub const CLIPBOARD_SYNC_SAVED_OFF: &str =
    "Saved: the clipboard stays where it is. This holds from the next session.";
/// The clipboard sync modes exposed on touch/mobile shells (and any shell that offers
/// asymmetric host-to-viewer sync alongside bidirectional sync).
pub const CLIPBOARD_SYNC_OFF: &str = "Off";
pub const CLIPBOARD_SYNC_RECEIVE_ONLY: &str = "Receive from host";
pub const CLIPBOARD_SYNC_RECEIVE_ONLY_NOTE: &str = "Text copied on the remote computer comes to this device automatically. Use Paste to send text from this device without iOS paste prompts.";
pub const CLIPBOARD_SYNC_BIDIRECTIONAL: &str = "Both ways";
pub const CLIPBOARD_SYNC_BIDIRECTIONAL_NOTE: &str = "Also sends what you copy on this device automatically. On iOS, allow Paste from Other Apps in Settings to avoid repeated prompts.";
/// One-tap command that sends this device's clipboard and pastes on the remote computer.
pub const PASTE_TO_REMOTE: &str = "Paste";

// The statistics panel.
pub const STAT_PICTURE: &str = "Picture";
pub const STAT_PRESENTED: &str = "Presented";
pub const STAT_BITRATE: &str = "Bitrate";
pub const STAT_ROUND_TRIP: &str = "Round trip";
pub const STAT_RECEIVE_TO_PRESENT: &str = "Receive to present";
pub const STAT_LOSS_EVENTS: &str = "Loss events";
pub const STAT_LOSS: &str = "Loss";
pub const STAT_HOST_TARGET: &str = "Host target";
pub const STAT_DATAGRAM: &str = "Datagram";
pub const STAT_PATH: &str = "Path";
/// What a row shows for a number the core does not have.
pub const STAT_UNKNOWN: &str = "–";
pub const PATH_TAILSCALE: &str = "Tailscale";
pub const PATH_WIRED: &str = "Wired";
pub const PATH_WIFI: &str = "Wi-Fi";
pub const PATH_WEBTRANSPORT: &str = "WebTransport";
pub const PATH_OTHER: &str = "Other";

pub fn stat_picture(width: u32, height: u32) -> String {
    format!("{width} × {height}")
}

pub fn stat_frames_per_second(rate: &str) -> String {
    format!("{rate} fps")
}

pub fn stat_megabits(rate: &str) -> String {
    format!("{rate} Mbit/s")
}

pub fn stat_milliseconds(time: &str) -> String {
    format!("{time} ms")
}

pub fn stat_round_trip_with_jitter(rtt: &str, jitter: &str) -> String {
    format!("{rtt} · {jitter} jitter")
}

pub fn stat_bytes(size: u32) -> String {
    format!("{size} bytes")
}

// The home window and the Settings window.
pub const SEARCH: &str = "Search";
pub const PAIR: &str = "Pair";
/// What the TUI puts before a name that is a hint.
pub const HINT_MARK: &str = "~";
/// The host's code in the form it is typed in.
pub const CODE_PLACEHOLDER: &str = "XXXX-XXXX";
/// The label of the button that shows a row's addresses.
pub const ADDRESSES: &str = "Addresses";
pub const SETTINGS_TITLE: &str = "Settings";
/// The groups the Settings page puts its settings in, in this order.
pub const SETTINGS_GROUP_CONTROLS_AND_DISPLAY: &str = "Controls and display";
pub const SETTINGS_GROUP_CONNECTION: &str = "Connection";
pub const SETTINGS_GROUP_SESSIONS: &str = "Sessions";
pub const SETTINGS_GROUP_CLIPBOARD_AND_PRIVACY: &str = "Clipboard and privacy";
pub const SETTINGS_GROUP_QUALITY: &str = "Quality";
/// The button that adds the firewall rules a Windows host needs, at Windows' prompt.
pub const ALLOW: &str = "Allow";

/// What the pairing sheet says before the computer's name.
pub const ENTER_CODE_LEAD: &str = "Enter the code shown on";

pub fn enter_code(name: &str) -> String {
    format!("{ENTER_CODE_LEAD} {name}")
}

/// Said in the home window where the list of computers could not be started
/// (`DirectoryError::Unavailable`).
pub const DEVICE_LIST_UNAVAILABLE: &str = "The list of computers could not be started.";

/// Said where a pairing entry could not begin for a host (`PairingEntry::begin` failed).
pub const PAIRING_NOT_STARTED: &str = "Pairing could not be started. Try again.";

/// Said where a change to the viewer's settings could not be saved
/// (`SettingsError::NotSaved`).
pub const SETTINGS_NOT_SAVED: &str = "The viewer settings could not be saved.";

/// The Settings window's bitrate ceilings: the choice that leaves one to each host, and each
/// network's name and the line under it. A session asks for the ceiling of the network it is
/// on, and a host lowers an ask to what its path carries, so each line says what is asked.
pub const BITRATE_CEILING_HOSTS_OWN: &str = "Host's own";
/// Said once for every surface: under each ceiling, and on its own line in `rdx viewer`. A macro,
/// so that `concat!` can put the sentence into the notes.
macro_rules! encoder_limit {
    () => {
        "H.264, HEVC and AV1 top out at 200 Mbps."
    };
}
pub const BITRATE_ENCODER_LIMIT_NOTE: &str = encoder_limit!();
pub const BITRATE_NETWORK_LOCAL: &str = "Local network ceiling";
pub const BITRATE_NETWORK_LOCAL_NOTE: &str = concat!("Asked for while a session's path is on the local network, wired or Wi-Fi. A host lowers an ask to what its path carries and reports what it uses. ", encoder_limit!());
pub const BITRATE_NETWORK_REMOTE: &str = "Remote ceiling";
pub const BITRATE_NETWORK_REMOTE_NOTE: &str = concat!("Asked for while a session's path goes over Tailscale or another route off the local network. A host lowers an ask to what its path carries and reports what it uses. ", encoder_limit!());
pub const BITRATE_NETWORK_CELLULAR: &str = "Metered network ceiling";
pub const BITRATE_NETWORK_CELLULAR_NOTE: &str = concat!("Asked for whatever the path while this computer's network is cellular or metered, or set to use little data. A host lowers an ask to what its path carries and reports what it uses. ", encoder_limit!());

/// The frame-rate cap: its name, the choice that sets none, and the line under it. A fixed
/// cap is said as a frame rate ([`stat_frames_per_second`]).
pub const FRAME_RATE_CAP: &str = "Frame-rate cap";
pub const FRAME_RATE_CAP_DISPLAY_MAXIMUM: &str = "Display maximum";
pub const FRAME_RATE_CAP_NOTE: &str = "Every host is asked for at most this many frames a second from the next session. A host never captures faster than its display refreshes, and a lower limit set for one host still holds there.";

/// The codec every host is asked for: its name, its choices, and the line under it.
pub const CODEC: &str = "Codec";
pub const CODEC_AUTOMATIC: &str = "Automatic";
pub const CODEC_AV1: &str = "AV1";
pub const CODEC_HEVC: &str = "HEVC";
pub const CODEC_HEVC_444: &str = "HEVC 4:4:4";
pub const CODEC_H264: &str = "H.264";
pub const CODEC_NOTE: &str = "Every host is asked for this codec from the next session. Only codecs this computer can decode are listed, and a host that cannot encode it uses the best both have.";

/// The switches the pill and every surface's settings name alike: the Control and Command
/// swap, who draws the pointer, the statistics panel and where a Tailscale session's media goes.
pub const MODIFIER_SWAP: &str = "Swap Control and Command";
pub const LOCAL_POINTER: &str = "Local pointer";
pub const REMOTE_POINTER: &str = "Remote pointer";
pub const SHOW_STATISTICS: &str = "Show Statistics";
pub const KEEP_MEDIA_INSIDE_TAILSCALE: &str = "Keep media inside Tailscale";

/// System shortcuts: its name and the line under it. The line names the keys of every
/// platform, because the same setting is shown on each.
pub const SYSTEM_SHORTCUTS: &str = "System shortcuts";
pub const SYSTEM_SHORTCUTS_NOTE: &str = "While a session is fullscreen, the system's own shortcuts go to the remote computer and not to this one: on Windows the Windows key and Alt+Tab, on a Mac Command-Tab, Command-Space and the like, on Linux the Super key and Alt+Tab where the desktop allows it. It applies from the next session.";

/// The modifiers the session's own shortcuts use (release input, pin the pill, fullscreen,
/// switch display): its name, its choices and the line under it. Control is Control and Alt is
/// Option on a Mac.
pub const SHORTCUT_KEYS: &str = "Shortcut keys";
pub const SHORTCUT_KEYS_STANDARD: &str = "Standard";
pub const SHORTCUT_KEYS_CONTROL_ALT: &str = "Control + Alt";
pub const SHORTCUT_KEYS_CONTROL_SHIFT: &str = "Control + Shift";
pub const SHORTCUT_KEYS_ALT_SHIFT: &str = "Alt + Shift";
pub const SHORTCUT_KEYS_NOTE: &str = "The keys held with Escape, T, F, the arrows and 1 to 9 to release input, pin the toolbar, go fullscreen and switch display. Standard keeps each platform's own; another uses that pair on both, Alt being Option on a Mac. On Windows, Control + Alt also catches AltGr, and Control + Shift + Escape opens Task Manager unless a fullscreen session has system shortcuts on. It applies from the next session.";

/// How a new desktop session's window opens: its name, its choices and the line under it.
pub const SESSION_WINDOW: &str = "Session window";
pub const SESSION_WINDOW_WINDOW: &str = "Window";
pub const SESSION_WINDOW_FULLSCREEN: &str = "Fullscreen";
pub const SESSION_WINDOW_NOTE: &str = "How a new desktop session opens. A single application's window from an app stream always opens as a window.";

/// How much sound the viewer holds back before it plays: its name, its choices and the line
/// under it. Holding back more rides out a poor connection, and costs delay.
pub const AUDIO_DELAY: &str = "Audio delay";
pub const AUDIO_DELAY_LOWEST: &str = "Lowest";
pub const AUDIO_DELAY_BALANCED: &str = "Balanced";
pub const AUDIO_DELAY_SMOOTHEST: &str = "Smoothest";
pub const AUDIO_DELAY_NOTE: &str = "How long the viewer lets sound wait before it plays. Lowest keeps sound closest to the picture and can crackle on a poor connection; Smoothest rides out a poor connection and plays later. It applies from the next session.";

/// How long a dropped session keeps trying to come back: its name, the choice with no limit,
/// and the line under it. A limit is said as a duration ([`reconnect_duration`]).
pub const RECONNECT_FOR: &str = "Reconnect for";
pub const RECONNECT_UNTIL_CLOSED: &str = "Until the window is closed";
pub const RECONNECT_FOR_NOTE: &str = "How long a dropped session keeps trying to come back before it gives up. It applies from the next session.";
/// What a session says under the shells' "Reconnecting…" while it joins its host again after
/// the connection to it was lost, for as long as the limit above lets it.
pub const RECONNECTING_AFTER_LOSS: &str = "The connection to the host was lost. Joining it again.";

/// A reconnect limit in whole seconds, as the shortest whole number of minutes when it is
/// one: "30 seconds", "2 minutes", "10 minutes".
pub fn reconnect_duration(seconds: u32) -> String {
    match (seconds / 60, seconds % 60) {
        (1, 0) => "1 minute".to_owned(),
        (minutes, 0) if minutes > 1 => format!("{minutes} minutes"),
        _ => format!("{seconds} seconds"),
    }
}

/// Whether this computer tells the LAN hosts it joins what it is called: its name and the
/// line under it.
pub const NAME_SHARING: &str = "Share this computer's name";
pub const NAME_SHARING_NOTE: &str = "Tells each LAN host this computer joins what it is called, from its next join. A host that was told keeps the name until this computer joins it again with sharing off.";

/// What a device with no quality settings of its own starts with: its name and the line under
/// it. The modes and the priorities are said with the session's own words
/// ([`crate::quality::MODE_AUTO`], [`crate::quality::PRIORITY_PERFORMANCE`] and the like).
pub const DEFAULT_QUALITY: &str = "Default quality";
pub const DEFAULT_QUALITY_NOTE: &str = "What a device with no quality settings of its own starts with, from the next session. Settings you have changed for a device stay as they are.";

// The macOS app's menus and its own messages.
pub const MENU_SETTINGS: &str = "Settings…";
pub const MENU_EDIT: &str = "Edit";
pub const MENU_CUT: &str = "Cut";
pub const MENU_COPY: &str = "Copy";
pub const MENU_PASTE: &str = "Paste";
pub const MENU_SELECT_ALL: &str = "Select All";
pub const MENU_WINDOW: &str = "Window";
pub const MENU_MINIMIZE: &str = "Minimize";
pub const MENU_ENTER_FULL_SCREEN: &str = "Enter Full Screen";
pub const MENU_EXIT_FULL_SCREEN: &str = "Exit Full Screen";

pub fn quit_app(app_name: &str) -> String {
    format!("Quit {app_name}")
}

/// One line on standard error when the instance could not be started. The sentence after
/// it is the instance's own and names no argument.
pub fn not_started(reason: &str) -> String {
    format!("RDX: {reason}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_keyboard_names_the_modifiers_it_has_keys_for() {
        let names = |keyboard| {
            [
                ModifierKey::Control,
                ModifierKey::Shift,
                ModifierKey::Alt,
                ModifierKey::Meta,
            ]
            .map(|key| modifier(keyboard, key))
        };
        assert_eq!(
            names(KeyboardKind::Apple),
            ["Control", "Shift", "Option", "Command"]
        );
        assert_eq!(
            names(KeyboardKind::Windows),
            ["Control", "Shift", "Alt", "Windows"]
        );
    }

    #[test]
    fn a_reconnect_limit_is_said_in_seconds_or_whole_minutes() {
        assert_eq!(reconnect_duration(30), "30 seconds");
        assert_eq!(reconnect_duration(60), "1 minute");
        assert_eq!(reconnect_duration(120), "2 minutes");
        assert_eq!(reconnect_duration(600), "10 minutes");
        assert_eq!(reconnect_duration(90), "90 seconds");
    }
}
