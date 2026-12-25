//! The viewer's saved choices, `viewer-settings.json`: one file with this one reader and
//! writer, which `rdx viewer`, the interface and the app's sessions share. A session reads
//! it as it starts; a change made elsewhere applies to the next one.
//!
//! The file is one JSON object of schema 1 with every field written out: `cursor_mode`
//! (`local` or `remote`), `system_shortcuts`, `media_inside_tailscale`, `show_statistics`,
//! `window_width`, `window_height`, `pill_anchor`, `control_command_swap`,
//! `bitrate_ceiling_local_kbps`, `bitrate_ceiling_remote_kbps`,
//! `bitrate_ceiling_cellular_kbps`, `frame_rate_cap`, `codec` (`automatic`, `av1`, `hevc` or
//! `h264`), `shortcut_keys` (`standard`, `control_alt`, `control_shift` or `alt_shift`),
//! `session_window` (`window` or `fullscreen`), `audio_delay` (`lowest`, `balanced` or
//! `smoothest`), `reconnect_for_secs`, `clipboard_sync`, `control_command_swap` and
//! `guest_direct_p2p`. A field this version does not know is passed over,
//! so that a later version can add one; a file that lacks a field, is of another schema or
//! is not this file at all is unreadable as a whole, except the fourteen that came later: a
//! file without `pill_anchor`, or with a number past 10000, has the anchor at the centre;
//! one without a network's bitrate ceiling, or with a number outside its range, has that
//! network's default ([`BitrateNetwork::default_kbps`]); one without `frame_rate_cap`, or with a number that is no choice,
//! has no cap; one without `codec`, or with a word this version does not know, has the
//! automatic codec; one without `shortcut_keys`, `session_window` or `audio_delay`, or with
//! a word this version does not know, has the standard keys, a window and the balanced
//! delay; one without `reconnect_for_secs`, or with a number that is no choice, keeps a
//! dropped session trying for two minutes; one without `clipboard_sync`, or with anything
//! but a boolean, syncs the clipboard; one without `control_command_swap`, or with
//! anything but true, sends every modifier as the key it is; and one without
//! `guest_direct_p2p`, or with anything but true, keeps guest links relayed unless agreed to. That key replaced
//! `modifier_swap`, which was on by default and is passed over now, so that an "on" saved by
//! that default no longer trades Control and Command; and the three ceilings replaced the
//! single `bitrate_ceiling_kbps`, which is passed over too. A value
//! of another JSON type in any of them counts as missing. A version from before one of
//! them passes over it and, saving, drops it.
//!
//! The root is handed in, as a whole path from the top. Nothing is read or written outside
//! it, and a save makes no folder: the root is the channel's own, which only the pairing
//! store may make, since a channel folder made any other way is one the store later
//! refuses. A test never names the installed root.

use crate::state_file;
pub use rdx_input::cursor::CursorMode;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::Path;

/// The file's name under the root.
pub const FILE_NAME: &str = "viewer-settings.json";
/// The file's schema version.
pub const SCHEMA_VERSION: u32 = 1;

/// The size a session window has the first time, in points.
pub const FIRST_WINDOW: (u32, u32) = (1280, 800);
/// The smallest size a session window is given.
pub const MINIMUM_WINDOW: (u32, u32) = (480, 320);
/// Where the session pill's anchor stands when it was never moved: the centre, in
/// ten-thousandths of the window's width.
pub const PILL_ANCHOR_CENTRE: u16 = 5000;
/// The anchor at the right edge, in the same ten-thousandths.
pub const PILL_ANCHOR_SPAN: u16 = 10000;
/// The bitrate ceiling a person may set, in kilobits a second: from the quality floor of the
/// host's policy (2 Mbps) to the most a local network's path carries (1 Gbps). The viewer core
/// holds these to the host's numbers.
pub const BITRATE_CEILING_MIN_KBPS: u32 = 2_000;
pub const BITRATE_CEILING_MAX_KBPS: u32 = 1_000_000;
/// The ceilings every surface lists after the host's own, in kilobits a second.
pub const BITRATE_CEILING_STOPS_KBPS: [u32; 13] = [
    2_000, 4_000, 8_000, 16_000, 25_000, 50_000, 100_000, 150_000, 200_000, 300_000, 500_000,
    750_000, 1_000_000,
];
/// The frame-rate caps a person may set, in frames a second, lowest first. 0, the display's
/// own rate, is the other choice. The highest is the most a quality request may carry
/// (`rdx_input::quality::MAX_FPS`).
pub const FRAME_RATE_CAPS: [u8; 5] = [30, 60, 120, 144, 240];
/// How long a dropped session keeps trying to come back, in seconds, that a person may
/// choose: 0, until the window is closed, last.
pub const RECONNECT_FOR_SECS: [u32; 4] = [30, 120, 600, 0];
/// What a computer that never chose has.
pub const RECONNECT_DEFAULT_SECS: u32 = 120;
/// Default client-side software noise suppression: on for Windows and Linux (where OS audio
/// pipelines vary widely), off on macOS and iOS where Apple's `VoiceProcessingIO` already runs
/// built-in noise suppression so speech is never double-processed.
pub const DEFAULT_MIC_NOISE_SUPPRESSION: bool =
    cfg!(any(target_os = "windows", target_os = "linux"));
/// A settings file is a few hundred bytes; anything larger is not one this program wrote.
const MAX_BYTES: usize = 4096;

/// The file as it is written.
#[derive(Serialize, Deserialize)]
struct Saved {
    schema_version: u32,
    cursor_mode: SavedCursor,
    system_shortcuts: bool,
    media_inside_tailscale: bool,
    show_statistics: bool,
    window_width: u32,
    window_height: u32,
    #[serde(default)]
    pill_anchor: serde_json::Value,
    // Read as any JSON value, as the choices below, so that a number of another type costs
    // only its own ceiling.
    #[serde(default)]
    bitrate_ceiling_local_kbps: serde_json::Value,
    #[serde(default)]
    bitrate_ceiling_remote_kbps: serde_json::Value,
    #[serde(default)]
    bitrate_ceiling_cellular_kbps: serde_json::Value,
    // Read as any JSON value, so that a number or a codec this version does not know, or a
    // value of another type (a string cap, a numeric codec, null, a number past u32::MAX),
    // costs only this choice and not the file.
    #[serde(default)]
    frame_rate_cap: serde_json::Value,
    #[serde(default)]
    codec: serde_json::Value,
    // Read as any JSON value, as the two above, so that a word or number this version does
    // not know costs only its own choice.
    #[serde(default)]
    shortcut_keys: serde_json::Value,
    #[serde(default)]
    session_window: serde_json::Value,
    #[serde(default)]
    audio_delay: serde_json::Value,
    #[serde(default)]
    reconnect_for_secs: serde_json::Value,
    #[serde(default)]
    clipboard_sync: serde_json::Value,
    #[serde(default)]
    control_command_swap: serde_json::Value,
    #[serde(default)]
    guest_direct_p2p: serde_json::Value,
    #[serde(default)]
    mic_noise_suppression: serde_json::Value,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SavedCursor {
    Local,
    Remote,
}

/// The codec the app's sessions ask every host for. A host that cannot encode it, and a
/// viewer that no longer decodes it, make it [`CodecChoice::Automatic`]: the best codec both
/// ends have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CodecChoice {
    #[default]
    Automatic,
    Av1,
    Hevc,
    Hevc444,
    H264,
}

impl CodecChoice {
    /// Every choice, in the order a surface lists them.
    pub const ALL: [Self; 5] = [
        Self::Automatic,
        Self::Av1,
        Self::Hevc,
        Self::Hevc444,
        Self::H264,
    ];

    /// The codec's id on the wire (docs/direct.md §3.3), or None for no preference.
    pub fn wire_id(self) -> Option<u8> {
        match self {
            Self::Automatic => None,
            Self::H264 => Some(1),
            Self::Hevc => Some(2),
            Self::Av1 => Some(3),
            Self::Hevc444 => Some(5),
        }
    }

