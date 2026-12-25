//! Centered cards: help, confirmation, and the "terminal too small" notice.
use super::{card, theme::Theme};
use crate::code_entry::GROUP;
use crate::discovery::safe_text;
use crate::host_banner;
use crate::tui::foreground::CAN_MOVE_TO_BACKGROUND;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use crate::tui::model::Tone;
use crate::tui::session::{SecretCode, SecretQr};
use crate::tui::settings::{Entry, Row, SettingsCard};
#[cfg(any(target_os = "macos", target_os = "windows"))]
use crate::tui::state::AppsCard;
use crate::tui::state::{
    ConfirmCard, GuestQuitCard, HostQuitCard, HostQuitChoice, NameCard, Naming, PickEntry,
    PickerCard, QuitCard, Session, State,
};
use ratatui::{
    layout::{Alignment, Rect, Size},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Clear, Paragraph, Wrap},
    Frame,
};
#[cfg(any(target_os = "macos", target_os = "windows"))]
use rdx_session::HostApp;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use rdx_words::stream as words;
use std::time::Duration;

// The help card is a reference of every key, while the Host tab and the key hints list only
// the keys that apply to the host as last read. So the rows say what each key is for: a start
// needs no host, a stop and a code need one, and the settings stand with or without one.
// `M` shares the row: the card has none to spare.
#[cfg(not(target_os = "windows"))]
const HOST_KEYS: (&str, &str) = ("h s x M", "Host tab: host here, background, stop; media");
// A Windows host's row of code keys also holds the firewall key, so the sound key stands here,
// in words short enough not to wrap.
#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
const HOST_KEYS: (&str, &str) = ("h s x M A", "Host tab: host, detach, stop; media; sound");
// Without a host catalog the firewall command does not exist, as in that build's CLI help.
// The LAN hosting setting and the media route setting are the installed RDX's, so their
// keys stand in every build. This build has no row of code keys, which leaves it one for
// the two settings (`CODE_KEYS`).
#[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
const HOST_KEYS: (&str, &str) = ("s x d D E", "Host tab: start, stop; startup on/off/admin");

/// Where a help line applies: in every build, or only where joining is, or is not, compiled.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shown {
    Always,
    WithJoin,
    WithoutJoin,
}

/// macOS asks any host it may ask for a code. A Windows host gives a code only to the
/// interface that started it with `h`, which the Host tab says when `c` is not offered: the
/// row has no room for it, or for the card's QR key (which the card names itself), beside the
/// key for administrator rights. The card is 60 columns wide, the smallest window, so a row
/// is cut, not wrapped, past 45.
#[cfg(not(target_os = "windows"))]
const CODE_KEYS: (&str, &str) = (
    "c d D R L A",
    "code (q QR); startup on/off/reset; LAN; sound",
);
#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
const CODE_KEYS: (&str, &str) = ("c d D E a L", "code; startup on/off/admin; firewall; LAN");
/// A build that cannot host asks no host for a code. Its row holds the three settings.
#[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
const CODE_KEYS: (&str, &str) = ("L M A", "Host tab: LAN on/off; Tailscale media; sound");
/// A build that joins LAN hosts tells them this computer's name unless `/share-name` says
/// not to. The card has no row to spare, so the command shares the row of the pairing keys,
/// which must stay short enough not to wrap.
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-app-catalog")
))]
const PAIRING_KEYS: &str = "forget or name (Pairings tab); /share-name";
#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-app-catalog")
)))]
const PAIRING_KEYS: &str = "forget or name the pairing (Pairings tab)";
/// `s` on a row asks a host for one app's window, in the RDX app. Linux has none, so there
/// `s` only gives `/stream`'s refusal and the row leaves it out, as the key hints do.
#[cfg(not(target_os = "linux"))]
const OPEN_KEYS: (&str, &str) = ("o s /open", "own window; s: one app's window (/stream)");
#[cfg(target_os = "linux")]
const OPEN_KEYS: (&str, &str) = ("o /open", "join a row or typed target in its own window");
/// The card does not scroll and is as tall as its rows, so related keys share a row: on the
/// build with the most rows it must fit a 20-row terminal.
const HELP_KEYS: [(&str, &str, Shown); 19] = [
    ("1 2 3 4", "switch tab", Shown::Always),
    ("← → Tab", "next or previous tab", Shown::Always),
    (
        "↑ ↓ j k",
        "move the selection; Home End: first, last",
        Shown::Always,
    ),
    // On the Host tab `t` opens the card about who may connect over Tailscale.
    (
        "t u",
        "Devices tab: track, untrack; Host tab: access",
        Shown::Always,
    ),
    ("/", "open the command palette", Shown::Always),
    (
        "r l ,",
        "refresh; log of commands and joins; settings",
        Shown::Always,
    ),
    (
        "Enter U",
        "join the selected row (Devices); U: update",
        Shown::WithJoin,
    ),
    (OPEN_KEYS.0, OPEN_KEYS.1, Shown::WithJoin),
    (
        "/detach",
        "move the session to its own window",
        Shown::WithJoin,
    ),
    ("d", "disconnect the session (Devices tab)", Shown::WithJoin),
    // The card is as tall as it may be, so what the key does not do is said when it is pressed.
    (
        "w",
        "auto-join new hosts on/off (/autojoin)",
        Shown::WithJoin,
    ),
    // The name card also opens by itself when a code makes a pairing; the card says so.
    ("f n", PAIRING_KEYS, Shown::Always),
    (HOST_KEYS.0, HOST_KEYS.1, Shown::Always),
    (CODE_KEYS.0, CODE_KEYS.1, Shown::Always),
    (
        "? Esc",
        "show this card; Esc closes it or the palette",
        Shown::Always,
    ),
    (
        "Enter y n",
        "run a command; choose or answer in a card",
        Shown::Always,
    ),
    ("Ctrl+C", "quit (press twice)", Shown::WithoutJoin),
    (
        "Ctrl+C",
        "quit (press twice); disconnects a session",
        Shown::WithJoin,
    ),
    ("Mouse", "click a row or tab, wheel scrolls", Shown::Always),
];
const KEY_COLUMN: usize = 12;
const HELP_WIDTH: u16 = 60;

