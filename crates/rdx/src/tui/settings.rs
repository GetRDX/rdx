//! The Settings card (`,` and `/settings`), in four groups.
//!
//! Interface: the colour theme, whether the interface updates itself as it opens, and agent
//! control, the owner's switch for `rdx mcp`. Each is saved in `cli-settings.json`
//! (`crate::local_settings`), the file `rdx mcp on|off` saves too.
//!
//! Viewer: the RDX app's choices for its next session, with the app's words and choices. They
//! live in the app's `viewer-settings.json` and are read and saved through `rdx viewer`
//! (`crate::viewer_settings_cmd`), one field at a time, which turns them away where it does
//! (a build without the app, as on Linux, or an isolated run).
//!
//! Hosting: LAN hosting, media inside Tailscale and sound sharing, on every system that hosts.
//! A key on one of these rows
//! is the Host tab's own key (`L`, `M`, `A`), so it asks the same questions, makes the same
//! refusals and saves through the same commands (`rdx host lan`, `rdx host media`,
//! `rdx host audio`); the rows show what the Host tab shows, read with the host.
//!
//! Privacy: whether this computer tells the LAN hosts it joins what it is called
//! (`crate::share_name`), and the default quality a device with no settings of its own starts
//! from (`crate::quality_cmd`, which `rdx quality default` saves through). Both are the
//! installed RDX's, so an isolated run turns them away.
//!
//! The settings file is read once as the interface starts, before the terminal is taken, for
//! the theme and the update at launch. The card reads all three files again on a worker each
//! time it opens, so it shows what `rdx mcp on|off`, `rdx viewer`, `rdx quality` or the app
//! saved meanwhile. Every change is saved on that worker, in the order it was made, and the
//! card shows the change at once. The theme also applies at once, and `/theme` saves it the
//! same way. `RDX_TUI_THEME` and `RDX_NO_AUTO_UPDATE=1` win over what is saved while they are
//! set, and the card says so; `NO_COLOR` turns colour off and leaves the theme as it is.
//!
//! The card has more rows than the smallest window has lines, so the drawing scrolls them
//! with the selection (`ui::modal::settings`); `entries` lists the rows with their headings.
use super::app::Effect;
use super::model::Tone;
use super::overlays::{self, Setting};
use super::state::{Overlay, State};
use super::ui::theme::{Theme, ThemeKind};
use super::{host_audio, host_mic, host_p2p, lan_hosting, media_route};
use crate::local_settings::{Change, Read, Switch};
use crate::quality_cmd::{self, DefaultRead};
use crate::share_name::Shared;
use crate::viewer_settings_cmd;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use rdx_devices::quality::Mode as QualityMode;
use rdx_devices::settings::{
    self as viewer, AudioDelay, BitrateNetwork, CodecChoice, CursorMode, SessionOpening,
    ShortcutKeys, ViewerSettings,
};
use std::io::Write;
use std::path::{Path, PathBuf};

/// The headings the rows stand under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Interface,
    Viewer,
    Hosting,
    Privacy,
}

impl Group {
    pub fn title(self) -> &'static str {
        match self {
            Self::Interface => "Interface",
            Self::Viewer => "Viewer",
            Self::Hosting => "Hosting",
            Self::Privacy => "Privacy",
        }
    }
}

/// The card's rows, top to bottom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row {
    Theme,
    AutoUpdate,
    AgentControl,
    Swap,
    Cursor,
    SystemShortcuts,
    Statistics,
    InsideTailscale,
    /// The ceiling a session on this network asks for.
    BitrateCeiling(BitrateNetwork),
    FrameRateCap,
    Codec,
    ShortcutKeys,
    SessionWindow,
    AudioDelay,
    ReconnectFor,
    ClipboardSync,
    LanHosting,
    HostMedia,
    SoundSharing,
    HostMic,
    HostP2p,
    NameSharing,
    DefaultMode,
    DefaultPriority,
}

impl Row {
    pub const ALL: [Self; 26] = [
        Self::Theme,
        Self::AutoUpdate,
        Self::AgentControl,
        Self::Cursor,
        Self::Swap,
        Self::SystemShortcuts,
        Self::Statistics,
        Self::InsideTailscale,
        Self::BitrateCeiling(BitrateNetwork::Local),
        Self::BitrateCeiling(BitrateNetwork::Remote),
        Self::BitrateCeiling(BitrateNetwork::Cellular),
        Self::FrameRateCap,
        Self::Codec,
        Self::ShortcutKeys,
        Self::SessionWindow,
        Self::AudioDelay,
        Self::ReconnectFor,
        Self::ClipboardSync,
        Self::LanHosting,
        Self::HostMedia,
        Self::SoundSharing,
        Self::HostMic,
        Self::HostP2p,
        Self::NameSharing,
        Self::DefaultMode,
        Self::DefaultPriority,
    ];

    /// The rows this build shows, top to bottom. Direct peer-to-peer hosting is macOS and
    /// Windows only for now, so Linux leaves that row out. Host microphone forwarding is macOS
    /// and Linux only for now, so Windows leaves that row out.
    pub fn shown() -> Vec<Self> {
        Self::ALL
            .into_iter()
            .filter(|row| match *row {
                Self::HostP2p => host_p2p::IS_SUPPORTED,
                Self::HostMic => host_mic::IS_SUPPORTED,
                _ => true,
            })
            .collect()
    }

    pub fn group(self) -> Group {
        match self {
            Self::Theme | Self::AutoUpdate | Self::AgentControl => Group::Interface,
            Self::Swap
            | Self::Cursor
            | Self::SystemShortcuts
            | Self::Statistics
            | Self::InsideTailscale
            | Self::BitrateCeiling(_)
            | Self::FrameRateCap
            | Self::Codec
            | Self::ShortcutKeys
            | Self::SessionWindow
            | Self::AudioDelay
            | Self::ReconnectFor
            | Self::ClipboardSync => Group::Viewer,
            Self::LanHosting
            | Self::HostMedia
            | Self::SoundSharing
            | Self::HostMic
            | Self::HostP2p => Group::Hosting,
            Self::NameSharing | Self::DefaultMode | Self::DefaultPriority => Group::Privacy,
        }
    }

    pub fn label(self) -> &'static str {
        use rdx_words::app;
        match self {
            Self::Theme => "Theme",
            Self::AutoUpdate => "Update at launch",
            Self::AgentControl => "Agent control (MCP)",
            Self::Swap => app::MODIFIER_SWAP,
            Self::Cursor => "Cursor",
            Self::SystemShortcuts => app::SYSTEM_SHORTCUTS,
            Self::Statistics => app::SHOW_STATISTICS,
            Self::InsideTailscale => app::KEEP_MEDIA_INSIDE_TAILSCALE,
            Self::BitrateCeiling(network) => network.label(),
            Self::FrameRateCap => app::FRAME_RATE_CAP,
            Self::Codec => app::CODEC,
            Self::ShortcutKeys => app::SHORTCUT_KEYS,
            Self::SessionWindow => app::SESSION_WINDOW,
            Self::AudioDelay => app::AUDIO_DELAY,
            Self::ReconnectFor => app::RECONNECT_FOR,
            Self::ClipboardSync => app::CLIPBOARD_SYNC,
            Self::LanHosting => "LAN hosting",
            Self::HostMedia => "Tailscale media",
            Self::SoundSharing => "Sound sharing",
            Self::HostMic => rdx_words::mic::cli::TUI_HOST_ROW_LABEL,
            Self::HostP2p => rdx_words::guest::DIRECT_P2P_HOST_SETTING_LABEL,
            Self::NameSharing => app::NAME_SHARING,
            Self::DefaultMode => app::DEFAULT_QUALITY,
            Self::DefaultPriority => "Default quality priority",
        }
    }
}

/// One line of the card's list: a heading where a group begins, then its rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    Heading(Group),
    Row(Row),
}

/// What the card lists, top to bottom.
pub fn entries() -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut group = None;
    for row in Row::shown() {
        if group != Some(row.group()) {
            group = Some(row.group());
            entries.push(Entry::Heading(row.group()));
        }
        entries.push(Entry::Row(row));
    }
    entries
}

/// The app's settings the card shows, as the settings worker last read them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewerRead {
    /// Not read yet.
    Unread,
    Read {
        /// Every field of the file; a codec in it is asked for only while this computer
        /// decodes it.
        settings: ViewerSettings,
        /// What this computer decodes in hardware, bit (id − 1) for each codec.
        decodable: u32,
    },
    /// `rdx viewer` turns the settings away here, for this reason.
    Refused(String),
}

/// One change to the app's settings, saved as the `rdx viewer` command of its field saves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewerChange {
    ModifierSwap(bool),
    Cursor(CursorMode),
    SystemShortcuts(bool),
    Statistics(bool),
    MediaInsideTailscale(bool),
    /// The ceiling of a network, in kilobits a second, 0 for the host's own.
    BitrateCeiling(BitrateNetwork, u32),
    FrameRateCap(u8),
    Codec(CodecChoice),
    ShortcutKeys(ShortcutKeys),
    SessionWindow(SessionOpening),
    AudioDelay(AudioDelay),
    /// In seconds, 0 until the window is closed.
    ReconnectFor(u32),
    ClipboardSync(bool),
}