    /// The choice that asks for the codec of wire id `id`; Automatic for None and for an id
    /// that names no codec.
    pub fn from_wire_id(id: Option<u8>) -> Self {
        Self::ALL
            .into_iter()
            .find(|choice| choice.wire_id() == id)
            .unwrap_or(Self::Automatic)
    }

    /// The word the file uses for it, which `rdx viewer codec` takes too (`auto` there for
    /// Automatic).
    pub fn word(self) -> &'static str {
        match self {
            Self::Automatic => "automatic",
            Self::Av1 => "av1",
            Self::Hevc => "hevc",
            Self::Hevc444 => "hevc444",
            Self::H264 => "h264",
        }
    }

    /// What every surface calls it.
    pub fn label(self) -> &'static str {
        use rdx_words::app;
        match self {
            Self::Automatic => app::CODEC_AUTOMATIC,
            Self::Av1 => app::CODEC_AV1,
            Self::Hevc => app::CODEC_HEVC,
            Self::Hevc444 => app::CODEC_HEVC_444,
            Self::H264 => app::CODEC_H264,
        }
    }

    /// Whether a computer that decodes `decodable` in hardware (bit id − 1 for each codec,
    /// as a presenter reports them) may ask for it. Automatic and H.264, which every
    /// presenter decodes, always.
    fn is_decodable(self, decodable: u32) -> bool {
        match self.wire_id() {
            None | Some(1) => true,
            Some(id) => decodable & (1 << (id - 1)) != 0,
        }
    }
}

/// The codec choices a computer that decodes `decodable` in hardware has, in the order a
/// surface lists them: Automatic, then the codecs it decodes, best first.
pub fn codec_choices(decodable: u32) -> Vec<CodecChoice> {
    CodecChoice::ALL
        .into_iter()
        .filter(|choice| choice.is_decodable(decodable))
        .collect()
}

/// What a saved `choice` asks for on a computer that decodes `decodable`: itself while it is
/// decoded, and Automatic once it is not, as after a move to other hardware.
pub fn decodable_or_automatic(choice: CodecChoice, decodable: u32) -> CodecChoice {
    if choice.is_decodable(decodable) {
        choice
    } else {
        CodecChoice::Automatic
    }
}

/// Whether `cap` is a frame-rate cap the file keeps: 0 (the display's own rate) or one of
/// [`FRAME_RATE_CAPS`].
pub fn is_frame_rate_cap(cap: u8) -> bool {
    cap == 0 || FRAME_RATE_CAPS.contains(&cap)
}

/// What every surface calls the frame-rate cap `cap`.
pub fn frame_rate_cap_label(cap: u8) -> String {
    if cap == 0 {
        rdx_words::app::FRAME_RATE_CAP_DISPLAY_MAXIMUM.to_owned()
    } else {
        rdx_words::app::stat_frames_per_second(&cap.to_string())
    }
}

/// The modifiers the session's own shortcuts use: releasing input with Escape, pinning the
/// pill with T, fullscreen with F, switching display with the arrows and 1-9. Control is
/// Control and Alt is Option on a Mac.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShortcutKeys {
    /// Each platform's own chords, unchanged.
    #[default]
    Standard,
    /// Every one of those chords on both platforms with this pair as its modifiers.
    ControlAlt,
    ControlShift,
    AltShift,
}

impl ShortcutKeys {
    /// Every choice, in the order a surface lists them.
    pub const ALL: [Self; 4] = [
        Self::Standard,
        Self::ControlAlt,
        Self::ControlShift,
        Self::AltShift,
    ];

    /// The word the file uses for it. `rdx viewer shortcut-keys` takes it with a hyphen.
    pub fn word(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::ControlAlt => "control_alt",
            Self::ControlShift => "control_shift",
            Self::AltShift => "alt_shift",
        }
    }

    /// What every surface calls it.
    pub fn label(self) -> &'static str {
        use rdx_words::app;
        match self {
            Self::Standard => app::SHORTCUT_KEYS_STANDARD,
            Self::ControlAlt => app::SHORTCUT_KEYS_CONTROL_ALT,
            Self::ControlShift => app::SHORTCUT_KEYS_CONTROL_SHIFT,
            Self::AltShift => app::SHORTCUT_KEYS_ALT_SHIFT,
        }
    }
}

/// How a new desktop session's window opens. An app stream's single-application window
/// always opens as a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SessionOpening {
    #[default]
    Window,
    Fullscreen,
}

impl SessionOpening {
    /// Every choice, in the order a surface lists them.
    pub const ALL: [Self; 2] = [Self::Window, Self::Fullscreen];

    /// The word the file uses for it, which `rdx viewer session-window` takes too.
    pub fn word(self) -> &'static str {
        match self {
            Self::Window => "window",
            Self::Fullscreen => "fullscreen",
        }
    }

    /// What every surface calls it.
    pub fn label(self) -> &'static str {
        use rdx_words::app;
        match self {
            Self::Window => app::SESSION_WINDOW_WINDOW,
            Self::Fullscreen => app::SESSION_WINDOW_FULLSCREEN,
        }
    }
}

/// How much sound the viewer holds back before it plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AudioDelay {
    Lowest,
    #[default]
    Balanced,
    Smoothest,
}

/// The playout buffer's numbers for an [`AudioDelay`], in milliseconds: the target delay's
/// floor, start and ceiling, and the most audio the buffer holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioTargetMs {
    pub target_min: u32,
    pub target_start: u32,
    pub target_max: u32,
    pub queue_max: u32,
}

impl AudioDelay {
    /// Every choice, in the order a surface lists them.
    pub const ALL: [Self; 3] = [Self::Lowest, Self::Balanced, Self::Smoothest];

    /// The word the file uses for it, which `rdx viewer audio-delay` takes too.
    pub fn word(self) -> &'static str {
        match self {
            Self::Lowest => "lowest",
            Self::Balanced => "balanced",
            Self::Smoothest => "smoothest",
        }
    }

    /// What every surface calls it.
    pub fn label(self) -> &'static str {
        use rdx_words::app;
        match self {
            Self::Lowest => app::AUDIO_DELAY_LOWEST,
            Self::Balanced => app::AUDIO_DELAY_BALANCED,
            Self::Smoothest => app::AUDIO_DELAY_SMOOTHEST,
        }
    }

    /// The buffer's numbers. Balanced is what the buffer had before there was a choice
    /// (`rdx_direct_audio::AUDIO_TARGET_MIN_MS` and the constants beside it).
    pub fn target_ms(self) -> AudioTargetMs {
        let (target_min, target_start, target_max, queue_max) = match self {
            Self::Lowest => (10, 20, 60, 140),
            Self::Balanced => (15, 30, 120, 200),
            Self::Smoothest => (40, 60, 200, 280),
        };
        AudioTargetMs {
            target_min,
            target_start,
            target_max,
            queue_max,
        }
    }
}

/// Whether `secs` is a reconnect limit the file keeps: one of [`RECONNECT_FOR_SECS`].
pub fn is_reconnect_for_secs(secs: u32) -> bool {
    RECONNECT_FOR_SECS.contains(&secs)
}

/// What every surface calls the reconnect limit `secs`; 0 has no limit.
pub fn reconnect_label(secs: u32) -> String {
    if secs == 0 {
        rdx_words::app::RECONNECT_UNTIL_CLOSED.to_owned()
    } else {
        rdx_words::app::reconnect_duration(secs)
    }
}

