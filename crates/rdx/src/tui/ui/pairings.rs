//! Pairings tab: the saved LAN pairings on this computer, each under the name it is known by.
use super::{card, highlight, text, theme::Theme};
use crate::tui::{
    model::{PairingRow, Tone},
    names::{self, Shown},
    state::State,
};
use ratatui::{
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::{Block, Paragraph},
    Frame,
};

const ID_COLUMN: usize = 12;
const RELATIONSHIP_COLUMN: usize = 25;
/// The relationship in two words, where the CLI's wording does not fit.
const ROLE_COLUMN: usize = 13;
const STATUS_COLUMN: usize = 9;
/// Spaces around the columns: one leading and one after each of the first four.
const SPACING: usize = 5;
const NAME_MIN: usize = 16;
/// The longest automatic name with its mark, `~Viewer paired 31 Dec 23:59`.
const NAME_MAX: usize = 27;
/// An IPv4 address with its port.
const ADDRESS_COLUMN: usize = 21;
/// Inner width from which the CLI's relationship wording fits beside a name and an address.
const WIDE: usize =
    NAME_MIN + ID_COLUMN + RELATIONSHIP_COLUMN + STATUS_COLUMN + ADDRESS_COLUMN + SPACING;
const NAME_HINT: &str = "n names the selected pairing";

/// How the row is divided at this width. The name comes first and always shows. On a narrow
/// screen the relationship is shortened, and then the address gives way: the name says which
/// computer it is, and the address is in `rdx devices`. It also gives way to a name that
/// would otherwise be cut: `longest` is the widest name listed.
#[derive(Clone, Copy)]
struct Columns {
    name: usize,
    relationship: usize,
    /// None when there is no room for an address.
    address: Option<usize>,
}

fn columns(width: usize, longest: usize) -> Columns {
    let relationship = if width >= WIDE {
        RELATIONSHIP_COLUMN
    } else {
        ROLE_COLUMN
    };
    let rest = width.saturating_sub(ID_COLUMN + relationship + STATUS_COLUMN + SPACING);
    if rest < longest.clamp(NAME_MIN, NAME_MAX) + ADDRESS_COLUMN {
        return Columns {
            name: rest.min(NAME_MAX),
            relationship,
            address: None,
        };
    }
    let name = (rest - ADDRESS_COLUMN).min(NAME_MAX);
    Columns {
        name,
        relationship,
        address: Some(rest - name),
    }
}

pub fn render(frame: &mut Frame, body: Rect, state: &State, theme: Theme) {
    let block = frame_block(state, body, theme);
    let inner = block.inner(body);
    frame.render_widget(block, body);
    let pane = &state.pairings;
    if pane.items.is_empty() {
        let message = if pane.load.is_loaded {
            " No saved LAN pairings on this computer."
        } else {
            " Reading saved pairings…"
        };
        frame.render_widget(Paragraph::new(Line::styled(message, theme.dim())), inner);
        return;
    }
    let shown: Vec<Shown> = pane
        .items
        .iter()
        .map(|pairing| names::of_pairing(state, pairing))
        .collect();
    let widths = shown.iter().map(|shown| text::width(&name_text(shown)));
    let columns = columns(usize::from(inner.width), widths.max().unwrap_or_default());
    let mut lines = vec![header(columns, theme)];
    let visible = usize::from(inner.height).saturating_sub(1);
    let rows = pane.items.iter().zip(&shown).enumerate();
    for (index, (pairing, shown)) in rows.skip(pane.cursor.offset).take(visible) {
        let line = row(pairing, shown, columns, theme);
        lines.push(highlight(line, index == pane.cursor.selected, theme));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

/// What the card's bottom edge says: a failed load first, so the last good list stays
/// visible, then why no names are shown, then how to name a pairing that has no name.
fn edge_note(state: &State) -> Option<(&str, Tone)> {
    if let Some(error) = &state.pairings.load.error {
        return Some((error, Tone::Bad));
    }
    if let Some(note) = &state.pairings_note {
        return Some((note, Tone::Warn));
    }
    let selected = state.selected_pairing()?;
    let is_unnamed = matches!(names::of_pairing(state, selected), Shown::Unnamed(_));
    let is_live = selected.saved.status != crate::devices::Status::Forgotten;
    (is_unnamed && is_live).then_some((NAME_HINT, Tone::Muted))
}

fn frame_block(state: &State, body: Rect, theme: Theme) -> Block<'static> {
    let count = state.pairings.items.len();
    let title = Span::styled(format!(" Pairings ({count}) "), theme.accent());
    let block = card(title.into(), theme);
    match edge_note(state) {
        Some((note, tone)) => {
            let shown = text::shown(note, usize::from(body.width).saturating_sub(4));
            block.title_bottom(Span::styled(format!(" {shown} "), theme.tone(tone)))
        }
        None => block,
    }
}

fn header(columns: Columns, theme: Theme) -> Line<'static> {
    let mut text = format!(
        " {} {} {} {}",
        text::cell("NAME", columns.name),
        text::cell("ID", ID_COLUMN),
        text::cell("RELATIONSHIP", columns.relationship),
        text::cell("STATUS", STATUS_COLUMN)
    );
    if columns.address.is_some() {
        text.push_str(" LAST ADDRESS");
    }
    Line::styled(text, theme.dim())
}

/// The automatic name is marked in text so it reads without colour.
fn name_text(shown: &Shown) -> String {
    match shown {
        Shown::Nickname(name) => name.clone(),
        Shown::Automatic(name) => format!("~{name}"),
        Shown::Unnamed(label) => (*label).to_owned(),
    }
}

/// A nickname is drawn plainly. A name nobody here typed, and the label of a pairing without
/// one, are dim.
fn name_span(shown: &Shown, columns: usize, theme: Theme) -> Span<'static> {
    let style = match shown {
        Shown::Nickname(_) => Style::default(),
        Shown::Automatic(_) | Shown::Unnamed(_) => theme.dim(),
    };
    let text = name_text(shown);
    Span::styled(format!(" {} ", text::cell(&text, columns)), style)
}

fn row(pairing: &PairingRow, shown: &Shown, columns: Columns, theme: Theme) -> Line<'static> {
    let relationship = if columns.relationship == RELATIONSHIP_COLUMN {
        pairing.relationship
    } else {
        pairing.role()
    };
    let relationship = text::cell(relationship, columns.relationship);
    let status = text::cell(pairing.status_label, STATUS_COLUMN);
    let mut spans = vec![
        name_span(shown, columns.name, theme),
        Span::styled(
            format!("{} ", text::cell(&pairing.id, ID_COLUMN)),
            theme.dim(),
        ),
        Span::raw(format!("{relationship} ")),
        Span::styled(format!("{status} "), theme.tone(pairing.tone)),
    ];
    if let Some(address) = columns.address {
        let value = pairing.address.as_deref().unwrap_or("-");
        spans.push(Span::raw(text::shown(value, address)));
    }
    Line::from(spans)
}