impl ViewerChange {
    /// The `rdx viewer` command that saves this change: the one save path of the file.
    pub fn command(self) -> viewer_settings_cmd::Command {
        use viewer_settings_cmd::Command;
        match self {
            Self::ModifierSwap(is_on) => Command::Swap(Some(is_on)),
            Self::Cursor(mode) => Command::Cursor(Some(mode)),
            Self::SystemShortcuts(is_on) => Command::SystemShortcuts(Some(is_on)),
            Self::Statistics(is_on) => Command::Statistics(Some(is_on)),
            Self::MediaInsideTailscale(is_on) => Command::InsideTailscale(Some(is_on)),
            Self::BitrateCeiling(network, kbps) => Command::BitrateCeiling(network, Some(kbps)),
            Self::FrameRateCap(cap) => Command::FrameRate(Some(cap)),
            Self::Codec(codec) => Command::Codec(Some(codec)),
            Self::ShortcutKeys(keys) => Command::ShortcutKeys(Some(keys)),
            Self::SessionWindow(window) => Command::SessionWindow(Some(window)),
            Self::AudioDelay(delay) => Command::AudioDelay(Some(delay)),
            Self::ReconnectFor(secs) => Command::ReconnectFor(Some(secs)),
            Self::ClipboardSync(on) => Command::Clipboard(Some(on)),
        }
    }

    /// `settings` as they are once this change is saved.
    fn apply(self, settings: &mut ViewerSettings) {
        match self {
            Self::ModifierSwap(is_on) => settings.modifier_swap = is_on,
            Self::Cursor(mode) => settings.cursor_mode = mode,
            Self::SystemShortcuts(is_on) => settings.system_shortcuts = is_on,
            Self::Statistics(is_on) => settings.show_statistics = is_on,
            Self::MediaInsideTailscale(is_on) => settings.media_inside_tailscale = is_on,
            Self::BitrateCeiling(network, kbps) => {
                settings.set_bitrate_ceiling_kbps(network, kbps);
            }
            Self::FrameRateCap(cap) => settings.frame_rate_cap = cap,
            Self::Codec(codec) => settings.codec = codec,
            Self::ShortcutKeys(keys) => settings.shortcut_keys = keys,
            Self::SessionWindow(window) => settings.session_window = window,
            Self::AudioDelay(delay) => settings.audio_delay = delay,
            Self::ReconnectFor(secs) => settings.reconnect_for_secs = secs,
            Self::ClipboardSync(on) => settings.clipboard_sync = on,
        }
    }
}

/// The privacy settings the card shows, as the settings worker last read them. Each has its
/// own answer, since each command turns away on its own terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrivacyRead {
    /// Not read yet.
    Unread,
    Read {
        /// Whether this computer tells the LAN hosts it joins its name, or why
        /// `rdx devices share-name` turns the setting away here.
        name_sharing: Result<Shared, String>,
        /// The default quality, or why `rdx quality` turns the settings away here.
        default_quality: Result<DefaultRead, String>,
    },
}

/// One change to a privacy setting, saved as `rdx devices share-name` or `rdx quality default`
/// saves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivacyChange {
    NameSharing(bool),
    /// The default's mode, and its priority where the change gives one (the saved one stays
    /// otherwise).
    DefaultQuality {
        mode: QualityMode,
        priority: Option<u8>,
    },
}

impl PrivacyChange {
    /// Saves this change as its CLI command does, which prints its answer to `output`.
    pub fn save(self, output: &mut impl Write) -> Result<(), String> {
        match self {
            Self::NameSharing(is_on) => crate::share_name::run(Some(is_on), output),
            Self::DefaultQuality { mode, priority } => {
                quality_cmd::run(quality_cmd::Command::Default { mode, priority }, output)
            }
        }
    }