/// The choice among `all` that a saved JSON `value` names by its word, or the default one for
/// a value that is missing, of another type or no word of this version.
fn choice_of<T: Copy + Default>(
    value: &serde_json::Value,
    all: &[T],
    word: fn(T) -> &'static str,
) -> T {
    value
        .as_str()
        .and_then(|saved| all.iter().copied().find(|choice| word(*choice) == saved))
        .unwrap_or_default()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewerSettings {
    /// Who draws the cursor on a session that settled `cursor`.
    pub cursor_mode: CursorMode,
    /// Control and Command trade places wherever a session offers it. Off unless chosen:
    /// every modifier then reaches the host as the key it is (Control as Control, Alt as
    /// Option, Windows as Command and back), so Control-C stays Control-C in a terminal.
    pub modifier_swap: bool,
    /// On Windows, the Windows key and Alt+Tab go to the remote computer while a session is
    /// fullscreen.
    pub system_shortcuts: bool,
    /// Keep the media of a Tailscale-admitted session on tailnet addresses.
    pub media_inside_tailscale: bool,
    pub show_statistics: bool,
    /// The session window's last content size, in points.
    pub window: (u32, u32),
    /// Where a person left the session pill's anchor, in ten-thousandths of the window's
    /// width from its left edge: [`PILL_ANCHOR_CENTRE`] unless moved, never past
    /// [`PILL_ANCHOR_SPAN`]. The Windows app keeps it here; the macOS app in a user default.
    pub pill_anchor: u16,
    /// The bitrate ceilings the app's sessions ask a host for, in kilobits a second, one for
    /// each [`BitrateNetwork`]: a session asks for the one of the network it is on. 0 leaves
    /// it to the host (50 Mbps on a host of this version), else from
    /// [`BITRATE_CEILING_MIN_KBPS`] to [`BITRATE_CEILING_MAX_KBPS`]. A host holds it to what
    /// the path carries, and a lower limit remembered for one host still holds there.
    pub bitrate_ceiling_local_kbps: u32,
    pub bitrate_ceiling_remote_kbps: u32,
    pub bitrate_ceiling_cellular_kbps: u32,
    /// The most frames a second the app's sessions ask every host for: 0 leaves it to the
    /// host's display, else one of [`FRAME_RATE_CAPS`]. A host never captures faster than its
    /// display refreshes, and a lower limit remembered for one host still holds there.
    pub frame_rate_cap: u8,
    /// The codec the app's sessions ask every host for.
    pub codec: CodecChoice,
    /// The modifiers the session's own shortcuts use.
    pub shortcut_keys: ShortcutKeys,
    /// How a new desktop session's window opens.
    pub session_window: SessionOpening,
    /// How much sound a session holds back before it plays.
    pub audio_delay: AudioDelay,
    /// How long a dropped session keeps trying to come back, in seconds: one of
    /// [`RECONNECT_FOR_SECS`], 0 until the window is closed.
    pub reconnect_for_secs: u32,
    /// Whether a session keeps the two computers' clipboards in step, however each was
    /// copied to. Absent, and anything but a boolean, syncs.
    pub clipboard_sync: bool,
    /// Whether the viewer remembers the person's agreement to try direct peer-to-peer on
    /// guest links ("Save for later"). Absent, anything but true, and an unreadable file are
    /// false so guest links stay relayed until explicitly agreed to.
    pub guest_direct_p2p: bool,
    /// Whether client-side microphone noise suppression (85 Hz wind high-pass + RNNoise with
    /// anti-voice-eating floor) runs on the viewer's encoder path. Absent or non-boolean values
    /// fall back to [`DEFAULT_MIC_NOISE_SUPPRESSION`].
    pub mic_noise_suppression: bool,
}

/// Whether `kbps` is a bitrate ceiling the file keeps: 0 (the host's own) or within the range.
pub fn is_bitrate_ceiling(kbps: u32) -> bool {
    kbps == 0 || (BITRATE_CEILING_MIN_KBPS..=BITRATE_CEILING_MAX_KBPS).contains(&kbps)
}

/// The kind of network a session's path is on, which chooses the bitrate ceiling it asks its
/// host for. The viewer core chooses it: a path on the local network (wired or Wi-Fi) is
/// Local, one over Tailscale or any other route Remote, and either is Cellular while the
/// platform says this computer's network is cellular, metered or set to use little data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BitrateNetwork {
    Local,
    Remote,
    Cellular,
}

impl BitrateNetwork {
    /// Every network, in the order a surface lists them.
    pub const ALL: [Self; 3] = [Self::Local, Self::Remote, Self::Cellular];

    /// The word `rdx viewer bitrate-ceiling` takes for it.
    pub fn word(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
            Self::Cellular => "cellular",
        }
    }

    /// What every surface calls its ceiling.
    pub fn label(self) -> &'static str {
        use rdx_words::app;
        match self {
            Self::Local => app::BITRATE_NETWORK_LOCAL,
            Self::Remote => app::BITRATE_NETWORK_REMOTE,
            Self::Cellular => app::BITRATE_NETWORK_CELLULAR,
        }
    }

    /// The line a surface shows under its ceiling.
    pub fn note(self) -> &'static str {
        use rdx_words::app;
        match self {
            Self::Local => app::BITRATE_NETWORK_LOCAL_NOTE,
            Self::Remote => app::BITRATE_NETWORK_REMOTE_NOTE,
            Self::Cellular => app::BITRATE_NETWORK_CELLULAR_NOTE,
        }
    }

    /// The ceiling a computer that never chose asks for on it: the host's own (0), except on
    /// a metered or cellular network, where a session asks for 8 Mbps.
    pub fn default_kbps(self) -> u32 {
        match self {
            Self::Local | Self::Remote => 0,
            Self::Cellular => 8_000,
        }
    }
}

/// The ceilings a surface lists for `network`, in kilobits a second: 0, the host's own, first,
/// then [`BITRATE_CEILING_STOPS_KBPS`], with the network's default and `saved` each in its
/// place among them when it is a ceiling the file keeps and none of them.
pub fn bitrate_ceiling_choices(network: BitrateNetwork, saved: u32) -> Vec<u32> {
    let mut choices: Vec<u32> = std::iter::once(0)
        .chain(BITRATE_CEILING_STOPS_KBPS)
        .collect();
    for kbps in [network.default_kbps(), saved] {
        if is_bitrate_ceiling(kbps) && !choices.contains(&kbps) {
            let at = choices.partition_point(|listed| *listed < kbps);
            choices.insert(at, kbps);
        }
    }
    choices
}

impl Default for ViewerSettings {
    /// What a computer that never saved a choice has.
    fn default() -> Self {
        Self {
            cursor_mode: CursorMode::Local,
            modifier_swap: false,
            system_shortcuts: true,
            media_inside_tailscale: false,
            show_statistics: false,
            window: FIRST_WINDOW,
            pill_anchor: PILL_ANCHOR_CENTRE,
            bitrate_ceiling_local_kbps: BitrateNetwork::Local.default_kbps(),
            bitrate_ceiling_remote_kbps: BitrateNetwork::Remote.default_kbps(),
            bitrate_ceiling_cellular_kbps: BitrateNetwork::Cellular.default_kbps(),
            frame_rate_cap: 0,
            codec: CodecChoice::Automatic,
            shortcut_keys: ShortcutKeys::Standard,
            session_window: SessionOpening::Window,
            audio_delay: AudioDelay::Balanced,
            reconnect_for_secs: RECONNECT_DEFAULT_SECS,
            clipboard_sync: true,
            guest_direct_p2p: false,
            mic_noise_suppression: DEFAULT_MIC_NOISE_SUPPRESSION,
        }
    }
}

impl ViewerSettings {
    /// What a file that cannot be read means: the defaults, except that media stays inside
    /// Tailscale. A setting that cannot be read takes the narrower meaning, so a person who
    /// chose the tunnel is never moved off it by a damaged file.
    pub fn unreadable() -> Self {
        Self {
            media_inside_tailscale: true,
            // A file that cannot be read takes the narrower choice: the clipboard stays
            // where it is, and guest links stay relayed.
            clipboard_sync: false,
            guest_direct_p2p: false,
            ..Self::default()
        }
    }

