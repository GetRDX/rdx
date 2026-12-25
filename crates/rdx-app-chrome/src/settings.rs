//! Saving the viewer's choices from a session's pill and from the home window's Settings.
//!
//! `Settings::set` replaces the whole record, and `rdx viewer`, `rdx tui` and other sessions
//! write the same file. So each change reads the file again right before it saves, and
//! changes the one field: a choice made elsewhere since the window opened, or another
//! window's size, is not written back as it was. The caller runs this off the thread that
//! draws, and one change after another.

use rdx_viewer_core::facade::{
    AudioDelay, BitrateNetwork, CursorMode, DefaultQuality, SessionOpening, Settings, ShortcutKeys,
    VideoCodec, ViewerSettings,
};

/// One change, and nothing else of the record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsChange {
    CursorMode(CursorMode),
    ModifierSwap(bool),
    SystemShortcuts(bool),
    MediaInsideTailscale(bool),
    ShowStatistics(bool),
    /// Where the pill's anchor stands, in the file's ten-thousandths of the width.
    PillAnchor(u16),
    /// The frame-rate cap the next sessions ask every host for; 0 is the display maximum.
    FrameRateCap(u8),
    /// The codec the next sessions ask every host for; None is Automatic.
    Codec(Option<VideoCodec>),
    /// The bitrate ceiling the next sessions on a network ask a host for, in kilobits a
    /// second; 0 leaves it to the host.
    BitrateCeiling(BitrateNetwork, u32),
    ShortcutKeys(ShortcutKeys),
    SessionWindow(SessionOpening),
    AudioDelay(AudioDelay),
    /// How long a dropped session keeps trying to come back, in seconds; 0 is until the
    /// window is closed.
    ReconnectFor(u32),
    /// Whether the sessions keep both computers' clipboards in step.
    ClipboardSync(bool),
    /// Whether viewer-to-host microphone audio runs through noise suppression.
    MicNoiseSuppression(bool),
}

/// The file keeps the anchor's place in ten-thousandths of the window's width.
const ANCHOR_SPAN: f64 = 10_000.0;

/// The anchor's place as the file keeps it, from a fraction of the window's width.
pub fn saved_anchor(fraction: f64) -> u16 {
    (fraction.clamp(0.0, 1.0) * ANCHOR_SPAN).round() as u16
}

/// The anchor's place as a fraction of the window's width, from the file's number.
pub fn anchor_fraction(saved: u16) -> f64 {
    f64::from(saved) / ANCHOR_SPAN
}

impl SettingsChange {
    pub fn applied(self, settings: ViewerSettings) -> ViewerSettings {
        match self {
            SettingsChange::CursorMode(cursor_mode) => ViewerSettings {
                cursor_mode,
                ..settings
            },
            SettingsChange::ModifierSwap(modifier_swap) => ViewerSettings {
                modifier_swap,
                ..settings
            },
            SettingsChange::SystemShortcuts(system_shortcuts) => ViewerSettings {
                system_shortcuts,
                ..settings
            },
            SettingsChange::MediaInsideTailscale(media_inside_tailscale) => ViewerSettings {
                media_inside_tailscale,
                ..settings
            },
            SettingsChange::ShowStatistics(show_statistics) => ViewerSettings {
                show_statistics,
                ..settings
            },
            SettingsChange::PillAnchor(pill_anchor) => ViewerSettings {
                pill_anchor,
                ..settings
            },
            SettingsChange::FrameRateCap(frame_rate_cap) => ViewerSettings {
                frame_rate_cap,
                ..settings
            },
            SettingsChange::Codec(codec) => ViewerSettings { codec, ..settings },
            SettingsChange::BitrateCeiling(BitrateNetwork::Local, kbps) => ViewerSettings {
                bitrate_ceiling_local_kbps: kbps,
                ..settings
            },
            SettingsChange::BitrateCeiling(BitrateNetwork::Remote, kbps) => ViewerSettings {
                bitrate_ceiling_remote_kbps: kbps,
                ..settings
            },
            SettingsChange::BitrateCeiling(BitrateNetwork::Cellular, kbps) => ViewerSettings {
                bitrate_ceiling_cellular_kbps: kbps,
                ..settings
            },
            SettingsChange::ShortcutKeys(shortcut_keys) => ViewerSettings {
                shortcut_keys,
                ..settings
            },
            SettingsChange::SessionWindow(session_window) => ViewerSettings {
                session_window,
                ..settings
            },
            SettingsChange::AudioDelay(audio_delay) => ViewerSettings {
                audio_delay,
                ..settings
            },
            SettingsChange::ReconnectFor(reconnect_for_secs) => ViewerSettings {
                reconnect_for_secs,
                ..settings
            },
            SettingsChange::ClipboardSync(clipboard_sync) => ViewerSettings {
                clipboard_sync,
                ..settings
            },
            SettingsChange::MicNoiseSuppression(mic_noise_suppression) => ViewerSettings {
                mic_noise_suppression,
                ..settings
            },
        }
    }
}

