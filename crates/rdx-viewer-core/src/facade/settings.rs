//! The viewer's saved choices, as a shell reads and changes them. The file and its one
//! reader and writer are `rdx_devices::settings`, which `rdx viewer` and the interface use
//! too; this is their face toward a shell.
//!
//! A file that cannot be read gives the defaults with media kept inside Tailscale, the
//! narrower route, so a person who chose the tunnel is never moved off it by a damaged
//! file. Nothing is read or written outside the root a shell names.

use super::{
    AudioDelay, BitrateNetwork, CursorMode, QualityMode, QualitySettings, SessionOpening,
    ShortcutKeys, VideoCodec,
};
use rdx_devices::quality::{self as quality_file, DefaultEntry, Mode};
use rdx_devices::settings::{self as saved, CodecChoice};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

/// The viewer's choices. The window's size and the pill's anchor are the app's alone; the
/// rest are also set by `rdx viewer`.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewerSettings {
    pub cursor_mode: CursorMode,
    /// Control and Command trade places wherever a session offers it.
    pub modifier_swap: bool,
    /// On Windows, the Windows key and Alt+Tab go to the remote computer while a session is
    /// fullscreen.
    pub system_shortcuts: bool,
    /// Keep the media of a Tailscale-admitted session on tailnet addresses, from the next
    /// connection on.
    pub media_inside_tailscale: bool,
    pub show_statistics: bool,
    /// The session window's last content size, in points.
    pub window_width: u32,
    pub window_height: u32,
    /// Where the session pill's anchor stands, in ten-thousandths of the window's width:
    /// 5000 is the centre. The Windows app keeps it here; the macOS app in a user default.
    pub pill_anchor: u16,
    /// The bitrate ceilings the next sessions ask a host for, in kilobits a second, one for
    /// each [`BitrateNetwork`]: a session asks for the one of the network it is on, which
    /// the core chooses. 0 leaves it to the host, else 2000 to 1000000
    /// (`rdx_devices::settings`). A host holds it to what the path carries; a lower limit
    /// remembered for one host still holds there. [`Settings::set`] refuses another number.
    #[cfg_attr(feature = "bindings", uniffi(default = 0))]
    pub bitrate_ceiling_local_kbps: u32,
    #[cfg_attr(feature = "bindings", uniffi(default = 0))]
    pub bitrate_ceiling_remote_kbps: u32,
    #[cfg_attr(feature = "bindings", uniffi(default = 8000))]
    pub bitrate_ceiling_cellular_kbps: u32,
    /// The most frames a second the next sessions ask every host for: 0 leaves it to the
    /// host's display, else one of [`frame_rate_caps`]. A host never captures faster than its
    /// display refreshes; a lower limit remembered for one host still holds there.
    /// [`Settings::set`] refuses another number.
    #[cfg_attr(feature = "bindings", uniffi(default = 0))]
    pub frame_rate_cap: u8,
    /// The codec a shell asks every host for in [`StartOptions::codec`](super::StartOptions),
    /// through [`decodable_codec`]: None is Automatic.
    #[cfg_attr(feature = "bindings", uniffi(default = None))]
    pub codec: Option<VideoCodec>,
    /// The modifiers the session's own shortcuts use, from the next session on.
    pub shortcut_keys: ShortcutKeys,
    /// How the next desktop session's window opens. An app stream's window always opens as
    /// a window.
    pub session_window: SessionOpening,
    /// How much sound the next sessions hold back before they play.
    pub audio_delay: AudioDelay,
    /// How long a dropped session keeps trying to come back, in seconds: one of
    /// [`reconnect_choices`], where 0 is until the window is closed. [`Settings::set`]
    /// refuses another number.
    #[cfg_attr(feature = "bindings", uniffi(default = 120))]
    pub reconnect_for_secs: u32,
    /// Whether the next sessions keep the two computers' clipboards in step, however each
    /// was copied to. A session's own toggle changes it for that session at once.
    #[cfg_attr(feature = "bindings", uniffi(default = true))]
    pub clipboard_sync: bool,
    /// Whether guest links may upgrade to a direct peer-to-peer connection when the host also
    /// agrees. Off by default.
    #[cfg_attr(feature = "bindings", uniffi(default = false))]
    pub guest_direct_p2p: bool,
    /// Whether client-side microphone noise suppression runs on the viewer's encoder path.
    /// Defaults on for Windows/Linux and off for macOS/iOS (where `VoiceProcessingIO` runs).
    #[cfg_attr(feature = "bindings", uniffi(default = false))]
    pub mic_noise_suppression: bool,
}

