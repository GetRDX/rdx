//! Devices tab: the groups of the list, the detail pane for the selected row, and the
//! notes area.
use super::{card, detail, highlight, layout, text, theme::Theme};
use crate::tui::{
    model::{DeviceRow, Incomplete, NearbyRow, SilentRow, StatusKind, TailscaleView, Tone},
    names::{self, Shown},
    progress,
    sections::{self, Group, Sections},
    state::{Entry, State},
};
use ratatui::{
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
    Frame,
};

const WORD_COLUMN: usize = 10;
/// Marks a row whose computer has a row in the other group too; the detail pane names it.
const LINK_MARK: &str = " ↔";
/// Columns the mark takes from the name of a marked row.
const LINK_COLUMNS: usize = 2;

pub fn render(frame: &mut Frame, body: Rect, state: &State, theme: Theme) {
    let sections = Sections::of(state);
    let areas = layout::devices(body, state.notes(), sections::needs(state, &sections));
    for group in Group::ALL {
        let area = &areas.groups[group.index()];
        let count = sections.hidden(group).unwrap_or(sections.rows(group).len());
        let title = title(group, count, state, theme);
        let block = if areas.is_boxed {
            card(title, theme)
        } else {
            heading(title, theme)
        };
        frame.render_widget(block, area.frame);
        render_rows(frame, area.rows, group, &sections, state, theme);
        render_tracking(frame, area.note, state, theme);
    }
    render_detail(frame, areas.detail, state, theme);
    render_notes(frame, areas.warnings, state, theme);
}

/// A group on a short screen: one line with its title, where a box would take two.
fn heading(title: Line<'_>, theme: Theme) -> Block<'_> {
    Block::new()
        .borders(Borders::TOP)
        .border_style(theme.border())
        .title(title)
}

fn title(group: Group, count: usize, state: &State, theme: Theme) -> Line<'static> {
    let name = format!(" {} ({count}) ", group.title());
    let mut spans = vec![Span::styled(name, theme.accent())];
    if group == Group::Local && state.listen.is_some() {
        spans.push(Span::styled("· auto-join on ", theme.dim()));
    }
    // The pass that is running asks the Tailscale machines, and takes the longest for them.
    if group == Group::Tailscale && state.devices.load.is_in_flight {
        let spin = text::spinner(state.frame);
        spans.push(Span::styled(format!("{spin} checking… "), theme.dim()));
    }
    Line::from(spans)
}

fn render_rows(
    frame: &mut Frame,
    area: Rect,
    group: Group,
    sections: &Sections<'_>,
    state: &State,
    theme: Theme,
) {
    let rows = sections.rows(group);
    if let Some(count) = sections.hidden(group) {
        let line = format!(
            " {} · /groups show {}",
            rdx_words::hidden_devices(count),
            group.word()
        );
        frame.render_widget(Paragraph::new(Line::styled(line, theme.dim())), area);
        return;
    }
    if rows.is_empty() {
        let silent = Group::NotResponding;
        let has_silent = sections
            .hidden(silent)
            .unwrap_or(sections.rows(silent).len())
            > 0;
        let line = empty_state(group, state, has_silent, theme);
        frame.render_widget(Paragraph::new(line), area);
        return;
    }
    let first = sections.start(group);
    let visible = rows
        .iter()
        .enumerate()
        .skip(state.devices.offsets[group.index()])
        .take(usize::from(area.height));
    let lines: Vec<Line> = visible
        .map(|(position, entry)| {
            let is_selected = first + position == state.devices.selected;
            let line = match entry {
                Entry::Device(device) => row(state, device, group, area.width, theme),
                Entry::Nearby(nearby) => nearby_row(nearby, area.width, theme),
                Entry::Silent(silent) => silent_row(silent, area.width, theme),
            };
            highlight(line, is_selected, theme)
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

/// A computer discovered on this network: the word says what joining it takes.
fn nearby_row(row: &NearbyRow, width: u16, theme: Theme) -> Line<'static> {
    let tone = theme.tone(row.trust.tone());
    owner_row("●", &row.name, row.trust.listed(), tone, width)
}

/// A computer that is announced on this network and gave no answer: the glyph and the word
/// of a device that does not answer, so that it is not taken for one that can be joined.
fn silent_row(row: &SilentRow, width: u16, theme: Theme) -> Line<'static> {
    let status = StatusKind::NotResponding;
    let tone = theme.tone(status.tone());
    owner_row(status.glyph(), &row.name, SilentRow::LISTED, tone, width)
}

/// A row of the viewer owner's list: its glyph and its word in `tone`, with the name between.
fn owner_row(glyph: &str, name: &str, word: &str, tone: Style, width: u16) -> Line<'static> {
    let name_columns = usize::from(width).saturating_sub(WORD_COLUMN + 4);
    Line::from(vec![
        Span::styled(format!(" {glyph}"), tone),
        Span::raw(" "),
        Span::raw(text::cell(name, name_columns)),
        Span::raw(" "),
        Span::styled(text::cell(word, WORD_COLUMN), tone),
    ])
}

