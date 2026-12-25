//! `rdx viewer swap [on|off]`, `rdx viewer inside-tailscale [on|off]`,
//! `rdx viewer bitrate-ceiling [local|remote|cellular [<Mbps>|host|default]]`,
//! `rdx viewer frame-rate [max|<fps>]`,
//! `rdx viewer codec [auto|av1|hevc|hevc444|h264]`, `rdx viewer system-shortcuts [on|off]`,
//! `rdx viewer cursor [local|remote]`, `rdx viewer statistics [on|off]`,
//! `rdx viewer shortcut-keys [standard|control-alt|control-shift|alt-shift]`,
//! `rdx viewer session-window [window|fullscreen]`,
//! `rdx viewer audio-delay [lowest|balanced|smoothest]`,
//! `rdx viewer reconnect-for [30s|2m|10m|until-closed]`,
//! `rdx viewer clipboard [on|off]`: the choices the RDX app's sessions
//! start with, shown or saved from the terminal. `rdx viewer` alone shows all of them. The
//! interface's `/viewer` runs these same commands.
//!
//! The codecs offered are the apps': Automatic, and those this computer decodes in hardware
//! as the app's presenter would ([`crate::hardware_codecs`]).
//!
//! The choices live in `viewer-settings.json` in the installed channel's folder, beside the
//! LAN store, which is where the app keeps them. The file has one reader and one writer,
//! `rdx_devices::settings`, and this command goes through them like the app does. A session
//! of the app reads the file as it starts, so a change holds from the next session. Nothing
//! here asks a host or a session anything, and nothing here says what one does.
//!
//! A save changes one field. The file is read again right before it is written and only
//! that field is replaced, so what the app or another command saved in the meantime stays.
//! No lock is shared with the app: a change of another field that lands between this
//! command's read and its write, which are a few instructions apart, is written over with
//! what was read. A file that cannot be read is read as the defaults with media kept inside
//! Tailscale, and a save then writes exactly that with the one field changed: the file has
//! nothing else to keep.
//!
//! The settings are the installed RDX's: a run that `RDX_STATE_DIR` isolates neither reads
//! nor changes them.
use rdx_devices::settings::{
    self, AudioDelay, BitrateNetwork, CodecChoice, CursorMode, SessionOpening, ShortcutKeys,
    ViewerSettings, BITRATE_CEILING_MAX_KBPS, BITRATE_CEILING_MIN_KBPS, FRAME_RATE_CAPS,
};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// What `rdx viewer` answers to any words but the ones it takes.
pub const USAGE: &str = "Run rdx viewer to see the RDX app's saved settings, or rdx viewer swap on|off, rdx viewer inside-tailscale on|off, rdx viewer bitrate-ceiling local|remote|cellular <2-1000 Mbps>|host|default, rdx viewer frame-rate max|30|60|120|144|240, rdx viewer codec auto|av1|hevc|hevc444|h264, rdx viewer system-shortcuts on|off, rdx viewer cursor local|remote, rdx viewer statistics on|off, rdx viewer shortcut-keys standard|control-alt|control-shift|alt-shift, rdx viewer session-window window|fullscreen, rdx viewer audio-delay lowest|balanced|smoothest, rdx viewer reconnect-for 30s|2m|10m|until-closed or rdx viewer clipboard on|off.";

/// What every form answers in a run that `RDX_STATE_DIR` isolates.
pub const ISOLATED: &str = "The viewer settings belong to the installed RDX, so they are not read or changed while RDX_STATE_DIR is set.";

/// What every form answers in a build whose channel or platform has no RDX app.
pub const NO_APP: &str = "The RDX app is not part of this build, so it has no saved settings.";

/// The channel's folder is made by the pairing store alone, and a save makes none.
const NO_FOLDER: &str = "The viewer settings could not be saved: RDX has no folder on this computer yet. The first pairing makes it.";

/// The words after `rdx viewer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// None: every setting as the app's next session reads them.
    Show,
    /// `swap`, with `on` or `off` to save: whether Control and Command trade places.
    Swap(Option<bool>),
    /// `inside-tailscale`, with `on` or `off` to save: whether the media of a session
    /// joined over Tailscale stays on Tailscale addresses.
    InsideTailscale(Option<bool>),
    /// `bitrate-ceiling` alone: the ceilings of every network.
    BitrateCeilings,
    /// `bitrate-ceiling` with a network, and with whole megabits a second, `host` or `default`
    /// to save: the ceiling the app's sessions on that network ask a host for, in kilobits a
    /// second, 0 for the host's own.
    BitrateCeiling(BitrateNetwork, Option<u32>),
    /// `frame-rate`, with one of the caps or `max` to save: the most frames a second the
    /// app's sessions ask every host for, 0 for the display maximum.
    FrameRate(Option<u8>),
    /// `codec`, with `auto` or a codec to save: the codec the app's sessions ask every host
    /// for.
    Codec(Option<CodecChoice>),
    /// `system-shortcuts`, with `on` or `off` to save: whether the system's own shortcuts go
    /// to the remote computer while a session is fullscreen.
    SystemShortcuts(Option<bool>),
    /// `cursor`, with `local` or `remote` to save: who draws the cursor.
    Cursor(Option<CursorMode>),
    /// `statistics`, with `on` or `off` to save: whether a session opens with the statistics
    /// panel showing.
    Statistics(Option<bool>),
    /// `shortcut-keys`, with a choice to save: the modifiers the session's own shortcuts use.
    ShortcutKeys(Option<ShortcutKeys>),
    /// `session-window`, with `window` or `fullscreen` to save: how a new desktop session
    /// opens.
    SessionWindow(Option<SessionOpening>),
    /// `audio-delay`, with a choice to save: how much sound a session holds back.
    AudioDelay(Option<AudioDelay>),
    /// `reconnect-for`, with a limit to save, in seconds, 0 for until the window is closed:
    /// how long a dropped session keeps trying to come back.
    ReconnectFor(Option<u32>),
    /// `clipboard`, with `on` or `off` to save whether the clipboard syncs.
    Clipboard(Option<bool>),
}

fn switch(word: &str) -> Result<bool, &'static str> {
    match word {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err(USAGE),
    }
}

const KBPS_PER_MBPS: u32 = 1000;

/// The network a ceiling is for, by its word.
fn network(word: &str) -> Result<BitrateNetwork, &'static str> {
    BitrateNetwork::ALL
        .into_iter()
        .find(|network| network.word() == word)
        .ok_or(USAGE)
}

