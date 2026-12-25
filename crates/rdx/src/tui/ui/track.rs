//! The track card: this owner's Tailscale machines, each with a mark that says whether it is
//! tracked. It is drawn inside the body, so the notice that answers a key stays visible.
use super::{card, highlight, modal, text, theme::Theme};
use crate::tui::{
    model::Tone,
    state::{State, TrackCard, TrackedFile},
    tracking::{self, TrackRow},
};
use ratatui::{
    layout::Rect,
    text::{Line, Span},
    widgets::{Clear, Paragraph},
    Frame,
};

const WIDTH: u16 = 58;
/// The widest word in it is "not in tailnet".
const PRESENCE_COLUMN: usize = 14;
/// A row's margin, its mark and the gaps beside the name.
const MARK_COLUMNS: usize = 6;
const KEYS: &str = " a add · r remove · Space toggle · Esc close";
const THIS_COMPUTER: &str = " This computer: ";
const NOT_LISTED: &str = " (not listed: it cannot join itself)";
/// Where the card cannot be made wide enough for the reason.
const NOT_LISTED_SHORT: &str = " (not listed)";

/// The computer the interface runs on. Tailscale lists only the other machines, so without
/// this line it looks as if one were missing.
fn this_computer(name: &str, columns: usize, theme: Theme) -> Line<'static> {
    let suffix = if this_computer_columns(name) <= columns {
        NOT_LISTED
    } else {
        NOT_LISTED_SHORT
    };
    let taken = text::width(THIS_COMPUTER) + text::width(suffix);
    let name = text::shown(name, columns.saturating_sub(taken));
    Line::styled(format!("{THIS_COMPUTER}{name}{suffix}"), theme.dim())
}

/// Columns the line takes with the whole name and the whole reason.
fn this_computer_columns(name: &str) -> usize {
    let name = text::shown(name, usize::MAX);
    text::width(THIS_COMPUTER) + text::width(&name) + text::width(NOT_LISTED)
}

/// How many machines are tracked, which is what decides what the Devices list scans.
fn header(state: &State, theme: Theme) -> Line<'static> {
    if state.tracking.file == TrackedFile::Unreadable {
        let text = " Tracking is unavailable: the saved file cannot be read";
        return Line::styled(text, theme.tone(Tone::Warn));
    }
    Line::from(match state.tracking.tracked.len() {
        0 => " Nothing tracked: every machine is scanned".to_owned(),
        count => format!(" {count} tracked"),
    })
}

/// What the list under it is: still being read, unreadable, or the machines and how many.
fn status(state: &State, count: usize, columns: usize, theme: Theme) -> Line<'static> {
    let load = &state.tracking.load;
    if let Some(reason) = &load.error {
        let text = format!(" {}", text::shown(reason, columns.saturating_sub(1)));
        return Line::styled(text, theme.tone(Tone::Bad));
    }
    let text = if load.is_in_flight {
        format!(" {} Reading Tailscale…", text::spinner(state.frame))
    } else if count > tracking::visible_rows(state) {
        format!(" Your Tailscale machines ({count}, ↑↓ scrolls):")
    } else {
        " Your Tailscale machines:".to_owned()
    };
    Line::styled(text, theme.dim())
}

fn machine(row: &TrackRow, is_selected: bool, columns: usize, theme: Theme) -> Line<'static> {
    let mark = if row.is_tracked { "[x]" } else { "[ ]" };
    let name_columns = columns.saturating_sub(MARK_COLUMNS + PRESENCE_COLUMN);
    let name = text::cell(&tracking::label(&row.name), name_columns);
    let presence = text::cell(row.presence.word(), PRESENCE_COLUMN);
    let line = Line::from(vec![
        Span::raw(format!(" {mark} {name} ")),
        Span::styled(presence, theme.dim()),
    ]);
    highlight(line, is_selected, theme)
}

/// The machines in view, or the one line that says why there are none.
fn machines(
    rows: &[TrackRow],
    track: &TrackCard,
    state: &State,
    columns: usize,
) -> Vec<Line<'static>> {
    let theme = state.theme;
    if rows.is_empty() {
        let text = if tracking::is_tailnet_read(state) {
            " No other machine of yours is in Tailscale."
        } else {
            ""
        };
        return vec![Line::styled(text, theme.dim())];
    }
    let visible = tracking::visible_rows(state);
    let shown = rows.iter().enumerate().skip(track.cursor.offset);
    shown
        .take(visible)
        .map(|(index, row)| machine(row, index == track.cursor.selected, columns, theme))
        .collect()
}

pub fn render(frame: &mut Frame, body: Rect, state: &State, track: &TrackCard, theme: Theme) {
    let rows = tracking::rows(state);
    let computer = state.this_computer.as_deref();
    // Wider where the body allows it, so the line about this computer is not cut.
    let wanted = computer.map_or(0, |name| this_computer_columns(name) + 2);
    let width = WIDTH
        .max(u16::try_from(wanted).unwrap_or(u16::MAX))
        .min(body.width);
    let columns = usize::from(width).saturating_sub(2);
    let mut lines: Vec<Line> = computer
        .map(|name| this_computer(name, columns, theme))
        .into_iter()
        .collect();
    lines.extend([
        header(state, theme),
        status(state, rows.len(), columns, theme),
    ]);
    lines.extend(machines(&rows, track, state, columns));
    lines.push(Line::styled(KEYS, theme.dim()));
    let area = modal::centered(body, width, lines.len() as u16 + 2);
    let title = Span::styled(" Track devices ", theme.accent());
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines)
            .style(theme.base())
            .block(card(title.into(), theme)),
        area,
    );
}
