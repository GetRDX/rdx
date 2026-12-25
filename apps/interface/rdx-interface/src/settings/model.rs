//! What the Settings page's Appearance section shows, decided from what the app holds, apart
//! from GPUI: which option each group has selected and whether its options can be chosen.

use super::{Group, MONOS, THEMES};
use rdx_app::prefs::{AppPrefs, Mono, TextSize, Theme};

/// Whether a group's options can be chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Availability {
    /// The saved preferences have not been read yet: a choice would save over a value that was
    /// never seen.
    Waiting,
    Open,
    /// The operating system sets the text size; the group shows it and cannot change it.
    SetBySystem,
}

impl Availability {
    pub fn is_open(self) -> bool {
        self == Self::Open
    }
}

/// The Appearance section's three groups, as shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Model {
    pub theme: Theme,
    pub mono: Mono,
    /// The text size step shown selected, in percent; None where the operating system sets the
    /// size, which need not be one of the steps.
    pub text_percent: Option<u16>,
    /// The operating system's text size, in percent, where it sets it.
    pub system_percent: Option<u16>,
    /// Theme and code font.
    pub choices: Availability,
    pub text: Availability,
    /// A choice is in use that could not be saved.
    pub has_failed_save: bool,
}

/// Which of the page's two failure lines are drawn: a choice that could not be saved, and a
/// viewer setting that could not be saved. Both sit above the scrolled area, so one that
/// appears shrinks the viewport.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Failures {
    pub prefs: bool,
    pub viewer: bool,
}

impl Failures {
    /// Whether a line is drawn now that was not in `before`: the viewport shrank, so what holds
    /// the keyboard may now lie under what is pinned at the page's foot and must be shown
    /// again. A line that stays or goes changes nothing the keyboard needs.
    pub(super) fn is_new_since(self, before: Self) -> bool {
        (self.prefs && !before.prefs) || (self.viewer && !before.viewer)
    }
}

/// The section for `prefs` as the app uses them. `os_text_scale` is the operating system's
/// text scale where it owns the text size, else None.
pub fn model(
    prefs: &AppPrefs,
    has_read_prefs: bool,
    os_text_scale: Option<f32>,
    has_failed_save: bool,
) -> Model {
    let (text, text_percent) = match os_text_scale {
        Some(_) => (Availability::SetBySystem, None),
        None => (open_if(has_read_prefs), Some(prefs.text_size.percent())),
    };
    Model {
        theme: prefs.theme,
        mono: prefs.mono,
        text_percent,
        system_percent: os_text_scale.map(percent_of),
        choices: open_if(has_read_prefs),
        text,
        has_failed_save,
    }
}

/// The option of `group` that Tab reaches: the one shown selected, else the first (the text
/// size where the operating system sets it selects none). The other options are reached with
/// the arrow keys, as a radio group's are.
pub(super) fn tab_stop(shown: &Model, group: Group) -> usize {
    let selected = match group {
        Group::Theme => THEMES.iter().position(|(theme, _)| *theme == shown.theme),
        Group::Mono => MONOS.iter().position(|(mono, _)| *mono == shown.mono),
        Group::TextSize => shown
            .text_percent
            .and_then(|percent| TextSize::STEPS.iter().position(|step| *step == percent)),
    };
    selected.unwrap_or(0)
}

fn open_if(has_read_prefs: bool) -> Availability {
    if has_read_prefs {
        Availability::Open
    } else {
        Availability::Waiting
    }
}

/// The OS's text `scale` in whole percent; a scale past what a percent can hold is the most
/// it can.
fn percent_of(scale: f32) -> u16 {
    // A float-to-integer `as` saturates, and takes NaN to 0.
    (scale * 100.).round() as u16
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_app::prefs::TextSize;

    fn size(percent: u16) -> TextSize {
        crate::text_size::from_percent(percent).expect("a step")
    }

    fn prefs() -> AppPrefs {
        AppPrefs {
            theme: Theme::Dark,
            mono: Mono::System,
            text_size: size(150),
            ..AppPrefs::default()
        }
    }

    /// The groups show what the app holds, and open once it has read the saved preferences.
    #[test]
    fn once_the_preferences_are_read_each_group_shows_the_value_in_use() {
        let shown = model(&prefs(), true, None, false);
        assert_eq!(
            (shown.theme, shown.mono, shown.text_percent),
            (Theme::Dark, Mono::System, Some(150))
        );
        assert!(shown.choices.is_open() && shown.text.is_open());
    }

    /// Before they are read, a choice would save over a value nobody has seen: every group
    /// waits, whatever the OS says of the text size.
    #[test]
    fn until_the_preferences_are_read_the_choices_and_the_in_app_size_wait() {
        let shown = model(&AppPrefs::default(), false, None, false);
        assert_eq!(shown.choices, Availability::Waiting);
        assert_eq!(shown.text, Availability::Waiting);
    }

    /// Where the OS sets the size, the group selects no step (the OS's size need not be one,
    /// and a screen reader must not hear one called selected), names the OS's own size, and
    /// cannot be changed, read or not; the other groups are not the OS's to set.
    #[test]
    fn where_the_os_sets_the_text_size_its_group_selects_no_step_and_names_the_os_size() {
        for (scale, percent) in [(1.1, 110), (1.25, 125), (0.9, 90), (3.0, 300)] {
            for has_read in [true, false] {
                let shown = model(&prefs(), has_read, Some(scale), false);
                assert_eq!(shown.text, Availability::SetBySystem, "{scale}");
                assert_eq!(shown.text_percent, None, "{scale}");
                assert_eq!(shown.system_percent, Some(percent), "{scale}");
                assert_eq!(shown.choices.is_open(), has_read);
            }
        }
        assert_eq!(model(&prefs(), true, None, false).system_percent, None);
    }

    /// Tab reaches one option of each group, the one in use, so a group is one stop in the Tab
    /// order and not one per option.
    #[test]
    fn tab_reaches_only_the_option_in_use_of_each_group() {
        let shown = model(&prefs(), true, None, false);
        assert_eq!(THEMES[tab_stop(&shown, Group::Theme)].0, Theme::Dark);
        assert_eq!(MONOS[tab_stop(&shown, Group::Mono)].0, Mono::System);
        assert_eq!(TextSize::STEPS[tab_stop(&shown, Group::TextSize)], 150,);
    }

    /// A failure line that appears shrinks the viewport under the focused control, so its
    /// appearing, either line's, calls for a reveal; its staying or going does not.
    #[test]
    fn a_failure_line_that_appears_is_new() {
        let none = Failures::default();
        let prefs = Failures {
            prefs: true,
            viewer: false,
        };
        let viewer = Failures {
            prefs: false,
            viewer: true,
        };
        let both = Failures {
            prefs: true,
            viewer: true,
        };
        assert!(prefs.is_new_since(none));
        assert!(viewer.is_new_since(none));
        assert!(viewer.is_new_since(prefs));
        assert!(both.is_new_since(prefs));
        assert!(!prefs.is_new_since(prefs));
        assert!(!prefs.is_new_since(both));
        assert!(!none.is_new_since(both));
    }

    #[test]
    fn a_choice_that_could_not_be_saved_is_carried_to_the_page() {
        assert!(model(&prefs(), true, None, true).has_failed_save);
        assert!(!model(&prefs(), true, None, false).has_failed_save);
    }
}
