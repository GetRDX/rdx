//! What the home window's Settings page shows and does, from the viewer's saved record and
//! the default quality: its rows in the macOS app's order, the change a choice makes, and
//! what the page says when a change was not saved.
//!
//! A change is shown at once and saved off the thread that draws (`win::writer`). The saves
//! answer one after another, and an answer made before a later choice lacks that choice, so
//! only the last answer of those in flight replaces what the page shows. A change that could
//! not be saved says so until a later one is, and the page reads the files again, as the
//! macOS app's Settings does.

use rdx_viewer_core::facade::{
    audio_delay_choices, audio_delay_label, bitrate_ceiling_choices, bitrate_network_label,
    bitrate_network_note, codec_choices, codec_label, codec_note, decodable_codec,
    frame_rate_cap_label, frame_rate_caps, pill_command_label, reconnect_choices, reconnect_label,
    session_window_choices, session_window_label, shortcut_keys_choices, shortcut_keys_label,
    BitrateNetwork, CursorMode, DefaultQuality, PillCommand, QualityMode, ViewerSettings,
};

use super::settings::SettingsChange;
use super::words;

/// The default quality's priority runs from performance (0) to quality.
const PRIORITY_STOPS: u8 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SettingId {
    Pointer,
    ModifierSwap,
    SystemShortcuts,
    ShowStatistics,
    MediaInsideTailscale,
    /// The ceiling a session on this network asks for.
    BitrateCeiling(BitrateNetwork),
    FrameRateCap,
    Codec,
    ShortcutKeys,
    SessionWindow,
    AudioDelay,
    MicNoiseSuppression,
    ReconnectFor,
    ClipboardSync,
    NameSharing,
    QualityMode,
    QualityPriority,
}

/// The groups of the page, in the order it shows them, each under its heading. They follow
/// [`ORDER`], which every surface shares, so each group is a run of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SettingGroup {
    ControlsAndDisplay,
    Connection,
    Sessions,
    ClipboardAndPrivacy,
    Quality,
}

impl SettingGroup {
    pub fn title(self) -> &'static str {
        match self {
            SettingGroup::ControlsAndDisplay => words::SETTINGS_GROUP_CONTROLS_AND_DISPLAY,
            SettingGroup::Connection => words::SETTINGS_GROUP_CONNECTION,
            SettingGroup::Sessions => words::SETTINGS_GROUP_SESSIONS,
            SettingGroup::ClipboardAndPrivacy => words::SETTINGS_GROUP_CLIPBOARD_AND_PRIVACY,
            SettingGroup::Quality => words::SETTINGS_GROUP_QUALITY,
        }
    }
}

/// The group a setting is shown in.
pub fn group(id: SettingId) -> SettingGroup {
    match id {
        SettingId::Pointer
        | SettingId::ModifierSwap
        | SettingId::SystemShortcuts
        | SettingId::ShowStatistics => SettingGroup::ControlsAndDisplay,
        SettingId::MediaInsideTailscale
        | SettingId::BitrateCeiling(_)
        | SettingId::FrameRateCap
        | SettingId::Codec => SettingGroup::Connection,
        SettingId::ShortcutKeys
        | SettingId::SessionWindow
        | SettingId::AudioDelay
        | SettingId::MicNoiseSuppression
        | SettingId::ReconnectFor => SettingGroup::Sessions,
        SettingId::ClipboardSync | SettingId::NameSharing => SettingGroup::ClipboardAndPrivacy,
        SettingId::QualityMode | SettingId::QualityPriority => SettingGroup::Quality,
    }
}

/// The order the page lists its settings in, which every surface shares: the cursor, the
/// keys, the panel and the path, then what is asked of hosts, then the session's own keys,
/// window, sound and reconnect limit, then whether the clipboard syncs, then whether
/// this computer's name is shared, and the default quality last.
pub const ORDER: [SettingId; 19] = [
    SettingId::Pointer,
    SettingId::ModifierSwap,
    SettingId::SystemShortcuts,
    SettingId::ShowStatistics,
    SettingId::MediaInsideTailscale,
    SettingId::BitrateCeiling(BitrateNetwork::Local),
    SettingId::BitrateCeiling(BitrateNetwork::Remote),
    SettingId::BitrateCeiling(BitrateNetwork::Cellular),
    SettingId::FrameRateCap,
    SettingId::Codec,
    SettingId::ShortcutKeys,
    SettingId::SessionWindow,
    SettingId::AudioDelay,
    SettingId::MicNoiseSuppression,
    SettingId::ReconnectFor,
    SettingId::ClipboardSync,
    SettingId::NameSharing,
    SettingId::QualityMode,
    SettingId::QualityPriority,
];