/// A ceiling for `network` in whole megabits a second within the range a person may save,
/// `host` for the host's own, or `default` for the network's default.
fn ceiling(network: BitrateNetwork, word: &str) -> Result<u32, &'static str> {
    match word {
        "host" => return Ok(0),
        "default" => return Ok(network.default_kbps()),
        _ => {}
    }
    let range = BITRATE_CEILING_MIN_KBPS..=BITRATE_CEILING_MAX_KBPS;
    match word.parse::<u32>() {
        Ok(mbps) if word.bytes().all(|byte| byte.is_ascii_digit()) => {
            let kbps = mbps.saturating_mul(KBPS_PER_MBPS);
            range.contains(&kbps).then_some(kbps).ok_or(USAGE)
        }
        _ => Err(USAGE),
    }
}

/// One of the caps the apps list, or `max` for the display's own rate.
fn frame_rate(word: &str) -> Result<u8, &'static str> {
    if word == "max" {
        return Ok(0);
    }
    FRAME_RATE_CAPS
        .into_iter()
        .find(|cap| cap.to_string() == word)
        .ok_or(USAGE)
}

/// What a codec is called after `rdx viewer codec`.
fn codec_word(choice: CodecChoice) -> &'static str {
    match choice {
        CodecChoice::Automatic => "auto",
        other => other.word(),
    }
}

fn codec(word: &str) -> Result<CodecChoice, &'static str> {
    CodecChoice::ALL
        .into_iter()
        .find(|choice| codec_word(*choice) == word)
        .ok_or(USAGE)
}

fn cursor_word(mode: CursorMode) -> &'static str {
    match mode {
        CursorMode::Local => "local",
        CursorMode::Remote => "remote",
    }
}

fn cursor(word: &str) -> Result<CursorMode, &'static str> {
    [CursorMode::Local, CursorMode::Remote]
        .into_iter()
        .find(|mode| cursor_word(*mode) == word)
        .ok_or(USAGE)
}

/// What a shortcut-keys choice is called after `rdx viewer shortcut-keys`: the file's word
/// with a hyphen, as the other commands spell a pair.
fn shortcut_keys_word(keys: ShortcutKeys) -> &'static str {
    match keys {
        ShortcutKeys::Standard => "standard",
        ShortcutKeys::ControlAlt => "control-alt",
        ShortcutKeys::ControlShift => "control-shift",
        ShortcutKeys::AltShift => "alt-shift",
    }
}

fn shortcut_keys(word: &str) -> Result<ShortcutKeys, &'static str> {
    ShortcutKeys::ALL
        .into_iter()
        .find(|keys| shortcut_keys_word(*keys) == word)
        .ok_or(USAGE)
}

fn session_window(word: &str) -> Result<SessionOpening, &'static str> {
    SessionOpening::ALL
        .into_iter()
        .find(|window| window.word() == word)
        .ok_or(USAGE)
}

fn audio_delay(word: &str) -> Result<AudioDelay, &'static str> {
    AudioDelay::ALL
        .into_iter()
        .find(|delay| delay.word() == word)
        .ok_or(USAGE)
}

/// The reconnect limits as `rdx viewer reconnect-for` spells them, one for each of the apps'
/// choices.
const RECONNECT_WORDS: [(&str, u32); 4] =
    [("30s", 30), ("2m", 120), ("10m", 600), ("until-closed", 0)];

fn reconnect_for(word: &str) -> Result<u32, &'static str> {
    RECONNECT_WORDS
        .into_iter()
        .find(|(spelled, _)| *spelled == word)
        .map(|(_, secs)| secs)
        .ok_or(USAGE)
}

/// What the words after `rdx viewer` ask for, or the usage line.
pub fn parse(words: &[&str]) -> Result<Command, &'static str> {
    match words {
        [] => Ok(Command::Show),
        ["swap"] => Ok(Command::Swap(None)),
        ["swap", word] => switch(word).map(|on| Command::Swap(Some(on))),
        ["inside-tailscale"] => Ok(Command::InsideTailscale(None)),
        ["inside-tailscale", word] => switch(word).map(|on| Command::InsideTailscale(Some(on))),
        ["bitrate-ceiling"] => Ok(Command::BitrateCeilings),
        ["bitrate-ceiling", word] => {
            network(word).map(|network| Command::BitrateCeiling(network, None))
        }
        ["bitrate-ceiling", word, value] => {
            let network = network(word)?;
            ceiling(network, value).map(|kbps| Command::BitrateCeiling(network, Some(kbps)))
        }
        ["frame-rate"] => Ok(Command::FrameRate(None)),
        ["frame-rate", word] => frame_rate(word).map(|cap| Command::FrameRate(Some(cap))),
        ["codec"] => Ok(Command::Codec(None)),
        ["codec", word] => codec(word).map(|choice| Command::Codec(Some(choice))),
        ["system-shortcuts"] => Ok(Command::SystemShortcuts(None)),
        ["system-shortcuts", word] => switch(word).map(|on| Command::SystemShortcuts(Some(on))),
        ["cursor"] => Ok(Command::Cursor(None)),
        ["cursor", word] => cursor(word).map(|mode| Command::Cursor(Some(mode))),
        ["statistics"] => Ok(Command::Statistics(None)),
        ["statistics", word] => switch(word).map(|on| Command::Statistics(Some(on))),
        ["shortcut-keys"] => Ok(Command::ShortcutKeys(None)),
        ["shortcut-keys", word] => {
            shortcut_keys(word).map(|keys| Command::ShortcutKeys(Some(keys)))
        }
        ["session-window"] => Ok(Command::SessionWindow(None)),
        ["session-window", word] => {
            session_window(word).map(|window| Command::SessionWindow(Some(window)))
        }
        ["audio-delay"] => Ok(Command::AudioDelay(None)),
        ["audio-delay", word] => audio_delay(word).map(|delay| Command::AudioDelay(Some(delay))),
        ["reconnect-for"] => Ok(Command::ReconnectFor(None)),
        ["reconnect-for", word] => {
            reconnect_for(word).map(|secs| Command::ReconnectFor(Some(secs)))
        }
        ["clipboard"] => Ok(Command::Clipboard(None)),
        ["clipboard", word] => switch(word).map(|on| Command::Clipboard(Some(on))),
        _ => Err(USAGE),
    }
}

fn swap_line(settings: &ViewerSettings) -> &'static str {
    if settings.modifier_swap {
        "Control and Command swap: on for the RDX app's next session."
    } else {
        "Control and Command swap: off for the RDX app's next session."
    }
}

/// A file that cannot be read counts as on, and nothing here can tell that from a saved
/// "on", so the line says both.
fn inside_line(settings: &ViewerSettings) -> &'static str {
    if settings.media_inside_tailscale {
        "Media inside Tailscale: on for the RDX app's next session. A settings file that cannot be read counts as on."
    } else {
        "Media inside Tailscale: off for the RDX app's next session."
    }
}

