//! What the viewer-settings controller holds, apart from GPUI and its threads: whether the
//! settings folder was found, the shared sheet once the files were first read, and the codecs
//! it offers, which arrive in either order. Until `rdx` says which codecs this computer decodes
//! the sheet offers H.264 alone, never every codec.

use crate::settings::viewer::{Press, Shown, Source};
use rdx_app_chrome::settings_sheet::{Edit, Pick, RowKind, Saved, SettingsSheet};
use rdx_control::app_bridge::{Answer, Fault};
use rdx_viewer_core::facade::{DefaultQuality, ViewerSettings};

/// Bit 0, H.264, which every presenter decodes.
const H264: u32 = 1;

/// What one read of the files found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Read {
    pub settings: ViewerSettings,
    pub quality: DefaultQuality,
    pub name_sharing: Option<bool>,
}

/// Whether the settings folder is known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Folder {
    Finding,
    Missing,
    Found,
}

pub struct Slot {
    folder: Folder,
    sheet: Option<SettingsSheet>,
    /// What the codec menu offers, bit (id − 1) for each codec.
    decodable: u32,
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            folder: Folder::Finding,
            sheet: None,
            decodable: H264,
        }
    }
}

impl Slot {
    /// The writer looked for the settings folder.
    pub fn found(&mut self, is_found: bool) {
        self.folder = if is_found {
            Folder::Found
        } else {
            Folder::Missing
        };
    }

    /// The files were read: the first read builds the sheet with the codecs known so far, a
    /// later one is handed to it.
    pub fn read(&mut self, read: Read) {
        let Read {
            settings,
            quality,
            name_sharing,
        } = read;
        match self.sheet.as_mut() {
            Some(sheet) => sheet.reloaded(settings, quality, name_sharing),
            None => {
                self.sheet = Some(SettingsSheet::new(
                    settings,
                    quality,
                    name_sharing,
                    Some(self.decodable),
                ));
            }
        }
    }

    /// The writer answered a save. True where the files are to be read again.
    pub fn saved(&mut self, saved: Saved) -> bool {
        self.sheet.as_mut().is_some_and(|sheet| sheet.saved(saved))
    }

    /// `rdx` answered which codecs this computer decodes, or did not: any other answer offers
    /// H.264 alone.
    pub fn answered(&mut self, answer: Result<Answer, Fault>) {
        self.decodable = match answer {
            Ok(Answer::DecodableCodecs { decodable }) => decodable | H264,
            _ => H264,
        };
        if let Some(sheet) = self.sheet.as_mut() {
            sheet.set_decodable(self.decodable);
        }
    }

    /// A press, made only where the sheet's row still draws what it was drawn against; the
    /// change to save, if it makes one.
    pub fn press(&mut self, press: &Press) -> Option<Edit> {
        if self.folder != Folder::Found {
            return None;
        }
        let sheet = self.sheet.as_mut()?;
        let (id, pick, label) = match press {
            Press::Choice { id, index, label } => (*id, Pick::Choice(*index), Some(label)),
            Press::Switch { id, is_on } => (*id, Pick::Switch(*is_on), None),
        };
        let row = sheet.rows().into_iter().find(|row| row.id == id)?;
        let is_as_drawn = match (row.kind, pick, label) {
            (RowKind::Switch { .. }, Pick::Switch(_), None) => true,
            (
                RowKind::Menu { options, .. } | RowKind::Radios { options, .. },
                Pick::Choice(index),
                Some(label),
            ) => options.get(index) == Some(label),
            _ => false,
        };
        if !is_as_drawn {
            return None;
        }
        sheet.pick(id, pick)
    }

