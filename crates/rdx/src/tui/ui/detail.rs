//! The detail pane for the selected device.
use super::{card, text, theme::Theme};
use crate::refusal;
use crate::tui::{
    host_words::{self, Words},
    model::{DeviceRow, HostRow, NearbyRow, SilentRow, StatusKind},
};
use ratatui::{
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::Paragraph,
    Frame,
};
use rdx_words::mac_settings::ControlPane;

pub(super) const LABEL_COLUMN: usize = 15;

/// Lines a sentence may take in the pane.
const SENTENCE_ROWS: usize = 2;

/// What the pane shows: the selected device, the name of its saved pairing when it is a Paired
/// LAN computer that has one and whether a person typed that name, the state of the managed
/// session when it was started from this device, and the note that the same computer has a
/// row in the other group, when it has.
#[derive(Clone, Copy)]
pub struct Shown<'a> {
    pub device: &'a DeviceRow,
    pub pairing_name: Option<&'a str>,
    /// Nobody typed the pairing's name, so the title is dim, as in the list.
    pub is_name_automatic: bool,
    pub session: Option<&'a str>,
    pub also: Option<&'a str>,
    /// The quality settings the app remembers for this device, as `rdx quality` says them
    /// (`quality_cmd::device_line`); none for a device with no entry.
    pub quality: Option<&'a str>,
}

pub fn render(frame: &mut Frame, area: Rect, shown: Option<Shown>, theme: Theme) {
    let Some(shown) = shown else {
        let block = card(Span::styled(" Details ", theme.accent()).into(), theme);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        frame.render_widget(
            Paragraph::new(Line::styled(" Nothing selected.", theme.dim())),
            inner,
        );
        return;
    };
    let name = shown.pairing_name.unwrap_or(&shown.device.name);
    let style = if shown.is_name_automatic {
        theme.dim()
    } else {
        theme.accent()
    };
    let inner = titled(frame, area, name, style, theme);
    let lines = lines(&shown, inner, theme);
    frame.render_widget(Paragraph::new(lines), inner);
}

/// Draws the pane's card with `name` as its title, in `style`, and gives the room inside it.
fn titled(frame: &mut Frame, area: Rect, name: &str, style: Style, theme: Theme) -> Rect {
    let name = text::shown(name, usize::from(area.width).saturating_sub(6));
    let block = card(Span::styled(format!(" {name} "), style).into(), theme);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    inner
}

/// A computer hosting on this network, as the viewer owner sees it. Nothing more is known of it
/// until it is opened: the owner keeps its address, and an unpaired host is only verified by its
/// code. A browsing owner lists it for as long as it is available and opens it again and again;
/// an installed viewer from before that offers only hosts that began hosting while the interface
/// was open, each hosting run once, and the pane says which it is. It says so in sentences over
/// its whole width, because a value beside a label is cut in a narrow window and these
/// sentences are the only sign of the older viewer.
pub fn render_nearby(
    frame: &mut Frame,
    area: Rect,
    row: &NearbyRow,
    is_browse: bool,
    theme: Theme,
) {
    let inner = titled(frame, area, &row.name, theme.accent(), theme);
    let lines = nearby_lines(row, is_browse, inner, theme);
    frame.render_widget(Paragraph::new(lines), inner);
}

/// A computer that is announced on this network and gave no answer. The pane says what is
/// known, which is only that, and that the row is not one to join: the name is what the
/// computer announces, and nothing has shown which computer it is.
pub fn render_silent(frame: &mut Frame, area: Rect, row: &SilentRow, theme: Theme) {
    let inner = titled(frame, area, &row.name, theme.dim(), theme);
    let width = usize::from(inner.width);
    let status = StatusKind::NotResponding;
    let word = format!("{} {}", status.glyph(), SilentRow::LISTED);
    let columns = width.saturating_sub(LABEL_COLUMN + 1);
    let mut lines = vec![styled_field(
        "Status",
        &word,
        theme.tone(status.tone()),
        columns,
        theme,
    )];
    lines.extend(sentence(row.about(), width, Style::default()));
    lines.extend(sentence(SILENT_ADVICE, width, Style::default()));
    frame.render_widget(Paragraph::new(lines), inner);
}

/// What becomes of a silent row, which needs no key: the viewer asks by itself. Two lines
/// of the narrowest pane hold it.
const SILENT_ADVICE: &str = "Not joinable now. Asked again every few seconds.";