/// A device under its own name, or under the name of its saved pairing for a Paired LAN
/// computer, which the list otherwise knows only by its address; a name nobody typed is dim.
/// An Offline row says how it would be reached where the others say their status: its group
/// already says it is offline.
fn row(state: &State, device: &DeviceRow, group: Group, width: u16, theme: Theme) -> Line<'static> {
    let named = names::shown_of_device(state, device);
    let name_style = match named {
        Some(Shown::Automatic(_)) => theme.dim(),
        _ => Style::default(),
    };
    let name = named.as_ref().and_then(Shown::name);
    let name = name.unwrap_or(&device.name);
    let tone = theme.tone(device.status.tone());
    let (word, word_style) = match group {
        Group::Offline => (sections::reach(device), theme.dim()),
        Group::Local | Group::Tailscale | Group::NotResponding => (device.status.short(), tone),
    };
    let is_linked = sections::twin(state, device).is_some();
    let mark = if is_linked { LINK_MARK } else { "" };
    let name_columns = usize::from(width)
        .saturating_sub(WORD_COLUMN + 4)
        .saturating_sub(if is_linked { LINK_COLUMNS } else { 0 });
    Line::from(vec![
        Span::styled(format!(" {}", device.status.glyph()), tone),
        Span::raw(" "),
        Span::styled(text::cell(name, name_columns), name_style),
        Span::styled(mark, theme.dim()),
        Span::raw(" "),
        Span::styled(text::cell(word, WORD_COLUMN), word_style),
    ])
}

/// The one line an empty group shows. Offline and Not responding say nothing: the title
/// already counts none.
///
/// An empty Tailscale group whose machines are all under Not responding says that none
/// answers: they are online.
fn empty_state(group: Group, state: &State, has_silent: bool, theme: Theme) -> Line<'static> {
    let checking = || format!(" {} Checking…", text::spinner(state.frame));
    let text = match group {
        Group::Offline | Group::NotResponding => return Line::default(),
        _ if !state.devices.load.is_loaded => checking(),
        // The devices can be loaded before the worker has started discovery, which launches
        // the viewer first: until it reports, nothing says whether this network was searched.
        Group::Local if !state.has_lan_report => checking(),
        // Nothing was searched, so nothing is said about what a search found: the notes
        // under the list say why discovery is not running.
        Group::Local if state.lan_note.is_some() => " Discovery is not running.".to_owned(),
        // The search did not come to an end: that nothing is listed does not mean that
        // nothing is there. The notes under the list say it whole.
        Group::Local => match state.lan_incomplete {
            Some(incomplete) => format!(" {}", incomplete.listed()),
            None => format!(" {}", rdx_words::NONE_ON_THIS_NETWORK),
        },
        Group::Tailscale => {
            let line = match state.listed_tailscale() {
                TailscaleView::Checking | TailscaleView::Running if has_silent => {
                    rdx_words::NONE_ANSWERING
                }
                TailscaleView::Checking | TailscaleView::Running => rdx_words::NONE_ONLINE,
                TailscaleView::NotRunning => rdx_words::TAILSCALE_NOT_RUNNING,
                // Neither is a tailnet without machines. A row under the list says the
                // same and where the reason is told (`TailscaleView::unasked_row`).
                TailscaleView::NotFound => "No Tailscale program found.",
                TailscaleView::Refused => "Tailscale program not asked.",
                TailscaleView::EndpointRefused => "Tailscale endpoint not used.",
                TailscaleView::Unknown => rdx_words::TAILSCALE_UNREAD,
            };
            format!(" {line}")
        }
    };
    Line::styled(text, theme.dim())
}

/// The last line of the Tailscale group: tracking is about its machines only.
fn render_tracking(frame: &mut Frame, area: Rect, state: &State, theme: Theme) {
    let (Some(hint), true) = (state.tracking_hint(), area.height > 0) else {
        return;
    };
    let columns = usize::from(area.width).saturating_sub(1);
    let line = Line::styled(format!(" {}", text::shown(&hint, columns)), theme.dim());
    frame.render_widget(Paragraph::new(line), area);
}