/// What a device with no quality settings of its own starts with: the `default` entry of
/// `viewer-quality.json` (`rdx quality default`), which [`Settings`] reads and saves beside the
/// viewer's choices. A device's own entry is never changed by it.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefaultQuality {
    pub mode: QualityMode,
    /// 0 (performance) to 4 (quality).
    pub priority: u8,
}

fn codec_of(choice: CodecChoice) -> Option<VideoCodec> {
    choice.wire_id().and_then(VideoCodec::from_id)
}

fn choice_of(codec: Option<VideoCodec>) -> CodecChoice {
    CodecChoice::from_wire_id(codec.map(VideoCodec::id))
}

/// The bitrate ceilings a surface lists for `network`, in kilobits a second: 0, the host's
/// own, first, then the stops from 2 Mbps to 1 Gbps, with the network's default and
/// `saved_kbps` each in its place among them when it is a ceiling the file keeps.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn bitrate_ceiling_choices(network: BitrateNetwork, saved_kbps: u32) -> Vec<u32> {
    saved::bitrate_ceiling_choices(network, saved_kbps)
}

/// What a surface calls the ceiling of `network`.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn bitrate_network_label(network: BitrateNetwork) -> String {
    network.label().to_owned()
}

/// The line a surface shows under the ceiling of `network`.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn bitrate_network_note(network: BitrateNetwork) -> String {
    network.note().to_owned()
}

/// The ceiling of `network` on a computer that never chose one, in kilobits a second.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn bitrate_ceiling_default_kbps(network: BitrateNetwork) -> u32 {
    network.default_kbps()
}

/// The frame-rate caps a surface lists, in frames a second: 0, the display's own rate, first.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn frame_rate_caps() -> Vec<u8> {
    std::iter::once(0).chain(saved::FRAME_RATE_CAPS).collect()
}

/// What a surface calls the frame-rate cap `cap`.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn frame_rate_cap_label(cap: u8) -> String {
    saved::frame_rate_cap_label(cap)
}

/// The codecs a shell lists, Automatic (None) first, from `decodable`: what its presenter
/// decodes in hardware, bit (id − 1) for each codec. H.264 is always among them.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn codec_choices(decodable: u32) -> Vec<Option<VideoCodec>> {
    saved::codec_choices(decodable)
        .into_iter()
        .map(codec_of)
        .collect()
}

/// What a surface calls `codec`; None is Automatic.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn codec_label(codec: Option<VideoCodec>) -> String {
    choice_of(codec).label().to_owned()
}

/// The codec a session asks for on a computer that decodes `decodable`: the saved `codec`
/// while it is decoded, and Automatic (None) once it is not.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn decodable_codec(codec: Option<VideoCodec>, decodable: u32) -> Option<VideoCodec> {
    codec_of(saved::decodable_or_automatic(choice_of(codec), decodable))
}

/// The note a surface shows under its codec choice.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn codec_note(_codec: Option<VideoCodec>, _decodable: u32) -> String {
    rdx_words::app::CODEC_NOTE.to_owned()
}

/// The shortcut keys a surface lists, in the order it shows them.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn shortcut_keys_choices() -> Vec<ShortcutKeys> {
    ShortcutKeys::ALL.to_vec()
}

/// What a surface calls `keys`.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn shortcut_keys_label(keys: ShortcutKeys) -> String {
    keys.label().to_owned()
}

