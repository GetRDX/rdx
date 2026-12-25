use super::DisplayCell;
use crate::facade::{
    display_label, display_layout, display_stat, display_words, DisplayAvailability, DisplayError,
    DisplayList, HostDisplay,
};
use rdx_input::displays::{Entry, PictureReason, SelectResult, State};
use std::time::Duration;

fn display(id: u8, x: i32, y: i32, width: u16, height: u16) -> HostDisplay {
    HostDisplay {
        id,
        is_main: id == 1,
        is_builtin: false,
        is_mirrored: false,
        is_selectable: true,
        pixel_width: width.saturating_mul(2),
        pixel_height: height.saturating_mul(2),
        scale_percent: 200,
        x,
        y,
        width,
        height,
        refresh_hz: 60,
        rotation_quarters: 0,
    }
}

/// Section 3's label: the id, built-in or external, the pixels, and "not available" for a
/// display the host will not switch to. Nothing else of the display is in it.
#[test]
fn a_label_says_the_id_the_kind_and_the_pixels_and_marks_one_not_available() {
    let built_in = HostDisplay {
        is_builtin: true,
        pixel_width: 3456,
        pixel_height: 2234,
        ..display(1, 0, 0, 1728, 1117)
    };
    let external = HostDisplay {
        pixel_width: 2560,
        pixel_height: 1440,
        ..display(2, 1728, 0, 2560, 1440)
    };
    let elsewhere = HostDisplay {
        is_selectable: false,
        pixel_width: 1920,
        pixel_height: 1080,
        ..display(3, -1920, 0, 1920, 1080)
    };
    let unknown = HostDisplay {
        pixel_width: 0,
        pixel_height: 0,
        ..display(255, i32::MIN, i32::MAX, 0, 0)
    };
    assert_eq!(display_label(built_in), "Display 1 (built-in, 3456 × 2234)");
    assert_eq!(display_label(external), "Display 2 (external, 2560 × 1440)");
    assert_eq!(
        display_label(elsewhere),
        "Display 3 (external, 1920 × 1080, not available)"
    );
    assert_eq!(display_label(unknown), "Display 255 (external, 0 × 0)");
}

/// A picker's layout keeps the arrangement's proportions inside a unit square, and its
/// arithmetic holds at the extremes of the wire's numbers: positions at both ends of `i32`,
/// sizes of 0 and a scale of 0.
#[test]
fn the_layout_keeps_the_arrangement_and_holds_at_the_extremes_of_its_numbers() {
    let rects = display_layout(vec![
        display(1, 0, 0, 1000, 500),
        display(2, 1000, -250, 500, 1000),
    ]);
    let places: Vec<_> = rects
        .iter()
        .map(|rect| (rect.id, rect.x, rect.y, rect.width, rect.height))
        .collect();
    // The arrangement is 1500 by 1000 points from (0, -250): its longer side is the unit.
    assert_eq!(
        places,
        [
            (1, 0.0, 250.0 / 1500.0, 1000.0 / 1500.0, 500.0 / 1500.0),
            (2, 1000.0 / 1500.0, 0.0, 500.0 / 1500.0, 1000.0 / 1500.0),
        ]
    );

    let far_apart = display_layout(vec![
        display(1, i32::MIN, i32::MIN, u16::MAX, u16::MAX),
        display(2, i32::MAX, i32::MAX, u16::MAX, u16::MAX),
    ]);
    for rect in &far_apart {
        for value in [rect.x, rect.y, rect.width, rect.height] {
            assert!(
                value.is_finite() && (0.0..=1.0).contains(&value),
                "{rect:?}"
            );
        }
    }
    assert_eq!(far_apart[0].x, 0.0);
    assert!(far_apart[1].x + far_apart[1].width <= 1.0);

    // No size in points: the pixels at the scale give it, and without a scale the pixels.
    let sizeless = HostDisplay {
        width: 0,
        height: 0,
        pixel_width: 400,
        pixel_height: 200,
        ..display(1, 0, 0, 0, 0)
    };
    let unscaled = HostDisplay {
        scale_percent: 0,
        x: 200,
        ..sizeless
    };
    let nothing = HostDisplay {
        pixel_width: 0,
        pixel_height: 0,
        scale_percent: 0,
        x: 600,
        ..sizeless
    };
    let rects = display_layout(vec![sizeless, unscaled, nothing]);
    let widths: Vec<_> = rects.iter().map(|rect| rect.width).collect();
    assert_eq!(widths, [200.0 / 601.0, 400.0 / 601.0, 1.0 / 601.0]);
    assert!(display_layout(Vec::new()).is_empty());
}