pub(super) fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

pub fn help(frame: &mut Frame, area: Rect, is_join_available: bool, theme: Theme) {
    let lines: Vec<Line> = HELP_KEYS
        .iter()
        .filter(|(_, _, shown)| match shown {
            Shown::Always => true,
            Shown::WithJoin => is_join_available,
            Shown::WithoutJoin => !is_join_available,
        })
        .map(|(key, action, _)| {
            Line::from(vec![
                Span::styled(format!(" {key:<KEY_COLUMN$}"), theme.accent()),
                Span::raw(*action),
            ])
        })
        .collect();
    let card_area = centered(area, HELP_WIDTH, lines.len() as u16 + 2);
    frame.render_widget(Clear, card_area);
    frame.render_widget(
        Paragraph::new(lines)
            .style(theme.base())
            .block(card(Span::styled(" Help ", theme.accent()).into(), theme)),
        card_area,
    );
}

const CODE_WIDTH: u16 = 50;
const PLACEHOLDERS: &str = "____";

/// The code as typed so far, from the entry's own buffer. The hyphen follows the entry's state,
/// because it is its own backspace step: drawing it always would make that key look dead.
/// The frame buffer copies these glyphs as it draws; that is the person's own typing, shown to
/// them, and the entry's buffer stays the only holder that is zeroized.
fn code_field<'a>(entered: &'a [u8], has_separator: bool, theme: Theme) -> Line<'a> {
    let (first, second) = entered.split_at(entered.len().min(GROUP));
    // Only alphabet characters are ever stored, so both halves are ASCII.
    let first = std::str::from_utf8(first).unwrap_or_default();
    let second = std::str::from_utf8(second).unwrap_or_default();
    Line::from(vec![
        Span::raw("   "),
        Span::styled(first, theme.accent()),
        Span::styled(&PLACEHOLDERS[first.len()..], theme.dim()),
        Span::styled(if has_separator { "-" } else { " " }, theme.accent()),
        Span::styled(second, theme.accent()),
        Span::styled(&PLACEHOLDERS[second.len()..], theme.dim()),
    ])
}

/// The pairing-code prompt for the session that asked for a code.
pub fn code(frame: &mut Frame, area: Rect, state: &State, theme: Theme) {
    let Session::NeedCode {
        label,
        entry,
        expires,
    } = &state.session
    else {
        return;
    };
    let width = CODE_WIDTH.min(area.width);
    let columns = usize::from(width).saturating_sub(4);
    let title = format!(
        " Pairing code · {} ",
        super::text::shown(label, columns.saturating_sub(16))
    );
    let (entered, has_separator) = entry.visible();
    let seconds = expires.saturating_duration_since(state.now).as_secs();
    let lines = vec![
        Line::from(" Type the code shown by the host:"),
        Line::default(),
        code_field(entered, has_separator, theme),
        Line::default(),
        Line::styled(format!(" Expires in {seconds} s"), theme.dim()),
        Line::styled(" Enter submits · Esc cancels", theme.dim()),
    ];
    let card_area = centered(area, width, lines.len() as u16 + 2);
    frame.render_widget(Clear, card_area);
    frame.render_widget(
        Paragraph::new(lines)
            .style(theme.base())
            .block(card(Span::styled(title, theme.accent()).into(), theme)),
        card_area,
    );
}

const HOST_CODE_WIDTH: u16 = 50;

/// Minutes and seconds left, rounded up so the last second still shows `0:01`.
fn countdown(remaining: Duration) -> String {
    let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0);
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// What the pairing-code card shows.
pub struct HostCode<'a> {
    pub code: &'a SecretCode,
    pub lan_address: &'a str,
    pub remaining: Duration,
    pub qr: Option<&'a SecretQr>,
    pub shows_qr: bool,
}

/// The card's rows above and below the QR code: the code, the join command and the hint.
const QR_TEXT_ROWS: u16 = 3;

impl HostCode<'_> {
    /// The QR code with its size in cells, when the card is to show one that can be drawn.
    fn wanted_qr(&self) -> Option<(&SecretQr, u16, u16)> {
        let qr = self.qr.filter(|_| self.shows_qr)?;
        let (columns, rows) = qr.0.dimensions().ok()?;
        Some((qr, columns, rows))
    }

    /// The keys of the card without a QR code on it.
    fn text_hint(&self) -> &'static str {
        match (self.qr.is_some(), self.shows_qr) {
            (true, true) => " q hides the QR code · Esc closes",
            (true, false) => " q shows a QR code · Esc closes",
            (false, _) => " Esc closes",
        }
    }

    /// The code as the host prints it, `ABCD-2345`, drawn from the borrowed bytes.
    fn code_spans(&self, theme: Theme) -> Vec<Span<'_>> {
        let (first, second) = self.code.0.as_bytes().split_at(GROUP);
        // Only alphabet characters are ever held, so both halves are ASCII.
        let first = std::str::from_utf8(first).unwrap_or_default();
        let second = std::str::from_utf8(second).unwrap_or_default();
        vec![
            Span::raw("   "),
            Span::styled(first, theme.accent().add_modifier(Modifier::BOLD)),
            Span::styled("-", theme.accent()),
            Span::styled(second, theme.accent().add_modifier(Modifier::BOLD)),
        ]
    }
}

