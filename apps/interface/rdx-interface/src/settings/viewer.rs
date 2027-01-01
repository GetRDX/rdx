//! What the Settings page draws of the viewer's settings, decided apart from GPUI: the rows of
//! the shared sheet ([`rdx_app_chrome::settings_sheet::SettingsSheet`]) in its order and groups,
//! each a switch or one radio group, and the keyboard's rules for them. The interface edits
//! these settings for the viewer it starts; it does not own them, and nothing here decides a
//! row, a word, a choice or a note: the sheet does.

use rdx_app_chrome::settings_sheet::{self, RowKind, SettingGroup, SettingId, SettingsSheet};

/// What there is to draw from.
pub enum Source<'a> {
    /// The settings folder is being found, or the files were not read yet.
    Waiting,
    /// This copy keeps no settings folder (it runs under `RDX_STATE_DIR`, or the folder could
    /// not be found): nothing can be changed.
    Missing,
    Read(&'a SettingsSheet),
}

/// The viewer's part of the page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Shown {
    /// Nothing is drawn of it yet.
    Waiting,
    /// One plain sentence in place of the groups, and nothing editable.
    Unavailable,
    Read {
        groups: Vec<Group>,
        /// The sheet's sentence that the last change was not saved.
        failure: Option<&'static str>,
    },
}

/// One of the sheet's groups, under its heading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub group: SettingGroup,
    pub title: &'static str,
    pub rows: Vec<Row>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub id: SettingId,
    pub title: Option<String>,
    pub note: Option<String>,
    pub control: RowControl,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowControl {
    Switch {
        is_on: bool,
    },
    /// A menu or the radios: one radio group, its options side by side.
    Choices {
        options: Vec<String>,
        selected: Option<usize>,
    },
}

/// A control of the viewer's rows: its setting and, of a radio group, the option's place (0
/// for a switch). The page keeps a focus handle for each for its life.
pub type Key = (SettingId, usize);

/// A press, with what it was drawn against: the controller makes it only where the sheet's row
/// still draws that, since a menu can change while it is shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Press {
    Choice {
        id: SettingId,
        index: usize,
        label: String,
    },
    Switch {
        id: SettingId,
        is_on: bool,
    },
}

impl Shown {
    pub fn of(source: Source<'_>) -> Self {
        let sheet = match source {
            Source::Waiting => return Self::Waiting,
            Source::Missing => return Self::Unavailable,
            Source::Read(sheet) => sheet,
        };
        let mut groups: Vec<Group> = Vec::new();
        for row in sheet.rows() {
            let in_group = settings_sheet::group(row.id);
            let drawn = Row {
                id: row.id,
                title: row.title,
                note: row.note,
                control: RowControl::of(row.kind),
            };
            match groups.last_mut() {
                Some(last) if last.group == in_group => last.rows.push(drawn),
                _ => groups.push(Group {
                    group: in_group,
                    title: in_group.title(),
                    rows: vec![drawn],
                }),
            }
        }
        Self::Read {
            groups,
            failure: sheet.failure(),
        }
    }

    /// The groups drawn, none while there are none.
    pub fn groups(&self) -> &[Group] {
        match self {
            Self::Read { groups, .. } => groups,
            Self::Waiting | Self::Unavailable => &[],
        }
    }

    pub(crate) fn row(&self, id: SettingId) -> Option<&Row> {
        self.groups()
            .iter()
            .flat_map(|group| &group.rows)
            .find(|row| row.id == id)
    }
}

impl RowControl {
    fn of(kind: RowKind) -> Self {
        match kind {
            RowKind::Switch { is_on } => Self::Switch { is_on },
            RowKind::Menu { options, selected } | RowKind::Radios { options, selected } => {
                Self::Choices { options, selected }
            }
        }
    }

    /// The option Tab reaches in a radio group: the one chosen, else the first; 0 for a switch.
    pub fn tab_stop(&self) -> usize {
        match self {
            Self::Switch { .. } => 0,
            Self::Choices { options, selected } => selected
                .filter(|chosen| *chosen < options.len())
                .unwrap_or(0),
        }
    }