/// How a setting is drawn and what it offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowKind {
    /// A box with a label.
    Switch { is_on: bool },
    /// A header showing the choice, and the list it opens.
    Menu {
        options: Vec<String>,
        selected: Option<usize>,
    },
    /// The choices side by side, each a box of its own, as the pill's popovers draw a choice.
    Radios {
        options: Vec<String>,
        selected: Option<usize>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingRow {
    pub id: SettingId,
    /// None for the pointer, whose two choices name themselves.
    pub title: Option<String>,
    pub note: Option<String>,
    pub kind: RowKind,
}

/// What a control of a row reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    Switch(bool),
    Choice(usize),
}

/// A change to hand to the writer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edit {
    Viewer(SettingsChange),
    DefaultQuality(DefaultQuality),
    /// Whether this computer tells the LAN hosts it joins what it is called.
    NameSharing(bool),
}

/// How a save went, as the writer reports it: the record as saved, or None when it could not
/// be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Saved {
    Viewer(Option<ViewerSettings>),
    DefaultQuality(Option<DefaultQuality>),
    NameSharing(Option<bool>),
}

struct Choice {
    label: String,
    edit: Edit,
    is_current: bool,
}

pub struct SettingsSheet {
    settings: ViewerSettings,
    quality: DefaultQuality,
    /// The name sharing choice read beside the pairing store; None where it cannot be read,
    /// which withholds the name, so the switch shows it off.
    name_sharing: Option<bool>,
    /// What the presenter decodes in hardware, bit (id − 1) for each codec. A page opened
    /// where no presenter has said lists every codec: a session asks for Automatic where
    /// the saved one is not decoded.
    decodable_codecs: u32,
    failure: Option<&'static str>,
    /// Changes handed to the writer that it has not answered.
    pending: u32,
    /// An answer in the changes in flight said that its change was not saved.
    has_failed: bool,
    /// A failed save asked for a read that has not arrived; that read is applied even
    /// when another change has started since.
    is_reload_owed: bool,
}

impl SettingsSheet {
    pub fn new(
        settings: ViewerSettings,
        quality: DefaultQuality,
        name_sharing: Option<bool>,
        decodable_codecs: Option<u32>,
    ) -> SettingsSheet {
        SettingsSheet {
            settings,
            quality,
            name_sharing,
            decodable_codecs: decodable_codecs.unwrap_or(u32::MAX),
            failure: None,
            pending: 0,
            has_failed: false,
            is_reload_owed: false,
        }
    }

    /// What the presenter decodes became known, bit (id − 1) for each codec: the codec menu
    /// offers those from now on. The saved codec is kept as it was saved, and shows as
    /// Automatic while it is not among them, as a session asks for it.
    pub fn set_decodable(&mut self, decodable_codecs: u32) {
        self.decodable_codecs = decodable_codecs;
    }