/// The viewer's choices as a window starts: those under `root`, or, where the shell keeps
/// no settings (None), what a file that cannot be read means: the narrower choice, with media
/// kept inside Tailscale.
pub fn saved(root: Option<String>) -> ViewerSettings {
    match root {
        Some(root) => Settings::load(root).get(),
        None => rdx_devices::settings::ViewerSettings::unreadable().into(),
    }
}

/// Makes `change` to what the file under `root` holds now. The record as saved, or None
/// when it could not be saved and the file is what it was.
pub fn save(root: &str, change: SettingsChange) -> Option<ViewerSettings> {
    let latest = Settings::load(root.to_owned());
    let changed = change.applied(latest.get());
    latest.set(changed).ok().map(|()| changed)
}

/// The default quality as the file holds it now.
pub fn default_quality(root: &str) -> DefaultQuality {
    Settings::load(root.to_owned()).default_quality()
}

/// Saves `quality` as the default for a device with no settings of its own. The quality as
/// saved, or None when it could not be saved.
pub fn save_default_quality(root: &str, quality: DefaultQuality) -> Option<DefaultQuality> {
    Settings::load(root.to_owned())
        .set_default_quality(quality)
        .ok()
        .map(|()| quality)
}

/// The name sharing choice saved beside the pairing store under `root`, or None where it
/// cannot be read.
pub fn name_sharing(root: &str) -> Option<bool> {
    Settings::load(root.to_owned()).name_sharing()
}

