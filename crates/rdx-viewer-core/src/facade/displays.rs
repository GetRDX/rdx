//! The host's displays (`docs/superpowers/specs/2026-10-09-display-switch-design.md`, sections
//! 3 and 6): the list a host that settled `displays` sends, the one its picture is of, and the
//! call that asks for another. A display is known by numbers only: no name crosses the wire,
//! so none is here, and the words a shell shows of one are the core's ([`display_label`]).
//!
//! A session that settled `displays` stays `Presenting` through a switch. It is `switching`
//! from [`ViewerSession::select_display`], or from a state of a new picture, until the first
//! frame of that picture was shown; meanwhile no input is sent and what the person held is
//! released, as losing focus does.

use super::session::ViewerSession;
use std::fmt;

/// Whether the host offers a choice of displays.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayAvailability {
    /// The host has not answered yet.
    Unknown,
    /// The session settled `displays`.
    Available,
    /// The host did not answer `displays`: it shows its main display.
    HostUnsupported,
}

/// One display of the host, by its numbers.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostDisplay {
    /// The host's number for the display in this session, 1 to 255, never reused in it.
    pub id: u8,
    /// The host's main display now.
    pub is_main: bool,
    /// The computer's own panel.
    pub is_builtin: bool,
    /// Other displays show this one's picture.
    pub is_mirrored: bool,
    /// The host will switch to it. One it will not is listed, and is shown as not available.
    pub is_selectable: bool,
    /// Native backing pixels in the current rotation.
    pub pixel_width: u16,
    pub pixel_height: u16,
    /// Backing pixels per point in hundredths, 0 when unknown.
    pub scale_percent: u16,
    /// The display's rectangle in the host's arrangement, in points, the main display's
    /// top-left at 0, 0. Only proportions and neighbours mean anything.
    pub x: i32,
    pub y: i32,
    pub width: u16,
    pub height: u16,
    /// 0 when unknown.
    pub refresh_hz: u16,
    /// Quarter turns, 0 to 3.
    pub rotation_quarters: u8,
}

/// The host's displays as the session knows them now.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayList {
    pub availability: DisplayAvailability,
    /// The display the picture is of. None before the host's first list, and while the host
    /// has no display to show.
    pub current: Option<u8>,
    /// A switch is under way: input is held and the last picture stays.
    pub switching: bool,
    /// Main display first, in the host's order. Empty until the host's first list.
    pub displays: Vec<HostDisplay>,
}

/// Why the picture is of the display it is of.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayReason {
    /// The session's first picture.
    Start,
    /// This viewer asked for it.
    Requested,
    /// The display shown before was disconnected: the host shows its main display.
    DisplayRemoved,
    /// The display's size, scale or rotation changed.
    GeometryChanged,
    /// The host could not capture the display it showed.
    CaptureFailed,
    /// A reason this viewer does not know.
    Other,
}

/// Why the host did not switch to the display asked for.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayRefusal {
    /// The host lists no such display now, or will not switch to it.
    NoSuchDisplay,
    /// The host could not capture it.
    CaptureFailed,
}

/// A switch ended: the first frame of the new picture was shown, or the host refused the
/// display asked for and the picture stays.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplaySwitch {
    /// The display the picture is of now; None while the host has no display to show.
    pub display: Option<u8>,
    pub reason: DisplayReason,
    /// Set when the host refused the display asked for.
    pub refused: Option<DisplayRefusal>,
}

/// Why [`ViewerSession::select_display`] asked the host for nothing.
#[cfg_attr(feature = "bindings", derive(uniffi::Error))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayError {
    /// The host did not answer `displays`, or has not answered yet.
    HostUnsupported,
    /// The session is not presenting, or the host has not sent its list yet.
    NotPresenting,
    /// The host lists no display of that id.
    UnknownDisplay,
    /// The host lists that display and will not switch to it.
    NotSelectable,
}

/// A binding gives an error to the other language with its text.
impl fmt::Display for DisplayError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::HostUnsupported => "the host offers no choice of displays",
            Self::NotPresenting => "the session is not presenting a list of displays",
            Self::UnknownDisplay => "the host lists no such display",
            Self::NotSelectable => "the host will not switch to that display",
        })
    }
}

/// One display's place in a picker that draws the host's arrangement: fractions of the
/// arrangement's longer side, from its top-left corner, so that the arrangement fits a unit
/// square and keeps its proportions.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayRect {
    pub id: u8,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// The fixed words of the Display menu and the pill's popover.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayWords {
    /// The menu's title and the pill control's spoken label.
    pub title: String,
    pub next: String,
    pub previous: String,
    /// The menu's one line toward a host that offers no choice of displays.
    pub unsupported: String,
}

/// The calls of the host's displays, an exported block of their own.
#[cfg_attr(feature = "bindings", uniffi::export)]
impl ViewerSession {
    /// The host's displays as the session knows them now.
    /// [`SessionEvents::on_displays`](super::SessionEvents) gives each change.
    pub fn displays(&self) -> DisplayList {
        self.guarded(crate::displays::unknown(), |shared| shared.display_list())
    }

    /// Asks the host to show display `id` of its list. It returns at once: the session is
    /// `switching` from here until the first frame of that display was shown, or the host
    /// refused it, which [`SessionEvents::on_display_switched`](super::SessionEvents) says.
    /// What the person holds is released, as losing focus does, and no input is sent
    /// meanwhile. Choices made faster than the host takes them go out at most four times a
    /// second, the newest winning. The display already shown, while no switch is under way,
    /// is asked for nothing. A choice the host has not answered in 3 s is given up as one it
    /// could not show.
    pub fn select_display(&self, id: u8) -> Result<(), DisplayError> {
        self.guarded(Err(DisplayError::NotPresenting), |shared| {
            shared.select_display(id)
        })
    }
}

/// What a display is called: "Display 2 (external, 2560 × 1440)", with "not available" for
/// one the host will not switch to. Made of the numbers alone, so it names no device.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn display_label(display: HostDisplay) -> String {
    crate::displays::label(&display)
}

/// The `display` field of the hand forms' `--stats` line: `<id>/<n>`, the display shown and
/// how many the host lists, `-` for what is not known. `-` alone for a host that offers no
/// choice or has not answered.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn display_stat(list: DisplayList) -> String {
    crate::displays::stat(&list)
}

/// Where each display goes in a picker that draws the host's arrangement. A display whose
/// size in points is unknown takes its size from its pixels and scale.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn display_layout(displays: Vec<HostDisplay>) -> Vec<DisplayRect> {
    crate::displays::layout(&displays)
}

/// The fixed words of the Display menu and the pill's popover.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn display_words() -> DisplayWords {
    use crate::displays::words;
    DisplayWords {
        title: words::TITLE.to_owned(),
        next: words::NEXT.to_owned(),
        previous: words::PREVIOUS.to_owned(),
        unsupported: words::NO_CHOICE.to_owned(),
    }
}