    /// `read` as it is once this change is saved.
    fn apply(self, read: &mut PrivacyRead) {
        let PrivacyRead::Read {
            name_sharing,
            default_quality,
        } = read
        else {
            return;
        };
        match self {
            Self::NameSharing(is_on) => {
                if let Ok(shared) = name_sharing {
                    *shared = if is_on { Shared::On } else { Shared::Off };
                }
            }
            Self::DefaultQuality { mode, priority } => {
                if let Ok(default) = default_quality {
                    default.mode = mode;
                    default.priority = priority.unwrap_or(default.priority);
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsCard {
    pub selected: Row,
}

/// The saved settings as last read, and what this build and its environment make of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub read: Read,
    /// The folder `read` came from, as the launch found it: None where it could not be found.
    pub folder: Option<PathBuf>,
    /// `RDX_TUI_THEME`, where it names a theme: it decides the theme at every launch.
    pub env_theme: Option<ThemeKind>,
    /// `RDX_NO_AUTO_UPDATE=1` is set: no update runs at launch, whatever is saved.
    pub is_update_opted_out: bool,
    /// The build was compiled with `RDX_AUTO_UPDATE=1`, so it updates at launch at all.
    pub is_built_to_update: bool,
    /// The build serves agents: the development channel, with the `agent-mcp` feature.
    pub has_agent_server: bool,
    /// The RDX app's settings.
    pub viewer: ViewerRead,
    /// Saves of `viewer` asked of the worker and not answered yet. A read lands only while
    /// none waits, since one made before the last save would take the card back.
    pub viewer_saves_pending: usize,
    /// Name sharing and the default quality.
    pub privacy: PrivacyRead,
    /// The same for `privacy`.
    pub privacy_saves_pending: usize,
}

impl Settings {
    /// What a build knows before anything is read: every default, no environment.
    pub fn unread() -> Self {
        Self {
            read: Read::Saved(Default::default()),
            folder: None,
            env_theme: None,
            is_update_opted_out: false,
            is_built_to_update: super::launch_update::is_built_to_update(),
            has_agent_server: cfg!(feature = "agent-mcp"),
            viewer: ViewerRead::Unread,
            viewer_saves_pending: 0,
            privacy: PrivacyRead::Unread,
            privacy_saves_pending: 0,
        }
    }
}

/// What the update row says, and its key, in a build made without `RDX_AUTO_UPDATE=1`.
const NOT_BUILT_TO_UPDATE: &str = "This build was not compiled with RDX_AUTO_UPDATE=1, so it \
    never updates itself at launch and this setting does not apply here. rdx update and \
    /update work in every build.";
const NO_COLOR: &str = "Colour is off (NO_COLOR), so the theme does not change.";
const THEME_NOTE: &str = "Applies now and is saved for the next launch, as /theme does.";
const UPDATE_NOTE: &str = "Installs a newer rdx as the interface opens, as rdx update does. \
    The interface goes on running the build it started with.";
const UPDATE_OPTED_OUT: &str =
    "RDX_NO_AUTO_UPDATE=1 is set, so no update runs at launch whatever is saved here.";
const AGENT_NOTE: &str = "Whether rdx mcp may let an agent operate hosts from here. Off: \
    rdx mcp does not start, and a running one refuses the agent's next call. The same as rdx \
    mcp on|off.";
/// Said of a switch while the file cannot be read.
const UNREADABLE_OFF: &str =
    "The settings file cannot be read, so this counts as off. A change saves it again.";
const UNREADABLE_THEME: &str = "The settings file cannot be read. A change saves it again.";
const SWAP_NOTE: &str = "Whether Control and Command trade places in the RDX app's sessions, \
    where a session offers that. Off, each key is itself: Control is Control, Alt is Option \
    and the Windows key is Command. It applies from the next session.";
const CURSOR_NOTE: &str = "Who draws the cursor in the RDX app's sessions: this computer \
    (local) or the remote computer (remote). It applies from the next session.";
const STATISTICS_NOTE: &str = "Whether a session of the RDX app opens with the statistics \
    panel showing. It applies from the next session.";
const INSIDE_TAILSCALE_NOTE: &str = "Whether the RDX app keeps the media of a session joined \
    over Tailscale inside Tailscale. A settings file that cannot be read counts as on. It \
    applies from the next session.";
const LAN_NOTE: &str = "Whether hosts on this computer listen on this network or on Tailscale \
    only, as rdx host lan on|off saves it. Turning it off may end a session that joined over \
    this network.";
const HOST_MEDIA_NOTE: &str = "Whether the media of sessions this computer's host admits over \
    Tailscale stays on Tailscale addresses, as rdx host media inside-tailscale on|off saves \
    it. It changes nobody's access.";
const SOUND_NOTE: &str = "Whether this computer's host shares its sound with viewers, as rdx \
    host audio on|off saves it. Turning it off stops the sound of a viewer that asked for it.";
const NAME_UNREADABLE: &str =
    "The setting cannot be read, so the name is withheld. A change saves it again.";
/// What a row shows where its command turns the setting away.
const NOT_HERE: &str = "does not apply here";

/// What the interface reads as it starts, before it takes the terminal: the saved settings,
/// with what the environment sets over them, and the theme they make. A folder that cannot
/// be found is a file that cannot be read.
pub fn at_launch() -> (Settings, Theme) {
    let (folder, read) = match crate::local_settings::folder() {
        Ok(folder) => {
            let read = crate::local_settings::read(&folder);
            (Some(folder), read)
        }
        Err(reason) => (None, Read::Unreadable(reason)),
    };
    let env_theme = std::env::var("RDX_TUI_THEME").ok();
    let no_color = std::env::var("NO_COLOR").ok();
    let theme = launch_theme(env_theme.as_deref(), read.theme(), no_color.as_deref());
    let settings = Settings {
        env_theme: env_theme.as_deref().and_then(ThemeKind::parse),
        is_update_opted_out: super::launch_update::is_opted_out(),
        read,
        folder,
        ..Settings::unread()
    };
    (settings, theme)
}

/// `,` and `/settings`: opens the card on its first row and reads the three files again.
/// The hosting rows show what the Host tab shows, which its own poll keeps current.
pub fn open(state: &mut State) -> Vec<Effect> {
    state.overlay = Some(Overlay::Settings(SettingsCard {
        selected: Row::Theme,
    }));
    vec![
        Effect::LoadSettings,
        Effect::LoadViewerSettings,
        Effect::LoadPrivacySettings,
    ]
}

/// The row `steps` away from `row`, held at the first and the last.
fn moved(row: Row, steps: isize) -> Row {
    let rows = Row::shown();
    let at = rows.iter().position(|each| *each == row).unwrap_or(0);
    let last = rows.len() - 1;
    rows[at.saturating_add_signed(steps).min(last)]
}

/// A key while the card is open: arrows move, Enter, Space and Right change the selected
/// row (Left steps a row with choices back, and turns a switch over as Right does), Esc and
/// `,` close it.
pub fn on_key(state: &mut State, mut card: SettingsCard, key: KeyEvent) -> Vec<Effect> {
    match key.code {
        KeyCode::Esc | KeyCode::Char(',') => return Vec::new(),
        KeyCode::Up | KeyCode::Char('k') => card.selected = moved(card.selected, -1),
        KeyCode::Down | KeyCode::Char('j') => card.selected = moved(card.selected, 1),
        _ => {}
    }
    state.overlay = Some(Overlay::Settings(card));
    match key.code {
        KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Right => change(state, card.selected, true),
        KeyCode::Left => change(state, card.selected, false),
        _ => Vec::new(),
    }
}

/// Changes `row`: the theme to the next one (the one before where not `is_forward`), a
/// switch to its other side. A switch that cannot be read is off, so it turns on.
fn change(state: &mut State, row: Row, is_forward: bool) -> Vec<Effect> {
    let settings = &state.settings;
    match row {
        Row::Theme => {
            let kind = state.theme.kind;
            let kind = if is_forward {
                kind.next()
            } else {
                kind.previous()
            };
            set_theme(state, kind)
        }
        Row::AutoUpdate if !settings.is_built_to_update => {
            state.notify(NOT_BUILT_TO_UPDATE, Tone::Warn);
            Vec::new()
        }
        Row::AutoUpdate => {
            let is_on = settings.read.auto_update_at_launch().is_on();
            save(state, Change::AutoUpdateAtLaunch(!is_on))
        }
        Row::AgentControl if !settings.has_agent_server => {
            state.notify(rdx_words::agent::MCP_NOT_BUILT, Tone::Warn);
            Vec::new()
        }
        Row::AgentControl => {
            let is_on = settings.read.agent_control().is_on();
            save(state, Change::AgentControl(!is_on))
        }
        Row::LanHosting => overlays::toggle_lan_hosting(state),
        Row::HostMedia => overlays::toggle_media_route(state),
        Row::SoundSharing => overlays::toggle_sound_sharing(state),
        Row::HostMic => overlays::toggle_host_mic(state),
        Row::HostP2p => overlays::toggle_host_p2p(state),
        Row::NameSharing | Row::DefaultMode | Row::DefaultPriority => {
            change_privacy(state, row, is_forward)
        }
        _ => change_viewer(state, row, is_forward),
    }
}

/// The element `steps` after `current` in `choices`, round from the last to the first; the
/// first where `current` is none of them.
fn stepped<T: Copy + PartialEq>(choices: &[T], current: T, is_forward: bool) -> Option<T> {
    let at = choices.iter().position(|choice| *choice == current);
    let count = choices.len();
    let next = match (at, is_forward) {
        (None, _) => 0,
        (Some(at), true) => (at + 1) % count.max(1),
        (Some(at), false) => (at + count - 1) % count.max(1),
    };
    choices.get(next).copied()
}

/// The change that steps `row` of the app's settings, as they are in `current`, to its next
/// choice (the one before where not `is_forward`); a switch turns over. None for a row that
/// is none of the app's.
fn next_viewer_change(
    row: Row,
    current: &ViewerSettings,
    decodable: u32,
    is_forward: bool,
) -> Option<ViewerChange> {
    match row {
        Row::Swap => Some(ViewerChange::ModifierSwap(!current.modifier_swap)),
        Row::SystemShortcuts => Some(ViewerChange::SystemShortcuts(!current.system_shortcuts)),
        Row::Statistics => Some(ViewerChange::Statistics(!current.show_statistics)),
        Row::InsideTailscale => Some(ViewerChange::MediaInsideTailscale(
            !current.media_inside_tailscale,
        )),
        Row::Cursor => {
            let modes = [CursorMode::Local, CursorMode::Remote];
            stepped(&modes, current.cursor_mode, is_forward).map(ViewerChange::Cursor)
        }
        Row::BitrateCeiling(network) => {
            // The choices every surface lists, with a ceiling `rdx viewer` saved between two
            // of them in its place.
            let kbps = current.bitrate_ceiling_kbps(network);
            let choices = viewer::bitrate_ceiling_choices(network, kbps);
            stepped(&choices, kbps, is_forward)
                .map(|kbps| ViewerChange::BitrateCeiling(network, kbps))
        }
        Row::FrameRateCap => {
            let caps: Vec<u8> = std::iter::once(0).chain(viewer::FRAME_RATE_CAPS).collect();
            stepped(&caps, current.frame_rate_cap, is_forward).map(ViewerChange::FrameRateCap)
        }
        Row::Codec => {
            let asked = viewer::decodable_or_automatic(current.codec, decodable);
            let choices = viewer::codec_choices(decodable);
            stepped(&choices, asked, is_forward).map(ViewerChange::Codec)
        }
        Row::ShortcutKeys => {
            let keys = current.shortcut_keys;
            stepped(&ShortcutKeys::ALL, keys, is_forward).map(ViewerChange::ShortcutKeys)
        }
        Row::SessionWindow => {
            let window = current.session_window;
            stepped(&SessionOpening::ALL, window, is_forward).map(ViewerChange::SessionWindow)
        }
        Row::AudioDelay => {
            let delay = current.audio_delay;
            stepped(&AudioDelay::ALL, delay, is_forward).map(ViewerChange::AudioDelay)
        }
        Row::ReconnectFor => {
            let secs = current.reconnect_for_secs;
            stepped(&viewer::RECONNECT_FOR_SECS, secs, is_forward).map(ViewerChange::ReconnectFor)
        }
        Row::ClipboardSync => Some(ViewerChange::ClipboardSync(!current.clipboard_sync)),
        _ => None,
    }
}

/// Steps a row of the app's settings and has the worker save it. Nothing is saved before the
/// settings were read, or where `rdx viewer` turns them away, which the notice then says.
fn change_viewer(state: &mut State, row: Row, is_forward: bool) -> Vec<Effect> {
    let (current, decodable) = match &state.settings.viewer {
        ViewerRead::Unread => return Vec::new(),
        ViewerRead::Refused(reason) => {
            let reason = reason.clone();
            state.notify(reason, Tone::Warn);
            return Vec::new();
        }
        ViewerRead::Read {
            settings,
            decodable,
        } => (*settings, *decodable),
    };
    let Some(change) = next_viewer_change(row, &current, decodable, is_forward) else {
        return Vec::new();
    };
    let mut shown = current;
    change.apply(&mut shown);
    state.settings.viewer = ViewerRead::Read {
        settings: shown,
        decodable,
    };
    state.settings.viewer_saves_pending += 1;
    vec![Effect::SaveViewerSetting(change)]
}

/// The priority stops of the default quality, lowest first.
const PRIORITIES: [u8; 5] = [0, 1, 2, 3, 4];

/// The change that steps the default quality's `row` to its other mode or next priority.
/// Refused, with the notice to give, when the file cannot be read: `rdx quality default`
/// changes nothing then, and says so.
fn next_default_change(
    row: Row,
    default: &DefaultRead,
    is_forward: bool,
) -> Result<Option<PrivacyChange>, String> {
    if default.is_unreadable {
        return Err(quality_cmd::UNREADABLE_NOT_CHANGED.to_owned());
    }
    Ok(match row {
        Row::DefaultMode => {
            let mode = match default.mode {
                QualityMode::Auto => QualityMode::Manual,
                QualityMode::Manual => QualityMode::Auto,
            };
            Some(PrivacyChange::DefaultQuality {
                mode,
                priority: None,
            })
        }
        Row::DefaultPriority => {
            let next = stepped(&PRIORITIES, default.priority, is_forward);
            next.map(|priority| PrivacyChange::DefaultQuality {
                mode: default.mode,
                priority: Some(priority),
            })
        }
        _ => None,
    })
}

/// Turns name sharing over, or steps the default quality's mode or priority, and has the
/// worker save it as `rdx devices share-name` or `rdx quality default` does. Nothing is saved
/// before the settings were read, or where the command of the row turns the setting away,
/// which the notice then says.
fn change_privacy(state: &mut State, row: Row, is_forward: bool) -> Vec<Effect> {
    let PrivacyRead::Read {
        name_sharing,
        default_quality,
    } = &state.settings.privacy
    else {
        return Vec::new();
    };
    let change = if row == Row::NameSharing {
        // A setting that cannot be read is off, so it turns on.
        match name_sharing {
            Ok(shared) => Ok(Some(PrivacyChange::NameSharing(*shared != Shared::On))),
            Err(reason) => Err(reason.clone()),
        }
    } else {
        match default_quality {
            Ok(default) => next_default_change(row, default, is_forward),
            Err(reason) => Err(reason.clone()),
        }
    };
    match change {
        Ok(Some(change)) => {
            change.apply(&mut state.settings.privacy);
            state.settings.privacy_saves_pending += 1;
            vec![Effect::SavePrivacySetting(change)]
        }
        Ok(None) => Vec::new(),
        Err(reason) => {
            state.notify(reason, Tone::Warn);
            Vec::new()
        }
    }
}

/// Shows `change` at once and has the worker save it.
fn save(state: &mut State, change: Change) -> Vec<Effect> {
    state.settings.read = state.settings.read.with(&change);
    vec![Effect::SaveSetting(change)]
}

/// `/theme <name>` and the card's theme row: applies the theme now and saves it. Without
/// colour it neither changes nor is saved.
pub fn set_theme(state: &mut State, kind: ThemeKind) -> Vec<Effect> {
    if !state.theme.is_colored {
        state.notify(NO_COLOR, Tone::Warn);
        return Vec::new();
    }
    state.theme = state.theme.with_kind(kind);
    save(state, Change::Theme(kind.name().into()))
}

/// A read of the file landed.
pub fn on_read(state: &mut State, read: Read) {
    state.settings.read = read;
}

/// A read of the app's settings landed. While a save waits the card keeps the value it
/// shows, which that save's answer then settles.
pub fn on_viewer_read(state: &mut State, read: ViewerRead) {
    if state.settings.viewer_saves_pending == 0 {
        state.settings.viewer = read;
    }
}

/// A save of the app's settings landed: `rdx viewer`'s answer, or why it was not saved, and
/// the settings as the worker read them after it. The card shows that read only once no
/// later save waits behind it, so quick presses end on the last value chosen, and a save
/// that failed ends on what is saved.
pub fn on_viewer_saved(state: &mut State, result: Result<String, String>, read: ViewerRead) {
    let pending = &mut state.settings.viewer_saves_pending;
    *pending = pending.saturating_sub(1);
    on_viewer_read(state, read);
    notify_saved(state, result);
}

/// A read of the privacy settings landed; kept off by a save that waits, as the app's are.
pub fn on_privacy_read(state: &mut State, read: PrivacyRead) {
    if state.settings.privacy_saves_pending == 0 {
        state.settings.privacy = read;
    }
}

/// A save of a privacy setting landed: the command's answer, or why it was not saved, and
/// the settings as the worker read them after it, shown by the same rule as the app's.
pub fn on_privacy_saved(state: &mut State, result: Result<String, String>, read: PrivacyRead) {
    let pending = &mut state.settings.privacy_saves_pending;
    *pending = pending.saturating_sub(1);
    on_privacy_read(state, read);
    notify_saved(state, result);
}

fn notify_saved(state: &mut State, result: Result<String, String>) {
    match result {
        Ok(said) => state.notify(said, Tone::Good),
        Err(reason) => state.notify(reason, Tone::Warn),
    }
}

/// A save landed: what the file holds now, or why it was not saved. A failed save reads the
/// file again, so the card stops showing what was not saved.
pub fn on_saved(state: &mut State, change: Change, result: Result<Read, String>) -> Vec<Effect> {
    match result {
        Ok(read) => {
            state.settings.read = read;
            let said = saved(&state.settings, &change);
            state.notify(said, Tone::Good);
            Vec::new()
        }
        Err(reason) => {
            state.notify(not_saved(&change, &reason), Tone::Warn);
            vec![Effect::LoadSettings]
        }
    }
}

/// What a save that landed says.
fn saved(settings: &Settings, change: &Change) -> String {
    use rdx_words::agent::control as words;
    match change {
        Change::Theme(name) => match settings.env_theme {
            Some(env) => format!(
                "Theme set to {name} and saved. RDX_TUI_THEME is set, so a launch takes {} while it is.",
                env.name()
            ),
            None => format!("Theme set to {name} and saved for the next launch."),
        },
        Change::AutoUpdateAtLaunch(true) if settings.is_update_opted_out => format!(
            "Saved: rdx tui updates itself as it opens. {UPDATE_OPTED_OUT}"
        ),
        Change::AutoUpdateAtLaunch(true) => {
            "Saved: rdx tui updates itself as it opens, from the next launch.".into()
        }
        Change::AutoUpdateAtLaunch(false) => {
            "Saved: rdx tui does not update itself as it opens. rdx update and /update still work.".into()
        }
        Change::AgentControl(true) => words::SAVED_ON.into(),
        Change::AgentControl(false) => words::SAVED_OFF.into(),
    }
}

/// What a save that failed for `reason` says.
fn not_saved(change: &Change, reason: &str) -> String {
    match change {
        Change::Theme(_) => format!("The theme is in use but could not be saved: {reason}."),
        Change::AutoUpdateAtLaunch(_) => {
            format!("Could not save the update at launch: {reason}.")
        }
        Change::AgentControl(_) => rdx_words::agent::control::not_saved(reason),
    }
}

/// The theme a launch takes: the one `RDX_TUI_THEME` names, else the saved one, else night;
/// colourless under `NO_COLOR`.
pub fn launch_theme(env: Option<&str>, saved: Option<&str>, no_color: Option<&str>) -> Theme {
    let named = env.filter(|name| ThemeKind::parse(name).is_some());
    Theme::resolve(named.or(saved), no_color)
}

fn switch_word(switch: Switch) -> &'static str {
    match switch {
        Switch::On => "on",
        Switch::Off => "off",
        Switch::Unreadable => "off: cannot be read",
    }
}

fn on_off(is_on: bool) -> &'static str {
    if is_on {
        "on"
    } else {
        "off"
    }
}

/// What the row shows as its value.
pub fn value(state: &State, row: Row) -> String {
    let settings = &state.settings;
    let word = match row {
        Row::Theme if !state.theme.is_colored => "colour off (NO_COLOR)",
        Row::Theme => state.theme.kind.name(),
        Row::AutoUpdate if !settings.is_built_to_update => NOT_HERE,
        Row::AutoUpdate => switch_word(settings.read.auto_update_at_launch()),
        Row::AgentControl if !settings.has_agent_server => "not in this build",
        Row::AgentControl => switch_word(settings.read.agent_control()),
        Row::LanHosting | Row::HostMedia | Row::SoundSharing | Row::HostMic | Row::HostP2p => {
            return host_value(state, row)
        }
        Row::NameSharing | Row::DefaultMode | Row::DefaultPriority => {
            return privacy_value(&settings.privacy, row)
        }
        _ => return viewer_value(&settings.viewer, row),
    };
    word.to_owned()
}

/// What a row of the app's settings shows: what the app's next session asks for.
fn viewer_value(read: &ViewerRead, row: Row) -> String {
    let (settings, decodable) = match read {
        ViewerRead::Unread => return "…".to_owned(),
        ViewerRead::Refused(_) => return NOT_HERE.to_owned(),
        ViewerRead::Read {
            settings,
            decodable,
        } => (settings, *decodable),
    };
    match row {
        Row::Swap => on_off(settings.modifier_swap).to_owned(),
        Row::Cursor => match settings.cursor_mode {
            CursorMode::Local => rdx_words::app::LOCAL_POINTER.to_owned(),
            CursorMode::Remote => rdx_words::app::REMOTE_POINTER.to_owned(),
        },
        Row::SystemShortcuts => on_off(settings.system_shortcuts).to_owned(),
        Row::Statistics => on_off(settings.show_statistics).to_owned(),
        Row::InsideTailscale => on_off(settings.media_inside_tailscale).to_owned(),
        Row::BitrateCeiling(network) => match settings.bitrate_ceiling_kbps(network) {
            0 => rdx_words::app::BITRATE_CEILING_HOSTS_OWN.to_owned(),
            kbps => rdx_words::quality::quality_mbps(kbps),
        },
        Row::FrameRateCap => viewer::frame_rate_cap_label(settings.frame_rate_cap),
        Row::Codec => viewer::decodable_or_automatic(settings.codec, decodable)
            .label()
            .to_owned(),
        Row::ShortcutKeys => settings.shortcut_keys.label().to_owned(),
        Row::SessionWindow => settings.session_window.label().to_owned(),
        Row::AudioDelay => settings.audio_delay.label().to_owned(),
        Row::ReconnectFor => viewer::reconnect_label(settings.reconnect_for_secs),
        Row::ClipboardSync => on_off(settings.clipboard_sync).to_owned(),
        _ => String::new(),
    }
}

/// The host setting a hosting row switches.
fn host_setting(row: Row) -> Setting {
    match row {
        Row::LanHosting => Setting::Lan,
        Row::HostMedia => Setting::Media,
        Row::SoundSharing => Setting::Sound,
        Row::HostMic => Setting::Mic,
        _ => Setting::P2p,
    }
}

/// The Host tab's words for the setting of a hosting row, from the reads of the host.
fn host_words(state: &State, row: Row) -> &'static str {
    match row {
        Row::LanHosting => {
            let saved = state.has_read_lan_hosting.then_some(state.lan_hosting);
            lan_hosting::words(saved, state.lan_running)
        }
        Row::HostMedia => media_route::words(state.media_route, state.media_running),
        Row::SoundSharing => host_audio::words(state.sound.saved, state.sound.running),
        Row::HostMic => host_mic::words(state.mic.saved, state.mic.running, state.mic.driver),
        _ => host_p2p::words(state.p2p.saved, state.p2p.running),
    }
}

/// What a hosting row shows: what the Host tab shows, and where its command turns the setting
/// away (Linux for P2P, Windows for microphone forwarding, or an isolated interface), that it
/// does not apply.
fn host_value(state: &State, row: Row) -> String {
    if row == Row::HostP2p && !host_p2p::IS_SUPPORTED {
        return NOT_HERE.to_owned();
    }
    if row == Row::HostMic && !host_mic::IS_SUPPORTED {
        return NOT_HERE.to_owned();
    }
    if overlays::isolated(state, host_setting(row)).is_some() {
        return NOT_HERE.to_owned();
    }
    host_words(state, row).to_owned()
}

fn mode_label(mode: QualityMode) -> &'static str {
    match mode {
        QualityMode::Auto => rdx_words::quality::MODE_AUTO,
        QualityMode::Manual => rdx_words::quality::MODE_MANUAL,
    }
}

