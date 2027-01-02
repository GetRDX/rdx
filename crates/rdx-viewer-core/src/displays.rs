//! The host's displays as the session holds them (the display-switch design, sections 3, 6
//! and 8): the newest DISPLAY_STATE, the choice that waits to go out and the one the host has
//! yet to answer, the sentences a switch leaves, and the words and numbers a shell shows of a
//! display. Everything here is made of the host's numbers: no string crosses the wire, so no
//! device name can reach a label, a log line or a journal record.
//!
//! The cell is shared between the facade's calls, which choose, and the session's thread,
//! which sends and reads (`run::display_lane`).

use crate::facade::{
    DisplayAvailability, DisplayError, DisplayList, DisplayReason, DisplayRect, DisplayRefusal,
    HostDisplay,
};
#[cfg(feature = "media")]
use crate::quality::sender::next_serial;
#[cfg(not(feature = "media"))]
fn next_serial(serial: u16) -> u16 {
    match serial.wrapping_add(1) {
        0 => 1,
        next => next,
    }
}
use rdx_input::displays::{
    is_at_or_after, Entry, PictureReason, Select, SelectResult, Spacing, State, SEND_INTERVAL,
};
use std::time::Duration;

/// The fixed words and the sentences of a switch.
pub(crate) mod words {
    pub(crate) const TITLE: &str = "Display";
    pub(crate) const NEXT: &str = "Next Display";
    pub(crate) const PREVIOUS: &str = "Previous Display";
    /// The menu's line toward a host that offers no choice.
    pub(crate) const NO_CHOICE: &str = "This host does not offer a choice of displays";
    pub(crate) const REMOVED: &str =
        "The host's display was disconnected. Showing its main display.";
    pub(crate) const NOT_SHOWN: &str = "The host could not show that display.";
    pub(crate) const NONE: &str = "The host has no display to show.";
    pub(crate) const UNSUPPORTED: &str =
        "That computer does not offer a choice of displays. Showing its main display.";

    /// `--display` named a place beyond the host's first list of `count`.
    pub(crate) fn out_of_range(count: usize) -> String {
        let noun = if count == 1 { "display" } else { "displays" };
        format!("That computer has {count} {noun}. Showing display 1.")
    }
}

/// The list of a session whose host has not answered.
pub(crate) fn unknown() -> DisplayList {
    DisplayList {
        availability: DisplayAvailability::Unknown,
        current: None,
        switching: false,
        displays: Vec::new(),
    }
}

fn host_display(entry: &Entry) -> HostDisplay {
    HostDisplay {
        id: entry.id,
        is_main: entry.is_main,
        is_builtin: entry.is_built_in,
        is_mirrored: entry.is_mirrored,
        is_selectable: entry.is_selectable,
        pixel_width: entry.pixel_width,
        pixel_height: entry.pixel_height,
        scale_percent: entry.scale_percent,
        x: entry.x,
        y: entry.y,
        width: entry.width,
        height: entry.height,
        refresh_hz: entry.refresh_hz,
        rotation_quarters: entry.rotation,
    }
}

pub(crate) fn reason(reason: PictureReason) -> DisplayReason {
    match reason {
        PictureReason::SessionStart => DisplayReason::Start,
        PictureReason::Requested => DisplayReason::Requested,
        PictureReason::DisplayRemoved => DisplayReason::DisplayRemoved,
        PictureReason::GeometryChanged => DisplayReason::GeometryChanged,
        PictureReason::CaptureFailed => DisplayReason::CaptureFailed,
        PictureReason::Other(_) => DisplayReason::Other,
    }
}

/// A reason as the log and the journal hold it: a fixed word.
pub(crate) fn reason_word(reason: DisplayReason) -> &'static str {
    match reason {
        DisplayReason::Start => "start",
        DisplayReason::Requested => "requested",
        DisplayReason::DisplayRemoved => "display_removed",
        DisplayReason::GeometryChanged => "geometry_changed",
        DisplayReason::CaptureFailed => "capture_failed",
        DisplayReason::Other => "other",
    }
}

/// What a select's result refuses; None for one that was applied. A number this viewer does
/// not know is a display the host could not show.
fn refusal(result: SelectResult) -> Option<DisplayRefusal> {
    match result {
        SelectResult::Applied => None,
        SelectResult::NoSuchDisplay => Some(DisplayRefusal::NoSuchDisplay),
        SelectResult::CaptureFailed | SelectResult::Other(_) => Some(DisplayRefusal::CaptureFailed),
    }
}

