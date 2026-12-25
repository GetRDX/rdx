//! Doctor tab: what the read-only capability report established, and under it one line that
//! says where the things doctor does not check are shown. Loading it never asks for a permission.
use super::{card, highlight, layout, text, theme::Theme};
use crate::discovery::safe_text;
use crate::tui::{model::DoctorRow, state::State};
use ratatui::{
    layout::{Margin, Rect},
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
    Frame,
};

const NAME_COLUMN: usize = 24;
const STATE_COLUMN: usize = 15;
/// Spaces around the columns: glyph gap, two after the name, one after the state.
const SPACING: usize = 5;

pub fn render(frame: &mut Frame, body: Rect, state: &State, theme: Theme) {
    let areas = layout::doctor(body);
    let block = card(title(state, body.width, theme), theme);
    let inner = block.inner(areas.table);
    frame.render_widget(block, areas.table);
    render_rows(frame, inner, state, theme);
    if let Some(info) = &state.doctor_info {
        let note = Paragraph::new(safe_text(&info.note))
            .style(theme.dim())
            .wrap(Wrap { trim: true });
        frame.render_widget(note, areas.note.inner(Margin::new(1, 0)));
    }
}

fn render_rows(frame: &mut Frame, inner: Rect, state: &State, theme: Theme) {
    let pane = &state.doctor;
    if pane.items.is_empty() {
        let message = Line::styled(" Inspecting this computer…", theme.dim());
        frame.render_widget(Paragraph::new(message), inner);
        return;
    }
    let taken = NAME_COLUMN + STATE_COLUMN + SPACING;
    let detail_columns = usize::from(inner.width).saturating_sub(taken);
    let rows = pane.items.iter().enumerate();
    let lines: Vec<Line> = rows
        .skip(pane.cursor.offset)
        .take(usize::from(inner.height))
        .map(|(index, row)| {
            let line = row_line(row, detail_columns, theme);
            highlight(line, index == pane.cursor.selected, theme)
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

fn title(state: &State, width: u16, theme: Theme) -> Line<'static> {
    let mut spans = vec![Span::styled(" Doctor ", theme.accent())];
    if let Some(info) = &state.doctor_info {
        let summary = text::shown(&info.summary, usize::from(width).saturating_sub(16));
        spans.push(Span::styled(format!("· {summary} "), theme.dim()));
    }
    Line::from(spans)
}

fn row_line(row: &DoctorRow, detail_columns: usize, theme: Theme) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!(" {}", row.glyph), theme.tone(row.tone)),
        Span::raw(format!(" {} ", text::cell(&row.name, NAME_COLUMN))),
        Span::styled(
            format!("{} ", text::cell(row.state, STATE_COLUMN)),
            theme.tone(row.tone),
        ),
        Span::styled(
            text::shown(row.detail.as_deref().unwrap_or(""), detail_columns),
            theme.dim(),
        ),
    ])
}
