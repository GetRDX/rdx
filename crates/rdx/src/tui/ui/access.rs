//! The access card: who this computer's host lets in over Tailscale, then the owner's devices
//! with what each holds toward this computer, or the lines that grant access to the one that
//! was selected among them. It is drawn inside the body, so the strip above the prompt stays
//! visible. What the card answers a key with it says itself, in its last rows: that strip
//! shows a running command in place of any notice.
use super::{card, highlight, modal, text, theme::Theme};
use crate::host_access::view::{self, Grant, Row};
use crate::tui::{
    host_access::{self, CardLine},
    model::Tone,
    state::{AccessCard, AccessShows, State},
};
use ratatui::{
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::{Clear, Paragraph},
    Frame,
};

/// The widest of the card's words for a grant is "not understood".
const GRANT_COLUMN: usize = 14;
/// The widest of them is "tried 30 days ago".
const TRIED_COLUMN: usize = 17;
/// A row's margin and the gaps beside its columns.
const ROW_GAPS: usize = 3;

/// What a device holds, in a word short enough for the card, and how much it stands out.
fn grant_words(grant: Grant) -> (&'static str, Option<Tone>) {
    match grant {
        Grant::Granted => ("granted", Some(Tone::Good)),
        Grant::Structured(policy) if !policy.allow_control => ("view-only", Some(Tone::Good)),
        Grant::Structured(policy) if policy.delegated => ("delegated", Some(Tone::Good)),
        Grant::Structured(_) => ("granted", Some(Tone::Good)),
        Grant::NotGranted => ("not granted", None),
        Grant::NotUnderstood => ("not understood", Some(Tone::Warn)),
        Grant::Unknown => ("unknown", Some(Tone::Muted)),
    }
}

fn toned(tone: Option<Tone>, theme: Theme) -> Style {
    tone.map_or_else(Style::default, |tone| theme.tone(tone))
}

/// Who is let in, as the Host tab says it.
fn rule(state: &State, columns: usize, theme: Theme) -> Line<'static> {
    let (words, tone) = host_access::rule_words(state.host_access.as_ref());
    let label = " Tailscale access: ";
    let room = columns.saturating_sub(text::width(label));
    Line::from(vec![
        Span::styled(label, theme.dim()),
        Span::styled(text::shown(words, room), toned(tone, theme)),
    ])
}

/// What the lines under it are: still being read, or what they list and that they scroll.
fn heading(state: &State, shown: &AccessCard, count: usize, theme: Theme) -> Line<'static> {
    let (load, what) = match shown.shows {
        AccessShows::Devices => (&state.access.load, "Your devices and the grant each holds"),
        AccessShows::Snippet | AccessShows::Waiting => (
            &state.access.snippet_load,
            "Lines for the tailnet policy file",
        ),
    };
    let text = if load.is_in_flight {
        format!(" {} Reading Tailscale…", text::spinner(state.frame))
    } else if count > host_access::visible_lines(state, shown) {
        format!(" {what} (↑↓ scrolls):")
    } else {
        format!(" {what}:")
    };
    Line::styled(text, theme.dim())
}

fn device(row: &Row, columns: usize, theme: Theme) -> Line<'static> {
    let (grant, tone) = grant_words(row.grant);
    let name_columns = columns.saturating_sub(ROW_GAPS + GRANT_COLUMN + TRIED_COLUMN);
    let tried = row
        .tried
        .map(|seconds| format!("tried {}", view::ago(seconds)));
    Line::from(vec![
        Span::raw(format!(" {} ", text::cell(&row.name, name_columns))),
        Span::styled(text::cell(grant, GRANT_COLUMN), toned(tone, theme)),
        Span::styled(
            format!(" {}", text::shown(&tried.unwrap_or_default(), TRIED_COLUMN)),
            theme.dim(),
        ),
    ])
}

fn drawn(line: &CardLine, columns: usize, theme: Theme) -> Line<'static> {
    let room = columns.saturating_sub(1);
    match line {
        CardLine::Device(row) => device(row, columns, theme),
        // A line of the snippet comes in rows that fit (`host_access::lines`): none is cut.
        CardLine::Code(code) => {
            Line::styled(format!(" {}", text::shown(code, room)), theme.accent())
        }
        CardLine::Note(note) => Line::styled(format!(" {}", text::shown(note, room)), theme.dim()),
        CardLine::Blank => Line::default(),
    }
}

/// The keys of the card as it stands. None of them changes who the host lets in: `s` and `S`
/// only show the lines that grant the selected device, or every member device, in the
/// Tailscale admin console. The devices' row is as long as the card's width allows.
fn keys(shown: &AccessCard) -> &'static str {
    match shown.shows {
        AccessShows::Snippet => " s devices · r refresh · Esc close",
        AccessShows::Waiting => " s devices · Esc stop waiting and close",
        AccessShows::Devices => " ↑↓ select · s lines · S all · w wait · r refresh · Esc",
    }
}

/// The card's last rows: what it answers the last key with, where that key made no lines,
/// and else its keys. An answer stands out as a notice of the same kind does.
fn last_rows(state: &State, shown: &AccessCard, theme: Theme) -> Vec<Line<'static>> {
    let answer = host_access::answer_rows(state, shown);
    if answer.is_empty() {
        return vec![Line::styled(keys(shown), theme.dim())];
    }
    let warn = theme.tone(Tone::Warn);
    let drawn = |row: String| Line::styled(format!(" {row}"), warn);
    answer.into_iter().map(drawn).collect()
}

pub fn render(frame: &mut Frame, body: Rect, state: &State, shown: &AccessCard, theme: Theme) {
    let width = host_access::CARD_WIDTH.min(body.width);
    let columns = usize::from(width).saturating_sub(2);
    let listed = host_access::lines(state, shown);
    let visible = host_access::visible_lines(state, shown);
    let mut lines = vec![
        rule(state, columns, theme),
        heading(state, shown, listed.len(), theme),
    ];
    let offset = host_access::shown_offset(state, shown);
    // The devices are the card's first lines, so a selected one is the line of its row.
    let selected = host_access::selected(state, shown);
    let in_view = listed.iter().enumerate().skip(offset).take(visible);
    lines.extend(
        in_view.map(|(row, line)| {
            highlight(drawn(line, columns, theme), selected == Some(row), theme)
        }),
    );
    lines.extend(last_rows(state, shown, theme));
    let area = modal::centered(body, width, lines.len() as u16 + 2);
    let title = Span::styled(" Tailscale access ", theme.accent());
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines)
            .style(theme.base())
            .block(card(title.into(), theme)),
        area,
    );
}