/// What the pane says of a discovered row, in the lines `inner` has. What the installed viewer
/// offers always comes whole: nothing else on the screen says it, and at the smallest
/// supported size it fills the pane that three notes and a three-row notice leave. The status
/// and the pairing sentence repeat the word beside the row in the list (`paired`, `needs
/// code`), so a pane too short for everything leaves the sentence out, then the status,
/// rather than end in half a sentence.
fn nearby_lines(row: &NearbyRow, is_browse: bool, inner: Rect, theme: Theme) -> Vec<Line<'static>> {
    let (source, join) = if is_browse {
        ("Hosting on this network now.", "Enter opens it.")
    } else {
        (
            "Began hosting while this was open.",
            "Enter opens it, once per hosting run.",
        )
    };
    let width = usize::from(inner.width);
    let plain = Style::default();
    let mut offered = sentence(source, width, plain);
    offered.extend(sentence(join, width, plain));
    let pairing = sentence(row.trust.pairing(), width, plain);
    let spare = usize::from(inner.height).saturating_sub(offered.len());
    let mut lines = Vec::new();
    if spare > 0 {
        lines.push(nearby_status(row, width, theme));
    }
    lines.extend(offered);
    // Beside the status line, which takes the first spare row.
    if pairing.len() < spare {
        lines.extend(pairing);
    }
    lines
}

fn nearby_status(row: &NearbyRow, width: usize, theme: Theme) -> Line<'static> {
    let columns = width.saturating_sub(LABEL_COLUMN + 1);
    let trust = format!("● {}", row.trust.short());
    let tone = theme.tone(row.trust.tone());
    styled_field("Status", &trust, tone, columns, theme)
}

/// A sentence over the pane's width, wrapped where a value beside a label would be cut.
fn sentence(text: &str, width: usize, style: Style) -> Vec<Line<'static>> {
    wrapped(text, width, SENTENCE_ROWS, style)
}

/// `text` over the pane's width in at most `rows` lines; a longer one ends in an ellipsis.
fn wrapped(text: &str, width: usize, rows: usize, style: Style) -> Vec<Line<'static>> {
    let lines = text::wrap(text, width.saturating_sub(1), rows);
    lines
        .into_iter()
        .map(|line| Line::styled(format!(" {line}"), style))
        .collect()
}

/// What a host that does not allow this device answered, under its status: the sentence every
/// command says it in. It has two parts, what happened and what to do about it. A pane with
/// too few lines for both shows the first, and one too short even for that shows neither,
/// rather than end in half a sentence: the notice of a refused join and the activity log say
/// it whole.
fn refusal_lines(width: usize, rows: usize) -> Vec<Line<'static>> {
    let whole = wrapped(refusal::NOT_ALLOWED, width, usize::MAX, Style::default());
    if whole.len() <= rows {
        return whole;
    }
    let happened = refusal::NOT_ALLOWED.split_inclusive(". ").next();
    let happened = happened.unwrap_or_default().trim_end();
    let first = wrapped(happened, width, usize::MAX, Style::default());
    if first.len() <= rows {
        first
    } else {
        Vec::new()
    }
}

pub(super) fn field(label: &str, value: &str, columns: usize, theme: Theme) -> Line<'static> {
    styled_field(label, value, Style::default(), columns, theme)
}

pub(super) fn styled_field(
    label: &str,
    value: &str,
    style: Style,
    columns: usize,
    theme: Theme,
) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!(" {label:<LABEL_COLUMN$}"), theme.dim()),
        Span::styled(text::shown(value, columns), style),
    ])
}

/// A row for something a host reported, in the tone of its wording.
pub(super) fn words_field(
    label: &str,
    (text, tone): &Words,
    columns: usize,
    theme: Theme,
) -> Line<'static> {
    styled_field(label, text, theme.tone(*tone), columns, theme)
}

/// The status beside its label. The list has only a short word for a status ("no access"),
/// so the pane is where it is read in full: one wider than the value column takes the
/// columns it lacks from the label's padding rather than end in an ellipsis. In a 60-column
/// terminal the value column has 12, and "! Not authorized" is 16. Only a status wider than
/// the pane is cut.
fn status_field(status: &str, style: Style, width: usize, theme: Theme) -> Line<'static> {
    const LABEL: &str = "Status";
    // The label and the one space that parts it from the status.
    let least = LABEL.len() + 1;
    let spare = width.saturating_sub(1 + text::width(status));
    let label_column = LABEL_COLUMN.min(spare).max(least);
    let columns = width.saturating_sub(1 + label_column);
    Line::from(vec![
        Span::styled(format!(" {LABEL:<label_column$}"), theme.dim()),
        Span::styled(text::shown(status, columns), style),
    ])
}