    /// The sentence that says the last change was not saved.
    pub fn failure(&self) -> Option<&'static str> {
        self.failure
    }

    /// The files were read again: what they hold replaces what the page shows. A failure
    /// stays said until a later change is saved. A read that arrives while changes are in
    /// flight is dropped: it was made before they were saved and would put the page back,
    /// and the last answer replaces the page instead. The one read a failed save asked for is
    /// applied even then, or the page would keep a value that was never saved.
    pub fn reloaded(
        &mut self,
        settings: ViewerSettings,
        quality: DefaultQuality,
        name_sharing: Option<bool>,
    ) {
        let is_owed = std::mem::take(&mut self.is_reload_owed);
        if self.pending > 0 && !is_owed {
            return;
        }
        self.settings = settings;
        self.quality = quality;
        self.name_sharing = name_sharing;
    }

    pub fn rows(&self) -> Vec<SettingRow> {
        ORDER.into_iter().map(|id| self.row(id)).collect()
    }

    fn row(&self, id: SettingId) -> SettingRow {
        let kind = match self.switch_state(id) {
            Some(is_on) => RowKind::Switch { is_on },
            None => {
                let choices = self.choices(id);
                let selected = choices.iter().position(|choice| choice.is_current);
                let options = choices.into_iter().map(|choice| choice.label).collect();
                if id == SettingId::Pointer {
                    RowKind::Radios { options, selected }
                } else {
                    RowKind::Menu { options, selected }
                }
            }
        };
        SettingRow {
            id,
            title: title(id),
            note: note(id, &self.settings, self.decodable_codecs),
            kind,
        }
    }

    fn switch_state(&self, id: SettingId) -> Option<bool> {
        match id {
            SettingId::ModifierSwap => Some(self.settings.modifier_swap),
            SettingId::SystemShortcuts => Some(self.settings.system_shortcuts),
            SettingId::ShowStatistics => Some(self.settings.show_statistics),
            SettingId::MediaInsideTailscale => Some(self.settings.media_inside_tailscale),
            SettingId::NameSharing => Some(self.name_sharing.unwrap_or(false)),
            SettingId::ClipboardSync => Some(self.settings.clipboard_sync),
            SettingId::MicNoiseSuppression => Some(self.settings.mic_noise_suppression),
            _ => None,
        }
    }

    /// The choices of a setting that offers a list, in the order they are shown, each with
    /// the change it makes.
    fn choices(&self, id: SettingId) -> Vec<Choice> {
        let settings = &self.settings;
        let viewer = |label: String, change: SettingsChange, is_current: bool| Choice {
            label,
            edit: Edit::Viewer(change),
            is_current,
        };
        match id {
            SettingId::Pointer => [
                (CursorMode::Local, PillCommand::LocalPointer),
                (CursorMode::Remote, PillCommand::RemotePointer),
            ]
            .into_iter()
            .map(|(mode, command)| {
                let label = words::visible_text(&pill_command_label(command, false)).to_owned();
                viewer(
                    label,
                    SettingsChange::CursorMode(mode),
                    mode == settings.cursor_mode,
                )
            })
            .collect(),
            SettingId::BitrateCeiling(network) => {
                let saved = ceiling_of(settings, network);
                bitrate_ceiling_choices(network, saved)
                    .into_iter()
                    .map(|kbps| {
                        viewer(
                            ceiling_label(kbps),
                            SettingsChange::BitrateCeiling(network, kbps),
                            kbps == saved,
                        )
                    })
                    .collect()
            }
            SettingId::FrameRateCap => frame_rate_caps()
                .into_iter()
                .map(|cap| {
                    viewer(
                        frame_rate_cap_label(cap),
                        SettingsChange::FrameRateCap(cap),
                        cap == settings.frame_rate_cap,
                    )
                })
                .collect(),
            SettingId::Codec => {
                // The codec shown is the one a session asks for.
                let asked = decodable_codec(settings.codec, self.decodable_codecs);
                codec_choices(self.decodable_codecs)
                    .into_iter()
                    .map(|codec| {
                        viewer(
                            codec_label(codec),
                            SettingsChange::Codec(codec),
                            codec == asked,
                        )
                    })
                    .collect()
            }
            SettingId::ShortcutKeys => shortcut_keys_choices()
                .into_iter()
                .map(|keys| {
                    viewer(
                        shortcut_keys_label(keys),
                        SettingsChange::ShortcutKeys(keys),
                        keys == settings.shortcut_keys,
                    )
                })
                .collect(),
            SettingId::SessionWindow => session_window_choices()
                .into_iter()
                .map(|window| {
                    viewer(
                        session_window_label(window),
                        SettingsChange::SessionWindow(window),
                        window == settings.session_window,
                    )
                })
                .collect(),
            SettingId::AudioDelay => audio_delay_choices()
                .into_iter()
                .map(|delay| {
                    viewer(
                        audio_delay_label(delay),
                        SettingsChange::AudioDelay(delay),
                        delay == settings.audio_delay,
                    )
                })
                .collect(),
            SettingId::ReconnectFor => reconnect_choices()
                .into_iter()
                .map(|secs| {
                    viewer(
                        reconnect_label(secs),
                        SettingsChange::ReconnectFor(secs),
                        secs == settings.reconnect_for_secs,
                    )
                })
                .collect(),
            SettingId::QualityMode => [
                (QualityMode::Auto, words::MODE_AUTO),
                (QualityMode::Manual, words::MODE_MANUAL),
            ]
            .into_iter()
            .map(|(mode, label)| Choice {
                label: label.to_owned(),
                edit: Edit::DefaultQuality(DefaultQuality {
                    mode,
                    ..self.quality
                }),
                is_current: mode == self.quality.mode,
            })
            .collect(),
            SettingId::QualityPriority => (0..=PRIORITY_STOPS)
                .map(|priority| Choice {
                    label: priority_word(priority).to_owned(),
                    edit: Edit::DefaultQuality(DefaultQuality {
                        priority,
                        ..self.quality
                    }),
                    is_current: priority == self.quality.priority.min(PRIORITY_STOPS),
                })
                .collect(),
            SettingId::ModifierSwap
            | SettingId::SystemShortcuts
            | SettingId::ShowStatistics
            | SettingId::MediaInsideTailscale
            | SettingId::MicNoiseSuppression
            | SettingId::ClipboardSync
            | SettingId::NameSharing => Vec::new(),
        }
    }

    /// A control of a row was used. The page shows the change at once; the change to save,
    /// or None where the control chose what was already chosen or names nothing.
    pub fn pick(&mut self, id: SettingId, pick: Pick) -> Option<Edit> {
        let edit = match pick {
            Pick::Switch(is_on) => self.switch_edit(id, is_on)?,
            Pick::Choice(index) => self.choices(id).into_iter().nth(index)?.edit,
        };
        let shown = |sheet: &Self| (sheet.settings, sheet.quality, sheet.switch_state(id));
        let before = shown(self);
        match edit {
            Edit::Viewer(change) => self.settings = change.applied(self.settings),
            Edit::DefaultQuality(quality) => self.quality = quality,
            Edit::NameSharing(is_on) => self.name_sharing = Some(is_on),
        }
        if before == shown(self) {
            return None;
        }
        self.pending += 1;
        Some(edit)
    }

    fn switch_edit(&self, id: SettingId, is_on: bool) -> Option<Edit> {
        self.switch_state(id)?;
        let change = match id {
            SettingId::NameSharing => return Some(Edit::NameSharing(is_on)),
            SettingId::ModifierSwap => SettingsChange::ModifierSwap(is_on),
            SettingId::SystemShortcuts => SettingsChange::SystemShortcuts(is_on),
            SettingId::ShowStatistics => SettingsChange::ShowStatistics(is_on),
            SettingId::MicNoiseSuppression => SettingsChange::MicNoiseSuppression(is_on),
            SettingId::ClipboardSync => SettingsChange::ClipboardSync(is_on),
            SettingId::MediaInsideTailscale => SettingsChange::MediaInsideTailscale(is_on),
            _ => return None,
        };
        Some(Edit::Viewer(change))
    }

    /// The writer answered one change. True when the page should read the files again,
    /// because a change was not saved and the page shows what the file does not hold.
    pub fn saved(&mut self, answer: Saved) -> bool {
        self.pending = self.pending.saturating_sub(1);
        let is_saved = match answer {
            Saved::Viewer(record) => record.is_some(),
            Saved::DefaultQuality(quality) => quality.is_some(),
            Saved::NameSharing(is_on) => is_on.is_some(),
        };
        self.has_failed |= !is_saved;
        if self.pending > 0 {
            return false;
        }
        match answer {
            Saved::Viewer(Some(record)) => self.settings = record,
            Saved::DefaultQuality(Some(quality)) => self.quality = quality,
            Saved::NameSharing(Some(is_on)) => self.name_sharing = Some(is_on),
            Saved::Viewer(None) | Saved::DefaultQuality(None) | Saved::NameSharing(None) => {}
        }
        let should_reload = std::mem::take(&mut self.has_failed);
        self.is_reload_owed |= should_reload;
        self.failure = should_reload.then_some(words::SETTINGS_NOT_SAVED);
        should_reload
    }
}

