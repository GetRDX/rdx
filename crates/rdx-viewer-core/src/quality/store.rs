//! A session's remembered quality settings (`docs/superpowers/specs/2026-10-07-quality-controls-design.md`,
//! "Persistence"): read once a host let the session in, and saved when a setting changes.
//!
//! The file is `rdx_devices::quality`'s, the one reader and writer the app's sessions and
//! `rdx quality` share, and it changes only through its `update`. A host is found by the
//! key of the identity it proved (`Session::peer_identity`, through
//! `rdx_devices::quality::Identity`), the key `rdx quality` computes from the same node id
//! or pinned LAN key, so neither names the host. The folder is the shell's
//! (`PlatformServices::settings_root`); a shell without one, and one whose state is isolated
//! (`RDX_STATE_DIR`), gives none, and nothing is read or saved.
//!
//! The bitrate ceilings and the frame-rate cap the person saved in the viewer's settings
//! (`viewer-settings.json` in the same folder, `rdx_devices::settings`) are read with them:
//! they are what every host is asked for, the ceiling of the network the session is on
//! ([`bitrate_network`]), under a lower limit remembered for the host ([`asked_bitrate`],
//! [`asked_fps`]), and they are never written into a host's entry.
//!
//! Both calls read and write a file, so the session's thread makes them on a blocking task.

use crate::facade::{InterfaceClass, NetworkPath, QualityFilter, QualityMode, QualitySettings};
use rdx_devices::quality::{
    self as file, DefaultEntry, Filter, HostEntry, HostKey, HostSettings, Mode,
};
use rdx_devices::settings::{
    self as viewer_settings, BitrateNetwork, ViewerSettings, BITRATE_CEILING_MAX_KBPS,
    BITRATE_CEILING_MIN_KBPS,
};
use rdx_direct_media::PathClass;
use std::io;
use std::path::PathBuf;

// The range a person may save stays within the host's: never below its quality bitrate floor
// (which can step lower under cellular congestion) and up to the most a local network carries.
const _: () = assert!(BITRATE_CEILING_MAX_KBPS * 1000 == rdx_direct_media::BITRATE_CEILING_MAX_LAN);
const _: () = assert!(BITRATE_CEILING_MIN_KBPS * 1000 >= rdx_direct_media::QUALITY_BITRATE_FLOOR);

/// Where one host's settings are kept.
pub(crate) struct Store {
    root: PathBuf,
    key: HostKey,
}

/// What the file holds for the host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Loaded {
    /// The host's entry. None when it has none, or its entry could not be read.
    pub entry: Option<HostEntry>,
    pub default: Option<DefaultEntry>,
    /// The viewer's saved choices, for their bitrate ceilings and frame-rate cap.
    pub viewer: ViewerSettings,
}

/// What a save writes for the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Saved {
    /// The settings, where they are to be remembered; None keeps the entry's own.
    pub settings: Option<QualitySettings>,
    /// The notices are off for the host. A save never turns them on again: only a reset
    /// does.
    pub are_notices_off: bool,
    /// What an entry that is made only for its notice choice holds.
    pub fallback: QualitySettings,
}

/// What a session starts with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Start {
    pub settings: QualitySettings,
    /// What the host starts with when nothing of this session's is remembered.
    pub fallback: QualitySettings,
    pub are_notices_off: bool,
    /// The settings are to be saved now: they are flags, and the session remembers them.
    pub saves_settings: bool,
}

impl Store {
    pub(crate) fn new(root: PathBuf, key: HostKey) -> Self {
        Self { root, key }
    }

    /// The host's entry and the default. A file that cannot be read is the defaults.
    pub(crate) fn load(&self) -> Loaded {
        let held = file::load(&self.root);
        let viewer = viewer_settings::load(&self.root);
        Loaded {
            entry: held.get(&self.key).copied(),
            default: held.default,
            viewer,
        }
    }

    /// Saves `saved` as the host's entry, the most recent. Refused with `InvalidData` while
    /// the file cannot be read, which is then left as it is.
    pub(crate) fn save(&self, saved: Saved) -> io::Result<()> {
        file::update(&self.root, |held| {
            let entry = held.get(&self.key).copied();
            let settings = saved
                .settings
                .map(to_file)
                .or(entry.map(|entry| entry.settings))
                .unwrap_or_else(|| to_file(saved.fallback));
            let notices_off = saved.are_notices_off || entry.is_some_and(|entry| entry.notices_off);
            held.set(HostEntry {
                key: self.key,
                settings,
                notices_off,
            });
        })
    }
}