/// What a host is asked for on `network`. The host holds it to what the path carries, so the
/// line says what is asked, not what a session gets.
fn ceiling_line(settings: &ViewerSettings, network: BitrateNetwork) -> String {
    let name = network.label();
    match settings.bitrate_ceiling_kbps(network) {
        0 => format!("{name}: the host's own for the RDX app's next session (50 Mbps on a host of this version)."),
        kbps => format!(
            "{name}: {} for the RDX app's next session, where the host and the path allow it.",
            rdx_words::quality::quality_mbps(kbps)
        ),
    }
}

/// Every network's line, then the limit of the hardware encoders that no ceiling passes.
fn ceiling_lines(settings: &ViewerSettings) -> Vec<String> {
    BitrateNetwork::ALL
        .into_iter()
        .map(|network| ceiling_line(settings, network))
        .chain([rdx_words::app::BITRATE_ENCODER_LIMIT_NOTE.to_owned()])
        .collect()
}

/// Where a session asks for the ceiling of `network`, as a saved line says it.
fn network_place(network: BitrateNetwork) -> &'static str {
    match network {
        BitrateNetwork::Local => "on a local network",
        BitrateNetwork::Remote => "over Tailscale or another route off the local network",
        BitrateNetwork::Cellular => "on a metered or cellular network",
    }
}

fn saved_ceiling(network: BitrateNetwork, kbps: u32) -> String {
    let place = network_place(network);
    match kbps {
        0 => format!("Saved: {place} the RDX app leaves the bitrate ceiling to the host. It applies from the next session."),
        kbps => format!(
            "Saved: {place} the RDX app asks hosts for up to {}. A host lowers an ask to what its path carries and reports what it uses, and a lower limit saved for one host still holds there. It applies from the next session.",
            rdx_words::quality::quality_mbps(kbps)
        ),
    }
}

/// What a host is asked for: it never captures faster than its display refreshes.
fn frame_rate_line(settings: &ViewerSettings) -> String {
    let label = settings::frame_rate_cap_label(settings.frame_rate_cap);
    match settings.frame_rate_cap {
        0 => format!("Frame-rate cap: {label} for the RDX app's next session."),
        _ => format!(
            "Frame-rate cap: {label} for the RDX app's next session, where the host's display allows it."
        ),
    }
}

fn saved_frame_rate(cap: u8) -> String {
    match cap {
        0 => "Saved: the RDX app leaves the frame rate to each host's display. It applies from the next session.".to_owned(),
        cap => format!(
            "Saved: the RDX app asks hosts for at most {cap} frames a second. A host never captures faster than its display refreshes, and a lower limit saved for one host still holds there. It applies from the next session."
        ),
    }
}

/// The codecs that may be saved on a computer that decodes `decodable`.
fn codec_choices_line(decodable: u32) -> String {
    let words: Vec<&str> = settings::codec_choices(decodable)
        .into_iter()
        .map(codec_word)
        .collect();
    format!("Choices on this computer: {}.", words.join(", "))
}

/// What a session asks for: the saved codec, or Automatic where this computer no longer
/// decodes it.
fn codec_line(settings: &ViewerSettings, decodable: u32) -> String {
    let asked = settings::decodable_or_automatic(settings.codec, decodable);
    let choices = codec_choices_line(decodable);
    if asked == settings.codec {
        format!(
            "Codec: {} for the RDX app's next session. {choices}",
            asked.label()
        )
    } else {
        format!(
            "Codec: {} for the RDX app's next session: {} is saved, but this computer cannot decode it. {choices}",
            asked.label(),
            settings.codec.label()
        )
    }
}

fn saved_codec(choice: CodecChoice) -> String {
    match choice {
        CodecChoice::Automatic => "Saved: the RDX app asks hosts for the best codec both ends have: AV1, then HEVC, then H.264. It applies from the next session.".to_owned(),
        codec => format!(
            "Saved: the RDX app asks hosts for {}. A host that cannot encode it uses the best both have. It applies from the next session.",
            codec.label()
        ),
    }
}

fn not_decoded(choice: CodecChoice, decodable: u32) -> String {
    format!(
        "This computer cannot decode {}, so the RDX app does not ask a host for it. {}",
        choice.label(),
        codec_choices_line(decodable)
    )
}

fn on_off(is_on: bool) -> &'static str {
    if is_on {
        "on"
    } else {
        "off"
    }
}

fn system_shortcuts_line(settings: &ViewerSettings) -> String {
    format!(
        "System shortcuts: {} for the RDX app's next session.",
        on_off(settings.system_shortcuts)
    )
}

fn cursor_line(settings: &ViewerSettings) -> String {
    format!(
        "Cursor: {} for the RDX app's next session.",
        cursor_word(settings.cursor_mode)
    )
}

fn statistics_line(settings: &ViewerSettings) -> String {
    format!(
        "Statistics: {} for the RDX app's next session.",
        on_off(settings.show_statistics)
    )
}

fn shortcut_keys_line(settings: &ViewerSettings) -> String {
    format!(
        "Shortcut keys: {} for the RDX app's next session.",
        settings.shortcut_keys.label()
    )
}

fn session_window_line(settings: &ViewerSettings) -> String {
    format!(
        "Session window: {} for the RDX app's next session.",
        settings.session_window.label()
    )
}

fn audio_delay_line(settings: &ViewerSettings) -> String {
    format!(
        "Audio delay: {} for the RDX app's next session.",
        settings.audio_delay.label()
    )
}

/// The limit as a phrase: the words of the apps, with no capital where it follows a colon.
fn reconnect_phrase(secs: u32) -> String {
    if secs == 0 {
        rdx_words::app::RECONNECT_UNTIL_CLOSED.to_lowercase()
    } else {
        settings::reconnect_label(secs)
    }
}

fn reconnect_for_line(settings: &ViewerSettings) -> String {
    format!(
        "Reconnect for: {} for the RDX app's next session.",
        reconnect_phrase(settings.reconnect_for_secs)
    )
}

fn clipboard_sync_line(settings: &ViewerSettings) -> &'static str {
    if settings.clipboard_sync {
        rdx_words::app::CLIPBOARD_SYNC_SHOW_ON
    } else {
        rdx_words::app::CLIPBOARD_SYNC_SHOW_OFF
    }
}

fn saved_clipboard_sync(on: bool) -> &'static str {
    if on {
        rdx_words::app::CLIPBOARD_SYNC_SAVED_ON
    } else {
        rdx_words::app::CLIPBOARD_SYNC_SAVED_OFF
    }
}

fn saved_system_shortcuts(on: bool) -> &'static str {
    if on {
        "Saved: while a session of the RDX app is fullscreen, the system's own shortcuts go to the remote computer: the Windows key and Alt+Tab on Windows, Command-Tab, Command-Space and the like on a Mac. It applies from the next session."
    } else {
        "Saved: the system's own shortcuts stay with this computer in sessions of the RDX app. It applies from the next session."
    }
}

