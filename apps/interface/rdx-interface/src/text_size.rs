//! The in-app text size's three actions (bigger, smaller, normal), bound to Cmd or Ctrl with =,
//! +, - and 0 and listed in the macOS View menu. Where the operating system gives a text size of
//! its own (Windows' text scale factor, GNOME's text scaling factor) it owns the size, and the
//! actions do nothing. Until the saved size has been read they do nothing either: a step from
//! the default would save over the size the person chose earlier.
//!
//! The Settings page's text size choice takes the same path ([`TextAction::To`]). Each size is
//! saved off the main thread by the interface's one preferences writer
//! ([`crate::prefs_writer`]).

use rdx_app::prefs::TextSize;

gpui::actions!(rdx_interface, [TextLarger, TextSmaller, TextNormal]);

/// What a text-size action asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextAction {
    Larger,
    Smaller,
    Normal,
    /// The size the Settings page's choice names.
    To(TextSize),
}

/// The text size of `percent`, if it is one of the steps.
pub fn from_percent(percent: u16) -> Option<TextSize> {
    if !TextSize::STEPS.contains(&percent) {
        return None;
    }
    let mut size = TextSize::default();
    while size.percent() < percent {
        size = size.larger();
    }
    Some(size)
}

/// The size `action` leads to from `current`, or None where there is nothing to do: the OS
/// owns the size, the saved size has not been read yet (`current` is None), or the size is
/// already where the action would take it.
pub fn after(action: TextAction, current: Option<TextSize>, is_from_os: bool) -> Option<TextSize> {
    if is_from_os {
        return None;
    }
    let current = current?;
    let next = match action {
        TextAction::Larger => current.larger(),
        TextAction::Smaller => current.smaller(),
        TextAction::Normal => TextSize::default(),
        TextAction::To(size) => size,
    };
    (next != current).then_some(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(percent: u16) -> TextSize {
        from_percent(percent).unwrap_or_else(|| panic!("no step of {percent}%"))
    }

    /// Only the steps are sizes: a percent between them or beyond them is none, so the Settings
    /// page can offer no size the preferences would not keep.
    #[test]
    fn only_a_step_is_a_size() {
        for percent in TextSize::STEPS {
            assert_eq!(from_percent(percent).map(TextSize::percent), Some(percent));
        }
        for percent in [0, 99, 110, 201, 300] {
            assert_eq!(from_percent(percent), None, "{percent}%");
        }
    }

    #[test]
    fn each_action_moves_the_in_app_size_one_step_or_back_to_normal() {
        let cases = [
            (TextAction::Larger, 100, Some(125)),
            (TextAction::Larger, 175, Some(200)),
            (TextAction::Smaller, 150, Some(125)),
            (TextAction::Normal, 175, Some(100)),
            // The Settings page names the size it wants.
            (TextAction::To(size(175)), 100, Some(175)),
            (TextAction::To(size(125)), 200, Some(125)),
            // Already there: nothing to save or redraw.
            (TextAction::Larger, 200, None),
            (TextAction::Smaller, 100, None),
            (TextAction::Normal, 100, None),
            (TextAction::To(size(150)), 150, None),
        ];
        for (action, from, to) in cases {
            assert_eq!(
                after(action, Some(size(from)), false).map(TextSize::percent),
                to,
                "{action:?} from {from}%"
            );
        }
    }

    fn every_action() -> [TextAction; 4] {
        [
            TextAction::Larger,
            TextAction::Smaller,
            TextAction::Normal,
            TextAction::To(size(175)),
        ]
    }

    /// Where the OS gives the size, an in-app step would be overridden at once (the OS factor
    /// wins in the resolver), so the actions change nothing and save nothing.
    #[test]
    fn no_action_changes_a_size_the_os_owns() {
        for action in every_action() {
            assert_eq!(after(action, Some(size(150)), true), None, "{action:?}");
        }
    }

    /// Before the saved size is read, the window shows the default; a step from there would
    /// save over the size chosen earlier, so the actions wait for it.
    #[test]
    fn no_action_changes_a_size_not_read_yet() {
        for action in every_action() {
            assert_eq!(after(action, None, false), None, "{action:?}");
        }
    }
}