/// The settings a session starts with: the flags, else the host's entry, else the default
/// entry over the built-in defaults. The entry's notice choice holds whatever the settings.
pub(crate) fn starting(
    flags: Option<QualitySettings>,
    forgets: bool,
    loaded: Option<&Loaded>,
) -> Start {
    let loaded = loaded.copied().unwrap_or_default();
    let fallback = loaded
        .default
        .map_or_else(QualitySettings::default, |default| QualitySettings {
            mode: from_mode(default.mode),
            priority: default.priority,
            reduce_audio: default.reduce_audio,
            ..QualitySettings::default()
        });
    let saved = loaded.entry.map(|entry| from_file(entry.settings));
    Start {
        settings: flags.or(saved).unwrap_or(fallback),
        fallback,
        are_notices_off: loaded.entry.is_some_and(|entry| entry.notices_off),
        saves_settings: flags.is_some() && !forgets,
    }
}

/// The network whose saved ceiling a session asks for: Cellular while the platform says this
/// computer's network is cellular, metered or set to use little data, whatever the path;
/// else the media path's, Local on the local network (wired or Wi-Fi) and Remote over
/// Tailscale or any other route; and before there is a path, Remote for a session the host
/// let in over Tailscale and Local for one let in by a LAN pairing.
pub(crate) fn bitrate_network(
    path: Option<PathClass>,
    is_tailscale_session: bool,
    platform: Option<NetworkPath>,
) -> BitrateNetwork {
    let is_metered = platform.is_some_and(|platform| {
        platform.is_expensive
            || platform.is_constrained
            || platform.class == InterfaceClass::Cellular
    });
    match path {
        _ if is_metered => BitrateNetwork::Cellular,
        Some(PathClass::Wired | PathClass::Wifi) => BitrateNetwork::Local,
        Some(PathClass::Tailscale | PathClass::Other) => BitrateNetwork::Remote,
        None if is_tailscale_session => BitrateNetwork::Remote,
        None => BitrateNetwork::Local,
    }
}

/// The `max_bitrate_kbps` a request asks for: the lower of the host's own limit and the
/// viewer's ceiling, where each is set (0 is none for both). With neither the host's
/// default holds.
pub(crate) fn asked_bitrate(host_kbps: u32, ceiling_kbps: u32) -> u32 {
    lower_where_set(host_kbps, ceiling_kbps)
}

/// The `max_fps` a request asks for: the lower of the host's own rate and the viewer's cap,
/// where each is set (0 is none for both). With neither the host's display holds.
pub(crate) fn asked_fps(host_fps: u8, cap: u8) -> u8 {
    lower_where_set(host_fps, cap)
}

fn lower_where_set<T: Ord + Default>(host: T, viewer: T) -> T {
    let none = T::default();
    if host == none {
        viewer
    } else if viewer == none {
        host
    } else {
        host.min(viewer)
    }
}

fn to_file(settings: QualitySettings) -> HostSettings {
    HostSettings {
        mode: match settings.mode {
            QualityMode::Auto => Mode::Auto,
            QualityMode::Manual => Mode::Manual,
        },
        scale_permille: settings.scale_permille,
        priority: settings.priority,
        max_fps: settings.max_fps,
        max_bitrate_kbps: settings.max_bitrate_kbps,
        reduce_audio: settings.reduce_audio,
        filter: match settings.filter {
            QualityFilter::Auto => Filter::Auto,
            QualityFilter::Bilinear => Filter::Bilinear,
            QualityFilter::Sharp => Filter::Sharp,
        },
    }
}

fn from_mode(mode: Mode) -> QualityMode {
    match mode {
        Mode::Auto => QualityMode::Auto,
        Mode::Manual => QualityMode::Manual,
    }
}