fn saved_cursor(mode: CursorMode) -> &'static str {
    match mode {
        CursorMode::Local => "Saved: sessions of the RDX app draw the cursor on this computer. It applies from the next session.",
        CursorMode::Remote => "Saved: sessions of the RDX app show the cursor the remote computer draws. It applies from the next session.",
    }
}

fn saved_statistics(on: bool) -> &'static str {
    if on {
        "Saved: sessions of the RDX app open with the statistics panel showing. It applies from the next session."
    } else {
        "Saved: sessions of the RDX app open with the statistics panel hidden. It applies from the next session."
    }
}

fn saved_shortcut_keys(keys: ShortcutKeys) -> String {
    match keys {
        ShortcutKeys::Standard => "Saved: sessions of the RDX app use each platform's own shortcut keys. It applies from the next session.".to_owned(),
        other => format!(
            "Saved: sessions of the RDX app use {} for their shortcuts on both platforms. It applies from the next session.",
            other.label()
        ),
    }
}

fn saved_session_window(window: SessionOpening) -> &'static str {
    match window {
        SessionOpening::Window => "Saved: the RDX app opens a new desktop session in a window. It applies from the next session.",
        SessionOpening::Fullscreen => "Saved: the RDX app opens a new desktop session fullscreen. A single application's window from an app stream always opens as a window. It applies from the next session.",
    }
}

fn saved_audio_delay(delay: AudioDelay) -> String {
    format!(
        "Saved: the RDX app uses the {} audio delay. It applies from the next session.",
        delay.word()
    )
}

fn saved_reconnect_for(secs: u32) -> String {
    if secs == 0 {
        "Saved: a dropped session of the RDX app keeps trying to come back until its window is closed. It applies from the next session.".to_owned()
    } else {
        format!(
            "Saved: a dropped session of the RDX app keeps trying to come back for {} before it gives up. It applies from the next session.",
            reconnect_phrase(secs)
        )
    }
}

fn saved_swap(on: bool) -> &'static str {
    if on {
        "Saved: Control and Command trade places in sessions of the RDX app, where a session offers that. It applies from the next session."
    } else {
        "Saved: Control, Alt and Command stay as they are in sessions of the RDX app. It applies from the next session."
    }
}

fn saved_inside(on: bool) -> &'static str {
    if on {
        "Saved: the RDX app keeps the media of a session joined over Tailscale inside Tailscale. It applies from the next session."
    } else {
        "Saved: the RDX app lets the media of a session joined over Tailscale use LAN addresses. It applies from the next session."
    }
}

/// Reads the file again and writes it back with one field changed (the module's note says
/// what window that leaves).
fn save_one(root: &Path, change: impl FnOnce(&mut ViewerSettings)) -> Result<(), String> {
    let mut settings = settings::load(root);
    change(&mut settings);
    settings::save(root, &settings).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => NO_FOLDER.to_owned(),
        _ => format!("The viewer settings could not be saved: {error}."),
    })
}

/// The lines `command` answers with for the settings under `root` on a computer that
/// decodes what `decodable` gives, after saving what it saves.
fn answer(
    root: &Path,
    decodable: impl FnOnce() -> u32,
    command: Command,
) -> Result<Vec<String>, String> {
    let line = match command {
        Command::Show => {
            let settings = settings::load(root);
            let mut lines = vec![
                swap_line(&settings).to_owned(),
                inside_line(&settings).to_owned(),
            ];
            lines.extend(ceiling_lines(&settings));
            lines.extend([
                frame_rate_line(&settings),
                codec_line(&settings, decodable()),
                system_shortcuts_line(&settings),
                cursor_line(&settings),
                statistics_line(&settings),
                shortcut_keys_line(&settings),
                session_window_line(&settings),
                audio_delay_line(&settings),
                reconnect_for_line(&settings),
                clipboard_sync_line(&settings).to_owned(),
            ]);
            return Ok(lines);
        }
        Command::BitrateCeilings => return Ok(ceiling_lines(&settings::load(root))),
        Command::Clipboard(None) => clipboard_sync_line(&settings::load(root)).to_owned(),
        Command::FrameRate(None) => frame_rate_line(&settings::load(root)),
        Command::Codec(None) => codec_line(&settings::load(root), decodable()),
        Command::Swap(None) => swap_line(&settings::load(root)).to_owned(),
        Command::InsideTailscale(None) => inside_line(&settings::load(root)).to_owned(),
        Command::BitrateCeiling(network, None) => ceiling_line(&settings::load(root), network),
        Command::SystemShortcuts(None) => system_shortcuts_line(&settings::load(root)),
        Command::Cursor(None) => cursor_line(&settings::load(root)),
        Command::Statistics(None) => statistics_line(&settings::load(root)),
        Command::ShortcutKeys(None) => shortcut_keys_line(&settings::load(root)),
        Command::SessionWindow(None) => session_window_line(&settings::load(root)),
        Command::AudioDelay(None) => audio_delay_line(&settings::load(root)),
        Command::ReconnectFor(None) => reconnect_for_line(&settings::load(root)),
        Command::Swap(Some(on)) => {
            save_one(root, |settings| settings.modifier_swap = on)?;
            saved_swap(on).to_owned()
        }
        Command::InsideTailscale(Some(on)) => {
            save_one(root, |settings| settings.media_inside_tailscale = on)?;
            saved_inside(on).to_owned()
        }
        Command::BitrateCeiling(network, Some(kbps)) => {
            save_one(root, |settings| {
                settings.set_bitrate_ceiling_kbps(network, kbps);
            })?;
            saved_ceiling(network, kbps)
        }
        Command::FrameRate(Some(cap)) => {
            save_one(root, |settings| settings.frame_rate_cap = cap)?;
            saved_frame_rate(cap)
        }
        Command::SystemShortcuts(Some(on)) => {
            save_one(root, |settings| settings.system_shortcuts = on)?;
            saved_system_shortcuts(on).to_owned()
        }
        Command::Cursor(Some(mode)) => {
            save_one(root, |settings| settings.cursor_mode = mode)?;
            saved_cursor(mode).to_owned()
        }
        Command::Statistics(Some(on)) => {
            save_one(root, |settings| settings.show_statistics = on)?;
            saved_statistics(on).to_owned()
        }
        Command::ShortcutKeys(Some(keys)) => {
            save_one(root, |settings| settings.shortcut_keys = keys)?;
            saved_shortcut_keys(keys)
        }
        Command::SessionWindow(Some(window)) => {
            save_one(root, |settings| settings.session_window = window)?;
            saved_session_window(window).to_owned()
        }
        Command::AudioDelay(Some(delay)) => {
            save_one(root, |settings| settings.audio_delay = delay)?;
            saved_audio_delay(delay)
        }
        Command::ReconnectFor(Some(secs)) => {
            save_one(root, |settings| settings.reconnect_for_secs = secs)?;
            saved_reconnect_for(secs)
        }
        Command::Clipboard(Some(on)) => {
            save_one(root, |settings| settings.clipboard_sync = on)?;
            saved_clipboard_sync(on).to_owned()
        }
        Command::Codec(Some(choice)) => {
            let decodable = decodable();
            if settings::decodable_or_automatic(choice, decodable) != choice {
                return Err(not_decoded(choice, decodable));
            }
            save_one(root, |settings| settings.codec = choice)?;
            saved_codec(choice)
        }
    };
    Ok(vec![line])
}