fn render_detail(frame: &mut Frame, area: Rect, state: &State, theme: Theme) {
    let device = match state.selected_entry() {
        Some(Entry::Nearby(row)) => {
            return detail::render_nearby(frame, area, row, state.is_lan_browse, theme);
        }
        Some(Entry::Silent(row)) => return detail::render_silent(frame, area, row, theme),
        Some(Entry::Device(device)) => device,
        None => return detail::render(frame, area, None, theme),
    };
    let is_session_host = state.session_device.as_deref() == Some(device.id.as_str());
    // The step a join is in says more than the chip's word; the progress line has the rest.
    let step = progress::shown(state).map(|shown| shown.step);
    let session = state
        .session
        .chip()
        .filter(|_| is_session_host)
        .map(|(glyph, word, _)| format!("{glyph} {}", step.as_deref().unwrap_or(word)));
    let named = names::shown_of_device(state, device);
    let also = sections::also_line(state, device);
    let quality = crate::quality_cmd::device_line(&device.id);
    let shown = detail::Shown {
        device,
        pairing_name: named.as_ref().and_then(Shown::name),
        is_name_automatic: matches!(named, Some(Shown::Automatic(_))),
        session: session.as_deref(),
        also: also.as_deref(),
        quality: quality.as_deref(),
    };
    detail::render(frame, area, Some(shown), theme);
}

fn render_notes(frame: &mut Frame, area: Rect, state: &State, theme: Theme) {
    let width = usize::from(area.width).saturating_sub(2);
    let line = |note: &str, tone: Tone| {
        Line::styled(format!(" {}", text::shown(note, width)), theme.tone(tone))
    };
    // Why the list of this network is incomplete comes first and whole: for a refusal by
    // macOS the sentence names where to allow the viewer. It is already wrapped to this
    // width, a line for each row it takes.
    let tone = state.lan_incomplete.map_or(Tone::Warn, Incomplete::tone);
    let incomplete = state.incomplete_lines();
    let incomplete = incomplete.iter().map(|note| line(note, tone));
    let mut lines: Vec<Line> = incomplete.collect();
    // That RDX asks no Tailscale program takes the next row for itself where one is left:
    // the row says where the reason is, and counted with a failed refresh and the warnings
    // it would be folded into their number. It is counted only where no row is left.
    let row = state.listed_tailscale().unasked_row();
    let row = row.map(|row| line(row, Tone::Warn));
    let has_row = lines.len() < usize::from(area.height);
    let (own, counted) = if has_row { (row, None) } else { (None, row) };
    lines.extend(own);
    let error = state.devices.load.error.iter();
    let error = error.map(|error| line(error, Tone::Bad));
    let lan = state.lan_note.iter().map(|note| line(note, Tone::Muted));
    // What `rdx list` says in a warning of the running host whose report says it has no
    // Tailscale program to ask, by the interface's own read of that host.
    let host = crate::tui::host_access::host_lookup_of(state);
    let host = host.map(|_| line(rdx_words::TUI_HOST_NO_PROGRAM_ROW, Tone::Warn));
    let warnings = state.shown_warnings();
    let warnings = warnings.map(|warning| line(warning, Tone::Muted));
    let others = counted.into_iter().chain(error).chain(lan).chain(host);
    let others = others.chain(warnings);
    add_notes(&mut lines, others.collect(), area, theme);
    frame.render_widget(Paragraph::new(lines), area);
}

/// Adds `notes` to `lines` in the rows of `area` that `lines` leave: all of them, or fewer
/// and a count of the rest. Where no row is left for the count it goes after the last words
/// of `lines`, when that row has the columns for it.
fn add_notes(lines: &mut Vec<Line<'static>>, notes: Vec<Line<'static>>, area: Rect, theme: Theme) {
    let room = usize::from(area.height).saturating_sub(lines.len());
    if notes.len() <= room {
        return lines.extend(notes);
    }
    let shown = room.saturating_sub(1);
    let more = Span::styled(format!(" +{} more", notes.len() - shown), theme.dim());
    lines.extend(notes.into_iter().take(shown));
    if room > 0 {
        return lines.push(more.into());
    }
    let columns = usize::from(area.width).saturating_sub(more.width());
    if let Some(last) = lines.last_mut().filter(|last| last.width() <= columns) {
        last.push_span(more);
    }
}