/// The one-time code the host issued. The frame buffer copies the glyphs as it draws; that
/// goes only to the person's own screen, and the `SecretCode` and the `SecretQr` stay the
/// zeroized holders. With `q` the card shows the invitation as a QR code instead of the join
/// command, where the terminal is large enough for one.
pub fn host_code(frame: &mut Frame, area: Rect, card: &HostCode, theme: Theme) {
    if let Some((qr, columns, rows)) = card.wanted_qr() {
        let needed = Size::new(columns + 2, rows + QR_TEXT_ROWS + 2);
        if area.width >= needed.width && area.height >= needed.height {
            return host_code_qr(frame, area, card, qr, Size::new(columns, rows), theme);
        }
        return host_code_text(frame, area, card, Some(needed), theme);
    }
    host_code_text(frame, area, card, None, theme)
}

fn code_card(lines: Vec<Line>, theme: Theme) -> Paragraph {
    Paragraph::new(lines).style(theme.base()).block(card(
        Span::styled(" Pairing code ", theme.accent()).into(),
        theme,
    ))
}

/// `too_small_for` is the terminal size a QR code that was asked for would need.
fn host_code_text(
    frame: &mut Frame,
    area: Rect,
    card: &HostCode,
    too_small_for: Option<Size>,
    theme: Theme,
) {
    let mut lines = vec![
        Line::from(" Show this code to the other computer:"),
        Line::default(),
        Line::from(card.code_spans(theme)),
        Line::default(),
        Line::from(" On the other computer run:"),
        Line::styled(
            format!("   {}", host_banner::join_command(card.lan_address)),
            theme.accent(),
        ),
        Line::default(),
        Line::styled(
            format!(" Single use. Expires in {}.", countdown(card.remaining)),
            theme.dim(),
        ),
    ];
    if let Some(needed) = too_small_for {
        let (width, height) = (needed.width, needed.height);
        let text = format!(" QR needs a terminal of {width}x{height}.");
        lines.push(Line::styled(text, theme.dim()));
    }
    lines.push(Line::styled(card.text_hint(), theme.dim()));
    let width = HOST_CODE_WIDTH.min(area.width);
    let card_area = centered(area, width, lines.len() as u16 + 2);
    frame.render_widget(Clear, card_area);
    frame.render_widget(code_card(lines, theme), card_area);
}

/// The QR code is drawn black on bright white whatever the theme, and also where colour is
/// switched off: inverted or uncoloured it does not scan. `tui::run` makes the terminal
/// writer keep these two colours under `NO_COLOR`.
fn host_code_qr(
    frame: &mut Frame,
    area: Rect,
    card: &HostCode,
    qr: &SecretQr,
    size: Size,
    theme: Theme,
) {
    let mut code = card.code_spans(theme);
    code.push(Span::styled(
        format!("   Expires in {}", countdown(card.remaining)),
        theme.dim(),
    ));
    let mut lines = vec![Line::from(code)];
    lines.extend((0..=size.height).map(|_| Line::default()));
    lines.push(Line::styled(
        " q shows the command · Esc closes",
        theme.dim(),
    ));
    let width = (size.width + 2).max(HOST_CODE_WIDTH).min(area.width);
    let card_area = centered(area, width, size.height + QR_TEXT_ROWS + 2);
    frame.render_widget(Clear, card_area);
    frame.render_widget(code_card(lines, theme), card_area);
    let x = card_area.x + (card_area.width - size.width) / 2;
    draw_qr(frame, x, card_area.y + 2, qr);
}

/// Draws the rows from `(x, y)` down, straight from the zeroized buffer that makes them.
fn draw_qr(frame: &mut Frame, x: u16, y: u16, qr: &SecretQr) {
    draw_rows(frame, x, y, |row| qr.0.for_each_row(row));
}

/// Draws the rows that `rows` hands out from `(x, y)` down, black on bright white.
fn draw_rows(
    frame: &mut Frame,
    x: u16,
    mut y: u16,
    rows: impl FnOnce(&mut dyn FnMut(&str) -> std::io::Result<()>) -> std::io::Result<()>,
) {
    let ink = Style::new().fg(Color::Black).bg(Color::White);
    let buffer = frame.buffer_mut();
    // A row that cannot be made is left blank; the text around it still says how to join.
    let _ = rows(&mut |row| {
        buffer.set_string(x, y, row, ink);
        y += 1;
        Ok(())
    });
}

/// The code-free QR card's text above and below its code, in lines no longer than the QR
/// code itself is wide: the card is as narrow as that in a small terminal, and a longer line
/// would be cut there, the safety line first.
const HOST_QR_ABOVE: [&str; 2] = [" Scan this with the RDX app to join", " over Tailscale."];
const HOST_QR_BELOW: [&str; 2] = [
    " No pairing code: only a device with",
    " an RDX grant gets in.",
];
const HOST_QR_WIDTH: u16 = 62;
/// The card's rows besides the QR code: the lines above it, the route, the lines below and
/// the hint.
const HOST_QR_TEXT_ROWS: u16 = (HOST_QR_ABOVE.len() + 1 + HOST_QR_BELOW.len() + 1) as u16;