/// Why no form of the command reads or saves anything here, if none does. An isolated run
/// comes first: it learns nothing of the installed RDX.
fn refusal(is_isolated: bool, has_app: bool) -> Option<&'static str> {
    if is_isolated {
        Some(ISOLATED)
    } else if !has_app {
        Some(NO_APP)
    } else {
        None
    }
}

/// The command for a run that is isolated or not, in a build with the app or without, with
/// the settings' folder looked up by `root`, and the codecs this computer decodes by
/// `decodable`, only once nothing turns the command away.
fn run_in(
    (is_isolated, has_app): (bool, bool),
    root: impl FnOnce() -> io::Result<PathBuf>,
    decodable: impl FnOnce() -> u32,
    command: Command,
    output: &mut impl Write,
) -> Result<(), String> {
    if let Some(refusal) = refusal(is_isolated, has_app) {
        return Err(refusal.into());
    }
    let root = root().map_err(not_found)?;
    for line in answer(&root, decodable, command)? {
        writeln!(output, "{line}").map_err(|_| crate::OUTPUT_ERROR.to_string())?;
    }
    Ok(())
}

fn not_found(error: io::Error) -> String {
    format!("The viewer settings could not be found: {error}.")
}

/// The installed channel's folder, where the app keeps the file: the LAN store's parent. The
/// quality settings (`quality_cmd`) are kept in the same folder.
pub(crate) fn installed_root() -> io::Result<PathBuf> {
    let store = rdx_control::installed_lan_root()?;
    let channel = store.parent().map(Path::to_path_buf);
    channel.ok_or_else(|| io::Error::other("the installed RDX has no folder"))
}

/// Whether this run is isolated, and whether the build has the app: the app's own rule says
/// which builds have it (`component::has_app`).
fn place() -> (bool, bool) {
    let is_isolated = crate::discovery::state_dir_override().is_some();
    (is_isolated, crate::component::has_app())
}

pub fn run(command: Command, output: &mut impl Write) -> Result<(), String> {
    let decodable = crate::hardware_codecs::decodable;
    run_in(place(), installed_root, decodable, command, output)
}