fn title(id: SettingId) -> Option<String> {
    let command = |command| words::visible_text(&pill_command_label(command, false)).to_owned();
    Some(match id {
        SettingId::Pointer => words::POINTER.to_owned(),
        SettingId::ModifierSwap => command(PillCommand::ModifierSwap),
        SettingId::ShowStatistics => command(PillCommand::ShowStatistics),
        SettingId::MediaInsideTailscale => command(PillCommand::KeepMediaInsideTailscale),
        SettingId::SystemShortcuts => words::SYSTEM_SHORTCUTS.to_owned(),
        SettingId::BitrateCeiling(network) => bitrate_network_label(network),
        SettingId::FrameRateCap => words::FRAME_RATE_CAP.to_owned(),
        SettingId::Codec => words::CODEC.to_owned(),
        SettingId::ShortcutKeys => words::SHORTCUT_KEYS.to_owned(),
        SettingId::SessionWindow => words::SESSION_WINDOW.to_owned(),
        SettingId::AudioDelay => words::AUDIO_DELAY.to_owned(),
        SettingId::MicNoiseSuppression => words::MIC_NOISE_SUPPRESSION.to_owned(),
        SettingId::ReconnectFor => words::RECONNECT_FOR.to_owned(),
        SettingId::ClipboardSync => words::CLIPBOARD_SYNC.to_owned(),
        SettingId::NameSharing => words::NAME_SHARING.to_owned(),
        SettingId::QualityMode => words::DEFAULT_QUALITY.to_owned(),
        SettingId::QualityPriority => words::QUALITY_PRIORITY.to_owned(),
    })
}