/// The code-free QR code of a host on Tailscale alone, drawn black on bright white as the
/// pairing code's is, or the size it needs where it does not fit.
pub fn host_qr(
    frame: &mut Frame,
    area: Rect,
    shown: &crate::tui::tailscale_qr::Card,
    theme: Theme,
) {
    let title = Span::styled(" Join over Tailscale ", theme.accent());
    let route = match &shown.name {
        Some(name) => format!(" {name} · {}", shown.address),
        None => format!(" {}", shown.address),
    };
    let needed = |(columns, rows): (u16, u16)| (columns + 2, rows + HOST_QR_TEXT_ROWS + 2);
    let dimensions = shown.qr.dimensions().ok();
    let fits = dimensions.filter(|size| {
        let (width, height) = needed(*size);
        area.width >= width && area.height >= height
    });
    let Some((columns, rows)) = fits else {
        let mut lines = Vec::from(HOST_QR_ABOVE.map(Line::from));
        lines.push(Line::styled(route, theme.accent()));
        lines.extend(HOST_QR_BELOW.map(Line::from));
        if let Some(size) = dimensions {
            let (width, height) = needed(size);
            let text = format!(" QR needs a terminal of {width}x{height}.");
            lines.push(Line::styled(text, theme.dim()));
        }
        lines.push(Line::styled(" Esc closes", theme.dim()));
        let card_area = centered(area, HOST_QR_WIDTH, lines.len() as u16 + 2);
        frame.render_widget(Clear, card_area);
        let paragraph = Paragraph::new(lines).style(theme.base());
        frame.render_widget(paragraph.block(card(title.into(), theme)), card_area);
        return;
    };
    let mut lines = Vec::from(HOST_QR_ABOVE.map(Line::from));
    lines.push(Line::styled(route, theme.accent()));
    lines.extend((0..rows).map(|_| Line::default()));
    lines.extend(HOST_QR_BELOW.map(Line::from));
    lines.push(Line::styled(" Esc closes", theme.dim()));
    let width = (columns + 2).max(HOST_QR_WIDTH).min(area.width);
    let card_area = centered(area, width, lines.len() as u16 + 2);
    frame.render_widget(Clear, card_area);
    let paragraph = Paragraph::new(lines).style(theme.base());
    frame.render_widget(paragraph.block(card(title.into(), theme)), card_area);
    let x = card_area.x + (card_area.width - columns) / 2;
    draw_rows(
        frame,
        x,
        card_area.y + 1 + HOST_QR_ABOVE.len() as u16 + 1,
        |row| shown.qr.for_each_row(row),
    );
}

const PICKER_WIDTH: u16 = 58;
const PICKER_TRUST_COLUMN: usize = 10;

fn picker_row(index: usize, entry: &PickEntry, columns: usize) -> String {
    let name_columns = columns.saturating_sub(PICKER_TRUST_COLUMN + 6);
    let name = super::text::cell(&entry.label, name_columns);
    // Only the first nine can be reached with a digit.
    let digit = match index {
        0..=8 => (index + 1).to_string(),
        _ => " ".into(),
    };
    format!(" {digit}. {name} {}", entry.trust.word())
}

fn picker_hint(count: usize) -> String {
    let keys = " Enter joins · Esc skips them all";
    if count > PickerCard::ROWS {
        format!("{keys} · {count} hosts, ↑↓ scrolls")
    } else {
        keys.into()
    }
}

/// The interface's name for the card `rdx join --listen` heads "New hosts are available:".
const PICKER_TITLE: &str = " Auto-join: new hosts are available ";

/// The hosts auto-join found, to choose one from or to skip.
pub fn picker(frame: &mut Frame, area: Rect, picker: &PickerCard, theme: Theme) {
    let width = PICKER_WIDTH.min(area.width);
    let columns = usize::from(width).saturating_sub(2);
    let shown = picker.entries.iter().enumerate().skip(picker.offset);
    let mut lines: Vec<Line> = shown
        .take(PickerCard::ROWS)
        .map(|(index, entry)| {
            let line = Line::from(picker_row(index, entry, columns));
            super::highlight(line, picker.selected == Some(index), theme)
        })
        .collect();
    let hint = picker_hint(picker.entries.len());
    lines.extend([Line::default(), Line::styled(hint, theme.dim())]);
    let card_area = centered(area, width, lines.len() as u16 + 2);
    frame.render_widget(Clear, card_area);
    frame.render_widget(
        Paragraph::new(lines).style(theme.base()).block(card(
            Span::styled(PICKER_TITLE, theme.accent()).into(),
            theme,
        )),
        card_area,
    );
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
const APPS_WIDTH: u16 = 58;
#[cfg(any(target_os = "macos", target_os = "windows"))]
const APPS_MORE: &str = " The host has more apps than it listed.";
#[cfg(any(target_os = "macos", target_os = "windows"))]
const APPS_KEYS: &str = " Type to filter · ↑↓ move · Enter open · Esc close";
/// The lines under the list for what the last answer could not open, or for the keys.
#[cfg(any(target_os = "macos", target_os = "windows"))]
const APPS_NOTE_ROWS: usize = 2;

/// One application as a row of the list: marked where selected, so that the highlight is not
/// the only sign, with its identifier and whether it is running.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn apps_row(app: &HostApp, is_selected: bool, columns: usize) -> String {
    let marker = if is_selected { "> " } else { "  " };
    let running = if app.is_running {
        format!(" {}", words::RUNNING)
    } else {
        String::new()
    };
    let row = format!(" {marker}{}  {}{running}", app.name, app.id);
    super::text::shown(&row, columns)
}