/// Saves the name sharing choice of the installed channel, as `rdx devices share-name` does.
/// The choice as saved, or None when it could not be saved, which is always so in a run that
/// keeps no settings.
pub fn save_name_sharing(is_on: bool) -> Option<bool> {
    rdx_app::settings::save_name_sharing(is_on)
        .ok()
        .map(|()| is_on)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_viewer_core::facade::QualityMode;
    use std::path::PathBuf;

    /// A folder of this test's own under the system's temporary one, removed at the end.
    struct Root(PathBuf);

    impl Root {
        fn new(name: &str) -> Root {
            let path =
                std::env::temp_dir().join(format!("rdx-chrome-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Root(path)
        }

        fn path(&self) -> String {
            self.0.to_str().unwrap().to_owned()
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_shell_with_no_settings_folder_keeps_media_inside_tailscale() {
        assert!(saved(None).media_inside_tailscale);
    }

    #[test]
    fn a_change_touches_its_field_and_no_other() {
        let before = ViewerSettings {
            cursor_mode: CursorMode::Local,
            modifier_swap: true,
            system_shortcuts: true,
            media_inside_tailscale: false,
            show_statistics: false,
            window_width: 1280,
            window_height: 800,
            pill_anchor: 5000,
            bitrate_ceiling_local_kbps: 80_000,
            bitrate_ceiling_remote_kbps: 0,
            bitrate_ceiling_cellular_kbps: 8_000,
            frame_rate_cap: 0,
            codec: None,
            shortcut_keys: ShortcutKeys::Standard,
            session_window: SessionOpening::Window,
            audio_delay: AudioDelay::Balanced,
            reconnect_for_secs: 120,
            clipboard_sync: true,
            guest_direct_p2p: false,
            mic_noise_suppression: false,
        };
        let changed = |change: SettingsChange| change.applied(before);
        assert_eq!(
            changed(SettingsChange::CursorMode(CursorMode::Remote)),
            ViewerSettings {
                cursor_mode: CursorMode::Remote,
                ..before
            }
        );
        assert_eq!(
            changed(SettingsChange::ModifierSwap(false)),
            ViewerSettings {
                modifier_swap: false,
                ..before
            }
        );
        assert_eq!(
            changed(SettingsChange::MediaInsideTailscale(true)),
            ViewerSettings {
                media_inside_tailscale: true,
                ..before
            }
        );
        assert_eq!(
            changed(SettingsChange::ShowStatistics(true)),
            ViewerSettings {
                show_statistics: true,
                ..before
            }
        );
        assert_eq!(
            changed(SettingsChange::PillAnchor(3000)),
            ViewerSettings {
                pill_anchor: 3000,
                ..before
            }
        );
        assert_eq!(
            changed(SettingsChange::FrameRateCap(144)),
            ViewerSettings {
                frame_rate_cap: 144,
                ..before
            }
        );
        assert_eq!(
            changed(SettingsChange::Codec(Some(VideoCodec::Hevc))),
            ViewerSettings {
                codec: Some(VideoCodec::Hevc),
                ..before
            }
        );
        assert_eq!(
            changed(SettingsChange::SystemShortcuts(false)),
            ViewerSettings {
                system_shortcuts: false,
                ..before
            }
        );
        assert_eq!(
            changed(SettingsChange::BitrateCeiling(
                BitrateNetwork::Local,
                400_000
            )),
            ViewerSettings {
                bitrate_ceiling_local_kbps: 400_000,
                ..before
            }
        );
        assert_eq!(
            changed(SettingsChange::BitrateCeiling(
                BitrateNetwork::Remote,
                40_000
            )),
            ViewerSettings {
                bitrate_ceiling_remote_kbps: 40_000,
                ..before
            }
        );
        assert_eq!(
            changed(SettingsChange::BitrateCeiling(BitrateNetwork::Cellular, 0)),
            ViewerSettings {
                bitrate_ceiling_cellular_kbps: 0,
                ..before
            }
        );
        assert_eq!(
            changed(SettingsChange::ShortcutKeys(ShortcutKeys::AltShift)),
            ViewerSettings {
                shortcut_keys: ShortcutKeys::AltShift,
                ..before
            }
        );
        assert_eq!(
            changed(SettingsChange::SessionWindow(SessionOpening::Fullscreen)),
            ViewerSettings {
                session_window: SessionOpening::Fullscreen,
                ..before
            }
        );
        assert_eq!(
            changed(SettingsChange::AudioDelay(AudioDelay::Smoothest)),
            ViewerSettings {
                audio_delay: AudioDelay::Smoothest,
                ..before
            }
        );
        assert_eq!(
            changed(SettingsChange::ReconnectFor(0)),
            ViewerSettings {
                reconnect_for_secs: 0,
                ..before
            }
        );
        assert_eq!(
            changed(SettingsChange::ClipboardSync(false)),
            ViewerSettings {
                clipboard_sync: false,
                ..before
            }
        );
        assert_eq!(
            changed(SettingsChange::MicNoiseSuppression(true)),
            ViewerSettings {
                mic_noise_suppression: true,
                ..before
            }
        );
    }

    /// The default quality is its own file: saving it leaves the viewer's record as it was,
    /// and what is read back is what was saved.
    #[test]
    fn the_default_quality_is_saved_and_read_back_beside_the_viewers_record() {
        let root = Root::new("default-quality");
        let opened = Settings::load(root.path()).get();
        let quality = DefaultQuality {
            mode: QualityMode::Auto,
            priority: 4,
        };
        assert_eq!(save_default_quality(&root.path(), quality), Some(quality));
        assert_eq!(default_quality(&root.path()), quality);
        assert_eq!(Settings::load(root.path()).get(), opened);
    }

    /// The anchor's place goes to the file and comes back as the same fraction, and a
    /// place past either side is kept at that side.
    #[test]
    fn the_anchors_place_is_saved_in_ten_thousandths_and_read_back() {
        for (fraction, saved) in [(0.0, 0), (0.3, 3000), (0.986, 9860), (1.0, 10_000)] {
            assert_eq!(saved_anchor(fraction), saved, "{fraction}");
            assert_eq!(anchor_fraction(saved), fraction, "{saved}");
        }
        assert_eq!(saved_anchor(-0.5), 0);
        assert_eq!(saved_anchor(1.5), 10_000);
    }

    /// The record is replaced whole, so a change reads the file when it is made. A choice
    /// another program saved after the window opened (`rdx viewer swap`, another session's
    /// window size) is kept, and only the field that changed differs.
    #[test]
    fn a_change_keeps_what_was_saved_by_others_since_the_window_opened() {
        let root = Root::new("keeps");
        let opened = Settings::load(root.path()).get();
        let other = ViewerSettings {
            window_width: 1700,
            window_height: 900,
            modifier_swap: !opened.modifier_swap,
            ..opened
        };
        Settings::load(root.path()).set(other).unwrap();

        let saved = save(
            &root.path(),
            SettingsChange::ShowStatistics(!opened.show_statistics),
        );

        let expected = ViewerSettings {
            show_statistics: !opened.show_statistics,
            ..other
        };
        assert_eq!(saved, Some(expected));
        assert_eq!(Settings::load(root.path()).get(), expected);
    }

    #[test]
    fn a_change_that_cannot_be_saved_gives_nothing_and_writes_nothing() {
        let parent = Root::new("absent");
        let absent = format!("{}\\absent", parent.path());
        assert_eq!(save(&absent, SettingsChange::ModifierSwap(false)), None);
        assert!(!std::path::Path::new(&absent).exists());
    }
}