/// The `--stats` field: `<id>/<n>`, with `-` for what is not known.
#[test]
fn the_stats_field_counts_the_list_and_says_a_dash_for_what_is_not_known() {
    let list = |availability, current, count: u8| DisplayList {
        availability,
        current,
        switching: false,
        displays: (1..=count).map(|id| display(id, 0, 0, 10, 10)).collect(),
    };
    assert_eq!(
        display_stat(list(DisplayAvailability::Available, Some(2), 3)),
        "2/3"
    );
    assert_eq!(
        display_stat(list(DisplayAvailability::Available, None, 2)),
        "-/2"
    );
    assert_eq!(
        display_stat(list(DisplayAvailability::Available, None, 0)),
        "-/0"
    );
    assert_eq!(
        display_stat(list(DisplayAvailability::Unknown, None, 0)),
        "-"
    );
    assert_eq!(
        display_stat(list(DisplayAvailability::HostUnsupported, None, 0)),
        "-"
    );
}

/// A cell of a host that listed two displays and shows the first.
fn cell_showing_the_first_of_two() -> DisplayCell {
    let entry = |id: u8| Entry {
        id,
        is_main: id == 1,
        is_built_in: false,
        is_mirrored: false,
        is_selectable: true,
        pixel_width: 100,
        pixel_height: 100,
        scale_percent: 100,
        x: 0,
        y: 0,
        width: 100,
        height: 100,
        refresh_hz: 60,
        rotation: 0,
    };
    DisplayCell {
        availability: DisplayAvailability::Available,
        state: Some(State {
            is_input_held: false,
            has_more_displays: false,
            list_rev: 1,
            picture_gen: 1,
            layout_gen: 1,
            select_serial: 0,
            select_result: SelectResult::Applied,
            reason: PictureReason::SessionStart,
            current_display: 1,
            displays: vec![entry(1), entry(2)],
        }),
        ..DisplayCell::default()
    }
}

/// A choice that is made clears the sentence the last one left, so that a refusal of the same
/// words is told again instead of reading as the one already shown.
#[test]
fn a_new_choice_clears_the_sentence_the_last_one_left() {
    let mut cell = cell_showing_the_first_of_two();
    assert_eq!(cell.select(2, true, Duration::ZERO), Ok(true));
    cell.told = Some("The host could not show that display.".to_owned());
    assert_eq!(cell.select(2, true, Duration::from_secs(1)), Ok(true));
    assert_eq!(cell.told, None);
}

/// A choice that asks for nothing leaves what was told.
#[test]
fn a_choice_of_the_display_shown_leaves_the_sentence() {
    let mut cell = cell_showing_the_first_of_two();
    cell.told = Some("The host could not show that display.".to_owned());
    assert_eq!(cell.select(1, true, Duration::ZERO), Ok(false));
    assert!(cell.told.is_some());
}

/// The menu's line toward a host that offers no choice is the core's, with the other words.
#[test]
fn the_words_of_the_menu_include_the_line_for_a_host_without_a_choice() {
    assert_eq!(
        display_words().unsupported,
        "This host does not offer a choice of displays"
    );
}

/// A choice the cell refuses because the host lists no such display, or will not switch to it,
/// leaves the core's sentence, so that a shell that only reads `told()` says why nothing
/// happened.
#[test]
fn a_choice_of_a_display_the_host_will_not_show_is_told_as_one_it_could_not_show() {
    let mut cell = cell_showing_the_first_of_two();
    assert_eq!(
        cell.select(9, true, Duration::ZERO),
        Err(DisplayError::UnknownDisplay)
    );
    assert_eq!(
        cell.told.as_deref(),
        Some("The host could not show that display.")
    );

    let mut cell = cell_showing_the_first_of_two();
    cell.state.as_mut().unwrap().displays[1].is_selectable = false;
    assert_eq!(
        cell.select(2, true, Duration::ZERO),
        Err(DisplayError::NotSelectable)
    );
    assert_eq!(
        cell.told.as_deref(),
        Some("The host could not show that display.")
    );

    let mut cell = cell_showing_the_first_of_two();
    assert_eq!(
        cell.select(2, false, Duration::ZERO),
        Err(DisplayError::NotPresenting)
    );
    assert_eq!(
        cell.told, None,
        "nothing is told of a session that does not present"
    );
}
