//! Screen geometry shared by drawing and mouse hit-testing, so a click lands on the row that
//! was drawn there.
use super::text;
use crate::tui::state::Tab;
use ratatui::layout::{Constraint, Layout, Rect, Size};
use ratatui::widgets::Block;
use std::ops::Range;

pub const MIN_WIDTH: u16 = 60;
pub const MIN_HEIGHT: u16 = 16;
/// Most rows the notes under the device list take.
pub const MAX_WARNING_ROWS: usize = 3;
const NOTE_ROWS: u16 = 3;
/// Most rows a notice may take; a longer one is cut with an ellipsis.
pub const MAX_NOTICE_ROWS: usize = 3;
/// Columns a notice loses to its margin: one before it and one after. A third would leave
/// the sentence for a host that refuses this device (`refusal::NOT_ALLOWED`) a word over
/// `MAX_NOTICE_ROWS` at `MIN_WIDTH`, where it has to be read whole.
const NOTICE_MARGIN: usize = 2;

#[derive(Debug, Clone, Copy)]
pub struct Areas {
    pub title: Rect,
    pub tabs: Rect,
    pub body: Rect,
    /// What just happened; blank when nothing did.
    pub notice: Rect,
    pub prompt: Rect,
    pub footer: Rect,
}

pub fn is_too_small(size: Size) -> bool {
    size.width < MIN_WIDTH || size.height < MIN_HEIGHT
}

/// A notice as it is drawn: cleaned, wrapped at word breaks to the width of a `width`-column
/// screen and at most `rows` rows, which is `MAX_NOTICE_ROWS` unless the strip also shows the
/// progress line of a join (`State::notice_room`). The layout and the drawing both use this,
/// so the space reserved for a notice is the space it takes.
pub fn notice_lines(value: &str, width: u16, rows: usize) -> Vec<String> {
    let columns = usize::from(width).saturating_sub(NOTICE_MARGIN);
    text::wrap(value, columns, rows)
}

/// Columns a line of the activity log loses to its card's borders and its own margin.
const LOG_MARGIN: usize = 6;
/// Columns the activity log has for a line at the smallest supported size.
const MIN_LOG_COLUMNS: usize = MIN_WIDTH as usize - LOG_MARGIN;

/// Columns the activity log has for a line of an entry. The drawing and the count of its
/// rows both wrap a longer line to this (`text::rows`), so the log scrolls to its last row.
pub fn log_columns(size: Size) -> usize {
    usize::from(size.width).saturating_sub(LOG_MARGIN)
}

/// A sentence for the activity log, cleaned and wrapped to the columns the log has at the
/// smallest supported size, so that it is the same lines at every size.
pub fn log_lines(value: &str) -> Vec<String> {
    text::wrap(value, MIN_LOG_COLUMNS, usize::MAX)
}

pub fn areas(area: Rect, notice_rows: u16) -> Areas {
    let [title, tabs, body, notice, prompt, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(notice_rows),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(area);
    Areas {
        title,
        tabs,
        body,
        notice,
        prompt,
        footer,
    }
}

pub fn tab_label(tab: Tab) -> String {
    format!(" {} {} ", tab.index() + 1, tab.title())
}

/// Columns each tab label occupies on the tab row, one blank column between labels.
pub fn tab_ranges() -> Vec<(Tab, Range<u16>)> {
    let mut start = 1u16;
    Tab::ALL
        .iter()
        .map(|tab| {
            let width = tab_label(*tab).chars().count() as u16;
            let range = start..start + width;
            start = range.end + 1;
            (*tab, range)
        })
        .collect()
}

pub fn tab_at(column: u16) -> Option<Tab> {
    tab_ranges()
        .into_iter()
        .find(|(_, range)| range.contains(&column))
        .map(|(tab, _)| tab)
}

/// Rows of the list column from which each group is drawn as a box. Below that the borders
/// of four boxes would take eight rows from the rows themselves, so each group gets a one-line
/// heading instead and none is dropped.
const BOXED_MIN_ROWS: u16 = 16;
/// The Devices list's groups, in reading order: Local, Tailscale, Not responding, Offline.
pub const GROUPS: usize = rdx_devices::rows::Group::COUNT;
/// The group whose last line says which machines are scanned.
const TRACKED_GROUP: usize = 1;

/// What the geometry of the Devices list depends on besides the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupNeeds {
    /// The lines each group would fill with room to spare: its rows, or the one line that says
    /// it has none. An empty group that says nothing wants no line.
    pub lines: [u16; GROUPS],
    /// The group that holds the cursor, which is given its lines first.
    pub focus: usize,
    pub has_tracking_line: bool,
}

/// Where one group of the Devices list is drawn.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct GroupArea {
    /// The whole group: its box or heading, and what is inside.
    pub frame: Rect,
    /// Where its rows are drawn, or the line that says it has none.
    pub rows: Rect,
    /// The line under the rows; no height where the group has none or it does not fit.
    pub note: Rect,
}

