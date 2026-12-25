//! The notice strip, the prompt bar and the command palette above it.
use super::{highlight, layout, text, theme::Theme};
use crate::tui::{
    model::Tone,
    pairing_choices::{self, Choice},
    palette::{self, Entry},
    progress,
    state::{Overlay, PaletteState, Session, State},
};
use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Clear, Paragraph},
    Frame,
};
use std::time::Duration;

const PALETTE_ROWS: usize = 8;
const PALETTE_WIDTH: u16 = 76;
const USAGE_COLUMN: usize = 30;
const COMMANDS_TITLE: &str = " Commands ";
const PAIRINGS_TITLE: &str = " Saved pairings ";
/// A pairing's whole id, as `rdx devices` prints it.
const PAIRING_ID_COLUMN: usize = 12;
/// The longest of the words for which way a pairing goes, "controls this".
const DIRECTION_COLUMN: usize = 13;
const IDLE_PROMPT: &str = "Type / for commands";

/// The running command while one runs, with any note under it, else the last result or the
/// reason a session failed, wrapped over as many rows as the layout reserved for it. While a
/// join is in progress its line is the strip's last row, under whichever of those shows.
pub fn render_notice(frame: &mut Frame, area: Rect, state: &State, theme: Theme) {
    let columns = usize::from(area.width).saturating_sub(3);
    let room = state.notice_room();
    let mut lines: Vec<Line> = if let Some(running) = &state.running {
        let spin = text::spinner(state.frame);
        let shown = text::shown(&running.label, columns.saturating_sub(12));
        let style = theme.tone(Tone::Warn);
        let mut lines = vec![Line::styled(format!(" {spin} Running: {shown}…"), style)];
        if let Some(note) = palette::running_note(&running.label) {
            lines.extend(wrapped(note, area.width, room, style));
        }
        lines
    } else if let Some(notice) = &state.notice {
        wrapped(&notice.text, area.width, room, theme.tone(notice.tone))
    } else if let Session::Failed { message } = &state.session {
        // A failed session stays visible after its notice has gone.
        wrapped(message, area.width, room, theme.tone(Tone::Bad))
    } else {
        Vec::new()
    };
    lines.extend(progress_line(state, columns, theme));
    frame.render_widget(Paragraph::new(lines), area);
}

fn wrapped(value: &str, width: u16, rows: usize, style: Style) -> Vec<Line<'static>> {
    layout::notice_lines(value, width, rows)
        .into_iter()
        .map(|line| Line::styled(format!(" {line}"), style))
        .collect()
}

/// The fewest columns in which a label still says which computer it is.
const MIN_LABEL_COLUMNS: usize = 6;
/// What stands between the progress and the label.
const LABEL_MARK: &str = " · ";
/// Columns kept for the seconds beside the step, as in " 120 s".
const SECONDS_COLUMNS: usize = 6;

/// The line of a join in progress: a spinner, the step, how long it has taken, how long it can
/// take where that is known, and what is being joined. In a narrow terminal the label goes
/// first, then the limit, then the step behind the try of a reconnect; what is left is cut.
fn progress_line(state: &State, columns: usize, theme: Theme) -> Option<Line<'static>> {
    let shown = progress::shown(state)?;
    let step = step_words(&shown, columns);
    let mut line = format!("{step} {} s", shown.elapsed.as_secs());
    let limit = shown
        .limit
        .map(|limit| format!(" (up to {} s)", whole(limit)));
    let fits = |part: &String, line: &str| text::width(line) + text::width(part) <= columns;
    if let Some(limit) = limit.filter(|limit| fits(limit, &line)) {
        line.push_str(&limit);
    }
    let room = columns.saturating_sub(text::width(&line) + text::width(LABEL_MARK));
    let is_named = !shown.label.is_empty();
    if is_named && room >= MIN_LABEL_COLUMNS.min(text::width(shown.label)) {
        line.push_str(LABEL_MARK);
        line.push_str(&text::shown(shown.label, room));
    }
    let spin = text::spinner(state.frame);
    let text = format!(" {spin} {}", text::fit(&line, columns));
    Some(Line::styled(text, theme.accent()))
}

/// The step, behind the try of a reconnect when there is one and both fit beside the seconds.
fn step_words(shown: &progress::Shown<'_>, columns: usize) -> String {
    let both = |retry: &str| text::width(retry) + 1 + text::width(&shown.step) + SECONDS_COLUMNS;
    match &shown.retry {
        Some(retry) if both(retry) <= columns => format!("{retry} {}", shown.step),
        Some(retry) => retry.clone(),
        None => shown.step.to_string(),
    }
}

/// Whole seconds, rounded up: a limit of 14.2 seconds is "up to 15 s".
fn whole(limit: Duration) -> u64 {
    limit.as_secs() + u64::from(limit.subsec_nanos() > 0)
}