/// See [`crate::facade::display_label`].
pub(crate) fn label(display: &HostDisplay) -> String {
    let kind = if display.is_builtin {
        "built-in"
    } else {
        "external"
    };
    let unavailable = if display.is_selectable {
        ""
    } else {
        ", not available"
    };
    format!(
        "{} {} ({kind}, {} × {}{unavailable})",
        words::TITLE,
        display.id,
        display.pixel_width,
        display.pixel_height
    )
}

/// See [`crate::facade::display_stat`].
pub(crate) fn stat(list: &DisplayList) -> String {
    if list.availability != DisplayAvailability::Available {
        return "-".to_owned();
    }
    let current = list
        .current
        .map_or_else(|| "-".to_owned(), |id| id.to_string());
    format!("{current}/{}", list.displays.len())
}

/// A display's extent in points along one axis: as the host gave it, else its pixels at its
/// scale, else its pixels; never 0, so that every display has a place.
fn extent(points: u16, pixels: u16, scale_percent: u16) -> i64 {
    if points > 0 {
        return i64::from(points);
    }
    let derived = match scale_percent {
        0 => i64::from(pixels),
        scale => i64::from(pixels) * 100 / i64::from(scale),
    };
    derived.max(1)
}

/// See [`crate::facade::display_layout`]. The arithmetic is in 64 bits, where the widest
/// arrangement of 32-bit positions and 16-bit sizes fits.
pub(crate) fn layout(displays: &[HostDisplay]) -> Vec<DisplayRect> {
    let rects: Vec<(u8, i64, i64, i64, i64)> = displays
        .iter()
        .map(|display| {
            let width = extent(display.width, display.pixel_width, display.scale_percent);
            let height = extent(display.height, display.pixel_height, display.scale_percent);
            (
                display.id,
                i64::from(display.x),
                i64::from(display.y),
                width,
                height,
            )
        })
        .collect();
    let left = rects.iter().map(|rect| rect.1).min().unwrap_or(0);
    let top = rects.iter().map(|rect| rect.2).min().unwrap_or(0);
    let right = rects.iter().map(|rect| rect.1 + rect.3).max().unwrap_or(0);
    let bottom = rects.iter().map(|rect| rect.2 + rect.4).max().unwrap_or(0);
    let side = (right - left).max(bottom - top).max(1) as f64;
    rects
        .into_iter()
        .map(|(id, x, y, width, height)| DisplayRect {
            id,
            x: (x - left) as f64 / side,
            y: (y - top) as f64 / side,
            width: width as f64 / side,
            height: height as f64 / side,
        })
        .collect()
}

/// A choice that went out, or waits to, and that the host has not answered yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Asked {
    pub serial: u16,
    /// When it was made, on the core's clock: a switch's time runs from here.
    pub at: Duration,
}

/// A picture the session waits to show: the state that began it, as the switch needs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Picture {
    pub picture_gen: u16,
    /// The Direct `layout_gen` of its first frame.
    pub layout_gen: u16,
    pub reason: DisplayReason,
    /// None when the host has no display to show.
    pub display: Option<u8>,
    /// The display's pixels, for the journal.
    pub pixels: Option<(u16, u16)>,
    /// The host holds input until it hears DISPLAY_READY of this picture.
    pub needs_ready: bool,
    /// Input waits for it: a picture after the first, or one whose input the host holds.
    pub is_switch: bool,
    /// When this viewer asked for it, for one it asked for.
    pub requested_at: Option<Duration>,
}

/// What a DISPLAY_STATE changed.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Arrived {
    /// It began a picture.
    pub picture: Option<Picture>,
    /// It refused the newest choice.
    pub refused: Option<DisplayRefusal>,
    /// It is the session's first list.
    pub is_first: bool,
}

/// The session's displays, between the facade and the session's thread.
pub(crate) struct DisplayCell {
    pub availability: DisplayAvailability,
    /// The host's newest state.
    pub state: Option<State>,
    /// A switch is under way: a choice the host has not answered, or a picture not yet shown
    /// that input waits for.
    pub is_switching: bool,
    /// What the person is told of the displays while the session presents.
    pub told: Option<String>,
    /// The serial of the newest choice, 0 before any.
    serial: u16,
    /// The choice that waits to go out, at most four a second.
    pub selects: Spacing<Select>,
    pub asked: Option<Asked>,
    /// The list the shell was given last.
    given: Option<DisplayList>,
}

