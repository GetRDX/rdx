//! The activity log overlay: what the commands of this run printed, and the steps of its joins.
use super::{card, layout, text, theme::Theme};
use crate::tui::{
    model::Tone,
    state::{LogEntry, LogView, State},
};
use ratatui::{
    layout::Rect,
    text::{Line, Span},
    widgets::{Clear, Paragraph},
    Frame,
};

pub fn render(frame: &mut Frame, body: Rect, state: &State, view: LogView, theme: Theme) {
    let title = format!(" Activity log ({}) ", state.log.len());
    let block = card(Span::styled(title, theme.accent()).into(), theme);
    let inner = block.inner(body);
    frame.render_widget(Clear, body);
    frame.render_widget(block, body);
    if state.log.is_empty() {
        let message = " No command has run and nothing was joined yet.";
        frame.render_widget(Paragraph::new(Line::styled(message, theme.dim())), inner);
        return;
    }
    let columns = layout::log_columns(state.size);
    let lines: Vec<Line> = state
        .log
        .iter()
        .flat_map(|entry| entry_lines(entry, columns, theme))
        .skip(view.scroll.min(state.max_log_scroll()))
        .take(usize::from(inner.height))
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

fn entry_lines(entry: &LogEntry, columns: usize, theme: Theme) -> Vec<Line<'static>> {
    let (glyph, tone) = if entry.has_succeeded {
        ("✓", Tone::Good)
    } else {
        ("✗", Tone::Bad)
    };
    let header = Line::styled(
        format!(" {glyph} {}", text::shown(&entry.label, columns)),
        theme.tone(tone),
    );
    // A line is never cut: the last words of a failed command are often what to do about it.
    let rows = entry
        .lines
        .iter()
        .flat_map(|line| text::rows(line, columns));
    let output = rows.map(|row| Line::styled(format!("   {row}"), theme.dim()));
    std::iter::once(header).chain(output).collect()
}