/// A priority as the quality popover names its five stops, with its number as `rdx quality`
/// prints it.
fn priority_label(priority: u8) -> String {
    use rdx_words::quality as words;
    let name = match priority {
        0 => words::PRIORITY_PERFORMANCE,
        1 => words::PRIORITY_LEANING_PERFORMANCE,
        2 => words::PRIORITY_BALANCED,
        3 => words::PRIORITY_LEANING_QUALITY,
        _ => words::PRIORITY_QUALITY,
    };
    format!("{name} ({priority})")
}

/// What a privacy row shows.
fn privacy_value(read: &PrivacyRead, row: Row) -> String {
    let PrivacyRead::Read {
        name_sharing,
        default_quality,
    } = read
    else {
        return "…".to_owned();
    };
    if row == Row::NameSharing {
        return match name_sharing {
            Ok(Shared::On) => "on".to_owned(),
            Ok(Shared::Off) => "off".to_owned(),
            Ok(Shared::Unreadable) => "off: cannot be read".to_owned(),
            Err(_) => NOT_HERE.to_owned(),
        };
    }
    match default_quality {
        Ok(default) if row == Row::DefaultMode => mode_label(default.mode).to_owned(),
        Ok(default) => priority_label(default.priority),
        Err(_) => NOT_HERE.to_owned(),
    }
}

