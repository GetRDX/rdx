//! Choosing between the host's displays: which display a chord or a row comes to, the
//! Display popover's rows, and whether the core's sentence about the displays is new.
//!
//! The list, its labels and its sentences are the core's (`ViewerSession::displays`,
//! `display_label`, `display_words`, `told`); this decides only what the pill and the keys
//! do with them. A display is known by the host's number, its id, which is never reused in
//! a session; a place is its position in the list, 1 being the main display.

use rdx_viewer_core::facade::{display_label, display_words, DisplayAvailability, DisplayList};

use super::keys::DisplayChord;
use super::model::{on_off, MenuRow, MenuSection, RowAction, RowStyle};

/// The id of the display `chord` comes to in `list`, or None when it comes to none: the host
/// offers no choice, the place is beyond the list or names a display the host will not
/// switch to, or there is no other display to cycle to.
///
/// Cycling follows the list's order from the display shown, skips displays the host will not
/// switch to and wraps. From a display that is not listed (none shown yet), next is the first
/// display and previous the last.
pub fn target(list: &DisplayList, chord: DisplayChord) -> Option<u8> {
    if list.availability != DisplayAvailability::Available {
        return None;
    }
    match chord {
        DisplayChord::Place(place) => {
            let index = usize::from(place).checked_sub(1)?;
            list.displays
                .get(index)
                .filter(|display| display.is_selectable)
                .map(|display| display.id)
        }
        DisplayChord::Next => step(list, true),
        DisplayChord::Previous => step(list, false),
    }
}

/// The first display after (or before) the one shown that the host will switch to, going
/// round the list once; never the one shown.
fn step(list: &DisplayList, is_forward: bool) -> Option<u8> {
    let count = list.displays.len();
    let shown = list
        .current
        .and_then(|id| list.displays.iter().position(|display| display.id == id));
    (1..=count)
        .map(|offset| match (is_forward, shown) {
            (true, Some(at)) => (at + offset) % count,
            (true, None) => offset - 1,
            (false, Some(at)) => (at + count - offset) % count,
            (false, None) => count - offset,
        })
        .map(|index| &list.displays[index])
        .find(|display| display.is_selectable && Some(display.id) != list.current)
        .map(|display| display.id)
}

/// The Display popover: the host's displays by their labels, a mark on the one shown, a
/// display the host will not switch to disabled, then Next and Previous.
pub fn sections(list: &DisplayList) -> Vec<MenuSection> {
    let places = list
        .displays
        .iter()
        .map(|display| {
            let label = display_label(*display);
            let is_current = list.current == Some(display.id);
            MenuRow {
                id: format!("display-{}", display.id),
                spoken: format!("{label}, {}", on_off(is_current)),
                title: label,
                style: RowStyle::Radio(is_current),
                is_enabled: display.is_selectable,
                closes_popover: true,
                action: RowAction::SelectDisplay(display.id),
            }
        })
        .collect();
    let words = display_words();
    let step_row = |id: &str, title: String, chord| {
        let target = target(list, chord);
        MenuRow {
            id: id.to_owned(),
            spoken: title.clone(),
            title,
            style: RowStyle::Button,
            is_enabled: target.is_some(),
            // Stepping leaves the popover open, so that the mark is seen to move.
            closes_popover: false,
            action: target.map_or(RowAction::None, RowAction::SelectDisplay),
        }
    };
    vec![
        MenuSection {
            id: "displays",
            heading: None,
            note: None,
            rows: places,
        },
        MenuSection {
            id: "display-steps",
            heading: None,
            note: None,
            rows: vec![
                step_row("next", words.next, DisplayChord::Next),
                step_row("previous", words.previous, DisplayChord::Previous),
            ],
        },
    ]
}

/// Whether a sentence the core says about the displays is one the person has been shown.
/// The core keeps a sentence until a switch the person asked for replaces it, and says that
/// it changed whenever the list does; so the same sentence read again is not shown again.
#[derive(Debug, Default)]
pub struct DisplayVoice {
    last: Option<String>,
}

impl DisplayVoice {
    /// The sentence to show for `told`, the core's word now: one not shown already. A host's
    /// refusal is shown whenever it comes, since a second refusal says the same words.
    pub fn fresh(&mut self, told: Option<String>, is_refusal: bool) -> Option<String> {
        let is_new = self.last != told;
        self.last.clone_from(&told);
        told.filter(|_| is_new || is_refusal)
    }
}