fn from_file(settings: HostSettings) -> QualitySettings {
    QualitySettings {
        mode: from_mode(settings.mode),
        scale_permille: settings.scale_permille,
        priority: settings.priority,
        max_fps: settings.max_fps,
        max_bitrate_kbps: settings.max_bitrate_kbps,
        reduce_audio: settings.reduce_audio,
        filter: match settings.filter {
            Filter::Auto => QualityFilter::Auto,
            Filter::Bilinear => QualityFilter::Bilinear,
            Filter::Sharp => QualityFilter::Sharp,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facade::QualityPreset;
    use rdx_devices::quality::{host_key, Identity};

    fn entry(settings: QualitySettings, notices_off: bool) -> HostEntry {
        HostEntry {
            key: host_key(Identity::Node("n1")),
            settings: to_file(settings),
            notices_off,
        }
    }

    /// Flags win over the host's entry, its entry over the default entry, and the default
    /// entry over the built-in defaults; the notice choice is the entry's whatever wins.
    #[test]
    fn a_session_starts_from_its_flags_its_hosts_entry_the_default_or_the_built_in() {
        let sharp = QualitySettings::preset(QualityPreset::SharpText);
        let low = QualitySettings::preset(QualityPreset::LowBandwidth);
        let default = DefaultEntry {
            mode: Mode::Manual,
            priority: 4,
            reduce_audio: false,
        };
        let held = Loaded {
            entry: Some(entry(low, true)),
            default: Some(default),
            ..Loaded::default()
        };
        let start = starting(Some(sharp), false, Some(&held));
        assert_eq!((start.settings, start.are_notices_off), (sharp, true));
        assert!(start.saves_settings);
        assert!(!starting(Some(sharp), true, Some(&held)).saves_settings);

        let start = starting(None, false, Some(&held));
        assert_eq!(start.settings, low);
        assert!(!start.saves_settings, "nothing changed");

        let defaulted = Loaded {
            entry: None,
            default: Some(default),
            ..Loaded::default()
        };
        let expected = QualitySettings {
            mode: QualityMode::Manual,
            priority: 4,
            reduce_audio: false,
            ..QualitySettings::default()
        };
        let start = starting(None, false, Some(&defaulted));
        assert_eq!((start.settings, start.fallback), (expected, expected));
        assert!(!start.are_notices_off);

        let start = starting(None, false, None);
        assert_eq!(start.settings, QualitySettings::default());
        assert_eq!(start.settings.mode, QualityMode::Manual);
    }

    /// Settings saved as Automatic stay Automatic: the built-in default is only for a host
    /// with neither an entry nor a default entry.
    #[test]
    fn saved_automatic_settings_start_as_automatic() {
        let auto = QualitySettings {
            mode: QualityMode::Auto,
            priority: 3,
            reduce_audio: true,
            ..QualitySettings::default()
        };
        let own_entry = Loaded {
            entry: Some(entry(auto, false)),
            default: None,
            ..Loaded::default()
        };
        assert_eq!(starting(None, false, Some(&own_entry)).settings, auto);

        let default_entry = Loaded {
            entry: None,
            default: Some(DefaultEntry {
                mode: Mode::Auto,
                priority: 3,
                reduce_audio: true,
            }),
            ..Loaded::default()
        };
        assert_eq!(starting(None, false, Some(&default_entry)).settings, auto);
    }

    /// The network a session asks the ceiling of: its media path's, Local on the local
    /// network and Remote over Tailscale or any other route; before a path is chosen, how
    /// the host let it in; and Cellular, whatever the path, while the platform says the
    /// network is cellular, metered or set to use little data.
    #[test]
    fn the_network_is_the_paths_unless_the_platform_says_it_is_metered() {
        use crate::facade::{InterfaceClass, NetworkPath};
        use rdx_devices::settings::BitrateNetwork::{Cellular, Local, Remote};
        use rdx_direct_media::PathClass::{Other, Tailscale, Wifi, Wired};
        let platform = |class, is_expensive, is_constrained| NetworkPath {
            class,
            is_expensive,
            is_constrained,
        };
        let plain = platform(InterfaceClass::Wifi, false, false);
        let rows = [
            (Some(Wired), false, Some(plain), Local),
            (Some(Wifi), true, Some(plain), Local),
            (Some(Tailscale), true, Some(plain), Remote),
            (Some(Other), false, Some(plain), Remote),
            (None, false, Some(plain), Local),
            (None, true, Some(plain), Remote),
            (None, true, None, Remote),
            (Some(Wired), false, None, Local),
            (
                Some(Wired),
                false,
                Some(platform(InterfaceClass::Wired, true, false)),
                Cellular,
            ),
            (
                Some(Tailscale),
                true,
                Some(platform(InterfaceClass::Wifi, false, true)),
                Cellular,
            ),
            (
                None,
                false,
                Some(platform(InterfaceClass::Cellular, false, false)),
                Cellular,
            ),
        ];
        for (path, is_tailscale_session, platform, network) in rows {
            assert_eq!(
                bitrate_network(path, is_tailscale_session, platform),
                network,
                "{path:?} {is_tailscale_session} {platform:?}"
            );
        }
    }

    #[test]
    fn settings_reach_the_file_and_come_back_as_they_were() {
        for preset in [
            QualityPreset::SharpText,
            QualityPreset::SmoothMotion,
            QualityPreset::LowBandwidth,
        ] {
            let settings = QualitySettings {
                filter: QualityFilter::Sharp,
                ..QualitySettings::preset(preset)
            };
            assert_eq!(from_file(to_file(settings)), settings);
        }
        let bilinear = QualitySettings {
            filter: QualityFilter::Bilinear,
            ..QualitySettings::default()
        };
        assert_eq!(from_file(to_file(bilinear)), bilinear);
    }
}