/// The note under a row.
fn note(id: SettingId, settings: &ViewerSettings, decodable: u32) -> Option<String> {
    let note = match id {
        SettingId::SystemShortcuts => words::SYSTEM_SHORTCUTS_NOTE,
        SettingId::BitrateCeiling(network) => return Some(bitrate_network_note(network)),
        SettingId::FrameRateCap => words::FRAME_RATE_CAP_NOTE,
        SettingId::Codec => return Some(codec_note(settings.codec, decodable)),
        SettingId::ShortcutKeys => words::SHORTCUT_KEYS_NOTE,
        SettingId::SessionWindow => words::SESSION_WINDOW_NOTE,
        SettingId::AudioDelay => words::AUDIO_DELAY_NOTE,
        SettingId::MicNoiseSuppression => words::MIC_NOISE_SUPPRESSION_NOTE,
        SettingId::ReconnectFor => words::RECONNECT_FOR_NOTE,
        SettingId::ClipboardSync => words::CLIPBOARD_SYNC_NOTE,
        SettingId::NameSharing => words::NAME_SHARING_NOTE,
        SettingId::QualityMode => words::DEFAULT_QUALITY_NOTE,
        _ => return None,
    };
    Some(note.to_owned())
}

/// The ceiling saved for `network`, in kilobits a second.
fn ceiling_of(settings: &ViewerSettings, network: BitrateNetwork) -> u32 {
    match network {
        BitrateNetwork::Local => settings.bitrate_ceiling_local_kbps,
        BitrateNetwork::Remote => settings.bitrate_ceiling_remote_kbps,
        BitrateNetwork::Cellular => settings.bitrate_ceiling_cellular_kbps,
    }
}

fn ceiling_label(kbps: u32) -> String {
    if kbps == 0 {
        words::BITRATE_CEILING_HOSTS_OWN.to_owned()
    } else {
        words::quality_mbps(kbps)
    }
}