/// What the card says of the selected row: what it does, and what holds over it now.
pub fn note(state: &State, row: Row) -> String {
    let settings = &state.settings;
    let is_unreadable = matches!(settings.read, Read::Unreadable(_));
    match row {
        Row::Theme if !state.theme.is_colored => NO_COLOR.into(),
        Row::Theme => match settings.env_theme {
            Some(env) => format!(
                "RDX_TUI_THEME={} is set, so every launch takes that theme. A change here applies now and is saved for launches without it.",
                env.name()
            ),
            None if is_unreadable => format!("{THEME_NOTE} {UNREADABLE_THEME}"),
            None => THEME_NOTE.into(),
        },
        Row::AutoUpdate if !settings.is_built_to_update => NOT_BUILT_TO_UPDATE.into(),
        Row::AutoUpdate if settings.is_update_opted_out => UPDATE_OPTED_OUT.into(),
        Row::AutoUpdate if is_unreadable => UNREADABLE_OFF.into(),
        Row::AutoUpdate => UPDATE_NOTE.into(),
        Row::AgentControl if !settings.has_agent_server => {
            rdx_words::agent::MCP_NOT_BUILT.into()
        }
        Row::AgentControl if is_unreadable => UNREADABLE_OFF.into(),
        Row::AgentControl => agent_note(settings.folder.as_deref()),
        Row::LanHosting
        | Row::HostMedia
        | Row::SoundSharing
        | Row::HostMic
        | Row::HostP2p => host_note(state, row),
        Row::NameSharing | Row::DefaultMode | Row::DefaultPriority => {
            privacy_note(&settings.privacy, row)
        }
        _ => viewer_note(&settings.viewer, row),
    }
}

/// The agent control row's note: what it does, then the folder the settings were read from
/// and the allowlist there, as `rdx mcp status` names them. Where the folder could not be
/// found there is nothing to name.
#[cfg(feature = "agent-mcp")]
fn agent_note(folder: Option<&Path>) -> String {
    use rdx_words::agent::control as words;
    let Some(folder) = folder else {
        return AGENT_NOTE.into();
    };
    let allowlist = rdx_agent::allowlist_path(folder);
    format!(
        "{AGENT_NOTE} {}. {}.",
        words::status_folder(&folder.display().to_string()),
        words::status_allowlist(&allowlist.display().to_string())
    )
}

/// A build without the agent server never reaches the note (its row says so instead), and
/// has no allowlist to name.
#[cfg(not(feature = "agent-mcp"))]
fn agent_note(_folder: Option<&Path>) -> String {
    AGENT_NOTE.into()
}

/// What the card says of a row of the app's settings: why `rdx viewer` turns them away where
/// it does, else what the row does.
fn viewer_note(read: &ViewerRead, row: Row) -> String {
    if let ViewerRead::Refused(reason) = read {
        return reason.clone();
    }
    use rdx_words::app;
    match row {
        Row::Swap => SWAP_NOTE,
        Row::Cursor => CURSOR_NOTE,
        Row::SystemShortcuts => app::SYSTEM_SHORTCUTS_NOTE,
        Row::Statistics => STATISTICS_NOTE,
        Row::InsideTailscale => INSIDE_TAILSCALE_NOTE,
        Row::BitrateCeiling(network) => network.note(),
        Row::FrameRateCap => app::FRAME_RATE_CAP_NOTE,
        Row::Codec => app::CODEC_NOTE,
        Row::ShortcutKeys => app::SHORTCUT_KEYS_NOTE,
        Row::SessionWindow => app::SESSION_WINDOW_NOTE,
        Row::AudioDelay => app::AUDIO_DELAY_NOTE,
        Row::ReconnectFor => app::RECONNECT_FOR_NOTE,
        Row::ClipboardSync => app::CLIPBOARD_SYNC_NOTE,
        _ => "",
    }
    .into()
}

/// What the card says of a hosting row: the command's refusal in an isolated interface, else
/// what the setting does and what the Host tab says of it now, in full, since the value is cut
/// to its column.
fn host_note(state: &State, row: Row) -> String {
    if row == Row::HostP2p && !host_p2p::IS_SUPPORTED {
        return rdx_words::guest::host_p2p::NO_SETTING.to_owned();
    }
    if row == Row::HostMic && !host_mic::IS_SUPPORTED {
        return rdx_words::mic::cli::NO_SETTING.to_owned();
    }
    if let Some(refusal) = overlays::isolated(state, host_setting(row)) {
        return refusal.to_owned();
    }
    let note = match row {
        Row::LanHosting => LAN_NOTE,
        Row::HostMedia => HOST_MEDIA_NOTE,
        Row::SoundSharing => SOUND_NOTE,
        Row::HostMic => rdx_words::mic::HOST_MIC_SETTING_NOTE,
        _ => rdx_words::guest::DIRECT_P2P_HOST_SETTING_NOTE,
    };
    format!("{note} Now: {}", host_words(state, row))
}