/// The applications of a host, for the card `/stream` opens: the finder of `rdx stream`.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn apps(frame: &mut Frame, area: Rect, card: &AppsCard, theme: Theme) {
    let width = APPS_WIDTH.min(area.width);
    let columns = usize::from(width).saturating_sub(2);
    let finder = &card.finder;
    let mut lines: Vec<Line> = finder
        .visible()
        .into_iter()
        .map(|(app, is_selected)| {
            let line = Line::from(apps_row(app, is_selected, columns));
            super::highlight(line, is_selected, theme)
        })
        .collect();
    if lines.is_empty() {
        lines.push(Line::styled(format!(" {}", words::NO_MATCH), theme.dim()));
    }
    // The list keeps its height as the typing narrows it, so the card does not jump.
    let reserved = finder.apps().len().clamp(1, AppsCard::ROWS);
    lines.resize(reserved.max(lines.len()), Line::default());
    if card.has_more {
        lines.push(Line::styled(APPS_MORE, theme.dim()));
    }
    let prompt = format!(" {}", words::FIND_PROMPT);
    let typed_columns = columns.saturating_sub(super::text::width(&prompt) + 1);
    lines.push(Line::from(vec![
        Span::styled(prompt, theme.dim()),
        Span::styled(
            super::text::shown_tail(finder.query(), typed_columns),
            theme.accent(),
        ),
        Span::styled(" ", theme.base().add_modifier(Modifier::REVERSED)),
    ]));
    lines.push(Line::default());
    let note = match &card.problem {
        Some(problem) => super::text::wrap(problem, columns.saturating_sub(1), APPS_NOTE_ROWS)
            .into_iter()
            .map(|row| Line::styled(format!(" {row}"), theme.tone(Tone::Warn)))
            .collect(),
        None => vec![Line::styled(APPS_KEYS, theme.dim())],
    };
    let blank = APPS_NOTE_ROWS - note.len();
    lines.extend(note);
    lines.extend((0..blank).map(|_| Line::default()));
    let title = format!(
        " Apps on {} ",
        super::text::shown(&card.label, columns.saturating_sub(10))
    );
    let card_area = centered(area, width, lines.len() as u16 + 2);
    frame.render_widget(Clear, card_area);
    frame.render_widget(
        Paragraph::new(lines).style(theme.base()).block(super::card(
            Span::styled(title, theme.accent()).into(),
            theme,
        )),
        card_area,
    );
}

/// Wide enough that the longest note of the card, the shortcut keys', takes seven rows, and
/// no wider than the smallest window.
const SETTINGS_WIDTH: u16 = 60;
/// Columns of a row's label, past the marker: the longest label is "Keep media inside
/// Tailscale" and a space, and the longest value, "Until the window is closed", fits what is
/// left.
const SETTINGS_LABEL: usize = 28;
/// Rows the selected row's note may take. The longest wraps to seven at the smallest width, and
/// the card keeps them all so that it does not change height as the selection moves.
pub(super) const SETTINGS_NOTE_ROWS: usize = 7;
/// Rows of the card that are neither the list nor the note: the borders, the blank line
/// above the note, the one above the keys, and the keys.
const SETTINGS_OTHER_ROWS: usize = 5;
const SETTINGS_KEYS: &str = " ↑↓ move · Enter change · Esc close";

/// The list's entries that show in `room` rows, scrolled so that the selected one stands in
/// the middle where the list is longer than that, and held to the list's ends.
fn settings_window(entries: &[Entry], selected: Row, room: usize) -> &[Entry] {
    let shown = entries.len().min(room.max(1));
    let at = entries
        .iter()
        .position(|entry| *entry == Entry::Row(selected))
        .unwrap_or(0);
    let first = at.saturating_sub(shown / 2).min(entries.len() - shown);
    &entries[first..first + shown]
}

/// The Settings card: its rows under their group headings, scrolled with the selection, the
/// selected row marked, then what that row does and what holds over it now
/// (`settings::note`).
pub fn settings(frame: &mut Frame, area: Rect, state: &State, card: SettingsCard, theme: Theme) {
    let width = SETTINGS_WIDTH.min(area.width);
    let columns = usize::from(width).saturating_sub(2);
    let entries = crate::tui::settings::entries();
    let room = usize::from(area.height).saturating_sub(SETTINGS_OTHER_ROWS + SETTINGS_NOTE_ROWS);
    let mut lines: Vec<Line> = settings_window(&entries, card.selected, room)
        .iter()
        .map(|entry| match entry {
            Entry::Heading(group) => Line::styled(format!(" {}", group.title()), theme.accent()),
            Entry::Row(row) => {
                let is_selected = *row == card.selected;
                let marker = if is_selected { "›" } else { " " };
                let label = row.label();
                let value = crate::tui::settings::value(state, *row);
                let text = format!(" {marker} {label:<SETTINGS_LABEL$}{value}");
                let line = Line::from(super::text::shown(&text, columns));
                super::highlight(line, is_selected, theme)
            }
        })
        .collect();
    lines.push(Line::default());
    let note = crate::tui::settings::note(state, card.selected);
    // Whole, not cleaned to the length of a name: a note here is a sentence of RDX's own.
    let mut note: Vec<Line> = super::text::wrap_whole(&note, columns.saturating_sub(1))
        .into_iter()
        .take(SETTINGS_NOTE_ROWS)
        .map(|row| Line::styled(format!(" {row}"), theme.dim()))
        .collect();
    note.resize(SETTINGS_NOTE_ROWS, Line::default());
    lines.extend(note);
    lines.push(Line::default());
    lines.push(Line::styled(SETTINGS_KEYS, theme.dim()));
    let card_area = centered(area, width, lines.len() as u16 + 2);
    frame.render_widget(Clear, card_area);
    frame.render_widget(
        Paragraph::new(lines).style(theme.base()).block(super::card(
            Span::styled(" Settings ", theme.accent()).into(),
            theme,
        )),
        card_area,
    );
}