    /// Whether `index` is one of its options (0 is a switch's).
    fn holds(&self, index: usize) -> bool {
        match self {
            Self::Switch { .. } => index == 0,
            Self::Choices { options, .. } => index < options.len(),
        }
    }
}

impl Row {
    /// What pressing option `index` of the row sends: for a switch the state it turns to. None
    /// where the row has no such option.
    pub fn press_of(&self, index: usize) -> Option<Press> {
        match &self.control {
            RowControl::Switch { is_on } => (index == 0).then_some(Press::Switch {
                id: self.id,
                is_on: !is_on,
            }),
            RowControl::Choices { options, .. } => Some(Press::Choice {
                id: self.id,
                index,
                label: options.get(index)?.clone(),
            }),
        }
    }
}

/// Where the keyboard goes when the control `held` of the last drawing held it and `now` is
/// drawn: None where it is still drawn (or no row of its setting is), else the row's own Tab
/// stop, the option chosen, as when a menu narrowed under it.
pub fn keyboard_after(held: Key, now: &Shown) -> Option<Key> {
    let (id, index) = held;
    let row = now.row(id)?;
    (!row.control.holds(index)).then(|| (id, row.control.tab_stop()))
}

pub fn dropdown_step(key: &str, at: usize, count: usize) -> Option<usize> {
    if count == 0 {
        return None;
    }
    match key {
        "down" => Some((at + 1) % count),
        "up" => Some((at + count - 1) % count),
        "home" => Some(0),
        "end" => Some(count - 1),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_app_chrome::settings_sheet::{ORDER, Pick, group};
    use rdx_viewer_core::facade::{DefaultQuality, QualityMode};

    fn sheet() -> SettingsSheet {
        SettingsSheet::new(
            rdx_app_chrome::settings::saved(None),
            DefaultQuality {
                mode: QualityMode::Manual,
                priority: 2,
            },
            Some(true),
            Some(0b011),
        )
    }

    fn choices(options: &[&str], selected: Option<usize>) -> RowControl {
        RowControl::Choices {
            options: options.iter().map(|option| (*option).to_owned()).collect(),
            selected,
        }
    }

    /// Every row of the sheet is drawn once, in the order every surface shares, under its own
    /// group's heading, the groups in the sheet's order and Quality last; a switch is a
    /// switch, and a menu and the radios are each one radio group with the sheet's options.
    #[test]
    fn the_rows_are_drawn_in_the_sheets_order_under_their_groups() {
        let sheet = sheet();
        let shown = Shown::of(Source::Read(&sheet));
        let drawn: Vec<SettingId> = shown
            .groups()
            .iter()
            .flat_map(|drawn| {
                for row in &drawn.rows {
                    assert_eq!(group(row.id), drawn.group, "{:?}", row.id);
                }
                assert_eq!(drawn.title, drawn.group.title());
                drawn.rows.iter().map(|row| row.id)
            })
            .collect();
        assert_eq!(drawn, ORDER);
        let titles: Vec<SettingGroup> = shown.groups().iter().map(|drawn| drawn.group).collect();
        assert_eq!(
            titles,
            [
                SettingGroup::ControlsAndDisplay,
                SettingGroup::Connection,
                SettingGroup::Sessions,
                SettingGroup::ClipboardAndPrivacy,
                SettingGroup::Quality,
            ]
        );
        for row in sheet.rows() {
            let drawn = shown.row(row.id).expect("drawn");
            let expected = match row.kind {
                RowKind::Switch { is_on } => RowControl::Switch { is_on },
                RowKind::Menu { options, selected } | RowKind::Radios { options, selected } => {
                    RowControl::Choices { options, selected }
                }
            };
            assert_eq!(drawn.control, expected, "{:?}", row.id);
            assert_eq!((&drawn.title, &drawn.note), (&row.title, &row.note));
        }
    }

    /// Before the files are read nothing is drawn, and where there is no settings folder the
    /// groups are one sentence with nothing to press.
    #[test]
    fn nothing_is_drawn_editable_before_a_read_or_without_a_folder() {
        assert_eq!(Shown::of(Source::Waiting), Shown::Waiting);
        assert_eq!(Shown::of(Source::Missing), Shown::Unavailable);
        assert!(Shown::Unavailable.groups().is_empty());
    }

    /// The sheet's sentence that a change was not saved is carried to the page, and goes with
    /// the next change that is.
    #[test]
    fn a_change_that_was_not_saved_is_said() {
        let mut sheet = sheet();
        let edit = sheet.pick(SettingId::ModifierSwap, Pick::Switch(true));
        assert!(edit.is_some());
        assert!(sheet.saved(settings_sheet::Saved::Viewer(None)));
        let Shown::Read { failure, .. } = Shown::of(Source::Read(&sheet)) else {
            panic!("read");
        };
        assert_eq!(failure, Some(rdx_words::app::SETTINGS_NOT_SAVED));
    }

    /// One Tab stop per radio group: the option chosen, else the first.
    #[test]
    fn a_radio_group_is_reached_by_tab_at_its_choice_else_its_first() {
        assert_eq!(choices(&["A", "B", "C"], Some(2)).tab_stop(), 2);
        assert_eq!(choices(&["A", "B"], None).tab_stop(), 0);
        assert_eq!(RowControl::Switch { is_on: true }.tab_stop(), 0);
    }

    /// A press carries the words of the option it was drawn with, and a switch the state it
    /// turns to.
    #[test]
    fn a_press_carries_what_it_was_drawn_against() {
        let menu = Row {
            id: SettingId::Codec,
            title: None,
            note: None,
            control: choices(&["Automatic", "H.264"], Some(0)),
        };
        assert_eq!(
            menu.press_of(1),
            Some(Press::Choice {
                id: SettingId::Codec,
                index: 1,
                label: "H.264".to_owned(),
            })
        );
        assert_eq!(menu.press_of(2), None);
        let switch = Row {
            id: SettingId::ModifierSwap,
            control: RowControl::Switch { is_on: false },
            ..menu
        };
        assert_eq!(
            switch.press_of(0),
            Some(Press::Switch {
                id: SettingId::ModifierSwap,
                is_on: true,
            })
        );
    }

    fn shown_with(id: SettingId, control: RowControl) -> Shown {
        Shown::Read {
            groups: vec![Group {
                group: group(id),
                title: group(id).title(),
                rows: vec![Row {
                    id,
                    title: None,
                    note: None,
                    control,
                }],
            }],
            failure: None,
        }
    }

    /// A state change never strands the keyboard: an option still drawn keeps it, and one a
    /// menu lost gives it to the option chosen.
    #[test]
    fn the_keyboard_stays_unless_its_option_went_and_then_goes_to_the_choice() {
        let id = SettingId::BitrateCeiling(rdx_viewer_core::facade::BitrateNetwork::Local);
        let wide = shown_with(id, choices(&["A", "B", "C", "D"], Some(1)));
        assert_eq!(keyboard_after((id, 3), &wide), None);
        let narrow = shown_with(id, choices(&["A", "B", "C"], Some(1)));
        assert_eq!(keyboard_after((id, 3), &narrow), Some((id, 1)));
        let switch = shown_with(SettingId::ModifierSwap, RowControl::Switch { is_on: true });
        assert_eq!(keyboard_after((SettingId::ModifierSwap, 0), &switch), None);
    }

    #[test]
    fn dropdown_step_navigates_and_wraps() {
        assert_eq!(dropdown_step("down", 0, 5), Some(1));
        assert_eq!(dropdown_step("down", 4, 5), Some(0));
        assert_eq!(dropdown_step("up", 0, 5), Some(4));
        assert_eq!(dropdown_step("up", 3, 5), Some(2));
        assert_eq!(dropdown_step("home", 3, 5), Some(0));
        assert_eq!(dropdown_step("end", 1, 5), Some(4));
        assert_eq!(dropdown_step("enter", 1, 5), None);
        assert_eq!(dropdown_step("down", 0, 0), None);
    }
}