fn lines(shown: &Shown, inner: Rect, theme: Theme) -> Vec<Line<'static>> {
    let device = shown.device;
    let width = usize::from(inner.width);
    let columns = width.saturating_sub(LABEL_COLUMN + 1);
    let status = format!("{} {}", device.status.glyph(), device.status_label);
    let tone = theme.tone(device.status.tone());
    let mut lines = vec![status_field(&status, tone, width, theme)];
    if device.status == StatusKind::NotAllowed {
        let spare = usize::from(inner.height).saturating_sub(lines.len());
        lines.extend(refusal_lines(width, spare));
    }
    lines.push(field("Source", device.source.label(), columns, theme));
    lines.extend(also_lines(shown.also, width, theme));
    let target = device.join_target.as_deref().unwrap_or("Unavailable");
    lines.push(field("Join target", target, columns, theme));
    lines.extend(address_lines(device, columns, theme));
    let last_seen = device.last_seen.as_deref().unwrap_or("Unknown");
    lines.push(field("Last seen", last_seen, columns, theme));
    if let Some(note) = device.seen_line() {
        lines.extend(wrapped(note, width, usize::MAX, theme.dim()));
    }
    if let Some(route) = &device.route_line {
        // Whole, as the refusal is: "expect higher latency" is the part that matters.
        lines.extend(wrapped(route, width, usize::MAX, theme.dim()));
    }
    if let Some(handshake) = &device.handshake_line {
        lines.extend(wrapped(handshake, width, usize::MAX, theme.dim()));
    }
    if let Some(quality) = shown.quality {
        let said = format!("Quality: {quality}");
        lines.extend(wrapped(&said, width, usize::MAX, theme.dim()));
    }
    if let Some(session) = shown.session {
        let dim = theme.dim();
        lines.push(styled_field("Session", session, dim, columns, theme));
    }
    if let Some(host) = &device.host {
        lines.push(Line::default());
        lines.extend(host_lines(host, columns, theme));
    }
    lines
}

/// The note that the computer has a row in the other group too, under the source it adds to.
fn also_lines(also: Option<&str>, width: usize, theme: Theme) -> Vec<Line<'static>> {
    let lines = also.map(|also| sentence(also, width, theme.dim()));
    lines.unwrap_or_default()
}

fn address_lines(device: &DeviceRow, columns: usize, theme: Theme) -> Vec<Line<'static>> {
    if device.addresses.is_empty() {
        return vec![field("Address", "Unavailable", columns, theme)];
    }
    device
        .addresses
        .iter()
        .enumerate()
        .map(|(index, address)| {
            let label = if index == 0 { "Address" } else { "" };
            field(label, address, columns, theme)
        })
        .collect()
}

fn host_lines(host: &HostRow, columns: usize, theme: Theme) -> Vec<Line<'static>> {
    [
        ("Listener", host_words::listener(&host.listener)),
        (
            "Screen capture",
            host_words::permission(&host.screen_capture),
        ),
        // A remote host's macOS version is not known here, and a 15-column label holds one name.
        (
            ControlPane::Either.label(),
            host_words::permission(&host.accessibility),
        ),
        (
            "Desktop",
            host_words::desktop(&host.desktop, &host.occupancy),
        ),
        ("Occupancy", host_words::occupancy(&host.occupancy)),
    ]
    .into_iter()
    .map(|(label, words)| words_field(label, &words, columns, theme))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::model::SourceKind;

    fn device() -> DeviceRow {
        DeviceRow {
            id: "tailscale:node-synthetic".into(),
            name: "Synthetic host".into(),
            status: StatusKind::Available,
            status_label: "Available",
            is_answered: true,
            source: SourceKind::Tailscale,
            observation: None,
            lan: None,
            join_target: Some("synthetic".into()),
            addresses: vec!["192.0.2.1".into()],
            last_seen: Some("just now".into()),
            route_line: Some("Connected directly over Tailscale".into()),
            handshake_line: Some("Last handshake 3 seconds ago".into()),
            was_rdx_host: false,
            host: None,
        }
    }

    fn said(quality: Option<&str>, width: u16) -> Vec<String> {
        let device = device();
        let shown = Shown {
            device: &device,
            pairing_name: None,
            is_name_automatic: false,
            session: Some("Connected"),
            also: None,
            quality,
        };
        let inner = Rect::new(0, 0, width, 30);
        let lines = lines(&shown, inner, Theme::resolve(None, None));
        lines.iter().map(ToString::to_string).collect()
    }

    /// The device's remembered quality settings stand under how it is reached, whole and
    /// wrapped, before the session; a device with none has no such line.
    #[test]
    fn the_detail_pane_says_the_remembered_quality_under_the_route_and_only_when_there_is_some() {
        let summary = "Manual, 70 %, up to 60 fps, notices off";
        let plain = said(None, 40);
        assert!(
            !plain.iter().any(|line| line.contains("Quality")),
            "{plain:?}"
        );
        let shown = said(Some(summary), 40);
        let at = |needle: &str| shown.iter().position(|line| line.contains(needle)).unwrap();
        assert!(at("Quality: Manual") > at("Last handshake"), "{shown:?}");
        assert!(at("Quality: Manual") < at("Session"), "{shown:?}");
        let joined = shown.join(" ");
        for part in ["Manual, 70 %", "up to 60 fps", "notices off"] {
            assert!(joined.contains(part), "{shown:?}");
        }
    }
}