const CONFIRM_WIDTH: u16 = 58;
const CHOICES: [&str; 2] = ["Confirm", "Cancel"];

/// Rows a line takes when wrapped to `columns`.
fn wrapped_rows(line: &str, columns: usize) -> u16 {
    super::text::width(line).div_ceil(columns.max(1)).max(1) as u16
}

pub fn confirm(frame: &mut Frame, area: Rect, confirm: &ConfirmCard, theme: Theme) {
    let width = CONFIRM_WIDTH.min(area.width);
    let columns = usize::from(width).saturating_sub(4);
    let detail: Vec<String> = confirm.detail.iter().map(|line| safe_text(line)).collect();
    let body: Vec<String> = confirm.lines.iter().map(|line| safe_text(line)).collect();
    let dim = detail
        .iter()
        .map(|line| Line::styled(format!(" {line}"), theme.dim()));
    let plain = body.iter().map(|line| Line::from(format!(" {line}")));
    let mut lines: Vec<Line> = dim.chain(plain).collect();
    lines.push(Line::default());
    for (index, choice) in CHOICES.iter().enumerate() {
        let marker = if index == confirm.selected {
            "›"
        } else {
            " "
        };
        let line = Line::from(format!(" {marker} {choice}"));
        lines.push(super::highlight(line, index == confirm.selected, theme));
    }
    let text = detail.iter().chain(&body);
    let rows: u16 = text.map(|line| wrapped_rows(line, columns)).sum();
    let card_area = centered(area, width, rows + 5);
    let title = format!(" {} ", super::text::shown(&confirm.title, columns));
    frame.render_widget(Clear, card_area);
    frame.render_widget(
        Paragraph::new(lines)
            .style(theme.base())
            .wrap(Wrap { trim: false })
            .block(card(Span::styled(title, theme.accent()).into(), theme)),
        card_area,
    );
}

const NAME_WIDTH: u16 = 58;

/// What Enter does in the name card, and what leaving it does. While the field holds the
/// automatic name the card put there, Enter saves nothing, and the line says that instead.
fn name_keys(naming: &NameCard) -> &'static str {
    let holds_suggestion = naming.holds_suggestion();
    match naming.occasion.keeps_automatic() {
        None => asked_keys(naming, holds_suggestion),
        Some(true) => kept_keys(naming.shows_reported, holds_suggestion),
        Some(false) if holds_suggestion => " Enter, Esc or empty leaves it unnamed",
        Some(false) => " Enter saves · Esc or empty leaves it unnamed",
    }
}

/// The same line in a card that opened after a pairing whose name stays when it is left. It
/// names the name that stays as `rdx devices` marks it, and as the notice after the card does:
/// one that computer reported for itself is not an automatic one.
fn kept_keys(shows_reported: bool, holds_suggestion: bool) -> &'static str {
    match (shows_reported, holds_suggestion) {
        (false, false) => " Enter saves · Esc or empty keeps the automatic name",
        (false, true) => " Enter, Esc or empty keeps the automatic name",
        (true, false) => " Enter saves · Esc or empty keeps the reported name",
        (true, true) => " Enter, Esc or empty keeps the reported name",
    }
}

/// The same line in a card that was asked for with `n`. Clearing is offered only where a
/// saved name is shown: without one there is nothing to clear, and the line would promise
/// what Enter then refuses. Over a field that is empty as it opened, Enter clears nothing either:
/// only a field the person emptied does, and the line says how.
fn asked_keys(naming: &NameCard, holds_suggestion: bool) -> &'static str {
    match (naming.has_saved_name, holds_suggestion) {
        (true, false) if naming.is_empty_as_opened() => {
            " Enter saves a typed name · Ctrl+U, Enter clears it"
        }
        (true, false) => " Enter saves · empty clears the name",
        (true, true) if naming.shows_reported => {
            " Enter keeps the reported name · empty clears the name"
        }
        (true, true) => " Enter keeps it automatic · empty clears the name",
        (false, false) => " Enter saves a typed name",
        (false, true) if naming.shows_reported => " Enter keeps the reported name",
        (false, true) => " Enter keeps it automatic",
    }
}

/// The card's title and its lines of keys. A card that opened by itself after a pairing says
/// what brought it up, what leaving it does to the name the pairing got, and that it closes
/// by itself: it opened unasked, perhaps with nobody there.
fn name_words(naming: &NameCard) -> (&'static str, Vec<&'static str>) {
    let title = match naming.occasion {
        Naming::Asked => " Name this pairing ",
        Naming::JoinedHost { .. } => " Name this computer ",
        Naming::PairedViewer { .. } => " Name the computer that just paired ",
    };
    let mut keys = vec![name_keys(naming)];
    if naming.occasion == Naming::Asked {
        keys.push(" Esc cancels · shown on this computer only");
    } else {
        keys.push(" Shown on this computer only");
        keys.push(" Closes by itself after a minute without a key");
    }
    (title, keys)
}