/// What the interface's Settings card shows: the saved settings and what this computer
/// decodes in hardware, or why every form of this command turns them away here.
pub fn read() -> Result<(ViewerSettings, u32), String> {
    if let Some(refusal) = refusal(place().0, place().1) {
        return Err(refusal.into());
    }
    let root = installed_root().map_err(not_found)?;
    Ok((settings::load(&root), crate::hardware_codecs::decodable()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    /// What a case of a test does to the settings it expects the file to hold.
    type Change = fn(&mut ViewerSettings);

    /// A folder of one test's own, standing in for the channel's folder.
    struct Root(PathBuf);

    impl Root {
        fn new() -> Self {
            let count = NEXT.fetch_add(1, Ordering::Relaxed);
            let name = format!("rdx-viewer-settings-{}-{count}", std::process::id());
            // The canonical path: a root is a whole path from the top.
            let base = fs::canonicalize(std::env::temp_dir()).unwrap();
            let path = base.join(name);
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn file(&self) -> PathBuf {
            self.0.join(settings::FILE_NAME)
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const INSTALLED: (bool, bool) = (false, true);
    /// What a computer with a hardware HEVC decoder decodes, bit (id − 1) for each codec.
    const H264_AND_HEVC: u32 = 0b011;
    const H264_AND_HEVC_444: u32 = (1 << 0) | (1 << 1) | (1 << 4);
    const H264_ONLY: u32 = 0b001;

    fn said(root: &Root, place: (bool, bool), words: &[&str]) -> Result<String, String> {
        said_decoding(root, place, H264_AND_HEVC, words)
    }

    fn said_decoding(
        root: &Root,
        place: (bool, bool),
        decodable: u32,
        words: &[&str],
    ) -> Result<String, String> {
        let command = parse(words).map_err(str::to_owned)?;
        let mut output = Vec::new();
        run_in(
            place,
            || Ok(root.0.clone()),
            || decodable,
            command,
            &mut output,
        )?;
        Ok(String::from_utf8(output).unwrap())
    }

    /// The plan's test: what `rdx viewer swap on` saves is what a session of the app starts
    /// with, since a session starts from `rdx_devices::settings::load` at the same folder.
    /// Until it is turned on, modifiers pass through.
    #[test]
    fn what_a_switch_saves_is_what_the_next_session_start_reads() {
        let root = Root::new();
        assert!(!settings::load(&root.0).modifier_swap, "the default");
        let on = said(&root, INSTALLED, &["swap", "on"]).unwrap();
        assert_eq!(on.trim_end(), saved_swap(true));
        assert!(settings::load(&root.0).modifier_swap);
        said(&root, INSTALLED, &["inside-tailscale", "on"]).unwrap();
        let read = settings::load(&root.0);
        assert!(read.media_inside_tailscale && read.modifier_swap);
        said(&root, INSTALLED, &["swap", "off"]).unwrap();
        said(&root, INSTALLED, &["inside-tailscale", "off"]).unwrap();
        let read = settings::load(&root.0);
        assert!(!read.modifier_swap && !read.media_inside_tailscale);
    }

    /// A save replaces its one field in the file as it is at that moment: what the app saved
    /// since this process last looked stays, every other field of it.
    #[test]
    fn a_switch_keeps_what_was_saved_elsewhere_in_the_meantime() {
        let root = Root::new();
        said(&root, INSTALLED, &["swap", "off"]).unwrap();
        // The app saves three other choices.
        let mut elsewhere = settings::load(&root.0);
        elsewhere.show_statistics = true;
        elsewhere.window = (1600, 900);
        elsewhere.media_inside_tailscale = true;
        settings::save(&root.0, &elsewhere).unwrap();
        said(&root, INSTALLED, &["swap", "on"]).unwrap();
        let mut expected = elsewhere;
        expected.modifier_swap = true;
        assert_eq!(settings::load(&root.0), expected);
        said(&root, INSTALLED, &["inside-tailscale", "off"]).unwrap();
        expected.media_inside_tailscale = false;
        assert_eq!(settings::load(&root.0), expected);
    }

    /// A file that cannot be read is shown as media inside Tailscale on, and saving the
    /// other switch does not move a person off the tunnel: the file that is written keeps
    /// media inside Tailscale until that switch itself is turned off.
    #[test]
    fn a_file_that_cannot_be_read_counts_as_inside_tailscale_until_that_is_turned_off() {
        let root = Root::new();
        fs::write(root.file(), b"not a settings file").unwrap();
        let shown = said(&root, INSTALLED, &["inside-tailscale"]).unwrap();
        assert!(shown.starts_with("Media inside Tailscale: on"), "{shown}");
        assert!(shown.contains("cannot be read counts as on"), "{shown}");
        // Showing saved nothing.
        assert_eq!(fs::read(root.file()).unwrap(), b"not a settings file");
        said(&root, INSTALLED, &["swap", "off"]).unwrap();
        let read = settings::load(&root.0);
        assert!(read.media_inside_tailscale && !read.modifier_swap);
        said(&root, INSTALLED, &["inside-tailscale", "off"]).unwrap();
        assert!(!settings::load(&root.0).media_inside_tailscale);
        let shown = said(&root, INSTALLED, &[]).unwrap();
        let lines: Vec<&str> = shown.lines().collect();
        assert_eq!(
            lines,
            [
                "Control and Command swap: off for the RDX app's next session.",
                "Media inside Tailscale: off for the RDX app's next session.",
                "Local network ceiling: the host's own for the RDX app's next session (50 Mbps on a host of this version).",
                "Remote ceiling: the host's own for the RDX app's next session (50 Mbps on a host of this version).",
                "Metered network ceiling: 8 Mbps for the RDX app's next session, where the host and the path allow it.",
                "H.264, HEVC and AV1 top out at 200 Mbps.",
                "Frame-rate cap: Display maximum for the RDX app's next session.",
                "Codec: Automatic for the RDX app's next session. Choices on this computer: auto, hevc, h264.",
                "System shortcuts: on for the RDX app's next session.",
                "Cursor: local for the RDX app's next session.",
                "Statistics: off for the RDX app's next session.",
                "Shortcut keys: Standard for the RDX app's next session.",
                "Session window: Window for the RDX app's next session.",
                "Audio delay: Balanced for the RDX app's next session.",
                "Reconnect for: 2 minutes for the RDX app's next session.",
                // The save over the unreadable file kept its narrower meaning: no sync.
                "Sync clipboard: Off for the RDX app's next session."
            ]
        );
    }

    /// Issue #166 and the per-network ceilings: each network's ceiling is saved in whole
    /// megabits from the quality floor to a gigabit, shown as the next session asks for it;
    /// `host` gives the choice back to the host and `default` sets the network's own default
    /// (the host's own, or 8 Mbps on a metered network). A number outside that range, a
    /// network this version does not know and a ceiling without its network save nothing.
    #[test]
    fn each_networks_ceiling_is_saved_shown_and_given_back_to_the_host() {
        let root = Root::new();
        let shown = said(&root, INSTALLED, &["bitrate-ceiling"]).unwrap();
        let lines: Vec<&str> = shown.lines().collect();
        assert_eq!(
            lines,
            [
                "Local network ceiling: the host's own for the RDX app's next session (50 Mbps on a host of this version).",
                "Remote ceiling: the host's own for the RDX app's next session (50 Mbps on a host of this version).",
                "Metered network ceiling: 8 Mbps for the RDX app's next session, where the host and the path allow it.",
                "H.264, HEVC and AV1 top out at 200 Mbps.",
            ]
        );
        let saved = said(&root, INSTALLED, &["bitrate-ceiling", "local", "800"]).unwrap();
        assert!(
            saved.starts_with(
                "Saved: on a local network the RDX app asks hosts for up to 800 Mbps."
            ),
            "{saved}"
        );
        let text = fs::read_to_string(root.file()).unwrap();
        assert!(
            text.contains("\"bitrate_ceiling_local_kbps\": 800000"),
            "{text}"
        );
        let shown = said(&root, INSTALLED, &["bitrate-ceiling", "local"]).unwrap();
        assert!(
            shown.starts_with("Local network ceiling: 800 Mbps for the RDX app's next session"),
            "{shown}"
        );
        assert_eq!(shown.lines().count(), 1, "{shown}");
        let saved = said(&root, INSTALLED, &["bitrate-ceiling", "remote", "1000"]).unwrap();
        assert!(saved.contains("up to 1 Gbps"), "{saved}");
        said(&root, INSTALLED, &["bitrate-ceiling", "cellular", "host"]).unwrap();
        let read = settings::load(&root.0);
        assert_eq!(
            (
                read.bitrate_ceiling_local_kbps,
                read.bitrate_ceiling_remote_kbps,
                read.bitrate_ceiling_cellular_kbps
            ),
            (800_000, 1_000_000, 0)
        );
        let shown = said(&root, INSTALLED, &[]).unwrap();
        assert!(shown.contains("Remote ceiling: 1 Gbps for"), "{shown}");
        assert!(
            shown.contains("Metered network ceiling: the host's own"),
            "{shown}"
        );
        said(
            &root,
            INSTALLED,
            &["bitrate-ceiling", "cellular", "default"],
        )
        .unwrap();
        said(&root, INSTALLED, &["bitrate-ceiling", "local", "default"]).unwrap();
        said(&root, INSTALLED, &["bitrate-ceiling", "remote", "2"]).unwrap();
        let read = settings::load(&root.0);
        assert_eq!(
            (
                read.bitrate_ceiling_local_kbps,
                read.bitrate_ceiling_remote_kbps,
                read.bitrate_ceiling_cellular_kbps
            ),
            (0, 2_000, 8_000)
        );
        let before = fs::read_to_string(root.file()).unwrap();
        for words in [
            &["bitrate-ceiling", "80"][..],
            &["bitrate-ceiling", "local", "1"],
            &["bitrate-ceiling", "local", "1001"],
            &["bitrate-ceiling", "remote", "4.5"],
            &["bitrate-ceiling", "cellular", "fast"],
            &["bitrate-ceiling", "wifi", "80"],
            &["bitrate-ceiling", "local", "80", "now"],
        ] {
            assert_eq!(
                said(&root, INSTALLED, words),
                Err(USAGE.to_owned()),
                "{words:?}"
            );
        }
        assert_eq!(fs::read_to_string(root.file()).unwrap(), before);
    }

    /// The frame-rate cap is one of the apps' choices, shown with their words and saved as
    /// the next session asks for it; `max` gives the rate back to each host's display, and a
    /// rate that is no choice saves nothing.
    #[test]
    fn the_frame_rate_cap_is_one_of_the_apps_choices_or_the_display_maximum() {
        let root = Root::new();
        let shown = said(&root, INSTALLED, &["frame-rate"]).unwrap();
        assert_eq!(
            shown.trim_end(),
            "Frame-rate cap: Display maximum for the RDX app's next session."
        );
        let saved = said(&root, INSTALLED, &["frame-rate", "60"]).unwrap();
        assert!(
            saved.starts_with("Saved: the RDX app asks hosts for at most 60 frames a second."),
            "{saved}"
        );
        assert_eq!(settings::load(&root.0).frame_rate_cap, 60);
        let shown = said(&root, INSTALLED, &[]).unwrap();
        assert!(
            shown.contains("Frame-rate cap: 60 fps for the RDX app's next session"),
            "{shown}"
        );
        for cap in settings::FRAME_RATE_CAPS {
            said(&root, INSTALLED, &["frame-rate", &cap.to_string()]).unwrap();
            assert_eq!(settings::load(&root.0).frame_rate_cap, cap);
        }
        let before = fs::read(root.file()).unwrap();
        for word in ["0", "50", "241", "060", "60.0", "fast", "Max"] {
            assert_eq!(
                said(&root, INSTALLED, &["frame-rate", word]),
                Err(USAGE.to_owned()),
                "{word}"
            );
        }
        assert_eq!(fs::read(root.file()).unwrap(), before);
        said(&root, INSTALLED, &["frame-rate", "max"]).unwrap();
        assert_eq!(settings::load(&root.0).frame_rate_cap, 0);
    }

    /// Only a codec this computer decodes in hardware is a choice, as in the apps: another
    /// is refused and saves nothing, and a saved codec this computer no longer decodes is
    /// shown as the Automatic a session then asks for.
    #[test]
    fn only_a_codec_this_computer_decodes_is_saved_and_one_it_no_longer_decodes_is_automatic() {
        let root = Root::new();
        let saved = said(&root, INSTALLED, &["codec", "hevc"]).unwrap();
        assert!(
            saved.starts_with("Saved: the RDX app asks hosts for HEVC."),
            "{saved}"
        );
        assert_eq!(settings::load(&root.0).codec, settings::CodecChoice::Hevc);
        let shown = said(&root, INSTALLED, &["codec"]).unwrap();
        assert_eq!(
            shown.trim_end(),
            "Codec: HEVC for the RDX app's next session. Choices on this computer: auto, hevc, h264."
        );
        let before = fs::read(root.file()).unwrap();
        let refused = said(&root, INSTALLED, &["codec", "av1"]).unwrap_err();
        assert_eq!(
            refused,
            "This computer cannot decode AV1, so the RDX app does not ask a host for it. Choices on this computer: auto, hevc, h264."
        );
        assert_eq!(fs::read(root.file()).unwrap(), before);
        for word in ["vp9", "HEVC", "automatic"] {
            assert_eq!(
                said(&root, INSTALLED, &["codec", word]),
                Err(USAGE.to_owned()),
                "{word}"
            );
        }

        let elsewhere = said_decoding(&root, INSTALLED, H264_ONLY, &["codec"]).unwrap();
        assert_eq!(
            elsewhere.trim_end(),
            "Codec: Automatic for the RDX app's next session: HEVC is saved, but this computer cannot decode it. Choices on this computer: auto, h264."
        );
        // HEVC 4:4:4 (bit 4) is saved and shown when hardware-decoded, and rejected or shown as
        // Automatic when only 4:2:0 HEVC is available.
        let refused_444 = said(&root, INSTALLED, &["codec", "hevc444"]).unwrap_err();
        assert_eq!(
            refused_444,
            "This computer cannot decode HEVC 4:4:4, so the RDX app does not ask a host for it. Choices on this computer: auto, hevc, h264."
        );
        let saved_444 =
            said_decoding(&root, INSTALLED, H264_AND_HEVC_444, &["codec", "hevc444"]).unwrap();
        assert!(
            saved_444.starts_with("Saved: the RDX app asks hosts for HEVC 4:4:4."),
            "{saved_444}"
        );
        assert_eq!(
            settings::load(&root.0).codec,
            settings::CodecChoice::Hevc444
        );
        let shown_444 = said_decoding(&root, INSTALLED, H264_AND_HEVC_444, &["codec"]).unwrap();
        assert_eq!(
            shown_444.trim_end(),
            "Codec: HEVC 4:4:4 for the RDX app's next session. Choices on this computer: auto, hevc, hevc444, h264."
        );
        let without_444 = said(&root, INSTALLED, &["codec"]).unwrap();
        assert_eq!(
            without_444.trim_end(),
            "Codec: Automatic for the RDX app's next session: HEVC 4:4:4 is saved, but this computer cannot decode it. Choices on this computer: auto, hevc, h264."
        );
        assert_eq!(
            said(&root, INSTALLED, &["codec", "pyrowave"]),
            Err(USAGE.to_owned())
        );
        said(&root, INSTALLED, &["codec", "auto"]).unwrap();
        assert_eq!(
            settings::load(&root.0).codec,
            settings::CodecChoice::Automatic
        );
    }

    /// The later choices are saved by their words, each changing its own field alone, and
    /// shown as the next session reads them. A word that names no choice saves nothing, and
    /// a limit is one of the four the apps list.
    #[test]
    fn each_later_choice_is_saved_by_its_word_and_changes_its_own_field_alone() {
        let root = Root::new();
        let shown = |words: &[&str]| said(&root, INSTALLED, words).unwrap().trim_end().to_owned();
        let mut expected = settings::ViewerSettings::default();
        let cases: [(&[&str], Change, &str); 10] = [
            (
                &["system-shortcuts", "off"],
                |settings| settings.system_shortcuts = false,
                "Saved: the system's own shortcuts stay with this computer",
            ),
            (
                &["cursor", "remote"],
                |settings| settings.cursor_mode = settings::CursorMode::Remote,
                "Saved: sessions of the RDX app show the cursor the remote computer draws.",
            ),
            (
                &["statistics", "on"],
                |settings| settings.show_statistics = true,
                "Saved: sessions of the RDX app open with the statistics panel showing.",
            ),
            (
                &["shortcut-keys", "control-shift"],
                |settings| settings.shortcut_keys = settings::ShortcutKeys::ControlShift,
                "Saved: sessions of the RDX app use Control + Shift for their shortcuts on both platforms.",
            ),
            (
                &["session-window", "fullscreen"],
                |settings| settings.session_window = settings::SessionOpening::Fullscreen,
                "Saved: the RDX app opens a new desktop session fullscreen.",
            ),
            (
                &["audio-delay", "smoothest"],
                |settings| settings.audio_delay = settings::AudioDelay::Smoothest,
                "Saved: the RDX app uses the smoothest audio delay.",
            ),
            (
                &["reconnect-for", "30s"],
                |settings| settings.reconnect_for_secs = 30,
                "Saved: a dropped session of the RDX app keeps trying to come back for 30 seconds",
            ),
            (
                &["reconnect-for", "10m"],
                |settings| settings.reconnect_for_secs = 600,
                "Saved: a dropped session of the RDX app keeps trying to come back for 10 minutes",
            ),
            (
                &["reconnect-for", "until-closed"],
                |settings| settings.reconnect_for_secs = 0,
                "Saved: a dropped session of the RDX app keeps trying to come back until its window is closed.",
            ),
            (
                &["clipboard", "off"],
                |settings| settings.clipboard_sync = false,
                "Saved: the clipboard stays where it is.",
            ),
        ];
        for (words, change, saved_line) in cases {
            let saved = shown(words);
            assert!(saved.starts_with(saved_line), "{words:?}: {saved}");
            change(&mut expected);
            assert_eq!(settings::load(&root.0), expected, "{words:?}");
        }
        for (words, line) in [
            (
                &["system-shortcuts"][..],
                "System shortcuts: off for the RDX app's next session.",
            ),
            (
                &["cursor"],
                "Cursor: remote for the RDX app's next session.",
            ),
            (
                &["statistics"],
                "Statistics: on for the RDX app's next session.",
            ),
            (
                &["shortcut-keys"],
                "Shortcut keys: Control + Shift for the RDX app's next session.",
            ),
            (
                &["session-window"],
                "Session window: Fullscreen for the RDX app's next session.",
            ),
            (
                &["audio-delay"],
                "Audio delay: Smoothest for the RDX app's next session.",
            ),
            (
                &["reconnect-for"],
                "Reconnect for: until the window is closed for the RDX app's next session.",
            ),
            (
                &["clipboard"],
                "Sync clipboard: Off for the RDX app's next session.",
            ),
        ] {
            assert_eq!(shown(words), line, "{words:?}");
        }
        let others: [([&str; 2], Change); 11] = [
            (["shortcut-keys", "standard"], |settings| {
                settings.shortcut_keys = settings::ShortcutKeys::Standard
            }),
            (["shortcut-keys", "control-alt"], |settings| {
                settings.shortcut_keys = settings::ShortcutKeys::ControlAlt
            }),
            (["shortcut-keys", "alt-shift"], |settings| {
                settings.shortcut_keys = settings::ShortcutKeys::AltShift
            }),
            (["session-window", "window"], |settings| {
                settings.session_window = settings::SessionOpening::Window
            }),
            (["audio-delay", "lowest"], |settings| {
                settings.audio_delay = settings::AudioDelay::Lowest
            }),
            (["audio-delay", "balanced"], |settings| {
                settings.audio_delay = settings::AudioDelay::Balanced
            }),
            (["reconnect-for", "2m"], |settings| {
                settings.reconnect_for_secs = 120
            }),
            (["cursor", "local"], |settings| {
                settings.cursor_mode = settings::CursorMode::Local
            }),
            (["system-shortcuts", "on"], |settings| {
                settings.system_shortcuts = true
            }),
            (["statistics", "off"], |settings| {
                settings.show_statistics = false
            }),
            (["clipboard", "on"], |settings| {
                settings.clipboard_sync = true
            }),
        ];
        for (words, change) in others {
            shown(&words);
            change(&mut expected);
            assert_eq!(settings::load(&root.0), expected, "{words:?}");
        }

        let before = fs::read(root.file()).unwrap();
        for words in [
            ["system-shortcuts", "maybe"],
            ["cursor", "sideways"],
            ["statistics", "yes"],
            ["shortcut-keys", "control_alt"],
            ["shortcut-keys", "Standard"],
            ["session-window", "full"],
            ["audio-delay", "instant"],
            ["reconnect-for", "45s"],
            ["reconnect-for", "120"],
            ["reconnect-for", "0"],
            ["clipboard", "nope"],
            ["clipboard", "natural"],
            ["clipboard-images", "on"],
        ] {
            assert_eq!(
                said(&root, INSTALLED, &words),
                Err(USAGE.to_owned()),
                "{words:?}"
            );
        }
        assert_eq!(fs::read(root.file()).unwrap(), before);
    }

    /// An isolated run is turned away before the settings' folder is even looked for, for
    /// the forms that show as for those that save, and so is a build without the app.
    #[test]
    fn an_isolated_run_and_a_build_without_the_app_read_and_save_nothing() {
        let root = Root::new();
        let forms: [&[&str]; 28] = [
            &[],
            &["swap"],
            &["swap", "off"],
            &["inside-tailscale"],
            &["inside-tailscale", "off"],
            &["bitrate-ceiling"],
            &["bitrate-ceiling", "local"],
            &["bitrate-ceiling", "local", "80"],
            &["frame-rate"],
            &["frame-rate", "60"],
            &["codec"],
            &["codec", "h264"],
            &["system-shortcuts"],
            &["system-shortcuts", "off"],
            &["cursor"],
            &["cursor", "remote"],
            &["statistics"],
            &["statistics", "on"],
            &["shortcut-keys"],
            &["shortcut-keys", "alt-shift"],
            &["session-window"],
            &["session-window", "fullscreen"],
            &["audio-delay"],
            &["audio-delay", "lowest"],
            &["reconnect-for"],
            &["reconnect-for", "10m"],
            &["clipboard"],
            &["clipboard", "on"],
        ];
        for (place, refusal) in [
            ((true, true), ISOLATED),
            ((true, false), ISOLATED),
            ((false, false), NO_APP),
        ] {
            for words in forms {
                let mut output = Vec::new();
                let looked_up = || -> io::Result<PathBuf> { panic!("the folder was looked for") };
                let probed = || -> u32 { panic!("the decoders were asked for") };
                let command = parse(words).unwrap();
                let answer = run_in(place, looked_up, probed, command, &mut output);
                assert_eq!(answer, Err(refusal.to_owned()), "{place:?} {words:?}");
                assert!(output.is_empty());
            }
        }
        assert!(!root.file().exists());
    }

    /// A save makes no folder: the channel's folder is the pairing store's to make.
    #[test]
    fn a_save_where_rdx_has_no_folder_yet_says_so_and_makes_none() {
        let root = Root::new();
        let absent = Root(root.0.join("absent"));
        let answer = said(&absent, INSTALLED, &["swap", "off"]);
        assert_eq!(answer, Err(NO_FOLDER.to_owned()));
        assert!(!absent.0.exists());
    }

    #[test]
    fn the_words_are_two_switches_each_alone_or_with_on_or_off() {
        assert_eq!(parse(&[]), Ok(Command::Show));
        assert_eq!(parse(&["swap"]), Ok(Command::Swap(None)));
        assert_eq!(parse(&["swap", "on"]), Ok(Command::Swap(Some(true))));
        assert_eq!(
            parse(&["inside-tailscale", "off"]),
            Ok(Command::InsideTailscale(Some(false)))
        );
        for words in [
            vec!["on"],
            vec!["swap", "maybe"],
            vec!["swap", "on", "off"],
            vec!["inside-tailscale", "On"],
            vec!["cursor", "sideways"],
        ] {
            assert_eq!(parse(&words), Err(USAGE), "{words:?}");
        }
    }
}