pub fn render_prompt(frame: &mut Frame, area: Rect, state: &State, theme: Theme) {
    let mut spans = vec![Span::styled(" › ", theme.accent())];
    match &state.overlay {
        Some(Overlay::Palette(palette)) => {
            let typed = text::shown_tail(&palette.input, usize::from(area.width).saturating_sub(6));
            spans.push(Span::raw(format!("/{typed}")));
            spans.push(Span::styled(
                " ",
                theme.base().add_modifier(Modifier::REVERSED),
            ));
        }
        _ => spans.push(Span::styled(IDLE_PROMPT, theme.dim())),
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The list in a card that sits on top of the prompt bar: the matching commands, or the
/// saved pairings to choose from where the command that was typed takes one.
pub fn render_palette(
    frame: &mut Frame,
    prompt: Rect,
    state: &State,
    palette: &PaletteState,
    theme: Theme,
) {
    let width = prompt.width.saturating_sub(2).min(PALETTE_WIDTH);
    let (title, lines) = palette_list(state, palette, usize::from(width), theme);
    let height = lines.len() as u16 + 2;
    let area = Rect::new(
        prompt.x + 1,
        prompt.y.saturating_sub(height),
        width,
        height.min(prompt.y),
    );
    let block = super::card(Span::styled(title, theme.accent()).into(), theme);
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).style(theme.base()).block(block), area);
}

/// The card's title and its rows, of which there is always at least one.
fn palette_list(
    state: &State,
    palette: &PaletteState,
    width: usize,
    theme: Theme,
) -> (&'static str, Vec<Line<'static>>) {
    let columns = width.saturating_sub(4);
    let pairings = pairing_choices::offered(state, &palette.input);
    if !pairings.is_empty() {
        let line = |choice: &Choice, is_selected| pairing_line(choice, columns, is_selected, theme);
        return (
            PAIRINGS_TITLE,
            windowed(&pairings, palette.selected, theme, line),
        );
    }
    let found = palette::matches(&palette.input);
    if found.is_empty() {
        let none = Line::styled(" No matching command.", theme.dim());
        return (COMMANDS_TITLE, vec![none]);
    }
    let line = |entry: &&Entry, is_selected| entry_line(entry, columns, is_selected, theme);
    (
        COMMANDS_TITLE,
        windowed(&found, palette.selected, theme, line),
    )
}

/// The window of rows around the selection, which is highlighted. The saved pairings can
/// become fewer behind an open palette, so a selection past the last row is shown on it,
/// which is where the next key takes it.
fn windowed<T>(
    rows: &[T],
    selected: usize,
    theme: Theme,
    line: impl Fn(&T, bool) -> Line<'static>,
) -> Vec<Line<'static>> {
    let selected = selected.min(rows.len().saturating_sub(1));
    let first = selected.saturating_sub(PALETTE_ROWS - 1);
    let shown = rows.iter().enumerate().skip(first).take(PALETTE_ROWS);
    shown
        .map(|(index, row)| highlight(line(row, index == selected), index == selected, theme))
        .collect()
}

/// A saved pairing to choose: its id, which is what the command takes, then what the
/// interface calls it and which way it goes. The name gives way first where the card is
/// narrow, because the id is what is filled in.
fn pairing_line(choice: &Choice, columns: usize, is_selected: bool, theme: Theme) -> Line<'static> {
    let marker = if is_selected { "▸" } else { " " };
    let name = columns.saturating_sub(PAIRING_ID_COLUMN + DIRECTION_COLUMN + 2);
    Line::from(vec![
        Span::styled(
            format!("{marker}{} ", text::cell(&choice.id, PAIRING_ID_COLUMN)),
            theme.accent(),
        ),
        Span::raw(format!("{} ", text::cell(&choice.name, name))),
        Span::styled(text::cell(choice.direction, DIRECTION_COLUMN), theme.dim()),
    ])
}

fn entry_line(entry: &Entry, columns: usize, is_selected: bool, theme: Theme) -> Line<'static> {
    let usage = match entry.arg {
        Some(arg) => format!("/{} {arg}", entry.name),
        None => format!("/{}", entry.name),
    };
    // The usage is where the palette says what a command takes, so it is never cut: one that
    // is wider than its column takes the room from its own summary.
    let usage_columns = USAGE_COLUMN.max(text::width(&usage));
    let marker = if is_selected { "▸" } else { " " };
    Line::from(vec![
        Span::styled(
            format!("{marker}{}", text::cell(&usage, usage_columns)),
            theme.accent(),
        ),
        Span::styled(
            format!(
                " {}",
                text::shown(entry.summary, columns.saturating_sub(usage_columns + 1))
            ),
            theme.dim(),
        ),
    ])
}