/// What the card says of a privacy row: why its command turns the setting away where it does,
/// else what the row does.
fn privacy_note(read: &PrivacyRead, row: Row) -> String {
    use rdx_words::app;
    let is_name = row == Row::NameSharing;
    let base = if is_name {
        app::NAME_SHARING_NOTE
    } else {
        app::DEFAULT_QUALITY_NOTE
    };
    let PrivacyRead::Read {
        name_sharing,
        default_quality,
    } = read
    else {
        return base.to_owned();
    };
    if is_name {
        return match name_sharing {
            Err(reason) => reason.clone(),
            Ok(Shared::Unreadable) => format!("{base} {NAME_UNREADABLE}"),
            Ok(_) => base.to_owned(),
        };
    }
    match default_quality {
        Err(reason) => reason.clone(),
        Ok(default) if default.is_unreadable => quality_cmd::UNREADABLE_NOT_CHANGED.to_owned(),
        Ok(_) => base.to_owned(),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::{init, update, Msg};
    use crate::tui::ui::theme::Theme;
    use ratatui::crossterm::event::KeyModifiers;
    use ratatui::layout::Size;
    use rdx_devices::settings::CodecChoice;
    use rdx_words::agent::control as agent_words;
    use std::time::Instant;

    fn fresh() -> State {
        init(Instant::now(), Size::new(80, 24)).0
    }

    fn key(state: &mut State, code: KeyCode) -> Vec<Effect> {
        let key = KeyEvent::new(code, KeyModifiers::NONE);
        update(state, Msg::Key { key, at: state.now })
    }

    fn command(state: &mut State, typed: &str) -> Vec<Effect> {
        key(state, KeyCode::Char('/'));
        for letter in typed.chars() {
            key(state, KeyCode::Char(letter));
        }
        key(state, KeyCode::Enter)
    }

    fn card(state: &State) -> SettingsCard {
        match &state.overlay {
            Some(Overlay::Settings(card)) => *card,
            other => panic!("no settings card: {other:?}"),
        }
    }

    fn notice(state: &State) -> (&str, Tone) {
        let notice = state.notice.as_ref().expect("a notice");
        (&notice.text, notice.tone)
    }

    /// Moves the selection to `row` with the arrow keys, which is how a person gets there.
    fn select(state: &mut State, row: Row) {
        let rows = Row::shown();
        let position = |row: Row| rows.iter().position(|each| *each == row).unwrap();
        let (from, to) = (position(card(state).selected), position(row));
        let code = if to >= from {
            KeyCode::Down
        } else {
            KeyCode::Up
        };
        for _ in 0..from.abs_diff(to) {
            key(state, code);
        }
    }

    /// The card on `row`, opened with `,`.
    fn open_on(row: Row) -> State {
        let mut state = fresh();
        key(&mut state, KeyCode::Char(','));
        select(&mut state, row);
        state
    }

    fn viewer_rows() -> impl Iterator<Item = Row> {
        Row::ALL
            .into_iter()
            .filter(|row| row.group() == Group::Viewer)
    }

    fn saves(change: Change) -> Vec<Effect> {
        vec![Effect::SaveSetting(change)]
    }

    /// `,` and `/settings` open the same card, each reading the files again so that what
    /// `rdx mcp on|off`, `rdx viewer`, `rdx quality` or the app saved meanwhile shows; Esc
    /// and `,` close it.
    #[test]
    fn a_comma_and_slash_settings_open_the_card_and_read_the_file_again() {
        let reads = vec![
            Effect::LoadSettings,
            Effect::LoadViewerSettings,
            Effect::LoadPrivacySettings,
        ];
        let mut state = fresh();
        assert_eq!(key(&mut state, KeyCode::Char(',')), reads);
        assert_eq!(card(&state).selected, Row::Theme);
        assert!(key(&mut state, KeyCode::Esc).is_empty());
        assert_eq!(state.overlay, None);
        assert_eq!(command(&mut state, "settings"), reads);
        card(&state);
        key(&mut state, KeyCode::Char(','));
        assert_eq!(state.overlay, None);
    }

    /// The theme row cycles the themes, applies each at once and saves it; `/theme` saves
    /// the same way.
    #[test]
    fn the_theme_applies_at_once_and_is_saved_from_the_card_and_from_slash_theme() {
        let mut state = open_on(Row::Theme);
        assert_eq!(state.theme.kind, ThemeKind::Night);
        let effects = key(&mut state, KeyCode::Enter);
        assert_eq!(effects, saves(Change::Theme("day".into())));
        assert_eq!(state.theme.kind, ThemeKind::Day);
        assert_eq!(state.settings.read.theme(), Some("day"));
        key(&mut state, KeyCode::Char(' '));
        assert_eq!(state.theme.kind, ThemeKind::Terminal);
        let effects = key(&mut state, KeyCode::Left);
        assert_eq!(effects, saves(Change::Theme("day".into())));
        assert_eq!(state.theme.kind, ThemeKind::Day);

        let mut state = fresh();
        let effects = command(&mut state, "theme terminal");
        assert_eq!(effects, saves(Change::Theme("terminal".into())));
        assert_eq!(state.theme.kind, ThemeKind::Terminal);
    }

    /// Under `NO_COLOR` the theme does not change, so nothing is saved either.
    #[test]
    fn without_colour_the_theme_neither_changes_nor_is_saved() {
        let mut state = open_on(Row::Theme);
        state.theme = Theme::resolve(None, Some("1"));
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(notice(&state).1, Tone::Warn);
        assert!(notice(&state).0.contains("NO_COLOR"));
        assert!(command(&mut state, "theme day").is_empty());
        assert!(!state.theme.is_colored);
    }

    /// The update at launch is saved only where the build has one; elsewhere the key says
    /// why it does not apply.
    #[test]
    fn the_update_at_launch_is_saved_only_in_a_build_that_updates_at_launch() {
        let mut state = open_on(Row::AutoUpdate);
        state.settings.is_built_to_update = false;
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(notice(&state), (NOT_BUILT_TO_UPDATE, Tone::Warn));
        state.settings.is_built_to_update = true;
        let effects = key(&mut state, KeyCode::Enter);
        assert_eq!(effects, saves(Change::AutoUpdateAtLaunch(false)));
        assert_eq!(state.settings.read.auto_update_at_launch(), Switch::Off);
        let effects = key(&mut state, KeyCode::Enter);
        assert_eq!(effects, saves(Change::AutoUpdateAtLaunch(true)));
    }

    /// Agent control is saved only in a build that serves agents; elsewhere the key says so
    /// in `rdx mcp`'s words. A setting that cannot be read is off, so the key turns it on.
    /// Neither way asks for a plan: the agent server is free.
    #[test]
    fn agent_control_is_saved_only_in_a_build_that_serves_agents() {
        let mut state = open_on(Row::AgentControl);
        state.settings.has_agent_server = false;
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(
            notice(&state),
            (rdx_words::agent::MCP_NOT_BUILT, Tone::Warn)
        );
        state.settings.has_agent_server = true;
        let effects = key(&mut state, KeyCode::Enter);
        assert_eq!(effects, saves(Change::AgentControl(false)));
        state.settings.read = Read::Unreadable("synthetic".into());
        let effects = key(&mut state, KeyCode::Enter);
        assert_eq!(effects, saves(Change::AgentControl(true)));
    }

    /// A save that landed says what it saved, in `rdx mcp`'s words for agent control, and the
    /// card shows the file as it is now. One that failed says why and reads the file again.
    #[test]
    fn a_save_that_landed_says_so_and_one_that_failed_says_why() {
        let mut state = open_on(Row::AgentControl);
        let written = Read::Saved(Default::default());
        let effects = update(
            &mut state,
            Msg::SettingSaved {
                change: Change::AgentControl(true),
                result: Ok(written.clone()),
            },
        );
        assert!(effects.is_empty());
        assert_eq!(notice(&state), (agent_words::SAVED_ON, Tone::Good));
        assert_eq!(state.settings.read, written);
        let effects = update(
            &mut state,
            Msg::SettingSaved {
                change: Change::AgentControl(false),
                result: Err("Synthetic reason".into()),
            },
        );
        assert_eq!(effects, vec![Effect::LoadSettings]);
        let (text, tone) = notice(&state);
        assert_eq!(tone, Tone::Warn);
        assert_eq!(text, agent_words::not_saved("Synthetic reason"));
        update(
            &mut state,
            Msg::SettingsRead(Read::Unreadable("gone".into())),
        );
        assert_eq!(state.settings.read, Read::Unreadable("gone".into()));
    }

    /// What a computer that decodes HEVC in hardware reads, with `settings` saved.
    fn viewer_read_of(settings: ViewerSettings) -> ViewerRead {
        ViewerRead::Read {
            settings,
            decodable: 0b011,
        }
    }

    /// The same with `cap` and `codec` saved and every other setting as a computer that never
    /// saved one has it.
    fn viewer_read(cap: u8, codec: CodecChoice) -> ViewerRead {
        viewer_read_of(ViewerSettings {
            frame_rate_cap: cap,
            codec,
            ..ViewerSettings::default()
        })
    }

    /// The frame-rate cap and the codec are the apps' choices with the apps' words: a key
    /// steps through the caps, and through the codecs this computer decodes, and saves the
    /// one it reaches through `rdx viewer`, showing it at once. A saved codec this computer
    /// does not decode shows as the Automatic a session asks for.
    #[test]
    fn the_frame_rate_cap_and_codec_rows_step_through_the_apps_choices_and_save_them() {
        let mut state = open_on(Row::FrameRateCap);
        update(
            &mut state,
            Msg::ViewerSettingsRead(viewer_read(0, CodecChoice::Automatic)),
        );
        assert_eq!(Row::FrameRateCap.label(), "Frame-rate cap");
        assert_eq!(value(&state, Row::FrameRateCap), "Display maximum");
        assert_eq!(
            note(&state, Row::FrameRateCap),
            rdx_words::app::FRAME_RATE_CAP_NOTE
        );
        let effects = key(&mut state, KeyCode::Enter);
        assert_eq!(
            effects,
            vec![Effect::SaveViewerSetting(ViewerChange::FrameRateCap(30))]
        );
        assert_eq!(value(&state, Row::FrameRateCap), "30 fps");
        key(&mut state, KeyCode::Left);
        let effects = key(&mut state, KeyCode::Left);
        assert_eq!(
            effects,
            vec![Effect::SaveViewerSetting(ViewerChange::FrameRateCap(240))]
        );

        key(&mut state, KeyCode::Down);
        assert_eq!(card(&state).selected, Row::Codec);
        assert_eq!(value(&state, Row::Codec), "Automatic");
        let mut reached = Vec::new();
        for _ in 0..3 {
            match key(&mut state, KeyCode::Enter).as_slice() {
                [Effect::SaveViewerSetting(ViewerChange::Codec(codec))] => reached.push(*codec),
                other => panic!("{other:?}"),
            }
        }
        use CodecChoice::{Automatic, Hevc, H264};
        assert_eq!(reached, [Hevc, H264, Automatic]);

        let mut state = open_on(Row::Codec);
        update(
            &mut state,
            Msg::ViewerSettingsRead(viewer_read(0, CodecChoice::Av1)),
        );
        assert_eq!(value(&state, Row::Codec), "Automatic");

        // When hardware decode includes HEVC 4:4:4 (bit 4), Settings lists and saves it, and
        // falls back to Automatic when bit 4 is absent.
        let mut state = open_on(Row::Codec);
        update(
            &mut state,
            Msg::ViewerSettingsRead(ViewerRead::Read {
                settings: ViewerSettings {
                    codec: CodecChoice::Automatic,
                    ..ViewerSettings::default()
                },
                decodable: 0b011 | (1 << 4),
            }),
        );
        let mut reached = Vec::new();
        for _ in 0..4 {
            match key(&mut state, KeyCode::Enter).as_slice() {
                [Effect::SaveViewerSetting(ViewerChange::Codec(codec))] => reached.push(*codec),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(reached, [Hevc, CodecChoice::Hevc444, H264, Automatic]);
        let mut state = open_on(Row::Codec);
        update(
            &mut state,
            Msg::ViewerSettingsRead(ViewerRead::Read {
                settings: ViewerSettings {
                    codec: CodecChoice::Hevc444,
                    ..ViewerSettings::default()
                },
                decodable: 0b011 | (1 << 4),
            }),
        );
        assert_eq!(value(&state, Row::Codec), rdx_words::app::CODEC_HEVC_444);
        let mut state = open_on(Row::Codec);
        update(
            &mut state,
            Msg::ViewerSettingsRead(viewer_read(0, CodecChoice::Hevc444)),
        );
        assert_eq!(value(&state, Row::Codec), "Automatic");
    }

    /// The worker answers each save in turn, with the settings as it read them after that
    /// save, while later presses wait behind it. Neither those answers nor a read asked
    /// before the last press takes the card back: quick presses end on the last value
    /// chosen, and once nothing waits, the card shows what is saved, as after a failed save.
    #[test]
    fn quick_presses_whose_answers_land_between_them_end_on_the_last_chosen_value() {
        use CodecChoice::Automatic;
        let saved = |cap| Msg::ViewerSettingSaved {
            result: Ok("Saved: synthetic.".into()),
            read: viewer_read(cap, Automatic),
        };
        let mut state = open_on(Row::FrameRateCap);
        update(
            &mut state,
            Msg::ViewerSettingsRead(viewer_read(0, Automatic)),
        );
        key(&mut state, KeyCode::Right);
        key(&mut state, KeyCode::Right);
        assert_eq!(value(&state, Row::FrameRateCap), "60 fps");
        assert!(update(&mut state, saved(30)).is_empty());
        assert_eq!(notice(&state), ("Saved: synthetic.", Tone::Good));
        assert_eq!(value(&state, Row::FrameRateCap), "60 fps");
        key(&mut state, KeyCode::Right);
        update(
            &mut state,
            Msg::ViewerSettingsRead(viewer_read(60, Automatic)),
        );
        update(&mut state, saved(60));
        assert_eq!(value(&state, Row::FrameRateCap), "120 fps");
        update(&mut state, saved(120));
        assert_eq!(value(&state, Row::FrameRateCap), "120 fps");

        update(
            &mut state,
            Msg::ViewerSettingsRead(viewer_read(144, Automatic)),
        );
        assert_eq!(value(&state, Row::FrameRateCap), "144 fps");
        key(&mut state, KeyCode::Right);
        assert_eq!(value(&state, Row::FrameRateCap), "240 fps");
        update(
            &mut state,
            Msg::ViewerSettingSaved {
                result: Err("Synthetic reason.".into()),
                read: viewer_read(144, Automatic),
            },
        );
        assert_eq!(notice(&state), ("Synthetic reason.", Tone::Warn));
        assert_eq!(value(&state, Row::FrameRateCap), "144 fps");
    }

    /// Where `rdx viewer` turns the settings away (no app in this build, as in a release build
    /// for Linux, or a run that `RDX_STATE_DIR` isolates), the rows say so and a key saves
    /// nothing; a save that failed says why.
    #[test]
    fn the_viewer_rows_save_nothing_where_rdx_viewer_turns_them_away() {
        let mut state = open_on(Row::Codec);
        let reason = "The RDX app is not part of this build, so it has no saved settings.";
        update(
            &mut state,
            Msg::ViewerSettingsRead(ViewerRead::Refused(reason.into())),
        );
        for row in viewer_rows() {
            assert_eq!(value(&state, row), "does not apply here");
            assert_eq!(note(&state, row), reason);
            select(&mut state, row);
            assert!(key(&mut state, KeyCode::Enter).is_empty(), "{row:?}");
            assert_eq!(notice(&state), (reason, Tone::Warn), "{row:?}");
        }

        update(
            &mut state,
            Msg::ViewerSettingSaved {
                result: Err("Synthetic reason.".into()),
                read: viewer_read(0, CodecChoice::Automatic),
            },
        );
        assert_eq!(notice(&state), ("Synthetic reason.", Tone::Warn));
        assert_eq!(value(&state, Row::Codec), "Automatic");
    }

    /// A launch takes the theme `RDX_TUI_THEME` names, else the saved one, else night;
    /// `NO_COLOR` turns colour off whatever was chosen.
    #[test]
    fn a_launch_takes_rdx_tui_theme_over_the_saved_theme() {
        for (env, saved, kind) in [
            (None, None, ThemeKind::Night),
            (None, Some("day"), ThemeKind::Day),
            (Some("terminal"), Some("day"), ThemeKind::Terminal),
            (Some("neon"), Some("day"), ThemeKind::Day),
            (None, Some("neon"), ThemeKind::Night),
        ] {
            let theme = launch_theme(env, saved, None);
            assert_eq!(
                (theme.kind, theme.is_colored),
                (kind, true),
                "{env:?} {saved:?}"
            );
        }
        assert!(!launch_theme(Some("day"), Some("day"), Some("1")).is_colored);
    }

    /// Each row says what holds now: an environment that wins over the saved value, a file
    /// that cannot be read, and a build in which the row does not apply.
    #[test]
    fn each_row_says_what_holds_now() {
        let mut state = fresh();
        assert_eq!(value(&state, Row::Theme), "night");
        state.settings.env_theme = Some(ThemeKind::Day);
        assert!(note(&state, Row::Theme).contains("RDX_TUI_THEME"));
        state.settings.is_built_to_update = true;
        assert_eq!(value(&state, Row::AutoUpdate), "on");
        state.settings.is_update_opted_out = true;
        assert!(note(&state, Row::AutoUpdate).contains("RDX_NO_AUTO_UPDATE=1"));
        state.settings.is_built_to_update = false;
        assert_eq!(value(&state, Row::AutoUpdate), "does not apply here");
        state.settings.has_agent_server = true;
        assert_eq!(value(&state, Row::AgentControl), "on");
        state.settings.read = Read::Unreadable("synthetic".into());
        assert_eq!(value(&state, Row::AgentControl), "off: cannot be read");
        assert!(note(&state, Row::AgentControl).contains("cannot be read"));
        state.settings.has_agent_server = false;
        assert_eq!(value(&state, Row::AgentControl), "not in this build");
        state.theme = Theme::resolve(None, Some("1"));
        assert_eq!(value(&state, Row::Theme), "colour off (NO_COLOR)");
    }

    /// The agent control row, the counterpart of `rdx mcp status`, names the folder the
    /// settings were read from and the allowlist there; a folder that was not found keeps
    /// the plain note.
    #[cfg(feature = "agent-mcp")]
    #[test]
    fn the_agent_control_note_names_the_settings_folder_and_the_allowlist() {
        let mut state = fresh();
        state.settings.has_agent_server = true;
        assert_eq!(note(&state, Row::AgentControl), AGENT_NOTE);
        let folder = std::env::temp_dir().join("rdx-settings-example");
        state.settings.folder = Some(folder.clone());
        assert_eq!(
            note(&state, Row::AgentControl),
            format!(
                "{AGENT_NOTE} Settings folder: {}. Allowlist: {}.",
                folder.display(),
                folder.join("agent-mcp.json").display()
            )
        );
    }

    /// Each of the app's rows shows what the file holds, steps through that row's choices (a
    /// switch turns over; each network's bitrate ceiling goes through the stops every surface
    /// lists) and saves its one field, showing the new value at once. Left steps back round
    /// the list, and a ceiling the CLI saved between two stops stays among them.
    #[test]
    fn each_viewer_row_steps_through_its_choices_and_saves_its_one_field() {
        let cases = [
            (Row::Swap, ViewerChange::ModifierSwap(true), "on"),
            (
                Row::Cursor,
                ViewerChange::Cursor(CursorMode::Remote),
                "Remote pointer",
            ),
            (
                Row::SystemShortcuts,
                ViewerChange::SystemShortcuts(false),
                "off",
            ),
            (Row::Statistics, ViewerChange::Statistics(true), "on"),
            (
                Row::InsideTailscale,
                ViewerChange::MediaInsideTailscale(true),
                "on",
            ),
            (
                Row::BitrateCeiling(BitrateNetwork::Local),
                ViewerChange::BitrateCeiling(BitrateNetwork::Local, 2_000),
                "2 Mbps",
            ),
            (
                Row::BitrateCeiling(BitrateNetwork::Remote),
                ViewerChange::BitrateCeiling(BitrateNetwork::Remote, 2_000),
                "2 Mbps",
            ),
            (
                Row::BitrateCeiling(BitrateNetwork::Cellular),
                ViewerChange::BitrateCeiling(BitrateNetwork::Cellular, 16_000),
                "16 Mbps",
            ),
            (
                Row::ShortcutKeys,
                ViewerChange::ShortcutKeys(ShortcutKeys::ControlAlt),
                "Control + Alt",
            ),
            (
                Row::SessionWindow,
                ViewerChange::SessionWindow(SessionOpening::Fullscreen),
                "Fullscreen",
            ),
            (
                Row::AudioDelay,
                ViewerChange::AudioDelay(AudioDelay::Smoothest),
                "Smoothest",
            ),
            (
                Row::ReconnectFor,
                ViewerChange::ReconnectFor(600),
                "10 minutes",
            ),
            (
                Row::ClipboardSync,
                ViewerChange::ClipboardSync(false),
                "off",
            ),
        ];
        for (row, change, shown) in cases {
            let mut state = open_on(row);
            let read = viewer_read_of(ViewerSettings::default());
            update(&mut state, Msg::ViewerSettingsRead(read));
            let effects = key(&mut state, KeyCode::Enter);
            assert_eq!(effects, vec![Effect::SaveViewerSetting(change)], "{row:?}");
            assert_eq!(value(&state, row), shown, "{row:?}");
        }

        let local = Row::BitrateCeiling(BitrateNetwork::Local);
        let mut state = open_on(local);
        let read = viewer_read_of(ViewerSettings::default());
        update(&mut state, Msg::ViewerSettingsRead(read));
        let effects = key(&mut state, KeyCode::Left);
        assert_eq!(
            effects,
            vec![Effect::SaveViewerSetting(ViewerChange::BitrateCeiling(
                BitrateNetwork::Local,
                1_000_000
            ))]
        );
        assert_eq!(value(&state, local), "1 Gbps");
        assert_eq!(
            value(&state, Row::BitrateCeiling(BitrateNetwork::Remote)),
            "Host's own",
            "the other networks keep theirs"
        );

        let between = ViewerSettings {
            bitrate_ceiling_local_kbps: 80_000,
            ..ViewerSettings::default()
        };
        for (code, kbps) in [(KeyCode::Right, 100_000), (KeyCode::Left, 50_000)] {
            let mut state = open_on(local);
            update(&mut state, Msg::ViewerSettingsRead(viewer_read_of(between)));
            let effects = key(&mut state, code);
            let change = ViewerChange::BitrateCeiling(BitrateNetwork::Local, kbps);
            assert_eq!(effects, vec![Effect::SaveViewerSetting(change)]);
        }
    }

    fn privacy_read(name_sharing: Shared, mode: QualityMode, priority: u8) -> PrivacyRead {
        PrivacyRead::Read {
            name_sharing: Ok(name_sharing),
            default_quality: Ok(DefaultRead {
                mode,
                priority,
                is_unreadable: false,
            }),
        }
    }

    fn quality_change(mode: QualityMode, priority: Option<u8>) -> Vec<Effect> {
        let change = PrivacyChange::DefaultQuality { mode, priority };
        vec![Effect::SavePrivacySetting(change)]
    }

    /// Name sharing turns over (a setting that cannot be read is off, so it turns on), and
    /// the default quality steps its mode, which leaves the saved priority alone, and its
    /// priority round the five stops, each shown at once. A read asked before a press does
    /// not take the card back while that press's save waits.
    #[test]
    fn the_privacy_rows_turn_over_and_step_and_save_through_their_commands() {
        use QualityMode::{Auto, Manual};
        let mut state = open_on(Row::NameSharing);
        let saved = privacy_read(Shared::On, Manual, 2);
        update(&mut state, Msg::PrivacySettingsRead(saved.clone()));
        assert_eq!(value(&state, Row::NameSharing), "on");
        let effects = key(&mut state, KeyCode::Enter);
        assert_eq!(
            effects,
            vec![Effect::SavePrivacySetting(PrivacyChange::NameSharing(
                false
            ))]
        );
        assert_eq!(value(&state, Row::NameSharing), "off");
        update(&mut state, Msg::PrivacySettingsRead(saved));
        assert_eq!(value(&state, Row::NameSharing), "off");
        let answer = Msg::PrivacySettingSaved {
            result: Ok("Saved: synthetic.".into()),
            read: privacy_read(Shared::Unreadable, Manual, 2),
        };
        update(&mut state, answer);
        assert_eq!(notice(&state), ("Saved: synthetic.", Tone::Good));
        assert_eq!(value(&state, Row::NameSharing), "off: cannot be read");
        let effects = key(&mut state, KeyCode::Enter);
        assert_eq!(
            effects,
            vec![Effect::SavePrivacySetting(PrivacyChange::NameSharing(true))]
        );

        select(&mut state, Row::DefaultMode);
        assert_eq!(value(&state, Row::DefaultMode), "Manual");
        assert_eq!(key(&mut state, KeyCode::Enter), quality_change(Auto, None));
        assert_eq!(value(&state, Row::DefaultMode), "Auto");

        select(&mut state, Row::DefaultPriority);
        assert_eq!(value(&state, Row::DefaultPriority), "Balanced (2)");
        let effects = key(&mut state, KeyCode::Enter);
        assert_eq!(effects, quality_change(Auto, Some(3)));
        assert_eq!(value(&state, Row::DefaultPriority), "Leaning quality (3)");
        key(&mut state, KeyCode::Left);
        let effects = key(&mut state, KeyCode::Left);
        assert_eq!(effects, quality_change(Auto, Some(1)));
        assert_eq!(
            value(&state, Row::DefaultPriority),
            "Leaning performance (1)"
        );
    }

    /// Each privacy row is turned away on its command's terms and saves nothing: both where
    /// the build or the environment refuses them, and a default quality whose file cannot be
    /// read, which `rdx quality default` leaves alone and says so. One command refusing does
    /// not stop the other row (a macOS release build whose pins name no app shares its name but
    /// has no app).
    #[test]
    fn the_privacy_rows_save_nothing_where_their_commands_turn_them_away() {
        let no_name = "Synthetic: no name here.";
        let no_quality = "Synthetic: no quality settings here.";
        let mut state = open_on(Row::NameSharing);
        let both_refused = PrivacyRead::Read {
            name_sharing: Err(no_name.into()),
            default_quality: Err(no_quality.into()),
        };
        update(&mut state, Msg::PrivacySettingsRead(both_refused));
        for (row, reason) in [
            (Row::NameSharing, no_name),
            (Row::DefaultMode, no_quality),
            (Row::DefaultPriority, no_quality),
        ] {
            select(&mut state, row);
            assert_eq!(value(&state, row), "does not apply here");
            assert_eq!(note(&state, row), reason);
            assert!(key(&mut state, KeyCode::Enter).is_empty(), "{row:?}");
            assert_eq!(notice(&state), (reason, Tone::Warn), "{row:?}");
        }

        let only_quality_refused = PrivacyRead::Read {
            name_sharing: Ok(Shared::Off),
            default_quality: Err(no_quality.into()),
        };
        update(&mut state, Msg::PrivacySettingsRead(only_quality_refused));
        select(&mut state, Row::NameSharing);
        let effects = key(&mut state, KeyCode::Enter);
        assert_eq!(
            effects,
            vec![Effect::SavePrivacySetting(PrivacyChange::NameSharing(true))]
        );
        select(&mut state, Row::DefaultMode);
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(notice(&state), (no_quality, Tone::Warn));

        let damaged = PrivacyRead::Read {
            name_sharing: Ok(Shared::On),
            default_quality: Ok(DefaultRead {
                mode: QualityMode::Manual,
                priority: 2,
                is_unreadable: true,
            }),
        };
        let mut state = open_on(Row::DefaultPriority);
        update(&mut state, Msg::PrivacySettingsRead(damaged));
        let unchanged = quality_cmd::UNREADABLE_NOT_CHANGED;
        assert_eq!(note(&state, Row::DefaultPriority), unchanged);
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(notice(&state), (unchanged, Tone::Warn));
    }

    /// Opening the card reads the files again, and what `rdx viewer`, `rdx quality`, `rdx
    /// devices share-name` or the app saved meanwhile shows in place of what it showed.
    #[test]
    fn the_card_shows_what_was_saved_elsewhere_once_it_reads_again() {
        use QualityMode::{Auto, Manual};
        let mut state = open_on(Row::Cursor);
        let read = viewer_read_of(ViewerSettings::default());
        update(&mut state, Msg::ViewerSettingsRead(read));
        let read = privacy_read(Shared::On, Manual, 2);
        update(&mut state, Msg::PrivacySettingsRead(read));
        assert_eq!(value(&state, Row::Cursor), "Local pointer");
        assert_eq!(value(&state, Row::ReconnectFor), "2 minutes");

        let elsewhere = ViewerSettings {
            cursor_mode: CursorMode::Remote,
            audio_delay: AudioDelay::Lowest,
            reconnect_for_secs: 0,
            ..ViewerSettings::default()
        };
        update(
            &mut state,
            Msg::ViewerSettingsRead(viewer_read_of(elsewhere)),
        );
        let read = privacy_read(Shared::Off, Auto, 4);
        update(&mut state, Msg::PrivacySettingsRead(read));
        let shown = [
            (Row::Cursor, "Remote pointer"),
            (Row::AudioDelay, "Lowest"),
            (Row::ReconnectFor, "Until the window is closed"),
            (Row::NameSharing, "off"),
            (Row::DefaultMode, "Auto"),
            (Row::DefaultPriority, "Quality (4)"),
        ];
        for (row, shown) in shown {
            assert_eq!(value(&state, row), shown, "{row:?}");
        }
    }

    /// A hosting row is the Host tab's own key: it saves through the same commands, asks
    /// nothing the tab would not, shows what the tab shows, and is turned away as the tab
    /// turns it away, before the host was read and in an isolated interface.
    #[test]
    fn the_hosting_rows_switch_what_the_host_tab_switches_and_refuse_as_it_does() {
        use crate::tui::host_access::Reading;
        use crate::tui::host_status::HostStatus;
        use rdx_session::access::audio::AudioSetting;
        use rdx_session::access::guest_p2p::GuestDirectP2pSetting;
        use rdx_session::access::media::MediaRoute;
        let run = |words: &[&str]| {
            let argv = words.iter().map(ToString::to_string).collect();
            vec![Effect::RunCommand { argv }]
        };
        let hosted = |row| {
            let mut state = open_on(row);
            state.host = HostStatus::NotHosting;
            state.has_read_lan_hosting = true;
            state.lan_hosting = Some(true);
            state.lan_running = Some(crate::host_lan::Answer::NoHost);
            state.media_route = Some(MediaRoute::Any);
            state.media_running = Some(crate::host_media::Answer::NoHost);
            state.sound.saved = Some(AudioSetting::On);
            state.sound.running = Some(crate::host_audio::Answer::NoHost);
            state.p2p.saved = Some(GuestDirectP2pSetting::Off);
            state.p2p.running = Some(host_p2p::Answer::NoHost);
            state
        };
        let mut cases = vec![
            (
                Row::LanHosting,
                "on at the next start",
                &["host", "lan", "off"][..],
            ),
            (
                Row::HostMedia,
                "saved: may use LAN addresses",
                &["host", "media", "inside-tailscale", "on"][..],
            ),
            (
                Row::SoundSharing,
                "shared at the next start",
                &["host", "audio", "off"][..],
            ),
        ];
        if host_p2p::IS_SUPPORTED {
            cases.push((
                Row::HostP2p,
                "off at the next start",
                &["host", "p2p", "on"][..],
            ));
        }
        for (row, shown, command) in cases {
            let mut state = hosted(row);
            assert_eq!(value(&state, row), shown, "{row:?}");
            assert!(
                note(&state, row).ends_with(&format!("Now: {shown}")),
                "{row:?}"
            );
            assert_eq!(key(&mut state, KeyCode::Enter), run(command), "{row:?}");

            let mut state = hosted(row);
            state.host_access = Some(Reading::Isolated);
            assert_eq!(value(&state, row), "does not apply here", "{row:?}");
            assert!(key(&mut state, KeyCode::Enter).is_empty(), "{row:?}");
            assert_eq!(state.notice.as_ref().unwrap().tone, Tone::Warn);
            assert!(state.running.is_none(), "{row:?}");
        }

        let mut state = hosted(Row::LanHosting);
        state.has_read_lan_hosting = false;
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(notice(&state).1, Tone::Warn);
        assert!(state.running.is_none());
    }

    /// Linux has the LAN hosting, media route and sound settings, as the Host tab does, so
    /// the card lists all three under its heading there.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_card_has_every_hosting_row_on_linux() {
        let hosting: Vec<Row> = Row::shown()
            .into_iter()
            .filter(|row| row.group() == Group::Hosting)
            .collect();
        assert_eq!(
            hosting,
            [
                Row::LanHosting,
                Row::HostMedia,
                Row::SoundSharing,
                Row::HostMic
            ]
        );
        assert!(entries().contains(&Entry::Heading(Group::Hosting)));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_leaves_host_mic_out_of_settings_rows() {
        assert!(!Row::shown().contains(&Row::HostMic));
        let state = fresh();
        assert_eq!(value(&state, Row::HostMic), NOT_HERE);
        assert_eq!(note(&state, Row::HostMic), rdx_words::mic::cli::NO_SETTING);
    }
}