#[cfg(test)]
mod tests {
    use rdx_viewer_core::facade::{display_label, HostDisplay};

    use super::super::model::{PillKind, Popover, RowAction, RowStyle, SessionModel};
    use super::*;

    fn display(id: u8, is_selectable: bool) -> HostDisplay {
        HostDisplay {
            id,
            is_main: id == 1,
            is_builtin: id == 1,
            is_mirrored: false,
            is_selectable,
            pixel_width: 2560,
            pixel_height: 1440,
            scale_percent: 100,
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
            refresh_hz: 60,
            rotation_quarters: 0,
        }
    }

    fn list(shown: &[(u8, bool)], current: Option<u8>) -> DisplayList {
        DisplayList {
            availability: DisplayAvailability::Available,
            current,
            switching: false,
            displays: shown
                .iter()
                .map(|(id, is_selectable)| display(*id, *is_selectable))
                .collect(),
        }
    }

    const NEXT: DisplayChord = DisplayChord::Next;
    const PREVIOUS: DisplayChord = DisplayChord::Previous;

    #[test]
    fn next_and_previous_follow_the_hosts_order_and_wrap() {
        let displays = |current| list(&[(1, true), (2, true), (3, true)], Some(current));
        assert_eq!(target(&displays(1), NEXT), Some(2));
        assert_eq!(target(&displays(2), NEXT), Some(3));
        assert_eq!(
            target(&displays(3), NEXT),
            Some(1),
            "past the last is the first"
        );
        assert_eq!(target(&displays(3), PREVIOUS), Some(2));
        assert_eq!(
            target(&displays(1), PREVIOUS),
            Some(3),
            "before the first is the last"
        );
    }

    /// Ids are the host's numbers, not places: a display that went and came back has a new
    /// one, and the cycle goes by the list.
    #[test]
    fn cycling_goes_by_the_list_and_not_by_the_ids() {
        let displays = list(&[(4, true), (9, true), (2, true)], Some(9));
        assert_eq!(target(&displays, NEXT), Some(2));
        assert_eq!(target(&displays, PREVIOUS), Some(4));
    }

    #[test]
    fn cycling_skips_the_displays_the_host_will_not_switch_to() {
        let displays = |current| list(&[(1, true), (2, false), (3, true)], current);
        assert_eq!(target(&displays(Some(1)), NEXT), Some(3));
        assert_eq!(target(&displays(Some(3)), PREVIOUS), Some(1));
        // The display shown can be one the host would not switch back to.
        assert_eq!(target(&displays(Some(2)), NEXT), Some(3));
        assert_eq!(target(&displays(Some(2)), PREVIOUS), Some(1));
    }

    #[test]
    fn from_no_display_next_is_the_first_and_previous_the_last() {
        for current in [None, Some(77)] {
            let displays = list(&[(1, false), (2, true), (3, true), (4, false)], current);
            assert_eq!(target(&displays, NEXT), Some(2), "{current:?}");
            assert_eq!(target(&displays, PREVIOUS), Some(3), "{current:?}");
        }
    }

    #[test]
    fn there_is_nothing_to_cycle_to_when_no_other_display_can_be_switched_to() {
        for displays in [
            list(&[], None),
            list(&[(1, true)], Some(1)),
            list(&[(1, true), (2, false)], Some(1)),
            list(&[(1, false), (2, false)], Some(1)),
        ] {
            assert_eq!(target(&displays, NEXT), None, "{displays:?}");
            assert_eq!(target(&displays, PREVIOUS), None, "{displays:?}");
        }
    }

    #[test]
    fn a_place_is_the_display_at_that_position_in_the_hosts_list() {
        let displays = list(&[(4, true), (9, false), (2, true)], Some(2));
        assert_eq!(target(&displays, DisplayChord::Place(1)), Some(4));
        assert_eq!(target(&displays, DisplayChord::Place(3)), Some(2));
        assert_eq!(
            target(&displays, DisplayChord::Place(2)),
            None,
            "the host will not switch to it"
        );
        for place in 4..=9 {
            assert_eq!(
                target(&displays, DisplayChord::Place(place)),
                None,
                "{place}"
            );
        }
        assert_eq!(target(&displays, DisplayChord::Place(0)), None);
    }