/// The ways a session window may open, in the order a surface lists them.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn session_window_choices() -> Vec<SessionOpening> {
    SessionOpening::ALL.to_vec()
}

/// What a surface calls `window`.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn session_window_label(window: SessionOpening) -> String {
    window.label().to_owned()
}

/// The audio delays a surface lists, lowest first.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn audio_delay_choices() -> Vec<AudioDelay> {
    AudioDelay::ALL.to_vec()
}

/// What a surface calls `delay`.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn audio_delay_label(delay: AudioDelay) -> String {
    delay.label().to_owned()
}

/// The reconnect limits a surface lists, in seconds: 0, until the window is closed, last.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn reconnect_choices() -> Vec<u32> {
    saved::RECONNECT_FOR_SECS.to_vec()
}

/// What a surface calls the reconnect limit `secs`.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn reconnect_label(secs: u32) -> String {
    saved::reconnect_label(secs)
}

impl From<saved::ViewerSettings> for ViewerSettings {
    fn from(settings: saved::ViewerSettings) -> Self {
        Self {
            cursor_mode: settings.cursor_mode,
            modifier_swap: settings.modifier_swap,
            system_shortcuts: settings.system_shortcuts,
            media_inside_tailscale: settings.media_inside_tailscale,
            show_statistics: settings.show_statistics,
            window_width: settings.window.0,
            window_height: settings.window.1,
            pill_anchor: settings.pill_anchor,
            bitrate_ceiling_local_kbps: settings.bitrate_ceiling_local_kbps,
            bitrate_ceiling_remote_kbps: settings.bitrate_ceiling_remote_kbps,
            bitrate_ceiling_cellular_kbps: settings.bitrate_ceiling_cellular_kbps,
            frame_rate_cap: settings.frame_rate_cap,
            codec: codec_of(settings.codec),
            shortcut_keys: settings.shortcut_keys,
            session_window: settings.session_window,
            audio_delay: settings.audio_delay,
            reconnect_for_secs: settings.reconnect_for_secs,
            clipboard_sync: settings.clipboard_sync,
            guest_direct_p2p: settings.guest_direct_p2p,
            mic_noise_suppression: settings.mic_noise_suppression,
        }
    }
}

impl From<ViewerSettings> for saved::ViewerSettings {
    fn from(settings: ViewerSettings) -> Self {
        Self {
            cursor_mode: settings.cursor_mode,
            modifier_swap: settings.modifier_swap,
            system_shortcuts: settings.system_shortcuts,
            media_inside_tailscale: settings.media_inside_tailscale,
            show_statistics: settings.show_statistics,
            window: (settings.window_width, settings.window_height),
            pill_anchor: settings.pill_anchor,
            bitrate_ceiling_local_kbps: settings.bitrate_ceiling_local_kbps,
            bitrate_ceiling_remote_kbps: settings.bitrate_ceiling_remote_kbps,
            bitrate_ceiling_cellular_kbps: settings.bitrate_ceiling_cellular_kbps,
            frame_rate_cap: settings.frame_rate_cap,
            codec: choice_of(settings.codec),
            shortcut_keys: settings.shortcut_keys,
            session_window: settings.session_window,
            audio_delay: settings.audio_delay,
            reconnect_for_secs: settings.reconnect_for_secs,
            clipboard_sync: settings.clipboard_sync,
            guest_direct_p2p: settings.guest_direct_p2p,
            mic_noise_suppression: settings.mic_noise_suppression,
        }
    }
}

/// Why a change was not saved. What [`Settings::get`] gives is then unchanged.
#[cfg_attr(feature = "bindings", derive(uniffi::Error))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SettingsError {
    NotSaved,
}

/// A binding gives an error to the other language with its text.
impl fmt::Display for SettingsError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::NotSaved => "the settings could not be saved",
        })
    }
}

