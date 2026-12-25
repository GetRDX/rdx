//! Title row (wordmark, version, this computer's name, and the host, auto-join, session and
//! Tailscale chips) and the tab strip.
use super::{layout, text, theme::Theme};
use crate::tui::{
    listen,
    model::Tone,
    progress,
    state::{Session, State},
};
use ratatui::{
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
    widgets::Paragraph,
    Frame,
};

const WORDMARK: &str = " rdx";
const VERSION: &str = concat!(" v", env!("CARGO_PKG_VERSION"));
/// What stands before this computer's name.
const ON: &str = " on ";
/// A name cut shorter than this says nothing, so it is left out instead.
const MIN_NAME_COLUMNS: usize = 4;
/// Columns of a name that the host chip leaves free: a longer name is cut before that chip
/// goes, a shorter one is shown whole.
const RESERVED_NAME_COLUMNS: usize = 16;

/// Which computer the interface runs on matters more than the version: over SSH it is not the
/// computer in front of the person. So where both do not fit, the version gives way, then the
/// host chip, and then the name is cut. The other chips are never moved by the name.
pub fn render_title(frame: &mut Frame, area: Rect, state: &State, theme: Theme) {
    let name = state
        .this_computer
        .as_deref()
        .map(|name| text::shown(name, usize::MAX));
    let (lead, reserved) = match &name {
        Some(name) => (
            WORDMARK.len(),
            name_columns(name).min(RESERVED_NAME_COLUMNS),
        ),
        None => (WORDMARK.len() + VERSION.len(), 0),
    };
    let room = usize::from(area.width).saturating_sub(lead);
    let right = chips(state, room, reserved, theme);
    let left_over = room.saturating_sub(spans_width(&right));
    let mut left = vec![Span::styled(WORDMARK, theme.accent())];
    left.extend(beside_wordmark(name.as_deref(), left_over, theme));
    frame.render_widget(Paragraph::new(Line::from(left)), area);
    frame.render_widget(Paragraph::new(Line::from(right).right_aligned()), area);
}

/// Columns the whole name takes with the word before it and a blank column after it.
fn name_columns(name: &str) -> usize {
    text::width(ON) + text::width(name) + 1
}

/// The version and this computer's name in `room` columns, or what of them fits.
fn beside_wordmark(name: Option<&str>, room: usize, theme: Theme) -> Vec<Span<'static>> {
    let version = Span::styled(VERSION, theme.dim());
    let Some(name) = name else {
        return vec![version];
    };
    let on = Span::styled(ON, theme.dim());
    if VERSION.len() + name_columns(name) <= room {
        return vec![version, on, Span::raw(name.to_owned())];
    }
    let columns = room.saturating_sub(name_columns(""));
    if columns >= MIN_NAME_COLUMNS.min(text::width(name)) {
        return vec![on, Span::raw(text::fit(name, columns))];
    }
    // Not even a cut name fits; the chips are drawn over a version that does not fit either.
    vec![version]
}

fn chip(label: &str, glyph: &str, word: &str, tone: Tone, theme: Theme) -> Vec<Span<'static>> {
    vec![
        Span::styled(format!("{label} "), theme.dim()),
        Span::styled(format!("{glyph} {word}  "), theme.tone(tone)),
    ]
}

fn spans_width(spans: &[Span]) -> usize {
    spans.iter().map(Span::width).sum()
}

/// The host, auto-join, session and Tailscale chips. The host chip is the first to go when
/// they do not all fit in `room` columns with `reserved` more for this computer's name, and
/// the auto-join chip the next; the Local group's title says that auto-join is on at any width.
fn chips(state: &State, room: usize, reserved: usize, theme: Theme) -> Vec<Span<'static>> {
    let tailscale = state.tailscale;
    let mut required = session_chip(state, theme);
    required.extend(chip(
        "Tailscale",
        tailscale.glyph(),
        tailscale.label(),
        tailscale.tone(),
        theme,
    ));
    let listening = listen::chip(state)
        .map(|(glyph, word, tone)| chip("Auto-join", glyph, word, tone, theme))
        .filter(|listening| spans_width(listening) + spans_width(&required) <= room)
        .unwrap_or_default();
    let shown: Vec<Span<'static>> = listening.into_iter().chain(required).collect();
    let (glyph, word, tone) = state.host.chip();
    let host = chip("Host", glyph, word, tone, theme);
    if spans_width(&host) + spans_width(&shown) + reserved <= room {
        host.into_iter().chain(shown).collect()
    } else {
        shown
    }
}

fn session_chip(state: &State, theme: Theme) -> Vec<Span<'static>> {
    let Some((glyph, word, tone)) = state.session.chip() else {
        return Vec::new();
    };
    // A window of its own is never "connected" here: the viewer takes it over instead.
    let is_opening_window =
        state.clock.is_hand_off && matches!(state.session, Session::Connecting { .. });
    let word = if is_opening_window {
        "opening window"
    } else {
        word
    };
    // Which try a lost connection is on, as the progress line says it in words.
    let word = match progress::try_of(state) {
        Some((number, of)) => format!("{word} {number}/{of}"),
        None => word.to_owned(),
    };
    chip("Session", glyph, &word, tone, theme)
}

pub fn render_tabs(frame: &mut Frame, area: Rect, state: &State, theme: Theme) {
    let mut spans = vec![Span::raw(" ")];
    for (tab, _) in layout::tab_ranges() {
        let style = if tab == state.tab {
            theme.accent().add_modifier(Modifier::UNDERLINED)
        } else {
            theme.dim()
        };
        spans.push(Span::styled(layout::tab_label(tab), style));
        spans.push(Span::raw(" "));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}