/// The card that names a pairing: which pairing it is, the name as typed so far with a block
/// where the next character goes, and what Enter and Esc do.
pub fn name(frame: &mut Frame, area: Rect, naming: &NameCard, theme: Theme) {
    let width = NAME_WIDTH.min(area.width);
    let columns = usize::from(width).saturating_sub(4);
    let about = format!("{} · {}", naming.id, naming.relationship);
    let typed = super::text::shown_tail(&naming.input, columns.saturating_sub(8));
    let cursor = theme.base().add_modifier(Modifier::REVERSED);
    let (title, keys) = name_words(naming);
    let mut lines = vec![
        Line::styled(
            format!(" {}", super::text::shown(&about, columns)),
            theme.dim(),
        ),
        Line::default(),
        Line::from(vec![
            Span::styled(" Name: ", theme.dim()),
            Span::styled(typed, theme.accent()),
            Span::styled(" ", cursor),
        ]),
        Line::default(),
    ];
    lines.extend(keys.into_iter().map(|line| Line::styled(line, theme.dim())));
    let card_area = centered(area, width, lines.len() as u16 + 2);
    let title = Span::styled(title, theme.accent());
    frame.render_widget(Clear, card_area);
    frame.render_widget(
        Paragraph::new(lines)
            .style(theme.base())
            .block(card(title.into(), theme)),
        card_area,
    );
}

const QUIT_WIDTH: u16 = 58;
const QUIT_CHOICES: [&str; 3] = [
    "Close the session and quit",
    "Keep the window open and quit",
    "Cancel",
];
/// A managed session cannot be handed to the viewer, so keeping its window means opening it
/// again, and the card says what that looks like and what can go wrong.
const KEEP_NOTE: [&str; 2] = [
    "The window closes and reopens, then rdx tui quits.",
    "If the host cannot be reached, no window is left.",
];
const KEEP_UNAVAILABLE: [&str; 2] = [
    "Not available for a computer that was discovered",
    "on this network and joined from that row.",
];

/// What to do with the connected session on quitting.
pub fn quit_session(frame: &mut Frame, area: Rect, quit: &QuitCard, theme: Theme) {
    let mut lines = vec![Line::from(" A desktop session is open."), Line::default()];
    for (index, choice) in QUIT_CHOICES.iter().enumerate() {
        let is_selected = index == quit.selected;
        let is_offered = index != QuitCard::KEEP || quit.can_keep;
        let marker = if is_selected { "›" } else { " " };
        let mut line = Line::from(format!(" {marker} {choice}"));
        if !is_offered {
            line = line.style(theme.dim());
        }
        lines.push(super::highlight(line, is_selected, theme));
        if index == QuitCard::KEEP {
            let note = if is_offered {
                KEEP_NOTE
            } else {
                KEEP_UNAVAILABLE
            };
            lines.extend(note.map(|row| Line::styled(format!("     {row}"), theme.dim())));
        }
    }
    let card_area = centered(area, QUIT_WIDTH, lines.len() as u16 + 2);
    frame.render_widget(Clear, card_area);
    frame.render_widget(
        Paragraph::new(lines).style(theme.base()).block(card(
            Span::styled(" Quit rdx tui ", theme.accent()).into(),
            theme,
        )),
        card_area,
    );
}

/// What the host quit card needs to know besides its selection.
#[derive(Clone, Copy)]
pub struct QuitHost {
    /// A session is open from here, which closes with the interface.
    pub has_session: bool,
    /// The host runs, so it can be handed to the background where its lease allows it.
    pub is_hosting: bool,
    /// The host can be handed to the background now (`foreground::can_move`).
    pub can_move: bool,
    /// A guest link is live, which is turned off with the interface.
    pub has_guest: bool,
}

fn host_quit_label(choice: HostQuitChoice) -> &'static str {
    match choice {
        HostQuitChoice::Stop => "Stop hosting and quit",
        HostQuitChoice::Keep => "Keep hosting in the background and quit",
        HostQuitChoice::Cancel => "Cancel",
    }
}

fn host_quit_intro(has_session: bool, may_keep: bool) -> Vec<Line<'static>> {
    let mut lines = vec![Line::from(" This interface is hosting this computer.")];
    if may_keep {
        lines.push(Line::from(
            " Stopping it ends the session of a connected viewer.",
        ));
    } else {
        lines.push(Line::from(
            " Quitting stops the host; a connected viewer loses",
        ));
        lines.push(Line::from(" its session."));
    }
    if has_session {
        lines.push(Line::from(" The session open from here closes too."));
    }
    lines.push(Line::default());
    lines
}