#[derive(Debug, Clone, Copy)]
pub struct DevicesAreas {
    pub groups: [GroupArea; GROUPS],
    /// Each group is a box; otherwise each has a one-line heading.
    pub is_boxed: bool,
    pub detail: Rect,
    pub warnings: Rect,
}

pub fn warning_rows(count: usize) -> u16 {
    count.min(MAX_WARNING_ROWS) as u16
}

/// Splits the `available` lines of the list column between the groups. Every group that has
/// something to show keeps one line, so each stays on screen and its rows can be reached with
/// the cursor. The rest goes to the group holding the cursor, then to the others in reading
/// order, each up to what it would fill.
fn share(needs: GroupNeeds, available: u16) -> [u16; GROUPS] {
    let mut wants = needs.lines;
    wants[TRACKED_GROUP] = wants[TRACKED_GROUP].saturating_add(needs.has_tracking_line.into());
    let order = [needs.focus.min(GROUPS - 1), 0, 1, 2, 3];
    let mut given = [0; GROUPS];
    let mut left = available;
    for limit in [1, u16::MAX] {
        for index in order {
            let more = wants[index]
                .min(limit)
                .saturating_sub(given[index])
                .min(left);
            given[index] += more;
            left -= more;
        }
    }
    given
}

fn group_area(frame: Rect, lines: u16, is_boxed: bool, is_note_wanted: bool) -> GroupArea {
    let inset = u16::from(is_boxed);
    // With a single line the group shows a row rather than the note about all of them.
    let has_note = is_note_wanted && lines >= 2;
    let rows = Rect::new(
        frame.x + inset,
        frame.y + 1,
        frame.width.saturating_sub(2 * inset),
        lines - u16::from(has_note),
    );
    let note = Rect::new(rows.x, rows.bottom(), rows.width, u16::from(has_note));
    GroupArea { frame, rows, note }
}

/// The groups stacked in the list column. The last one takes the rows nothing asked
/// for, so the column ends where the detail pane beside it does.
fn group_areas(column: Rect, needs: GroupNeeds) -> ([GroupArea; GROUPS], bool) {
    let is_boxed = column.height >= BOXED_MIN_ROWS;
    let chrome = if is_boxed { 2 } else { 1 };
    let content = column.height.saturating_sub(chrome * GROUPS as u16);
    let given = share(needs, content);
    let mut groups = [GroupArea::default(); GROUPS];
    let mut top = column.y;
    for (index, lines) in given.into_iter().enumerate() {
        let height = if index == GROUPS - 1 {
            column.bottom().saturating_sub(top)
        } else {
            chrome + lines
        };
        let frame = Rect::new(column.x, top, column.width, height);
        let is_note_wanted = index == TRACKED_GROUP && needs.has_tracking_line;
        groups[index] = group_area(frame, lines, is_boxed, is_note_wanted);
        top += height;
    }
    (groups, is_boxed)
}