    #[test]
    fn a_host_that_offers_no_choice_is_asked_for_nothing() {
        for availability in [
            DisplayAvailability::Unknown,
            DisplayAvailability::HostUnsupported,
        ] {
            let displays = DisplayList {
                availability,
                ..list(&[(1, true), (2, true)], Some(1))
            };
            for chord in [NEXT, PREVIOUS, DisplayChord::Place(2)] {
                assert_eq!(target(&displays, chord), None, "{availability:?} {chord:?}");
            }
        }
    }

    #[test]
    fn the_popover_lists_the_displays_by_the_cores_labels_marks_the_one_shown_and_disables_the_rest(
    ) {
        let shown = list(&[(1, true), (2, true), (3, false)], Some(2));
        let sections = sections(&shown);
        let rows: Vec<_> = sections.iter().flat_map(|section| &section.rows).collect();
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(
            ids,
            ["display-1", "display-2", "display-3", "next", "previous"]
        );

        for (row, (id, is_current, is_selectable)) in
            rows.iter()
                .zip([(1, false, true), (2, true, true), (3, false, false)])
        {
            assert_eq!(row.title, display_label(display(id, is_selectable)));
            assert_eq!(row.style, RowStyle::Radio(is_current), "{id}");
            assert_eq!(row.is_enabled, is_selectable, "{id}");
            assert_eq!(row.action, RowAction::SelectDisplay(id));
            assert!(row.closes_popover, "choosing a display closes the popover");
        }
        assert!(rows[2].title.contains("not available"));
        assert!(
            rows[1].spoken.starts_with(&rows[1].title) && rows[1].spoken != rows[0].spoken,
            "a screen reader hears which is shown"
        );

        let (next, previous) = (rows[3], rows[4]);
        assert_eq!(
            (next.title.as_str(), previous.title.as_str()),
            ("Next Display", "Previous Display")
        );
        assert_eq!(
            next.action,
            RowAction::SelectDisplay(1),
            "wraps past the last"
        );
        assert_eq!(previous.action, RowAction::SelectDisplay(1));
        assert!(next.is_enabled && previous.is_enabled);
        assert!(!next.closes_popover, "stepping shows the mark move");
    }

    #[test]
    fn next_and_previous_are_disabled_where_there_is_no_display_to_step_to() {
        let only = list(&[(1, true), (2, false)], Some(1));
        let sections = sections(&only);
        let rows: Vec<_> = sections.iter().flat_map(|section| &section.rows).collect();
        let steps: Vec<_> = rows
            .iter()
            .filter(|row| ["next", "previous"].contains(&row.id.as_str()))
            .collect();
        assert_eq!(steps.len(), 2);
        for row in steps {
            assert!(!row.is_enabled, "{}", row.id);
            assert_eq!(row.action, RowAction::None);
        }
    }

    /// The model hands the core its list, and the control it gets back opens the popover of
    /// the same list. When the core offers the control is the core's rule, tested there.
    #[test]
    fn the_models_display_control_opens_the_popover_of_its_list() {
        let two = list(&[(1, true), (2, true)], Some(1));
        let model = SessionModel {
            displays: Some(two.clone()),
            ..SessionModel::default()
        };
        assert!(model
            .pill_items()
            .iter()
            .any(|item| item.kind == PillKind::Display));
        assert_eq!(PillKind::Display.popover(), Some(Popover::Display));
        assert_eq!(model.sections(Popover::Display), sections(&two));
    }

    #[test]
    fn a_sentence_is_shown_once_until_the_core_says_something_else() {
        let mut voice = DisplayVoice::default();
        let removed = || Some("The host's display was disconnected.".to_owned());
        assert_eq!(voice.fresh(None, false), None);
        assert_eq!(voice.fresh(removed(), false), removed());
        assert_eq!(
            voice.fresh(removed(), false),
            None,
            "the list changed, the words did not"
        );
        let other = Some("The host could not show that display.".to_owned());
        assert_eq!(voice.fresh(other.clone(), false), other);
        // A switch the person asked for clears the sentence; the same words later are news.
        assert_eq!(voice.fresh(None, false), None);
        assert_eq!(voice.fresh(other.clone(), false), other);
    }

    #[test]
    fn a_refusal_is_shown_each_time_it_comes() {
        let mut voice = DisplayVoice::default();
        let refused = || Some("The host could not show that display.".to_owned());
        assert_eq!(voice.fresh(refused(), true), refused());
        assert_eq!(
            voice.fresh(refused(), true),
            refused(),
            "a second refusal, same words"
        );
        assert_eq!(
            voice.fresh(refused(), false),
            None,
            "a read of the same words is not one"
        );
    }
}