/// Leaving stops the host this interface started, and the card says what goes with it. Where
/// the host can be handed to the background instead, the card offers that once it runs.
pub fn quit_hosting(
    frame: &mut Frame,
    area: Rect,
    quit: &HostQuitCard,
    host: QuitHost,
    theme: Theme,
) {
    // A host that cannot move yet because it is still starting is spoken of as one that can.
    let may_keep = CAN_MOVE_TO_BACKGROUND && (host.can_move || !host.is_hosting);
    let mut lines = host_quit_intro(host.has_session, may_keep);
    if host.has_guest {
        lines.insert(
            lines.len() - 1,
            Line::from(format!(" {}", rdx_words::guest::TUI_QUIT_HOST_TOO)),
        );
    }
    for (index, choice) in HostQuitCard::CHOICES.iter().enumerate() {
        let is_selected = index == quit.selected;
        let is_offered = *choice != HostQuitChoice::Keep || host.can_move;
        let marker = if is_selected { "›" } else { " " };
        let mut line = Line::from(format!(" {marker} {}", host_quit_label(*choice)));
        if !is_offered {
            line = line.style(theme.dim());
        }
        lines.push(super::highlight(line, is_selected, theme));
        if !is_offered {
            let note = if host.is_hosting {
                rdx_words::host::TUI_KEEP_KEPT_IN_JOB
            } else {
                "Available once the host is running."
            };
            lines.push(Line::styled(format!("     {note}"), theme.dim()));
        }
    }
    let card_area = centered(area, QUIT_WIDTH, lines.len() as u16 + 2);
    frame.render_widget(Clear, card_area);
    frame.render_widget(
        Paragraph::new(lines).style(theme.base()).block(card(
            Span::styled(" Quit rdx tui ", theme.accent()).into(),
            theme,
        )),
        card_area,
    );
}

/// The narrowest the guest-link card is; it grows to keep the link on one line where the
/// terminal is wide enough.
const GUEST_WIDTH: u16 = 64;

/// The guest link once its host waits at the splice: the link to send, what it lets its
/// guest do, and the newest thing the host said of it. The link is drawn whole, over as many
/// rows as it needs.
pub fn guest_link(
    frame: &mut Frame,
    area: Rect,
    shown: &crate::tui::guest::Card<'_>,
    theme: Theme,
) {
    use rdx_words::guest as guest_words;
    let link_width = u16::try_from(shown.url.chars().count()).unwrap_or(u16::MAX);
    let width = link_width
        .saturating_add(4)
        .max(GUEST_WIDTH)
        .min(area.width);
    let columns = usize::from(width.saturating_sub(4)).max(1);
    let rows = |text: &str| super::text::rows(text, columns);
    let mut lines: Vec<Line> = rows(guest_words::TUI_CARD_SEND)
        .into_iter()
        .map(|row| Line::from(format!(" {row}")))
        .collect();
    lines.push(Line::default());
    let link = rows(shown.url).into_iter();
    lines.extend(link.map(|row| Line::styled(format!(" {row}"), theme.accent())));
    lines.push(Line::default());
    let sees = rows(&guest_words::tui_card_sees(shown.may)).into_iter();
    lines.extend(sees.map(|row| Line::from(format!(" {row}"))));
    let latest = if shown.is_turning_off {
        Some(guest_words::TUI_TURNING_OFF)
    } else {
        shown.last
    };
    for row in latest.map(rows).unwrap_or_default() {
        lines.push(Line::styled(format!(" {row}"), theme.dim()));
    }
    lines.push(Line::default());
    let keys = rows(guest_words::TUI_CARD_KEYS).into_iter();
    lines.extend(keys.map(|row| Line::styled(format!(" {row}"), theme.dim())));
    let height = u16::try_from(lines.len())
        .unwrap_or(u16::MAX)
        .saturating_add(2);
    let card_area = centered(area, width, height);
    frame.render_widget(Clear, card_area);
    let title = Span::styled(" Guest link ", theme.accent());
    let paragraph = Paragraph::new(lines).style(theme.base());
    frame.render_widget(paragraph.block(card(title.into(), theme)), card_area);
}

/// Leaving turns the guest link off, and the card says so, with whether a guest is in.
pub fn quit_guest(
    frame: &mut Frame,
    area: Rect,
    quit: &GuestQuitCard,
    is_guest_in: bool,
    theme: Theme,
) {
    use rdx_words::guest as guest_words;
    let mut lines = vec![Line::from(format!(" {}", guest_words::TUI_QUIT_LIVE))];
    if is_guest_in {
        lines.push(Line::from(format!(" {}", guest_words::TUI_QUIT_GUEST_IN)));
    }
    lines.push(Line::default());
    let choices = [guest_words::TUI_QUIT_TURN_OFF, "Cancel"];
    for (index, choice) in choices.iter().enumerate() {
        let is_selected = index == quit.selected;
        let marker = if is_selected { "›" } else { " " };
        let line = Line::from(format!(" {marker} {choice}"));
        lines.push(super::highlight(line, is_selected, theme));
    }
    let card_area = centered(area, QUIT_WIDTH, lines.len() as u16 + 2);
    frame.render_widget(Clear, card_area);
    frame.render_widget(
        Paragraph::new(lines).style(theme.base()).block(card(
            Span::styled(" Quit rdx tui ", theme.accent()).into(),
            theme,
        )),
        card_area,
    );
}

pub fn too_small(frame: &mut Frame, area: Rect, size: Size, theme: Theme) {
    let text = vec![
        Line::styled("Terminal too small", theme.accent()),
        Line::styled(
            format!(
                "{}x{} now, need at least {}x{}",
                size.width,
                size.height,
                super::layout::MIN_WIDTH,
                super::layout::MIN_HEIGHT
            ),
            theme.dim(),
        ),
    ];
    let card_area = centered(area, 34, 4);
    frame.render_widget(
        Paragraph::new(text)
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true })
            .block(card(Line::default(), theme)),
        card_area,
    );
}