/// The settings under one root, read once by [`Self::load`]. A change another process made
/// since is not seen: a session reads the file itself as it starts.
///
/// What [`Self::get`] gives is always what the file was last made to hold by this object,
/// or what it read: a change is saved first and held only once it is saved, and two changes
/// are saved one after the other, so the file and what is held never part ways.
#[cfg_attr(feature = "bindings", derive(uniffi::Object))]
pub struct Settings {
    root: PathBuf,
    held: Mutex<saved::ViewerSettings>,
    /// Taken by [`Self::set`] for the whole of a save, so that the order two changes reach
    /// the file in is the order they are held in. Nothing but another `set` waits on it:
    /// `get` never does, so no thread that only reads waits for a file.
    saving: Mutex<()>,
}

#[cfg_attr(feature = "bindings", uniffi::export)]
impl Settings {
    /// Reads the settings under `root`, the folder
    /// [`PlatformServices::settings_root`](super::PlatformServices::settings_root) names. A
    /// file that cannot be read gives the defaults with media kept inside Tailscale, the
    /// narrower route, and so does a root that is not a whole path from the top: nothing
    /// is read there, and nothing is ever saved there. A shell that keeps no settings
    /// (`settings_root` gives None) makes no `Settings`.
    #[cfg_attr(feature = "bindings", uniffi::constructor)]
    pub fn load(root: String) -> Arc<Settings> {
        let root = PathBuf::from(root);
        let held = Mutex::new(saved::load(&root));
        let saving = Mutex::new(());
        Arc::new(Settings { root, held, saving })
    }

    /// Never waits for a file.
    pub fn get(&self) -> ViewerSettings {
        (*self.held()).into()
    }

    /// Saves `settings` and holds them from then on. They apply to the next session. It
    /// writes a file, so a shell calls it off the thread that draws. A change that could
    /// not be saved changes nothing: [`Self::get`] still gives what the file holds.
    pub fn set(&self, settings: ViewerSettings) -> Result<(), SettingsError> {
        let settings = saved::ViewerSettings::from(settings);
        let _saving = self.saving.lock().unwrap_or_else(PoisonError::into_inner);
        saved::save(&self.root, &settings).map_err(|_| SettingsError::NotSaved)?;
        *self.held() = settings;
        Ok(())
    }

    /// The default quality in `viewer-quality.json`, or the built-in one (Manual, priority 2)
    /// where none is saved or the file cannot be read. It reads a file, so a shell calls it
    /// off the thread that draws.
    pub fn default_quality(&self) -> DefaultQuality {
        match quality_file::load(&self.root).default {
            Some(saved) => DefaultQuality {
                mode: from_mode(saved.mode),
                priority: saved.priority,
            },
            None => built_in_quality(),
        }
    }

    /// Saves `quality` as the default for a device with no settings of its own, as `rdx
    /// quality default` does: the file is read again right before it is written, every
    /// device's own entry stays, and the sound control is on in Auto and off in Manual. It
    /// applies from the next session. Nothing is saved for a priority past 4, or while the
    /// file cannot be read (`rdx quality reset --all` replaces it); a shell calls it off the
    /// thread that draws.
    pub fn set_default_quality(&self, quality: DefaultQuality) -> Result<(), SettingsError> {
        quality_file::update(&self.root, |file| {
            file.default = Some(DefaultEntry {
                mode: to_mode(quality.mode),
                priority: quality.priority,
                reduce_audio: quality.mode == QualityMode::Auto,
            });
        })
        .map_err(|_| SettingsError::NotSaved)
    }

    /// Whether this computer tells the LAN hosts it joins what it is called, as `rdx devices
    /// share-name` saved it beside the pairing store (`<root>/LAN`): true where nothing is
    /// saved, which is the default. None where it cannot be told: a file this program did
    /// not write, which withholds the name from every join, a root that is not a whole path,
    /// and a platform that keeps no such choice. It only reads, and reads a file, so a shell
    /// calls it off the thread that draws.
    pub fn name_sharing(&self) -> Option<bool> {
        saved_name_sharing(&self.root)
    }
}