/// The Devices tab: the groups in the left column, the detail pane beside them, and the
/// notes below both. Drawing and the mouse both take their geometry from here.
pub fn devices(body: Rect, warnings: usize, needs: GroupNeeds) -> DevicesAreas {
    let [main, warnings] = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(warning_rows(warnings)),
    ])
    .areas(body);
    let list_width = (main.width * 2 / 5).clamp(30, 48);
    let [list, detail] =
        Layout::horizontal([Constraint::Length(list_width), Constraint::Min(0)]).areas(main);
    let (groups, is_boxed) = group_areas(list, needs);
    DevicesAreas {
        groups,
        is_boxed,
        detail,
        warnings,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DoctorAreas {
    pub table: Rect,
    pub note: Rect,
}

pub fn doctor(body: Rect) -> DoctorAreas {
    let [table, note] =
        Layout::vertical([Constraint::Min(3), Constraint::Length(NOTE_ROWS)]).areas(body);
    DoctorAreas { table, note }
}

/// The region inside the list border where a tab with one list draws its rows. None for the
/// Devices tab, whose three groups each have a region of their own (see `devices`).
pub fn viewport(size: Size, tab: Tab, notice_rows: u16) -> Option<Rect> {
    let body = areas(Rect::new(0, 0, size.width, size.height), notice_rows).body;
    let frame = Block::bordered();
    match tab {
        Tab::Devices => None,
        Tab::Pairings => {
            let inner = frame.inner(body);
            Some(Rect::new(
                inner.x,
                inner.y + 1,
                inner.width,
                inner.height.saturating_sub(1),
            ))
        }
        Tab::Doctor => Some(frame.inner(doctor(body).table)),
        Tab::Host => Some(frame.inner(body)),
    }
}

/// Rows of the track card that are not machines: its border, two lines above them, one below.
const TRACK_CHROME: u16 = 5;

/// Machines the track card shows at once. The card is drawn inside the body, so the notice
/// and the key hints stay visible under it. `has_this_computer` is whether the card has its
/// line about the computer the interface runs on, which takes a row from the machines.
pub fn track_rows(size: Size, notice_rows: u16, has_this_computer: bool) -> usize {
    let body = areas(Rect::new(0, 0, size.width, size.height), notice_rows).body;
    let chrome = TRACK_CHROME + u16::from(has_this_computer);
    usize::from(body.height.saturating_sub(chrome)).max(1)
}

/// Rows of the access card that are not the lines it lists: its border, the rule and the
/// heading above them, and the keys below.
const ACCESS_CHROME: u16 = 5;

/// Lines the access card lists at once. Like the track card it is drawn inside the body.
pub fn access_rows(size: Size, notice_rows: u16) -> usize {
    let body = areas(Rect::new(0, 0, size.width, size.height), notice_rows).body;
    usize::from(body.height.saturating_sub(ACCESS_CHROME)).max(1)
}

/// Rows the activity log shows inside its card, which covers the body.
pub fn log_rows(size: Size, notice_rows: u16) -> usize {
    let body = areas(Rect::new(0, 0, size.width, size.height), notice_rows).body;
    usize::from(Block::bordered().inner(body).height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_notice_wraps_at_word_breaks_and_is_cut_after_three_rows() {
        let words = "Tailscale is not running so that name cannot be looked up and a computer on this network can be picked from the Nearby list instead";
        let lines = notice_lines(words, 30, MAX_NOTICE_ROWS);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines.iter().all(|line| text::width(line) <= 28));
        assert!(lines[2].ends_with('…'));
        assert_eq!(notice_lines("short", 80, MAX_NOTICE_ROWS), ["short"]);
        assert_eq!(notice_lines("", 80, MAX_NOTICE_ROWS), [""]);
    }

    #[test]
    fn a_word_longer_than_a_row_is_split_and_nothing_is_lost_in_a_fitting_notice() {
        let lines = notice_lines(&"x".repeat(40), 32, MAX_NOTICE_ROWS);
        assert_eq!(lines, ["x".repeat(30), "x".repeat(10)]);
        let fitting = "one two three four five six";
        let wrapped = notice_lines(fitting, 20, MAX_NOTICE_ROWS);
        assert_eq!(wrapped.join(" "), fitting);
    }

    /// The lines each group is given in a list column of `height` rows: its rows and note.
    fn given(height: u16, lines: [u16; GROUPS], focus: usize) -> ([u16; GROUPS], bool) {
        let needs = GroupNeeds {
            lines,
            focus,
            has_tracking_line: true,
        };
        let areas = devices(Rect::new(0, 2, 80, height), 0, needs);
        // The groups fill the column from its top to its bottom without a gap.
        let frames = areas.groups.map(|group| group.frame);
        assert_eq!(frames[0].y, 2);
        assert_eq!(frames[0].bottom(), frames[1].y);
        assert_eq!(frames[1].bottom(), frames[2].y);
        assert_eq!(frames[2].bottom(), frames[3].y);
        assert_eq!(frames[3].bottom(), 2 + height);
        let lines = areas
            .groups
            .map(|group| group.rows.height + group.note.height);
        (lines, areas.is_boxed)
    }

    #[test]
    fn the_groups_share_the_column_with_the_cursors_group_first_and_none_dropped() {
        // Room for everything: each group gets its rows, Tailscale its tracking line, and an
        // empty Not responding group is only its title.
        assert_eq!(given(23, [2, 5, 0, 3], 0), ([2, 6, 0, 3], true));
        // The smallest screen has eight rows left under four headings: every group with
        // something to show keeps a line, and the group with the cursor gets the rest first.
        assert_eq!(given(12, [4, 9, 0, 6], 0), ([4, 3, 0, 1], false));
        assert_eq!(given(12, [4, 9, 0, 6], 1), ([1, 6, 0, 1], false));
        assert_eq!(given(12, [4, 9, 0, 6], 3), ([1, 1, 0, 6], false));
        // With the notes and a long notice three rows are left: one row a group, no line
        // about tracking.
        let needs = GroupNeeds {
            lines: [4, 9, 0, 6],
            focus: 3,
            has_tracking_line: true,
        };
        let tight = devices(Rect::new(0, 2, 60, 7), 0, needs);
        assert_eq!(tight.groups.map(|group| group.rows.height), [1, 1, 0, 1]);
        assert_eq!(tight.groups[1].note.height, 0);
        // An empty Offline group is only its title.
        assert_eq!(given(12, [1, 2, 0, 0], 1), ([1, 3, 0, 0], false));
    }

    #[test]
    fn tab_labels_do_not_overlap_and_hit_test_to_their_tab() {
        let ranges = tab_ranges();
        assert!(ranges
            .windows(2)
            .all(|pair| pair[0].1.end < pair[1].1.start));
        for (tab, range) in &ranges {
            assert_eq!(tab_at(range.start), Some(*tab));
            assert_eq!(tab_at(range.end - 1), Some(*tab));
            assert_eq!(tab_at(range.end), None);
        }
    }
}
