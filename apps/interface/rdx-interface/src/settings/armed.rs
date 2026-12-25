//! What a section of the Settings page that asks twice draws, and where the keyboard goes as it
//! changes, decided apart from GPUI: Restart Hosting ([`super::hosting`]) and Reset Quality for
//! Every Device ([`super::reset_all`]). Each draws a status line, a row of buttons, or the armed
//! block in the arm button's place; the hub lets at most one arm stand at a time, so the page
//! shows at most one armed block.

use rdx_app_chrome::hub::{Act, Mark};
use rdx_words::app_shell as words;

/// Which destructive confirmation section on Settings: its words and element ids.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Twice {
    ResetAll,
}

/// The element ids of one section's parts.
pub struct Ids {
    pub armed: &'static str,
    pub question: &'static str,
    pub body: &'static str,
    pub announcement: &'static str,
    pub line: &'static str,
    pub reason: &'static str,
}

impl Twice {
    /// The armed block's question and the line under it.
    pub fn question(self) -> (&'static str, &'static str) {
        match self {
            Self::ResetAll => (
                words::RESET_ALL_QUALITY_TITLE,
                words::RESET_ALL_QUALITY_BODY,
            ),
        }
    }

    pub fn ids(self) -> Ids {
        match self {
            Self::ResetAll => Ids {
                armed: "reset-all-armed",
                question: "reset-all-question",
                body: "reset-all-body",
                announcement: "reset-all-announcement",
                line: "reset-all-line",
                reason: "reset-all-reason",
            },
        }
    }

    /// The element id of `control` in this section.
    pub fn control_id(self, control: Control) -> &'static str {
        match (self, control) {
            (Self::ResetAll, Control::Arm) => "reset-all-arm",
            (Self::ResetAll, Control::Retry) => "reset-all-retry",
            (Self::ResetAll, Control::Cancel) => "reset-all-cancel",
            (Self::ResetAll, Control::Confirm) => "reset-all-now",
        }
    }
}

/// A control of a section. The page keeps a focus handle for each for its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Control {
    /// The first press ("Restart Hosting…", "Reset Quality for Every Device…").
    Arm,
    /// Retry, Check Again or Start Hosting Again, beside the arm button or in its place.
    Retry,
    Cancel,
    /// The second press (Restart Now, Reset Now).
    Confirm,
}

/// A button as drawn: its control, its words, and what a press sends (None: it is drawn
/// disabled, out of the Tab order).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Button {
    pub control: Control,
    pub label: &'static str,
    pub act: Option<Act>,
}

/// A status line: its square mark, its words, and whether it is a live region.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub mark: Mark,
    pub words: String,
    pub is_live: bool,
}

/// The inline confirmation card replacing the arm button: question, body, and [Cancel, Confirm].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Armed {
    pub buttons: [Button; 2],
}

/// What a section draws under its note, top to bottom.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Section {
    /// A wait, a failure, a stage or a result.
    pub line: Option<Line>,
    /// The row of buttons, where the armed block is not.
    pub buttons: Vec<Button>,
    pub armed: Option<Armed>,
    /// Why the arm button is disabled, under it.
    pub reason: Option<&'static str>,
}

impl Section {
    pub(super) fn said(mark: Mark, words: &str, is_live: bool) -> Self {
        Self {
            line: Some(Line {
                mark,
                words: words.to_owned(),
                is_live,
            }),
            ..Self::default()
        }
    }

    pub(super) fn with(buttons: Vec<Button>) -> Self {
        Self {
            buttons,
            ..Self::default()
        }
    }

    /// Every button the section draws, in screen order.
    pub fn every_button(&self) -> impl Iterator<Item = &Button> {
        let armed = self.armed.iter().flat_map(|armed| armed.buttons.iter());
        self.buttons.iter().chain(armed)
    }

    /// What the section's enabled buttons send.
    #[cfg(test)]
    pub fn acts(&self) -> impl Iterator<Item = &Act> {
        self.every_button().filter_map(|button| button.act.as_ref())
    }

    /// Whether `control` is drawn and can be pressed.
    pub fn is_enabled(&self, control: Control) -> bool {
        self.every_button()
            .any(|button| button.control == control && button.act.is_some())
    }
}

/// The cause a press of `control` is.
pub fn pressed(control: Control) -> Cause {
    match control {
        Control::Arm => Cause::Armed,
        Control::Cancel => Cause::Cancelled,
        Control::Confirm => Cause::Fired,
        Control::Retry => Cause::Redrawn,
    }
}

/// Why the keyboard may have to move in a section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    /// The arm button was pressed.
    Armed,
    /// Cancel was pressed.
    Cancelled,
    /// The second press was made.
    Fired,
    /// The section is drawn again (the arm ran out, a status landed, a run moved on).
    Redrawn,
}

/// Where the keyboard goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Arm,
    Cancel,
    /// The section's heading, which takes the keyboard from code only.
    Heading,
}

/// Where the keyboard goes after `cause`, with `at` the section's control that holds it (None:
/// none of them does) and `now` what the section draws after it. None: it stays.
pub fn focus_after(cause: Cause, at: Option<Control>, now: &Section) -> Option<Target> {
    let is_armed = now.armed.is_some();
    let arm_or_heading = if now.is_enabled(Control::Arm) {
        Target::Arm
    } else {
        Target::Heading
    };
    match cause {
        Cause::Armed if is_armed => return Some(Target::Cancel),
        Cause::Cancelled if !is_armed => return Some(arm_or_heading),
        Cause::Fired if !is_armed => return Some(Target::Heading),
        // A press the hub did not take is judged as any other drawing.
        Cause::Armed | Cause::Cancelled | Cause::Fired | Cause::Redrawn => {}
    }
    match at? {
        Control::Cancel | Control::Confirm if !is_armed => Some(arm_or_heading),
        Control::Arm if !now.is_enabled(Control::Arm) => Some(Target::Heading),
        Control::Retry if !now.is_enabled(Control::Retry) => Some(arm_or_heading),
        Control::Arm | Control::Retry | Control::Cancel | Control::Confirm => None,
    }
}