/// The choice kept beside the store under `root`: the same reader a LAN join goes by.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn saved_name_sharing(root: &std::path::Path) -> Option<bool> {
    use rdx_session::lan::name_sharing::{setting_beside, Setting};
    match setting_beside(&root.join("LAN")) {
        Setting::On => Some(true),
        Setting::Off => Some(false),
        Setting::Unreadable => None,
    }
}

/// The session crate keeps that choice on desktops only.
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn saved_name_sharing(_root: &std::path::Path) -> Option<bool> {
    None
}

fn built_in_quality() -> DefaultQuality {
    let built_in = QualitySettings::default();
    DefaultQuality {
        mode: built_in.mode,
        priority: built_in.priority,
    }
}

fn from_mode(mode: Mode) -> QualityMode {
    match mode {
        Mode::Auto => QualityMode::Auto,
        Mode::Manual => QualityMode::Manual,
    }
}

fn to_mode(mode: QualityMode) -> Mode {
    match mode {
        QualityMode::Auto => Mode::Auto,
        QualityMode::Manual => Mode::Manual,
    }
}

impl Settings {
    fn held(&self) -> std::sync::MutexGuard<'_, saved::ViewerSettings> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    #[cfg(feature = "media")]
    use crate::tests::Root;
    use rdx_devices::settings::FILE_NAME;
    use std::fs;

    #[cfg(not(feature = "media"))]
    struct Root(PathBuf);

    #[cfg(not(feature = "media"))]
    impl Root {
        fn new(label: &str) -> Self {
            use std::os::unix::fs::DirBuilderExt;
            use std::sync::atomic::{AtomicU32, Ordering};
            use std::time::{SystemTime, UNIX_EPOCH};
            static COUNT: AtomicU32 = AtomicU32::new(0);
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "rdx-viewer-core-settings-{label}-{}-{unique}-{}",
                std::process::id(),
                COUNT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
    }

    #[cfg(not(feature = "media"))]
    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn chosen() -> ViewerSettings {
        ViewerSettings {
            cursor_mode: CursorMode::Remote,
            modifier_swap: false,
            system_shortcuts: false,
            media_inside_tailscale: false,
            show_statistics: true,
            window_width: 1440,
            window_height: 900,
            pill_anchor: 2500,
            bitrate_ceiling_local_kbps: 750_000,
            bitrate_ceiling_remote_kbps: 25_000,
            bitrate_ceiling_cellular_kbps: 4_000,
            frame_rate_cap: 144,
            codec: Some(VideoCodec::Hevc),
            shortcut_keys: ShortcutKeys::ControlShift,
            session_window: SessionOpening::Fullscreen,
            audio_delay: AudioDelay::Lowest,
            reconnect_for_secs: 600,
            clipboard_sync: false,
            guest_direct_p2p: true,
            mic_noise_suppression: false,
        }
    }