    /// The ceiling a session on `network` asks for, in kilobits a second; 0 leaves it to the
    /// host.
    pub fn bitrate_ceiling_kbps(&self, network: BitrateNetwork) -> u32 {
        match network {
            BitrateNetwork::Local => self.bitrate_ceiling_local_kbps,
            BitrateNetwork::Remote => self.bitrate_ceiling_remote_kbps,
            BitrateNetwork::Cellular => self.bitrate_ceiling_cellular_kbps,
        }
    }

    /// Sets the ceiling of `network`. [`save`] refuses one outside the range.
    pub fn set_bitrate_ceiling_kbps(&mut self, network: BitrateNetwork, kbps: u32) {
        let field = match network {
            BitrateNetwork::Local => &mut self.bitrate_ceiling_local_kbps,
            BitrateNetwork::Remote => &mut self.bitrate_ceiling_remote_kbps,
            BitrateNetwork::Cellular => &mut self.bitrate_ceiling_cellular_kbps,
        };
        *field = kbps;
    }

    fn has_bitrate_ceilings(&self) -> bool {
        BitrateNetwork::ALL
            .into_iter()
            .all(|network| is_bitrate_ceiling(self.bitrate_ceiling_kbps(network)))
    }
}

/// A saved network's ceiling: the number when it is one the file keeps, else the network's
/// default.
fn ceiling_of(value: &serde_json::Value, network: BitrateNetwork) -> u32 {
    value
        .as_u64()
        .and_then(|kbps| u32::try_from(kbps).ok())
        .filter(|kbps| is_bitrate_ceiling(*kbps))
        .unwrap_or(network.default_kbps())
}

/// The settings a file's bytes hold, or None for bytes that are not such a file. A window
/// smaller than [`MINIMUM_WINDOW`] is read as that.
fn parse(bytes: &[u8]) -> Option<ViewerSettings> {
    let saved: Saved = serde_json::from_slice(bytes).ok()?;
    (saved.schema_version == SCHEMA_VERSION).then(|| ViewerSettings {
        cursor_mode: match saved.cursor_mode {
            SavedCursor::Local => CursorMode::Local,
            SavedCursor::Remote => CursorMode::Remote,
        },
        modifier_swap: saved.control_command_swap.as_bool() == Some(true),
        system_shortcuts: saved.system_shortcuts,
        media_inside_tailscale: saved.media_inside_tailscale,
        show_statistics: saved.show_statistics,
        window: (
            saved.window_width.max(MINIMUM_WINDOW.0),
            saved.window_height.max(MINIMUM_WINDOW.1),
        ),
        pill_anchor: saved
            .pill_anchor
            .as_u64()
            .and_then(|anchor| u16::try_from(anchor).ok())
            .filter(|anchor| *anchor <= PILL_ANCHOR_SPAN)
            .unwrap_or(PILL_ANCHOR_CENTRE),
        bitrate_ceiling_local_kbps: ceiling_of(
            &saved.bitrate_ceiling_local_kbps,
            BitrateNetwork::Local,
        ),
        bitrate_ceiling_remote_kbps: ceiling_of(
            &saved.bitrate_ceiling_remote_kbps,
            BitrateNetwork::Remote,
        ),
        bitrate_ceiling_cellular_kbps: ceiling_of(
            &saved.bitrate_ceiling_cellular_kbps,
            BitrateNetwork::Cellular,
        ),
        frame_rate_cap: saved
            .frame_rate_cap
            .as_u64()
            .and_then(|cap| u8::try_from(cap).ok())
            .filter(|cap| is_frame_rate_cap(*cap))
            .unwrap_or(0),
        codec: saved
            .codec
            .as_str()
            .and_then(|word| {
                CodecChoice::ALL
                    .into_iter()
                    .find(|choice| choice.word() == word)
            })
            .unwrap_or(CodecChoice::Automatic),
        shortcut_keys: choice_of(&saved.shortcut_keys, &ShortcutKeys::ALL, ShortcutKeys::word),
        session_window: choice_of(
            &saved.session_window,
            &SessionOpening::ALL,
            SessionOpening::word,
        ),
        audio_delay: choice_of(&saved.audio_delay, &AudioDelay::ALL, AudioDelay::word),
        reconnect_for_secs: saved
            .reconnect_for_secs
            .as_u64()
            .and_then(|secs| u32::try_from(secs).ok())
            .filter(|secs| is_reconnect_for_secs(*secs))
            .unwrap_or(RECONNECT_DEFAULT_SECS),
        clipboard_sync: saved.clipboard_sync.as_bool().unwrap_or(true),
        guest_direct_p2p: saved.guest_direct_p2p.as_bool() == Some(true),
        mic_noise_suppression: saved
            .mic_noise_suppression
            .as_bool()
            .unwrap_or(DEFAULT_MIC_NOISE_SUPPRESSION),
    })
}

/// The settings saved under `root`. A missing file is the defaults; an unreadable one is
/// [`ViewerSettings::unreadable`], and so is a root that is not a whole path from the top,
/// where nothing is read: what such a root names depends on where the process stands.
/// Reading creates nothing.
pub fn load(root: &Path) -> ViewerSettings {
    if !root.is_absolute() {
        return ViewerSettings::unreadable();
    }
    match state_file::read_plain(&root.join(FILE_NAME), MAX_BYTES) {
        Ok(None) => ViewerSettings::default(),
        Ok(Some(bytes)) => parse(&bytes).unwrap_or_else(ViewerSettings::unreadable),
        Err(_) => ViewerSettings::unreadable(),
    }
}