impl Default for DisplayCell {
    fn default() -> Self {
        Self {
            availability: DisplayAvailability::Unknown,
            state: None,
            is_switching: false,
            told: None,
            serial: 0,
            selects: Spacing::new(SEND_INTERVAL),
            asked: None,
            given: None,
        }
    }
}

impl DisplayCell {
    pub(crate) fn list(&self) -> DisplayList {
        let state = self.state.as_ref();
        DisplayList {
            availability: self.availability,
            current: state
                .map(|state| state.current_display)
                .filter(|id| *id != 0),
            switching: self.is_switching,
            displays: state.map_or_else(Vec::new, |state| {
                state.displays.iter().map(host_display).collect()
            }),
        }
    }

    /// The list, when it is not the one the shell was given last.
    pub(crate) fn changed_list(&mut self) -> Option<DisplayList> {
        let list = self.list();
        if self.given.as_ref() == Some(&list) {
            return None;
        }
        self.given = Some(list.clone());
        Some(list)
    }

    /// `ViewerSession::select_display`: true when a choice was made, false when the display
    /// is shown already and nothing is under way.
    pub(crate) fn select(
        &mut self,
        id: u8,
        is_presenting: bool,
        now: Duration,
    ) -> Result<bool, DisplayError> {
        if self.availability != DisplayAvailability::Available {
            return Err(DisplayError::HostUnsupported);
        }
        let Some(state) = self.state.as_ref().filter(|_| is_presenting) else {
            return Err(DisplayError::NotPresenting);
        };
        let refusal = match state.displays.iter().find(|entry| entry.id == id) {
            None => Some(DisplayError::UnknownDisplay),
            Some(entry) if !entry.is_selectable => Some(DisplayError::NotSelectable),
            Some(_) => None,
        };
        if let Some(refusal) = refusal {
            // A shell that reads only `told()` says why nothing happened.
            self.told = Some(words::NOT_SHOWN.to_owned());
            return Err(refusal);
        }
        if state.current_display == id && !self.is_switching {
            return Ok(false);
        }
        // A refusal of this choice must read as new, even when its words are the last one's.
        self.told = None;
        self.ask(id, now);
        Ok(true)
    }

    /// Makes a choice of display `id`, whether or not the session presents: the newest wins.
    pub(crate) fn ask(&mut self, id: u8, now: Duration) {
        self.serial = next_serial(self.serial);
        let serial = self.serial;
        self.selects.offer(Select {
            display: id,
            serial,
        });
        self.asked = Some(Asked { serial, at: now });
        self.is_switching = true;
    }

    /// A DISPLAY_STATE arrived: it replaces the one before.
    pub(crate) fn arrive(&mut self, state: State) -> Arrived {
        let before = self.state.as_ref().map(|state| state.picture_gen);
        let is_new_picture = before != Some(state.picture_gen);
        // A serial of 0 answers nothing: it is no serial.
        let answered = self.asked.filter(|asked| {
            state.select_serial != 0 && is_at_or_after(state.select_serial, asked.serial)
        });
        let mut arrived = Arrived {
            is_first: before.is_none(),
            ..Arrived::default()
        };
        let mut requested_at = None;
        if let Some(asked) = answered {
            self.asked = None;
            arrived.refused = refusal(state.select_result);
            if arrived.refused.is_none() && is_new_picture {
                requested_at = Some(asked.at);
            }
        }
        if is_new_picture {
            let display = Some(state.current_display).filter(|id| *id != 0);
            let entry = state
                .displays
                .iter()
                .find(|entry| Some(entry.id) == display);
            arrived.picture = Some(Picture {
                picture_gen: state.picture_gen,
                layout_gen: state.layout_gen,
                reason: reason(state.reason),
                display,
                pixels: entry.map(|entry| (entry.pixel_width, entry.pixel_height)),
                needs_ready: state.is_input_held,
                is_switch: before.is_some() || state.is_input_held,
                requested_at,
            });
        }
        self.state = Some(state);
        arrived
    }

    /// Whether a switch is under way, from what waits: a choice the host has not answered,
    /// or a picture that input waits for (`is_awaited`).
    pub(crate) fn settle(&mut self, is_awaited: bool) {
        self.is_switching = self.asked.is_some() || is_awaited;
    }

    /// The reason of the picture shown now, for a refusal that leaves it.
    pub(crate) fn current_reason(&self) -> DisplayReason {
        self.state
            .as_ref()
            .map_or(DisplayReason::Start, |state| reason(state.reason))
    }
}

#[cfg(test)]
mod tests;