    fn names_in(directory: &std::path::Path) -> Vec<String> {
        let entries = fs::read_dir(directory).unwrap();
        let mut names: Vec<String> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// The settings as a shell has them, at a root of the test's own: a file that cannot be
    /// read leaves "media inside Tailscale" on, and a change is what the object holds and
    /// what the next start reads from the file, so the two agree.
    #[test]
    fn an_unreadable_file_keeps_media_inside_tailscale_and_a_change_is_what_the_next_start_reads() {
        let root = Root::new("settings");
        fs::write(root.0.join(FILE_NAME), "not a settings file").unwrap();
        let path = root.0.to_str().unwrap().to_owned();
        let settings = Settings::load(path.clone());
        assert!(settings.get().media_inside_tailscale);

        settings.set(chosen()).unwrap();
        assert_eq!(settings.get(), chosen());
        assert_eq!(Settings::load(path).get(), chosen());
        assert_eq!(names_in(&root.0), [FILE_NAME]);
    }

    /// A shell lists the codecs from what its presenter decodes in hardware, and a saved codec
    /// that is no longer decoded is asked for as Automatic; a cap that is no choice is not
    /// saved.
    #[test]
    fn a_shell_lists_only_decoded_codecs_and_a_cap_that_is_no_choice_is_not_saved() {
        let hevc = 1 << (VideoCodec::Hevc.id() - 1);
        let h264 = 1 << (VideoCodec::H264.id() - 1);
        assert_eq!(
            codec_choices(hevc | h264),
            [None, Some(VideoCodec::Hevc), Some(VideoCodec::H264)]
        );
        assert_eq!(codec_choices(h264), [None, Some(VideoCodec::H264)]);
        assert_eq!(decodable_codec(Some(VideoCodec::Hevc), h264), None);
        assert_eq!(
            decodable_codec(Some(VideoCodec::Hevc), hevc),
            Some(VideoCodec::Hevc)
        );
        assert_eq!(codec_label(None), "Automatic");
        assert_eq!(codec_label(Some(VideoCodec::H264)), "H.264");
        assert_eq!(frame_rate_caps(), [0, 30, 60, 120, 144, 240]);
        assert_eq!(frame_rate_cap_label(0), "Display maximum");
        assert_eq!(frame_rate_cap_label(120), "120 fps");

        let root = Root::new("settings-cap");
        let settings = Settings::load(root.0.to_str().unwrap().to_owned());
        let refused = ViewerSettings {
            frame_rate_cap: 50,
            ..chosen()
        };
        assert_eq!(settings.set(refused), Err(SettingsError::NotSaved));
        assert_eq!(settings.get().frame_rate_cap, 0);
    }

    /// A shell lists the later choices in the order the file's module gives, says them in
    /// the words every surface shares, and does not save a reconnect limit that is no choice.
    #[test]
    fn a_shell_lists_and_names_the_later_choices_and_a_limit_that_is_no_choice_is_not_saved() {
        assert_eq!(
            shortcut_keys_choices(),
            [
                ShortcutKeys::Standard,
                ShortcutKeys::ControlAlt,
                ShortcutKeys::ControlShift,
                ShortcutKeys::AltShift
            ]
        );
        assert_eq!(
            shortcut_keys_label(ShortcutKeys::ControlAlt),
            "Control + Alt"
        );
        assert_eq!(
            session_window_choices(),
            [SessionOpening::Window, SessionOpening::Fullscreen]
        );
        assert_eq!(
            session_window_label(SessionOpening::Fullscreen),
            "Fullscreen"
        );
        assert_eq!(
            audio_delay_choices(),
            [
                AudioDelay::Lowest,
                AudioDelay::Balanced,
                AudioDelay::Smoothest
            ]
        );
        assert_eq!(audio_delay_label(AudioDelay::Smoothest), "Smoothest");
        assert_eq!(reconnect_choices(), [30, 120, 600, 0]);
        assert_eq!(reconnect_label(0), "Until the window is closed");
        assert_eq!(reconnect_label(120), "2 minutes");

        let root = Root::new("settings-reconnect");
        let settings = Settings::load(root.0.to_str().unwrap().to_owned());
        assert_eq!(settings.get().reconnect_for_secs, 120);
        let refused = ViewerSettings {
            reconnect_for_secs: 45,
            ..chosen()
        };
        assert_eq!(settings.set(refused), Err(SettingsError::NotSaved));
        assert_eq!(settings.get().reconnect_for_secs, 120);
    }

    /// The default quality is the `default` entry of `viewer-quality.json` beside the
    /// settings: the built-in Manual at priority 2 until one is saved, saved as `rdx quality
    /// default` saves it (sound reduction follows the mode), and no host's own entry is
    /// touched. A priority past the highest, and a file that cannot be read, save nothing.
    #[test]
    fn the_default_quality_is_the_quality_files_default_entry_and_leaves_hosts_alone() {
        use rdx_devices::quality::{self as file, DefaultEntry, Mode};
        let root = Root::new("settings-quality");
        let settings = Settings::load(root.0.to_str().unwrap().to_owned());
        let built_in = DefaultQuality {
            mode: QualityMode::Manual,
            priority: 2,
        };
        assert_eq!(settings.default_quality(), built_in);

        let host = file::HostEntry {
            key: file::host_key(file::Identity::Node("synthetic-node")),
            settings: file::HostSettings {
                mode: Mode::Manual,
                scale_permille: 500,
                priority: 0,
                max_fps: 30,
                max_bitrate_kbps: 4000,
                reduce_audio: false,
                filter: file::Filter::Sharp,
            },
            notices_off: true,
        };
        file::update(&root.0, |held| held.set(host)).unwrap();

        let chosen = DefaultQuality {
            mode: QualityMode::Auto,
            priority: 4,
        };
        settings.set_default_quality(chosen).unwrap();
        assert_eq!(settings.default_quality(), chosen);
        let held = file::load(&root.0);
        assert_eq!(
            held.default,
            Some(DefaultEntry {
                mode: Mode::Auto,
                priority: 4,
                reduce_audio: true
            })
        );
        assert_eq!(held.hosts, [host]);

        let before = fs::read(root.0.join(file::FILE_NAME)).unwrap();
        let too_high = DefaultQuality {
            mode: QualityMode::Manual,
            priority: 5,
        };
        assert_eq!(
            settings.set_default_quality(too_high),
            Err(SettingsError::NotSaved)
        );
        assert_eq!(fs::read(root.0.join(file::FILE_NAME)).unwrap(), before);

        fs::write(root.0.join(file::FILE_NAME), "not a quality file").unwrap();
        assert_eq!(settings.default_quality(), built_in);
        assert_eq!(
            settings.set_default_quality(chosen),
            Err(SettingsError::NotSaved)
        );
        assert_eq!(
            fs::read(root.0.join(file::FILE_NAME)).unwrap(),
            b"not a quality file"
        );
    }

    /// Whether this computer tells the LAN hosts it joins its name, as `rdx devices
    /// share-name` saved it beside the pairing store in the settings root: on where nothing
    /// is saved, each saved choice as it is, and unknown (None) for a file this program did
    /// not write, which withholds the name, and for a root that is not a whole path.
    #[test]
    fn name_sharing_is_read_from_the_file_beside_the_pairing_store() {
        const FILE: &str = "lan-name-sharing.json";
        let root = Root::new("settings-name");
        let settings = Settings::load(root.0.to_str().unwrap().to_owned());
        assert_eq!(settings.name_sharing(), Some(true));
        fs::write(root.0.join(FILE), br#"{"schema_version":1,"share":false}"#).unwrap();
        assert_eq!(settings.name_sharing(), Some(false));
        fs::write(root.0.join(FILE), br#"{"schema_version":1,"share":true}"#).unwrap();
        assert_eq!(settings.name_sharing(), Some(true));
        fs::write(root.0.join(FILE), "not a setting").unwrap();
        assert_eq!(settings.name_sharing(), None);
        assert_eq!(Settings::load(String::new()).name_sharing(), None);
    }

    /// A change that cannot be saved is not held either, and no save makes a folder or a
    /// file outside the root: not on the way to a root that is not there, and not where the
    /// process stands for a root that is no whole path.
    #[test]
    fn a_change_that_cannot_be_saved_is_not_held_and_nothing_is_written_outside_the_root() {
        let parent = Root::new("settings-parent");
        let absent = parent.0.join("absent").join("root");
        let settings = Settings::load(absent.to_str().unwrap().to_owned());
        let before = settings.get();
        assert!(!before.media_inside_tailscale, "no file is the defaults");
        assert_eq!(settings.set(chosen()), Err(SettingsError::NotSaved));
        assert_eq!(settings.get(), before);
        assert_eq!(names_in(&parent.0), [""; 0], "a folder was made on the way");

        let nowhere = Settings::load(String::new());
        assert!(nowhere.get().media_inside_tailscale);
        assert_eq!(nowhere.set(chosen()), Err(SettingsError::NotSaved));
        assert!(nowhere.get().media_inside_tailscale);
        assert!(!std::path::Path::new(FILE_NAME).exists());
    }
}