fn priority_word(priority: u8) -> &'static str {
    match priority {
        0 => words::PRIORITY_PERFORMANCE,
        1 => words::PRIORITY_LEANING_PERFORMANCE,
        2 => words::PRIORITY_BALANCED,
        3 => words::PRIORITY_LEANING_QUALITY,
        _ => words::PRIORITY_QUALITY,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_viewer_core::facade::{AudioDelay, SessionOpening, ShortcutKeys, VideoCodec};

    fn record() -> ViewerSettings {
        ViewerSettings {
            cursor_mode: CursorMode::Remote,
            modifier_swap: true,
            system_shortcuts: false,
            media_inside_tailscale: true,
            show_statistics: false,
            window_width: 1280,
            window_height: 800,
            pill_anchor: 5000,
            bitrate_ceiling_local_kbps: 750_000,
            bitrate_ceiling_remote_kbps: 75_000,
            bitrate_ceiling_cellular_kbps: 8_000,
            frame_rate_cap: 60,
            codec: Some(VideoCodec::Av1),
            shortcut_keys: ShortcutKeys::ControlShift,
            session_window: SessionOpening::Fullscreen,
            audio_delay: AudioDelay::Lowest,
            reconnect_for_secs: 0,
            clipboard_sync: false,
            guest_direct_p2p: false,
            mic_noise_suppression: true,
        }
    }

    const QUALITY: DefaultQuality = DefaultQuality {
        mode: QualityMode::Manual,
        priority: 2,
    };

    /// Automatic, HEVC and H.264 are decoded; AV1 is not.
    fn sheet() -> SettingsSheet {
        SettingsSheet::new(record(), QUALITY, Some(true), Some(0b011))
    }

    fn row(sheet: &SettingsSheet, id: SettingId) -> SettingRow {
        sheet.rows().into_iter().find(|row| row.id == id).unwrap()
    }

    fn selected(sheet: &SettingsSheet, id: SettingId) -> Option<String> {
        match row(sheet, id).kind {
            RowKind::Menu { options, selected } | RowKind::Radios { options, selected } => {
                selected.map(|index| options[index].clone())
            }
            RowKind::Switch { .. } => None,
        }
    }

    /// Every setting the apps have is on the page, in the macOS app's order, each showing
    /// what the record holds: a ceiling saved from the terminal that is no stop is offered
    /// and marked, and a saved codec the presenter does not decode shows as Automatic.
    #[test]
    fn the_rows_show_what_the_record_holds_in_the_apps_order() {
        let sheet = sheet();
        let rows = sheet.rows();
        assert_eq!(
            rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            ORDER.to_vec()
        );
        // Each group's settings stand together, the groups in their order, so that the page
        // says each heading once.
        let mut groups: Vec<SettingGroup> = rows.iter().map(|row| group(row.id)).collect();
        groups.dedup();
        assert_eq!(
            groups,
            [
                SettingGroup::ControlsAndDisplay,
                SettingGroup::Connection,
                SettingGroup::Sessions,
                SettingGroup::ClipboardAndPrivacy,
                SettingGroup::Quality,
            ]
        );
        assert_eq!(
            row(&sheet, SettingId::ModifierSwap).kind,
            RowKind::Switch { is_on: true }
        );
        assert_eq!(
            row(&sheet, SettingId::SystemShortcuts).kind,
            RowKind::Switch { is_on: false }
        );
        assert_eq!(
            row(&sheet, SettingId::NameSharing).kind,
            RowKind::Switch { is_on: true }
        );
        assert_eq!(
            row(&sheet, SettingId::MicNoiseSuppression).kind,
            RowKind::Switch { is_on: true }
        );
        let expected = [
            (SettingId::Pointer, "Remote pointer"),
            (SettingId::BitrateCeiling(BitrateNetwork::Local), "750 Mbps"),
            (SettingId::BitrateCeiling(BitrateNetwork::Remote), "75 Mbps"),
            (
                SettingId::BitrateCeiling(BitrateNetwork::Cellular),
                "8 Mbps",
            ),
            (SettingId::FrameRateCap, "60 fps"),
            (SettingId::Codec, "Automatic"),
            (SettingId::ShortcutKeys, "Control + Shift"),
            (SettingId::SessionWindow, "Fullscreen"),
            (SettingId::AudioDelay, "Lowest"),
            (SettingId::ReconnectFor, "Until the window is closed"),
            (SettingId::QualityMode, "Manual"),
            (SettingId::QualityPriority, "Balanced"),
        ];
        for (id, label) in expected {
            assert_eq!(selected(&sheet, id).as_deref(), Some(label), "{id:?}");
        }
        let remote = SettingId::BitrateCeiling(BitrateNetwork::Remote);
        let RowKind::Menu { options, .. } = row(&sheet, remote).kind else {
            panic!("the ceiling is a menu");
        };
        assert_eq!(options.first().map(String::as_str), Some("Host's own"));
        assert_eq!(options[7], "75 Mbps", "a saved ceiling between two stops");
        assert_eq!(options.last().map(String::as_str), Some("1 Gbps"));
        assert_eq!(options.len(), 15);
        let RowKind::Menu { options, .. } = row(&sheet, SettingId::Codec).kind else {
            panic!("the codec is a menu");
        };
        assert_eq!(options, ["Automatic", "HEVC", "H.264"]);
    }

    /// A choice is shown at once and is the one change to save: its field and no other, or
    /// the default quality with the part that did not change kept. Choosing what is
    /// chosen saves nothing, and neither does an index that names no choice.
    #[test]
    fn a_choice_is_one_change_and_choosing_what_is_chosen_saves_nothing() {
        let mut sheet = sheet();
        assert_eq!(
            sheet.pick(SettingId::ShortcutKeys, Pick::Choice(3)),
            Some(Edit::Viewer(SettingsChange::ShortcutKeys(
                ShortcutKeys::AltShift
            )))
        );
        assert_eq!(
            selected(&sheet, SettingId::ShortcutKeys).as_deref(),
            Some("Alt + Shift")
        );
        assert_eq!(
            sheet.pick(SettingId::ModifierSwap, Pick::Switch(false)),
            Some(Edit::Viewer(SettingsChange::ModifierSwap(false)))
        );
        assert_eq!(
            sheet.pick(SettingId::QualityMode, Pick::Choice(0)),
            Some(Edit::DefaultQuality(DefaultQuality {
                mode: QualityMode::Auto,
                priority: 2
            }))
        );
        assert_eq!(
            sheet.pick(SettingId::QualityPriority, Pick::Choice(4)),
            Some(Edit::DefaultQuality(DefaultQuality {
                mode: QualityMode::Auto,
                priority: 4
            }))
        );
        assert_eq!(
            sheet.pick(SettingId::Pointer, Pick::Choice(1)),
            None,
            "already chosen"
        );
        assert_eq!(sheet.pick(SettingId::Pointer, Pick::Choice(2)), None);
        assert_eq!(sheet.pick(SettingId::Codec, Pick::Switch(true)), None);
    }

    /// Changes in flight are answered one after another. An early answer lacks the later
    /// choice, so only the last replaces what is shown; a change that was not saved says so
    /// and asks for the files to be read again, and the next saved change clears it.
    #[test]
    fn only_the_last_answer_replaces_the_page_and_a_failed_save_is_said_until_a_later_one() {
        let mut sheet = sheet();
        sheet
            .pick(SettingId::ShowStatistics, Pick::Switch(true))
            .unwrap();
        sheet.pick(SettingId::AudioDelay, Pick::Choice(2)).unwrap();
        let early = ViewerSettings {
            show_statistics: true,
            ..record()
        };
        let last = ViewerSettings {
            audio_delay: AudioDelay::Smoothest,
            ..early
        };
        assert!(!sheet.saved(Saved::Viewer(Some(early))));
        assert_eq!(
            selected(&sheet, SettingId::AudioDelay).as_deref(),
            Some("Smoothest"),
            "the early answer does not put the page back"
        );
        assert!(!sheet.saved(Saved::Viewer(Some(last))));
        assert_eq!(sheet.failure(), None);

        sheet
            .pick(SettingId::QualityPriority, Pick::Choice(0))
            .unwrap();
        assert!(sheet.saved(Saved::DefaultQuality(None)));
        assert_eq!(
            sheet.failure(),
            Some("The viewer settings could not be saved.")
        );
        sheet.reloaded(last, QUALITY, Some(true));
        assert_eq!(
            selected(&sheet, SettingId::QualityPriority).as_deref(),
            Some("Balanced"),
            "the page shows what the file holds"
        );
        assert!(sheet.failure().is_some(), "still said after the reload");

        sheet
            .pick(SettingId::ReconnectFor, Pick::Choice(0))
            .unwrap();
        assert!(!sheet.saved(Saved::Viewer(Some(ViewerSettings {
            reconnect_for_secs: 30,
            ..last
        }))));
        assert_eq!(sheet.failure(), None);
    }

    /// The read a failed save asks for may arrive after another change has started. It is
    /// still applied: dropped, the page would keep showing a value that was never saved,
    /// with no failure said for it.
    #[test]
    fn the_read_a_failed_save_asked_for_is_applied_though_another_change_is_in_flight() {
        let mut sheet = sheet();
        sheet
            .pick(SettingId::QualityPriority, Pick::Choice(0))
            .unwrap();
        assert!(sheet.saved(Saved::DefaultQuality(None)));
        sheet
            .pick(SettingId::ShowStatistics, Pick::Switch(true))
            .unwrap();
        sheet.reloaded(record(), QUALITY, Some(true));
        assert_eq!(
            selected(&sheet, SettingId::QualityPriority).as_deref(),
            Some("Balanced"),
            "the page shows what the file holds"
        );
    }

    /// A read of the files that arrives while a change is in flight was made before it was
    /// saved, so it does not put the page back; and the last answer, a default quality as
    /// much as a viewer record, is what the page shows once nothing is in flight.
    #[test]
    fn a_read_during_a_save_is_dropped_and_the_last_quality_answer_is_shown() {
        let mut sheet = sheet();
        sheet
            .pick(SettingId::QualityPriority, Pick::Choice(4))
            .unwrap();
        sheet.reloaded(record(), QUALITY, Some(true));
        assert_eq!(
            selected(&sheet, SettingId::QualityPriority).as_deref(),
            Some("Quality"),
            "a read made before the save does not put the page back"
        );
        let saved = DefaultQuality {
            mode: QualityMode::Auto,
            priority: 4,
        };
        assert!(!sheet.saved(Saved::DefaultQuality(Some(saved))));
        assert_eq!(
            selected(&sheet, SettingId::QualityMode).as_deref(),
            Some("Auto")
        );
        assert_eq!(
            selected(&sheet, SettingId::QualityPriority).as_deref(),
            Some("Quality")
        );
        // With nothing in flight a read replaces the page again.
        sheet.reloaded(record(), QUALITY, Some(true));
        assert_eq!(
            selected(&sheet, SettingId::QualityPriority).as_deref(),
            Some("Balanced")
        );
    }

    /// Sync clipboard is one switch that shows the saved choice and saves its own field.
    #[test]
    fn sync_clipboard_is_a_switch_that_saves_its_own_field() {
        let mut sheet = sheet();
        let shown = row(&sheet, SettingId::ClipboardSync);
        assert_eq!(shown.kind, RowKind::Switch { is_on: false });
        assert_eq!(shown.title.as_deref(), Some("Sync clipboard"));
        assert!(shown.note.is_some());
        assert_eq!(
            sheet.pick(SettingId::ClipboardSync, Pick::Switch(true)),
            Some(Edit::Viewer(SettingsChange::ClipboardSync(true)))
        );
        assert_eq!(
            row(&sheet, SettingId::ClipboardSync).kind,
            RowKind::Switch { is_on: true }
        );
        let noise = row(&sheet, SettingId::MicNoiseSuppression);
        assert_eq!(noise.kind, RowKind::Switch { is_on: true });
        assert_eq!(noise.title.as_deref(), Some(words::MIC_NOISE_SUPPRESSION));
        assert!(noise.note.is_some());
        assert_eq!(
            sheet.pick(SettingId::MicNoiseSuppression, Pick::Switch(false)),
            Some(Edit::Viewer(SettingsChange::MicNoiseSuppression(false)))
        );
        assert_eq!(
            row(&sheet, SettingId::MicNoiseSuppression).kind,
            RowKind::Switch { is_on: false }
        );
    }

    /// Name sharing sits after the reconnect limit and before the default quality, as on
    /// every surface. It shows the choice read beside the pairing store, off where that
    /// cannot be read (the name is then withheld); a switch is its own change to save, and
    /// the answer, or a later read, is what it shows.
    #[test]
    fn name_sharing_sits_before_the_default_quality_and_is_its_own_change() {
        let at = |id| ORDER.iter().position(|row| *row == id).unwrap();
        assert_eq!(
            at(SettingId::ClipboardSync),
            at(SettingId::ReconnectFor) + 1
        );
        assert_eq!(at(SettingId::NameSharing), at(SettingId::ClipboardSync) + 1);
        assert_eq!(at(SettingId::QualityMode), at(SettingId::NameSharing) + 1);

        let mut sheet = SettingsSheet::new(record(), QUALITY, None, Some(0b011));
        let shown = row(&sheet, SettingId::NameSharing);
        assert_eq!(shown.kind, RowKind::Switch { is_on: false });
        assert_eq!(shown.title.as_deref(), Some("Share this computer's name"));
        assert!(shown.note.is_some());

        assert_eq!(
            sheet.pick(SettingId::NameSharing, Pick::Switch(true)),
            Some(Edit::NameSharing(true))
        );
        assert_eq!(
            row(&sheet, SettingId::NameSharing).kind,
            RowKind::Switch { is_on: true }
        );
        assert!(!sheet.saved(Saved::NameSharing(Some(true))));
        assert_eq!(sheet.pick(SettingId::NameSharing, Pick::Switch(true)), None);

        sheet
            .pick(SettingId::NameSharing, Pick::Switch(false))
            .unwrap();
        assert!(
            sheet.saved(Saved::NameSharing(None)),
            "a failure reads again"
        );
        sheet.reloaded(record(), QUALITY, Some(true));
        assert_eq!(
            row(&sheet, SettingId::NameSharing).kind,
            RowKind::Switch { is_on: true }
        );
    }

    /// The codecs can become known after the page is drawn (when they come from the
    /// bundled `rdx`, which is asked after the page is drawn): the menu widens to them, or narrows again, and the codec saved stays
    /// what was saved, shown as Automatic only while it is not decoded.
    #[test]
    fn the_codec_menu_follows_what_becomes_decodable_and_keeps_the_saved_codec() {
        let codec_menu = |sheet: &SettingsSheet| match row(sheet, SettingId::Codec).kind {
            RowKind::Menu { options, .. } => options,
            other => panic!("{other:?}"),
        };
        // H.264 alone at first: the saved AV1 shows as Automatic.
        let mut sheet = SettingsSheet::new(record(), QUALITY, Some(true), Some(0b001));
        assert_eq!(codec_menu(&sheet), ["Automatic", "H.264"]);
        assert_eq!(
            selected(&sheet, SettingId::Codec).as_deref(),
            Some("Automatic")
        );

        sheet.set_decodable(0b111);
        let options = codec_menu(&sheet);
        assert!(options.iter().any(|option| option == "AV1"), "{options:?}");
        assert!(options.iter().any(|option| option == "HEVC"), "{options:?}");
        assert_eq!(selected(&sheet, SettingId::Codec).as_deref(), Some("AV1"));

        sheet.set_decodable(0b001);
        assert_eq!(codec_menu(&sheet), ["Automatic", "H.264"]);
        assert_eq!(
            selected(&sheet, SettingId::Codec).as_deref(),
            Some("Automatic")
        );
        sheet.set_decodable(0b111);
        assert_eq!(
            selected(&sheet, SettingId::Codec).as_deref(),
            Some("AV1"),
            "narrowing did not change what is saved"
        );
    }
}