    pub fn shown(&self) -> Shown {
        let source = match (self.folder, &self.sheet) {
            (Folder::Missing, _) => Source::Missing,
            (Folder::Found, Some(sheet)) => Source::Read(sheet),
            (Folder::Finding | Folder::Found, _) => Source::Waiting,
        };
        Shown::of(source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::viewer::RowControl;
    use rdx_app_chrome::settings_sheet::SettingId;
    use rdx_control::app_bridge::Answer;
    use rdx_viewer_core::facade::{BitrateNetwork, QualityMode, VideoCodec, codec_label};

    const LOCAL: SettingId = SettingId::BitrateCeiling(BitrateNetwork::Local);

    fn read() -> Read {
        Read {
            settings: rdx_app_chrome::settings::saved(None),
            quality: DefaultQuality {
                mode: QualityMode::Manual,
                priority: 2,
            },
            name_sharing: Some(false),
        }
    }

    fn found() -> Slot {
        let mut slot = Slot::default();
        slot.found(true);
        slot
    }

    fn control(slot: &Slot, id: SettingId) -> RowControl {
        let shown = slot.shown();
        shown
            .groups()
            .iter()
            .flat_map(|group| &group.rows)
            .find(|row| row.id == id)
            .map(|row| row.control.clone())
            .expect("drawn")
    }

    fn options(slot: &Slot, id: SettingId) -> Vec<String> {
        match control(slot, id) {
            RowControl::Choices { options, .. } => options,
            RowControl::Switch { .. } => panic!("a switch"),
        }
    }

    fn hevc() -> Result<Answer, Fault> {
        Ok(Answer::DecodableCodecs { decodable: 0b010 })
    }

    fn offers_hevc(slot: &Slot) -> bool {
        options(slot, SettingId::Codec).contains(&codec_label(Some(VideoCodec::Hevc)))
    }

    fn choice(slot: &Slot, id: SettingId, index: usize) -> Press {
        Press::Choice {
            id,
            index,
            label: options(slot, id)[index].clone(),
        }
    }

    /// Nothing is drawn until the folder is found and the files read; with no folder the
    /// groups are the one sentence, whatever is read or pressed after.
    #[test]
    fn the_rows_wait_for_the_first_read_and_a_missing_folder_draws_none() {
        let mut slot = found();
        assert_eq!(slot.shown(), Shown::Waiting);
        slot.read(read());
        assert!(!slot.shown().groups().is_empty());

        let mut missing = Slot::default();
        missing.found(false);
        assert_eq!(missing.shown(), Shown::Unavailable);
        let press = Press::Switch {
            id: SettingId::ModifierSwap,
            is_on: true,
        };
        assert_eq!(missing.press(&press), None);
    }

    /// The sheet stands at the first read with the codecs known so far: H.264 alone until `rdx`
    /// answers, the answer widening it after, and a read after the answer offering it from the
    /// start; a later read keeps it. H.264 is offered whatever the answer leaves out.
    #[test]
    fn the_codecs_widen_the_menu_in_either_order() {
        let mut first_read = found();
        first_read.read(read());
        assert_eq!(options(&first_read, SettingId::Codec).len(), 2);
        assert!(!offers_hevc(&first_read));
        first_read.answered(hevc());
        assert!(offers_hevc(&first_read));
        assert!(
            options(&first_read, SettingId::Codec).contains(&codec_label(Some(VideoCodec::H264)))
        );
        first_read.read(read());
        assert!(offers_hevc(&first_read));

        let mut first_answer = found();
        first_answer.answered(hevc());
        first_answer.read(read());
        assert!(offers_hevc(&first_answer));
    }

    /// An answer that is not the codecs, or that names none, offers H.264 alone: never every
    /// codec, which a presenter that cannot decode one would be asked for.
    #[test]
    fn any_other_answer_offers_h264_alone() {
        for answer in [
            Err(Fault::Failed),
            Ok(Answer::Refused {
                sentence: "No.".to_owned(),
            }),
            Ok(Answer::Hosting { fault: None }),
            Ok(Answer::DecodableCodecs { decodable: 0 }),
        ] {
            let mut slot = found();
            slot.answered(hevc());
            slot.read(read());
            slot.answered(answer.clone());
            assert_eq!(options(&slot, SettingId::Codec).len(), 2, "{answer:?}");
        }
    }

    /// A press is made only against the row it was drawn from: a ceiling saved between two stops
    /// is an item of its own, gone once the files hold a stop, so the place of a later item
    /// names another ceiling and its press is dropped; a switch's press on a radio group, or a
    /// choice's on a switch, is dropped too. The press drawn against the current row is made.
    #[test]
    fn a_press_drawn_against_a_menu_that_changed_is_dropped() {
        let between = Read {
            settings: rdx_viewer_core::facade::ViewerSettings {
                bitrate_ceiling_local_kbps: 600_000,
                ..read().settings
            },
            ..read()
        };
        let mut slot = found();
        slot.read(between);
        let wide = options(&slot, LOCAL);
        // The ceiling after the one between stops: its place names the next one once that goes.
        let after = wide.len() - 2;
        let stale = choice(&slot, LOCAL, after);
        slot.read(read());
        let narrow = options(&slot, LOCAL);
        assert_eq!(narrow.len(), wide.len() - 1);
        assert_ne!(narrow[after], wide[after]);
        assert_eq!(slot.press(&stale), None);
        // The host's own (the first) is the saved one; the next is a change.
        assert!(slot.press(&choice(&slot, LOCAL, 1)).is_some());

        let on_a_menu = Press::Switch {
            id: SettingId::Codec,
            is_on: true,
        };
        assert_eq!(slot.press(&on_a_menu), None);
        let on_a_switch = Press::Choice {
            id: SettingId::ModifierSwap,
            index: 0,
            label: String::new(),
        };
        assert_eq!(slot.press(&on_a_switch), None);
        let switch = Press::Switch {
            id: SettingId::ModifierSwap,
            is_on: true,
        };
        assert!(slot.press(&switch).is_some());
        assert_eq!(
            control(&slot, SettingId::ModifierSwap),
            RowControl::Switch { is_on: true },
            "shown at once"
        );
    }

    /// A change that was not saved asks for the files to be read again; that read is shown, so
    /// the page shows what is saved under the sentence that says the change was not.
    #[test]
    fn a_failed_save_reads_the_files_again_and_shows_what_is_saved() {
        let mut slot = found();
        slot.read(read());
        let switch = Press::Switch {
            id: SettingId::ModifierSwap,
            is_on: true,
        };
        assert!(slot.press(&switch).is_some());
        assert!(slot.saved(Saved::Viewer(None)), "read again");
        slot.read(read());
        assert_eq!(
            control(&slot, SettingId::ModifierSwap),
            RowControl::Switch { is_on: false }
        );
        let Shown::Read { failure, .. } = slot.shown() else {
            panic!("read");
        };
        assert_eq!(failure, Some(rdx_words::app::SETTINGS_NOT_SAVED));
    }

    /// Bit 4 (`1 << 4`, wire codec id 5) advertises hardware HEVC 4:4:4 decode: the Settings
    /// codec menu must offer `Hevc444` and keep a saved `Hevc444` selection without downgrading
    /// to Automatic.
    #[test]
    fn hevc_444_bit_widens_the_codec_menu_and_keeps_hevc444_selected() {
        const HEVC_444_BIT: u32 = 1 << 4;
        let hevc444_label = codec_label(Some(VideoCodec::Hevc444));
        let mut saved_hevc444 = read();
        saved_hevc444.settings.codec = Some(VideoCodec::Hevc444);

        let mut slot = found();
        slot.answered(Ok(Answer::DecodableCodecs {
            decodable: H264 | HEVC_444_BIT,
        }));
        slot.read(saved_hevc444);
        let RowControl::Choices { options, selected } = control(&slot, SettingId::Codec) else {
            panic!("codec choices");
        };
        assert!(
            options.contains(&hevc444_label),
            "HEVC 4:4:4 offered: {options:?}"
        );
        assert_eq!(
            selected.and_then(|index| options.get(index)),
            Some(&hevc444_label),
            "saved HEVC 4:4:4 must not downgrade to Automatic"
        );
    }
}