/// Saves `settings` under `root`, and nowhere else: the file is replaced in one step, and
/// a root that is not there is not made, since the folders on the way to it are outside it.
/// A root that is not a whole path from the top, a ceiling outside its range and a frame-rate
/// cap or a reconnect limit that is no choice are refused.
pub fn save(root: &Path, settings: &ViewerSettings) -> io::Result<()> {
    if !root.is_absolute()
        || !settings.has_bitrate_ceilings()
        || !is_frame_rate_cap(settings.frame_rate_cap)
        || !is_reconnect_for_secs(settings.reconnect_for_secs)
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if !root.is_dir() {
        return Err(io::ErrorKind::NotFound.into());
    }
    let saved = Saved {
        schema_version: SCHEMA_VERSION,
        cursor_mode: match settings.cursor_mode {
            CursorMode::Local => SavedCursor::Local,
            CursorMode::Remote => SavedCursor::Remote,
        },
        system_shortcuts: settings.system_shortcuts,
        media_inside_tailscale: settings.media_inside_tailscale,
        show_statistics: settings.show_statistics,
        window_width: settings.window.0,
        window_height: settings.window.1,
        pill_anchor: settings.pill_anchor.into(),
        bitrate_ceiling_local_kbps: settings.bitrate_ceiling_local_kbps.into(),
        bitrate_ceiling_remote_kbps: settings.bitrate_ceiling_remote_kbps.into(),
        bitrate_ceiling_cellular_kbps: settings.bitrate_ceiling_cellular_kbps.into(),
        frame_rate_cap: settings.frame_rate_cap.into(),
        codec: settings.codec.word().into(),
        shortcut_keys: settings.shortcut_keys.word().into(),
        session_window: settings.session_window.word().into(),
        audio_delay: settings.audio_delay.word().into(),
        reconnect_for_secs: settings.reconnect_for_secs.into(),
        clipboard_sync: settings.clipboard_sync.into(),
        control_command_swap: settings.modifier_swap.into(),
        guest_direct_p2p: settings.guest_direct_p2p.into(),
        mic_noise_suppression: settings.mic_noise_suppression.into(),
    };
    let mut bytes = serde_json::to_vec_pretty(&saved)?;
    bytes.push(b'\n');
    state_file::replace(root, FILE_NAME, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_file::test_support::TempDir;
    use std::fs;

    /// A file as a run of this version saves it, with every choice away from its default and
    /// media not kept inside Tailscale. The bytes are the contract `rdx viewer` and a later
    /// version read, so they are written out here and not made by `save`.
    const CHOSEN: &str = r#"{"schema_version":1,"cursor_mode":"remote","system_shortcuts":false,"media_inside_tailscale":false,"show_statistics":true,"window_width":1600,"window_height":900,"pill_anchor":2500,"bitrate_ceiling_local_kbps":750000,"bitrate_ceiling_remote_kbps":75000,"bitrate_ceiling_cellular_kbps":4000,"frame_rate_cap":60,"codec":"hevc","shortcut_keys":"control_alt","session_window":"fullscreen","audio_delay":"smoothest","reconnect_for_secs":600,"clipboard_sync":false,"control_command_swap":true,"guest_direct_p2p":true,"mic_noise_suppression":false}"#;

    fn chosen() -> ViewerSettings {
        ViewerSettings {
            cursor_mode: CursorMode::Remote,
            modifier_swap: true,
            system_shortcuts: false,
            media_inside_tailscale: false,
            show_statistics: true,
            window: (1600, 900),
            pill_anchor: 2500,
            bitrate_ceiling_local_kbps: 750_000,
            bitrate_ceiling_remote_kbps: 75_000,
            bitrate_ceiling_cellular_kbps: 4_000,
            frame_rate_cap: 60,
            codec: CodecChoice::Hevc,
            shortcut_keys: ShortcutKeys::ControlAlt,
            session_window: SessionOpening::Fullscreen,
            audio_delay: AudioDelay::Smoothest,
            reconnect_for_secs: 600,
            clipboard_sync: false,
            guest_direct_p2p: true,
            mic_noise_suppression: false,
        }
    }

    /// A file from before `clipboard_sync`, and one whose value is not a boolean, sync. A
    /// file that cannot be read does not.
    #[test]
    fn an_absent_or_odd_clipboard_sync_syncs_and_an_unreadable_file_does_not() {
        let state = TempDir::new();
        let file = state.0.join(FILE_NAME);
        fs::write(&file, CHOSEN.replace(r#","clipboard_sync":false"#, "")).unwrap();
        let absent = load(&state.0);
        assert!(
            !absent.media_inside_tailscale,
            "a file without the later fields is still that file"
        );
        assert!(absent.clipboard_sync);

        let odd = CHOSEN.replace(r#""clipboard_sync":false"#, r#""clipboard_sync":"natural""#);
        fs::write(&file, odd).unwrap();
        let unknown = load(&state.0);
        assert!(!unknown.media_inside_tailscale);
        assert!(unknown.clipboard_sync);

        assert!(!ViewerSettings::unreadable().clipboard_sync);
    }

    /// Every modifier reaches the host as the key it is unless the swap was chosen under its
    /// own key. A file of the build before, which saved `modifier_swap` on by default, is read
    /// with the swap off and stays readable; anything but true is off.
    #[test]
    fn a_modifier_passes_through_unless_the_swap_was_chosen_since() {
        assert!(!ViewerSettings::default().modifier_swap);
        assert!(!ViewerSettings::unreadable().modifier_swap);
        let state = TempDir::new();
        let file = state.0.join(FILE_NAME);
        let earlier = CHOSEN.replace(
            r#","control_command_swap":true"#,
            r#","modifier_swap":true"#,
        );
        fs::write(&file, &earlier).unwrap();
        let read = load(&state.0);
        assert!(
            !read.media_inside_tailscale,
            "the earlier file is still readable"
        );
        assert!(!read.modifier_swap);
        for value in ["false", "\"on\"", "1", "null"] {
            let other = CHOSEN.replace(
                r#""control_command_swap":true"#,
                &format!(r#""control_command_swap":{value}"#),
            );
            fs::write(&file, other).unwrap();
            let read = load(&state.0);
            assert!(
                !read.media_inside_tailscale && !read.modifier_swap,
                "{value}"
            );
        }
        fs::write(&file, CHOSEN).unwrap();
        assert!(load(&state.0).modifier_swap);
    }

    /// Guest direct peer-to-peer stays off unless explicitly saved as true; older files without
    /// the key and files with any non-true value remain readable and fail closed to false.
    #[test]
    fn guest_direct_p2p_is_off_unless_saved_true() {
        assert!(!ViewerSettings::default().guest_direct_p2p);
        assert!(!ViewerSettings::unreadable().guest_direct_p2p);
        let state = TempDir::new();
        let file = state.0.join(FILE_NAME);
        let earlier = CHOSEN.replace(r#","guest_direct_p2p":true"#, "");
        fs::write(&file, &earlier).unwrap();
        let read = load(&state.0);
        assert!(
            !read.media_inside_tailscale,
            "a file without guest_direct_p2p is still readable"
        );
        assert!(!read.guest_direct_p2p);
        for value in ["false", "\"on\"", "1", "null"] {
            let other = CHOSEN.replace(
                r#""guest_direct_p2p":true"#,
                &format!(r#""guest_direct_p2p":{value}"#),
            );
            fs::write(&file, other).unwrap();
            let read = load(&state.0);
            assert!(
                !read.media_inside_tailscale && !read.guest_direct_p2p,
                "{value}"
            );
        }
        fs::write(&file, CHOSEN).unwrap();
        assert!(load(&state.0).guest_direct_p2p);
    }

    #[test]
    fn mic_noise_suppression_defaults_by_platform_and_persists_explicit_choice() {
        let expected_default = cfg!(any(target_os = "windows", target_os = "linux"));
        assert_eq!(
            ViewerSettings::default().mic_noise_suppression,
            expected_default
        );
        let state = TempDir::new();
        let file = state.0.join(FILE_NAME);
        let earlier = CHOSEN.replace(r#","mic_noise_suppression":false"#, "");
        fs::write(&file, &earlier).unwrap();
        let read = load(&state.0);
        assert!(
            !read.media_inside_tailscale,
            "a file without mic_noise_suppression is still readable"
        );
        assert_eq!(read.mic_noise_suppression, expected_default);
        for value in [r#""yes""#, "1", "null", "[]"] {
            let odd = CHOSEN.replace(
                r#""mic_noise_suppression":false"#,
                &format!(r#""mic_noise_suppression":{value}"#),
            );
            fs::write(&file, odd).unwrap();
            let read = load(&state.0);
            assert!(
                !read.media_inside_tailscale && read.mic_noise_suppression == expected_default,
                "{value}"
            );
        }
        for explicit in [true, false] {
            let settings = ViewerSettings {
                mic_noise_suppression: explicit,
                ..chosen()
            };
            save(&state.0, &settings).unwrap();
            assert_eq!(load(&state.0).mic_noise_suppression, explicit);
        }
    }

    fn names_in(directory: &Path) -> Vec<String> {
        let entries = fs::read_dir(directory).unwrap();
        let mut names: Vec<String> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// The file's whole reading rule. A file this version wrote reads as it was written, a
    /// computer that never saved has the defaults, and everything else in the file's place
    /// is unreadable: the defaults, except that media stays inside Tailscale. Every broken
    /// file below says "not inside Tailscale", so a reader that took any of them at its word,
    /// or fell back to the plain defaults, would move a person off the tunnel.
    #[test]
    fn a_file_that_cannot_be_read_keeps_media_inside_tailscale() {
        let state = TempDir::new();
        let file = state.0.join(FILE_NAME);
        assert_eq!(load(&state.0), ViewerSettings::default(), "no file");
        fs::write(&file, CHOSEN).unwrap();
        assert_eq!(load(&state.0), chosen(), "a file of this version");

        let another_version = CHOSEN.replace(r#""schema_version":1"#, r#""schema_version":2"#);
        let without_a_field = CHOSEN.replace(r#""show_statistics":true,"#, "");
        let a_word_for_a_switch =
            CHOSEN.replace(r#""system_shortcuts":false"#, r#""system_shortcuts":"no""#);
        let an_unknown_cursor = CHOSEN.replace("remote", "sideways");
        let cut_short = &CHOSEN[..CHOSEN.len() / 2];
        let too_large = format!("{CHOSEN}{}", " ".repeat(64 * 1024));
        let broken = [
            ("another version", another_version.as_str()),
            ("a field missing", &without_a_field),
            ("a word for a switch", &a_word_for_a_switch),
            ("an unknown cursor mode", &an_unknown_cursor),
            ("cut short", cut_short),
            ("empty", ""),
            ("larger than a settings file", &too_large),
        ];
        for (what, bytes) in broken {
            fs::write(&file, bytes).unwrap();
            assert_eq!(load(&state.0), ViewerSettings::unreadable(), "{what}");
        }
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        assert_eq!(
            load(&state.0),
            ViewerSettings::unreadable(),
            "a directory in the file's place"
        );
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            fs::remove_dir(&file).unwrap();
            let target = state.0.join("target.json");
            fs::write(&target, CHOSEN).unwrap();
            std::os::unix::fs::symlink(&target, &file).unwrap();
            assert_eq!(
                load(&state.0),
                ViewerSettings::unreadable(),
                "a symlink in the file's place"
            );
        }
        // A root that is not given whole names a place that depends on where the process
        // stands: nothing is read there.
        assert_eq!(
            load(Path::new("rdx-settings-that-are-nowhere")),
            ViewerSettings::unreadable()
        );
    }

    /// The anchor came after the file's first version: a file from before it, and one whose
    /// anchor stands past the right edge, read with the anchor at the centre and the rest
    /// as written. A misplaced anchor is no reason to lose every other choice.
    #[test]
    fn an_anchor_that_is_missing_or_past_the_edge_is_the_centre() {
        let state = TempDir::new();
        let file = state.0.join(FILE_NAME);
        let centred = ViewerSettings {
            pill_anchor: PILL_ANCHOR_CENTRE,
            ..chosen()
        };
        let before_the_anchor = CHOSEN
            .replace(r#","pill_anchor":2500"#, "")
            .replace(CEILINGS, "")
            .replace(
                r#","frame_rate_cap":60,"codec":"hevc","shortcut_keys":"control_alt","session_window":"fullscreen","audio_delay":"smoothest","reconnect_for_secs":600"#,
                "",
            );
        let before_the_ceiling = ViewerSettings {
            bitrate_ceiling_local_kbps: 0,
            bitrate_ceiling_remote_kbps: 0,
            bitrate_ceiling_cellular_kbps: 8_000,
            frame_rate_cap: 0,
            codec: CodecChoice::Automatic,
            shortcut_keys: ShortcutKeys::Standard,
            session_window: SessionOpening::Window,
            audio_delay: AudioDelay::Balanced,
            reconnect_for_secs: RECONNECT_DEFAULT_SECS,
            ..centred
        };
        fs::write(&file, before_the_anchor).unwrap();
        assert_eq!(
            load(&state.0),
            before_the_ceiling,
            "a file from before the anchor"
        );
        for bad_anchor in [
            "10001",
            "70000",
            "-1",
            "null",
            r#""2500""#,
            "2500.5",
            "[2500]",
        ] {
            let bytes = CHOSEN.replace(
                r#""pill_anchor":2500"#,
                &format!(r#""pill_anchor":{bad_anchor}"#),
            );
            fs::write(&file, bytes).unwrap();
            assert_eq!(load(&state.0), centred, "bad pill_anchor {bad_anchor}");
        }
        fs::write(&file, CHOSEN.replace("2500", "10000")).unwrap();
        assert_eq!(
            load(&state.0).pill_anchor,
            PILL_ANCHOR_SPAN,
            "at the right edge"
        );
    }

    /// The three ceilings, as the file of [`CHOSEN`] holds them.
    const CEILINGS: &str = r#","bitrate_ceiling_local_kbps":750000,"bitrate_ceiling_remote_kbps":75000,"bitrate_ceiling_cellular_kbps":4000"#;

    /// A computer that never chose leaves the ceiling to the host on a local network and on
    /// a remote path, and asks for 8 Mbps on a metered or cellular network.
    #[test]
    fn each_network_has_its_own_default_ceiling() {
        let default = ViewerSettings::default();
        assert_eq!(default.bitrate_ceiling_kbps(BitrateNetwork::Local), 0);
        assert_eq!(default.bitrate_ceiling_kbps(BitrateNetwork::Remote), 0);
        assert_eq!(
            default.bitrate_ceiling_kbps(BitrateNetwork::Cellular),
            8_000
        );
        let read = chosen();
        assert_eq!(read.bitrate_ceiling_kbps(BitrateNetwork::Local), 750_000);
        assert_eq!(read.bitrate_ceiling_kbps(BitrateNetwork::Remote), 75_000);
        assert_eq!(read.bitrate_ceiling_kbps(BitrateNetwork::Cellular), 4_000);
        let mut changed = read;
        changed.set_bitrate_ceiling_kbps(BitrateNetwork::Remote, 0);
        assert_eq!(
            changed,
            ViewerSettings {
                bitrate_ceiling_remote_kbps: 0,
                ..read
            }
        );
    }

    /// Each network's ceiling is read on its own: a file without it, one whose number is
    /// outside the range a person may set, and one whose value is of another JSON type read
    /// that network's default and keep the rest as written. The single ceiling of the build
    /// before is passed over. A ceiling outside the range is not saved either.
    #[test]
    fn a_ceiling_that_is_missing_or_out_of_range_is_its_networks_default() {
        let state = TempDir::new();
        let file = state.0.join(FILE_NAME);
        let fields = [
            (BitrateNetwork::Local, "bitrate_ceiling_local_kbps", 750_000),
            (
                BitrateNetwork::Remote,
                "bitrate_ceiling_remote_kbps",
                75_000,
            ),
            (
                BitrateNetwork::Cellular,
                "bitrate_ceiling_cellular_kbps",
                4_000,
            ),
        ];
        for (network, key, kbps) in fields {
            let mut defaulted = chosen();
            defaulted.set_bitrate_ceiling_kbps(network, network.default_kbps());
            let field = format!(r#""{key}":{kbps}"#);
            let cases = [
                ("missing", CHOSEN.replace(&format!(",{field}"), "")),
                (
                    "below the floor",
                    CHOSEN.replace(&field, &format!(r#""{key}":1999"#)),
                ),
                (
                    "above the most",
                    CHOSEN.replace(&field, &format!(r#""{key}":1000001"#)),
                ),
                (
                    "a string",
                    CHOSEN.replace(&field, &format!(r#""{key}":"{kbps}""#)),
                ),
                (
                    "past u32",
                    CHOSEN.replace(&field, &format!(r#""{key}":4294967296"#)),
                ),
                ("null", CHOSEN.replace(&field, &format!(r#""{key}":null"#))),
            ];
            for (what, bytes) in cases {
                fs::write(&file, bytes).unwrap();
                assert_eq!(load(&state.0), defaulted, "{key} {what}");
            }
            for edge in [0, BITRATE_CEILING_MIN_KBPS, BITRATE_CEILING_MAX_KBPS] {
                fs::write(&file, CHOSEN.replace(&field, &format!(r#""{key}":{edge}"#))).unwrap();
                assert_eq!(load(&state.0).bitrate_ceiling_kbps(network), edge, "{key}");
            }
            fs::write(&file, CHOSEN).unwrap();
            for refused_kbps in [
                1,
                BITRATE_CEILING_MIN_KBPS - 1,
                BITRATE_CEILING_MAX_KBPS + 1,
            ] {
                let mut refused = chosen();
                refused.set_bitrate_ceiling_kbps(network, refused_kbps);
                let error = save(&state.0, &refused).unwrap_err();
                assert_eq!(
                    error.kind(),
                    io::ErrorKind::InvalidInput,
                    "{key} {refused_kbps}"
                );
                assert_eq!(fs::read_to_string(&file).unwrap(), CHOSEN, "{key}");
            }
        }
        let earlier = CHOSEN.replace(CEILINGS, r#","bitrate_ceiling_kbps":75000"#);
        fs::write(&file, earlier).unwrap();
        let read = load(&state.0);
        assert!(
            !read.media_inside_tailscale,
            "the earlier file is still readable"
        );
        for network in BitrateNetwork::ALL {
            assert_eq!(read.bitrate_ceiling_kbps(network), network.default_kbps());
        }
    }

    /// What every surface lists for a network's ceiling: the host's own first, then the
    /// stops from the quality floor to a gigabit, with a saved ceiling that is none of them
    /// in its place among them.
    /// Every surface shows the note under a ceiling, so it is where the 200 Mbps limit of the
    /// hardware encoders is said: a ceiling above it equals it for H.264, HEVC and AV1.
    #[test]
    fn every_ceiling_note_says_where_the_hardware_encoders_stop() {
        for network in BitrateNetwork::ALL {
            assert!(
                network
                    .note()
                    .ends_with("H.264, HEVC and AV1 top out at 200 Mbps."),
                "{}",
                network.word()
            );
        }
    }

    #[test]
    fn the_ceiling_choices_are_the_hosts_own_then_the_stops_with_an_odd_saved_one_among_them() {
        let stops = [
            2_000, 4_000, 8_000, 16_000, 25_000, 50_000, 100_000, 150_000, 200_000, 300_000,
            500_000, 750_000, 1_000_000,
        ];
        let listed = |saved| bitrate_ceiling_choices(BitrateNetwork::Local, saved);
        let expected: Vec<u32> = std::iter::once(0).chain(stops).collect();
        assert_eq!(listed(0), expected);
        assert_eq!(listed(50_000), expected);
        let mut with_odd = expected.clone();
        with_odd.insert(7, 80_000);
        assert_eq!(listed(80_000), with_odd);
        assert_eq!(listed(2_500)[..3], [0, 2_000, 2_500]);
        for network in BitrateNetwork::ALL {
            assert_eq!(
                bitrate_ceiling_choices(network, 0),
                expected,
                "{}",
                network.word()
            );
            assert!(bitrate_ceiling_choices(network, 0).contains(&network.default_kbps()));
        }
        // A number no file keeps is not listed.
        assert_eq!(listed(BITRATE_CEILING_MAX_KBPS + 1), expected);
    }

    /// The frame-rate cap and the codec came after the ceiling. A file from before them, and
    /// one whose cap is no choice a person has or whose codec is no word this version knows,
    /// or whose cap or codec is a JSON value of another type (a string, a negative number,
    /// null, a number past u32::MAX, a number for the codec), read with the display's own rate and the automatic codec and the rest as written: a
    /// choice this version cannot honour is no reason to lose every other one. A cap that is
    /// no choice is not saved either.
    #[test]
    fn a_frame_rate_cap_or_codec_that_is_missing_or_unknown_is_the_default() {
        let state = TempDir::new();
        let file = state.0.join(FILE_NAME);
        let cases = [
            (
                "both missing",
                CHOSEN.replace(r#","frame_rate_cap":60,"codec":"hevc""#, ""),
                0,
                CodecChoice::Automatic,
            ),
            (
                "a cap that is no choice",
                CHOSEN.replace(r#""frame_rate_cap":60"#, r#""frame_rate_cap":50"#),
                0,
                CodecChoice::Hevc,
            ),
            (
                "a cap above the most",
                CHOSEN.replace(r#""frame_rate_cap":60"#, r#""frame_rate_cap":241"#),
                0,
                CodecChoice::Hevc,
            ),
            (
                "an unknown codec",
                CHOSEN.replace(r#""codec":"hevc""#, r#""codec":"vp9""#),
                60,
                CodecChoice::Automatic,
            ),
        ];
        let cap_shapes = [
            r#""frame_rate_cap":"60""#,
            r#""frame_rate_cap":-60"#,
            r#""frame_rate_cap":null"#,
            r#""frame_rate_cap":60.5"#,
            r#""frame_rate_cap":4294967356"#,
            r#""frame_rate_cap":[60]"#,
        ]
        .map(|shape| {
            let bytes = CHOSEN.replace(r#""frame_rate_cap":60"#, shape);
            (shape, bytes, 0, CodecChoice::Hevc)
        });
        let codec_shapes = [
            r#""codec":3"#,
            r#""codec":null"#,
            r#""codec":true"#,
            r#""codec":{"word":"hevc"}"#,
        ]
        .map(|shape| {
            let bytes = CHOSEN.replace(r#""codec":"hevc""#, shape);
            (shape, bytes, 60, CodecChoice::Automatic)
        });
        let cases = cases.into_iter().chain(cap_shapes).chain(codec_shapes);
        for (what, bytes, cap, codec) in cases {
            fs::write(&file, bytes).unwrap();
            let expected = ViewerSettings {
                frame_rate_cap: cap,
                codec,
                ..chosen()
            };
            assert_eq!(load(&state.0), expected, "{what}");
        }
        for (word, codec) in [
            ("automatic", CodecChoice::Automatic),
            ("av1", CodecChoice::Av1),
            ("h264", CodecChoice::H264),
        ] {
            let bytes = CHOSEN.replace(r#""codec":"hevc""#, &format!(r#""codec":"{word}""#));
            fs::write(&file, bytes).unwrap();
            assert_eq!(load(&state.0).codec, codec, "{word}");
        }
        for cap in FRAME_RATE_CAPS {
            let bytes = CHOSEN.replace(
                r#""frame_rate_cap":60"#,
                &format!(r#""frame_rate_cap":{cap}"#),
            );
            fs::write(&file, bytes).unwrap();
            assert_eq!(load(&state.0).frame_rate_cap, cap);
        }
        fs::write(&file, CHOSEN).unwrap();
        for cap in [5, 50, 241] {
            let refused = ViewerSettings {
                frame_rate_cap: cap,
                ..chosen()
            };
            let error = save(&state.0, &refused).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{cap}");
            assert_eq!(fs::read_to_string(&file).unwrap(), CHOSEN, "{cap}");
        }
    }

    /// The shortcut keys, the session window, the audio delay and the reconnect limit came
    /// after the codec. A file from before them, a word or number this version does not
    /// know, and a JSON value of another type read each as its own default and keep the rest
    /// as written; every word and limit a person may choose reads back, and a limit that is
    /// no choice is not saved.
    #[test]
    fn a_later_choice_that_is_missing_or_unknown_is_its_default() {
        let state = TempDir::new();
        let file = state.0.join(FILE_NAME);
        let later = r#","shortcut_keys":"control_alt","session_window":"fullscreen","audio_delay":"smoothest","reconnect_for_secs":600"#;
        fs::write(&file, CHOSEN.replace(later, "")).unwrap();
        let before_them = ViewerSettings {
            shortcut_keys: ShortcutKeys::Standard,
            session_window: SessionOpening::Window,
            audio_delay: AudioDelay::Balanced,
            reconnect_for_secs: RECONNECT_DEFAULT_SECS,
            ..chosen()
        };
        assert_eq!(load(&state.0), before_them, "a file from before them");

        let cases = [
            (
                r#""shortcut_keys":"control_alt""#,
                r#""shortcut_keys":"hyper""#,
            ),
            (
                r#""shortcut_keys":"control_alt""#,
                r#""shortcut_keys":"controlalt""#,
            ),
            (r#""shortcut_keys":"control_alt""#, r#""shortcut_keys":2"#),
            (
                r#""session_window":"fullscreen""#,
                r#""session_window":"tabbed""#,
            ),
            (
                r#""session_window":"fullscreen""#,
                r#""session_window":null"#,
            ),
            (r#""audio_delay":"smoothest""#, r#""audio_delay":"instant""#),
            (
                r#""audio_delay":"smoothest""#,
                r#""audio_delay":["smoothest"]"#,
            ),
            (r#""reconnect_for_secs":600"#, r#""reconnect_for_secs":45"#),
            (
                r#""reconnect_for_secs":600"#,
                r#""reconnect_for_secs":"600""#,
            ),
            (r#""reconnect_for_secs":600"#, r#""reconnect_for_secs":-1"#),
            (
                r#""reconnect_for_secs":600"#,
                r#""reconnect_for_secs":600.5"#,
            ),
            (
                r#""reconnect_for_secs":600"#,
                r#""reconnect_for_secs":4294967896"#,
            ),
        ];
        for (chosen_shape, shape) in cases {
            fs::write(&file, CHOSEN.replace(chosen_shape, shape)).unwrap();
            let read = load(&state.0);
            let default = ViewerSettings::default();
            // Only the one field named in the case changes, to its default.
            let expected = ViewerSettings {
                shortcut_keys: if chosen_shape.contains("shortcut") {
                    default.shortcut_keys
                } else {
                    chosen().shortcut_keys
                },
                session_window: if chosen_shape.contains("session") {
                    default.session_window
                } else {
                    chosen().session_window
                },
                audio_delay: if chosen_shape.contains("audio") {
                    default.audio_delay
                } else {
                    chosen().audio_delay
                },
                reconnect_for_secs: if chosen_shape.contains("reconnect") {
                    default.reconnect_for_secs
                } else {
                    chosen().reconnect_for_secs
                },
                ..chosen()
            };
            assert_eq!(read, expected, "{shape}");
        }

        for keys in ShortcutKeys::ALL {
            let bytes = CHOSEN.replace("control_alt", keys.word());
            fs::write(&file, bytes).unwrap();
            assert_eq!(load(&state.0).shortcut_keys, keys, "{}", keys.word());
        }
        for window in SessionOpening::ALL {
            let bytes = CHOSEN.replace("fullscreen", window.word());
            fs::write(&file, bytes).unwrap();
            assert_eq!(load(&state.0).session_window, window, "{}", window.word());
        }
        for delay in AudioDelay::ALL {
            let bytes = CHOSEN.replace("smoothest", delay.word());
            fs::write(&file, bytes).unwrap();
            assert_eq!(load(&state.0).audio_delay, delay, "{}", delay.word());
        }
        for secs in RECONNECT_FOR_SECS {
            let bytes = CHOSEN.replace(
                r#""reconnect_for_secs":600"#,
                &format!(r#""reconnect_for_secs":{secs}"#),
            );
            fs::write(&file, bytes).unwrap();
            assert_eq!(load(&state.0).reconnect_for_secs, secs);
        }

        fs::write(&file, CHOSEN).unwrap();
        for secs in [1, 45, 601] {
            let refused = ViewerSettings {
                reconnect_for_secs: secs,
                ..chosen()
            };
            let error = save(&state.0, &refused).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{secs}");
            assert_eq!(fs::read_to_string(&file).unwrap(), CHOSEN, "{secs}");
        }
    }

    /// Each audio delay hands the buffer its four numbers: Balanced the ones the buffer had
    /// before there was a choice, the others a narrower and a wider range around them, and
    /// every preset a buffer that can start, climb to its ceiling and hold that much.
    #[test]
    fn each_audio_delay_has_its_own_buffer_numbers() {
        let numbers = |delay: AudioDelay| {
            let target = delay.target_ms();
            [
                target.target_min,
                target.target_start,
                target.target_max,
                target.queue_max,
            ]
        };
        assert_eq!(numbers(AudioDelay::Lowest), [10, 20, 60, 140]);
        assert_eq!(numbers(AudioDelay::Balanced), [15, 30, 120, 200]);
        assert_eq!(numbers(AudioDelay::Smoothest), [40, 60, 200, 280]);
        for delay in AudioDelay::ALL {
            let [min, start, max, queue] = numbers(delay);
            assert!(
                min <= start && start <= max && max <= queue,
                "{}",
                delay.word()
            );
        }
    }

    /// What every surface lists and what a session asks for, from the codecs this computer
    /// decodes in hardware (bit id − 1, as a presenter reports them): Automatic and H.264
    /// always, AV1 and HEVC only where decoded, best first; and a saved codec this computer
    /// no longer decodes counts as Automatic.
    #[test]
    fn only_the_codecs_this_computer_decodes_are_choices_and_another_counts_as_automatic() {
        use CodecChoice::{Automatic, Av1, Hevc, Hevc444, H264};
        let hevc = 1 << 1;
        let av1 = 1 << 2;
        let hevc444 = 1 << 4;
        for (decodable, choices) in [
            (0, vec![Automatic, H264]),
            (1, vec![Automatic, H264]),
            (hevc, vec![Automatic, Hevc, H264]),
            (av1 | hevc | 1, vec![Automatic, Av1, Hevc, H264]),
            (
                av1 | hevc | hevc444 | 1,
                vec![Automatic, Av1, Hevc, Hevc444, H264],
            ),
            (av1, vec![Automatic, Av1, H264]),
        ] {
            assert_eq!(codec_choices(decodable), choices, "{decodable:#b}");
        }
        assert_eq!(CodecChoice::from_wire_id(Some(4)), Automatic);
        assert_eq!(CodecChoice::from_wire_id(Some(5)), Hevc444);
        assert_eq!(decodable_or_automatic(Hevc, 1), Automatic);
        assert_eq!(decodable_or_automatic(Av1, hevc), Automatic);
        assert_eq!(decodable_or_automatic(Hevc444, hevc), Automatic);
        assert_eq!(decodable_or_automatic(Hevc444, hevc444), Hevc444);
        assert_eq!(decodable_or_automatic(Hevc, hevc), Hevc);
        assert_eq!(decodable_or_automatic(H264, 0), H264);
        assert_eq!(decodable_or_automatic(Automatic, 0), Automatic);
    }

    /// A window smaller than the smallest a session is given is read as that smallest one:
    /// a saved size can never make a window too small to use.
    #[test]
    fn a_saved_window_is_never_smaller_than_the_smallest_window() {
        let state = TempDir::new();
        let tiny = CHOSEN
            .replace(r#""window_width":1600"#, r#""window_width":3"#)
            .replace(r#""window_height":900"#, r#""window_height":0"#);
        fs::write(state.0.join(FILE_NAME), tiny).unwrap();
        assert_eq!(load(&state.0).window, MINIMUM_WINDOW);
    }

    /// What is saved is what the next start reads, and a save touches the root alone: one
    /// file in it, nothing left beside it, and no folder made on the way to a root that is
    /// not there. The root is the channel's folder, which only the pairing store may make.
    #[test]
    fn what_is_saved_is_read_back_and_nothing_is_written_outside_the_root() {
        let state = TempDir::new();
        let root = state.0.join("root");
        fs::create_dir(&root).unwrap();
        save(&root, &chosen()).unwrap();
        assert_eq!(load(&root), chosen());
        // The saved file is the written-out contract, field for field.
        let saved = fs::read_to_string(root.join(FILE_NAME)).unwrap();
        let saved: serde_json::Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(
            saved,
            serde_json::from_str::<serde_json::Value>(CHOSEN).unwrap()
        );
        assert_eq!(names_in(&root), [FILE_NAME]);

        let absent = state.0.join("absent");
        let refused = save(&absent.join("root"), &chosen());
        assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(
            names_in(&state.0),
            ["root"],
            "a folder was made outside the root"
        );

        let relative = Path::new("rdx-settings-that-are-nowhere");
        let refused = save(relative, &chosen());
        assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert!(!relative.exists());
    }
}
