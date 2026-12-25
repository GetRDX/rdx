//! Host tab: what the running host reports and the commands that change it.
use super::{card, text, theme::Theme};
use crate::host_lan::Answer;
use crate::own_host;
use crate::tui::{
    commands::NO_CODE_REQUESTED,
    foreground,
    host_access::{self, Reading},
    host_actions::host_actions,
    host_code, host_p2p,
    host_status::{HostInfo, HostMode, HostStatus},
    host_words::{self, Words},
    lan_hosting, media_route,
    model::Tone,
    state::{Foreground, State},
};
use ratatui::{
    layout::{Constraint, Flex, Layout, Rect},
    style::Style,
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
    Frame,
};
use rdx_session::access::LanState;
use rdx_words::mac_settings::ControlPane;

/// A Windows host reports no permission or desktop state, so those rows would only ever say
/// "unknown".
const REPORTS_ACCESS: bool = !cfg!(target_os = "windows");
/// Rows that what the host reported gets before anything else is given more than it needs.
const MIN_REPORTED_ROWS: usize = 3;
/// Rows the endpoints get before the keys are shortened to their hints: two endpoints and the
/// line that counts the rest.
const FEW_ENDPOINT_ROWS: usize = 3;
const SEPARATOR: &str = " · ";
/// What parts the key hints where the separator would cost them a second row.
const GAP: &str = "  ";
/// The column the values start in. The widest label of the tab is "Tailscale access".
const LABEL_COLUMN: usize = 17;

/// The tab keeps its keys in view at every size. In a window too short for everything, the
/// keys are drawn more compactly first; then the note about a code goes, the endpoints end in
/// a count, and what the host reported is cut to its newest lines. The host's state stays,
/// and under it who is let in over Tailscale and where LAN hosting stands; where even those
/// do not fit, the listener's row goes first where another row says the same
/// (`is_listener_said`), and then the count of the devices that were refused (`Brevity`).
/// The lines about the media of Tailscale sessions and about sharing this computer's sound
/// take a row only where one is left over once all of that is placed (`Above::fitted`): they
/// make nothing else give way, and the sound line is the first of the two to go. The lines
/// about sign-in startup and administrator rights stand under those two and take only the rows
/// they leave.
pub fn render(frame: &mut Frame, body: Rect, state: &State, theme: Theme) {
    let block = card(Span::styled(" Host ", theme.accent()).into(), theme);
    let inner = block.inner(body);
    frame.render_widget(block, body);
    let (width, height) = (usize::from(inner.width), usize::from(inner.height));
    let above = Above::of(state, width, height, theme);
    let actions = fitted_actions(state, theme, width, above.room(height));
    let action_rows = rows(&actions, width).min(height);
    let room = height - action_rows;
    // A blank row parts the keys from what is above them, where there is one to spare.
    let gap = usize::from(room > above.kept_rows());
    let lines = above.fitted(state, room - gap);
    let top_rows = rows(&lines, width).min(room - gap);
    let [top, _, bottom] = Layout::vertical([
        Constraint::Length(top_rows as u16),
        Constraint::Length(gap as u16),
        Constraint::Length(action_rows as u16),
    ])
    .flex(Flex::Start)
    .areas(inner);
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), top);
    frame.render_widget(Paragraph::new(actions).wrap(Wrap { trim: false }), bottom);
}

/// What stands above the keys, before any of it gives way to a short window.
struct Above {
    /// The host's state, who it lets in over Tailscale and where LAN hosting stands. Nothing
    /// gives way to make room for them; a window too short for all of them shows the first.
    kept: Vec<Line<'static>>,
    endpoints: Vec<Line<'static>>,
    /// That no code was asked for, and the blank row under it.
    note: Vec<Line<'static>>,
    /// What `rdx host status` also says of this computer's host: whether it starts at
    /// sign-in and whether it runs with administrator rights. They go in at the same place as
    /// the media and sound lines, under them, and only where rows are left over for all of
    /// them after those two have theirs.
    facts: Vec<Line<'static>>,
    /// Whether the media of Tailscale sessions stays inside Tailscale, and where the line
    /// goes among `kept` when a row is left over for it: under the LAN hosting line.
    media: (usize, Line<'static>),
    /// Whether this computer's host shares its sound: under the media line,
    /// and only where a row is left over beyond the one the media line took.
    sound: Option<Line<'static>>,
    /// Whether this computer's host allows direct peer-to-peer upgrades for Web Connect and
    /// guest links: under the sound line on macOS and Windows.
    p2p: Option<Line<'static>>,
    /// Whether this computer's host allows viewer microphone forwarding: under the P2P line
    /// (or sound line on Linux), showing live host report and virtual mic driver readiness.
    mic: Option<Line<'static>>,
    /// Rows the newest lines the host reported are given before the keys take their full form.
    reported_floor: usize,
    width: usize,
    theme: Theme,
}

/// Rows the keys may take: with everything above them shown, and with the least of it.
struct Room {
    whole: usize,
    least: usize,
}

/// Whether another row says what the listener's row would. The first row says that a host
/// is listening. A host whose report says that LAN hosting is off, and that has no other
/// address to listen on, says "starting" for as long as that lasts, and the LAN hosting
/// line says why. A listener in any other state has something of its own to say.
fn is_listener_said(state: &State) -> bool {
    let HostStatus::Hosting(info) = &state.host else {
        return false;
    };
    let is_lan_off = state.lan_running == Some(Answer::Follows(LanState::Off));
    info.listener == "listening" || (info.listener == "starting" && is_lan_off)
}

/// What the rows above the keys leave out in a window too short for all of them, the least
/// first. What goes is said elsewhere, and what stays is not: the `L` key is offered, so the
/// tab says whether LAN hosting is on, off or turning, before it counts refused devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Brevity {
    Whole,
    /// Without the listener's row where another row says the same (`is_listener_said`).
    WithoutListener,
    /// And without the count of the devices that were refused: `t` stays among the keys,
    /// and its card lists them.
    WithoutRefused,
}

impl Brevity {
    const ALL: [Self; 3] = [Self::Whole, Self::WithoutListener, Self::WithoutRefused];
}

/// The host's state, who it lets in over Tailscale, where LAN hosting stands and what a host
/// started here is doing, without what `brevity` leaves out.
fn kept_lines(state: &State, width: usize, theme: Theme, brevity: Brevity) -> Vec<Line<'static>> {
    let columns = value_columns(width);
    let omits_listener = brevity >= Brevity::WithoutListener && is_listener_said(state);
    let counts_refused = brevity < Brevity::WithoutRefused;
    let mut kept = status_lines(&state.host, columns, theme, omits_listener);
    kept.extend(access_lines(
        state.host_access.as_ref(),
        columns,
        theme,
        counts_refused,
    ));
    let saved = state.has_read_lan_hosting.then_some(state.lan_hosting);
    let value = lan_hosting::words(saved, state.lan_running);
    kept.push(field(
        "LAN hosting",
        value,
        Style::default(),
        columns,
        theme,
    ));
    kept.extend(phase_line(state, theme));
    kept
}

impl Above {
    fn of(state: &State, width: usize, height: usize, theme: Theme) -> Self {
        let columns = value_columns(width);
        let mut kept = Vec::new();
        for brevity in Brevity::ALL {
            kept = kept_lines(state, width, theme, brevity);
            // One row is the keys'. Without it for all of these, the last of them is cut.
            if rows(&kept, width) < height {
                break;
            }
        }
        let note = if host_code::should_note_no_code(state) {
            vec![note(NO_CODE_REQUESTED, theme), Line::default()]
        } else {
            Vec::new()
        };
        // One row is the blank line above them.
        let reported_floor = match foreground::shown_lines(state).len() {
            0 => 0,
            reported => reported.min(MIN_REPORTED_ROWS) + 1,
        };
        // The line about a host started here is the last of the kept ones, where there is one.
        let media_at = kept.len() - usize::from(phase_line(state, theme).is_some());
        Self {
            kept,
            facts: fact_lines(state, theme),
            media: (media_at, media_line(state, columns, theme)),
            sound: sound_line(state, columns, theme),
            p2p: p2p_line(state, columns, theme),
            mic: mic_line(state, columns, theme),
            endpoints: endpoint_lines(&state.host, columns, theme),
            note,
            reported_floor,
            width,
            theme,
        }
    }

    fn kept_rows(&self) -> usize {
        rows(&self.kept, self.width)
    }

    fn room(&self, height: usize) -> Room {
        // One row is the blank line above the keys.
        let needed = self.kept_rows() + self.reported_floor + 1;
        let whole = needed + self.endpoints.len() + rows(&self.note, self.width);
        let least = needed + self.endpoints.len().min(FEW_ENDPOINT_ROWS);
        Room {
            whole: height.saturating_sub(whole),
            least: height.saturating_sub(least),
        }
    }

    /// The lines that fit `budget` rows: the host's state, then as many endpoints as leave the
    /// reported lines their floor, then the reported lines, then the note if it still fits.
    fn fitted(self, state: &State, budget: usize) -> Vec<Line<'static>> {
        let (width, theme) = (self.width, self.theme);
        let mut free = budget.saturating_sub(self.kept_rows());
        let for_endpoints = free - self.reported_floor.min(free);
        let endpoints = fit_endpoints(self.endpoints, for_endpoints, width, theme);
        free -= endpoints.len();
        let reported = foreground::shown_lines(state);
        let reported = reported_lines(&reported, theme, width, free);
        free = free.saturating_sub(rows(&reported, width));
        let note = if rows(&self.note, width) <= free {
            self.note
        } else {
            Vec::new()
        };
        free = free.saturating_sub(rows(&note, width));
        let mut kept = self.kept;
        // Only rows that nothing else has taken. The media and sound lines are one row each,
        // cut to the columns, and are decided first, as they were before the facts existed:
        // the sound line has the row after the media line's, and none before it. The facts
        // are wrapped notes and stand under them, only where every one of their rows is left.
        let (at, media) = self.media;
        let mut extra = Vec::new();
        if free > 0 {
            extra.push(media);
            free -= 1;
            if let Some(sound) = self.sound.filter(|_| free > 0) {
                extra.push(sound);
                free -= 1;
                if let Some(p2p) = self.p2p.filter(|_| free > 0) {
                    extra.push(p2p);
                    free -= 1;
                }
                if let Some(mic) = self.mic.filter(|_| free > 0) {
                    extra.push(mic);
                    free -= 1;
                }
            }
        }
        if rows(&self.facts, width) <= free {
            extra.extend(self.facts);
        }
        kept.splice(at..at, extra);
        let parts = [note, kept, endpoints, reported];
        parts.into_iter().flatten().collect()
    }
}

/// The lines of `rdx host status` that the rows above leave out, in its words: whether the
/// installed host is registered to start at sign-in, which the command says whether or not a
/// host runs, and of a running Windows host whether it runs with administrator rights, which
/// is about that host's token. A host that did not report one has no line for it.
fn fact_lines(state: &State, theme: Theme) -> Vec<Line<'static>> {
    let sign_in = own_host::sign_in_line(state.host_sign_in);
    let elevation = match &state.host {
        HostStatus::Hosting(info) => info.elevation.map(own_host::elevation_line),
        _ => None,
    };
    sign_in
        .into_iter()
        .chain(elevation)
        .map(|words| note(words, theme))
        .collect()
}

/// The row about the saved choice to keep the media of Tailscale sessions inside Tailscale,
/// with what the running host does about it. Its key is no key of the host as it is now, so
/// it stands on this row and not among the keys below, where there is room for it: the
/// smallest window has none for another key, and the help card lists it at every size.
fn media_line(state: &State, columns: usize, theme: Theme) -> Line<'static> {
    const KEY: &str = " · M changes it";
    let words = media_route::words(state.media_route, state.media_running);
    let has_room = text::width(words) + text::width(KEY) <= columns;
    // Before the first read the key answers that the host is still being checked, and
    // in an isolated interface that it changes nothing.
    let is_isolated = state.host_access == Some(Reading::Isolated);
    let value = if state.media_route.is_some() && !is_isolated && has_room {
        format!("{words}{KEY}")
    } else {
        words.to_owned()
    };
    field("Tailscale media", &value, Style::default(), columns, theme)
}

/// The row about the saved choice to share this computer's sound, with what the running
/// host does about it. Its key stands on the row, as the media line's does.
fn sound_line(state: &State, columns: usize, theme: Theme) -> Option<Line<'static>> {
    use crate::tui::host_audio;
    const KEY: &str = " · A changes it";
    let words = host_audio::words(state.sound.saved, state.sound.running);
    let has_room = text::width(words) + text::width(KEY) <= columns;
    // Before the first read the key answers that the host is still being checked, and
    // in an isolated interface that it changes nothing.
    let is_isolated = state.host_access == Some(Reading::Isolated);
    let value = if state.sound.saved.is_some() && !is_isolated && has_room {
        format!("{words}{KEY}")
    } else {
        words.to_owned()
    };
    Some(field("Sound", &value, Style::default(), columns, theme))
}

/// The row about the saved choice to allow direct peer-to-peer upgrades for Web Connect and
/// guest links, with what the running host does about it. Shown on macOS and Windows only.
fn p2p_line(state: &State, columns: usize, theme: Theme) -> Option<Line<'static>> {
    if !host_p2p::IS_SUPPORTED {
        return None;
    }
    const KEY: &str = " · P changes it";
    let words = host_p2p::words(state.p2p.saved, state.p2p.running);
    let has_room = text::width(words) + text::width(KEY) <= columns;
    let is_isolated = state.host_access == Some(Reading::Isolated);
    let value = if state.p2p.saved.is_some() && !is_isolated && has_room {
        format!("{words}{KEY}")
    } else {
        words.to_owned()
    };
    Some(field(
        "Direct P2P",
        &value,
        Style::default(),
        columns,
        theme,
    ))
}

/// The row about viewer microphone forwarding (`host-mic.json`), showing what the running host's
/// own report says and virtual microphone driver readiness. Shown on macOS and Linux only.
fn mic_line(state: &State, columns: usize, theme: Theme) -> Option<Line<'static>> {
    use crate::tui::host_mic;
    if !host_mic::IS_SUPPORTED {
        return None;
    }
    const KEY: &str = " · V changes it";
    let words = host_mic::words(state.mic.saved, state.mic.running, state.mic.driver);
    let has_room = text::width(words) + text::width(KEY) <= columns;
    let is_isolated = state.host_access == Some(Reading::Isolated);
    let value = if state.mic.saved.is_some() && !is_isolated && has_room {
        format!("{words}{KEY}")
    } else {
        words.to_owned()
    };
    Some(field(
        rdx_words::mic::cli::TUI_HOST_ROW_LABEL,
        &value,
        Style::default(),
        columns,
        theme,
    ))
}

fn value_columns(width: usize) -> usize {
    width.saturating_sub(LABEL_COLUMN + 1)
}

/// A row of the tab: its label, then the value cleaned and cut to `columns`.
fn field(label: &str, value: &str, style: Style, columns: usize, theme: Theme) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!(" {label:<LABEL_COLUMN$}"), theme.dim()),
        Span::styled(text::shown(value, columns), style),
    ])
}

/// Who the host lets in over Tailscale, as the last read of the host found it, and under it,
/// where `counts_refused`, how many of the owner's devices it refused, when it refused any.
/// The rule is stated only for a host that is confirmed to keep to it (`host_access`).
fn access_lines(
    reading: Option<&Reading>,
    columns: usize,
    theme: Theme,
    counts_refused: bool,
) -> Vec<Line<'static>> {
    let (words, tone) = host_access::rule_words(reading);
    let style = tone.map_or_else(Style::default, |tone| theme.tone(tone));
    let mut lines = vec![field("Tailscale access", words, style, columns, theme)];
    let tried = host_access::tried_line(reading).filter(|_| counts_refused);
    lines.extend(tried.map(|tried| note(&tried, theme)));
    lines
}

/// The rows these lines take once wrapped to `width`.
fn rows(lines: &[Line], width: usize) -> usize {
    let width = width.max(1);
    lines
        .iter()
        .map(|line| line.width().div_ceil(width).max(1))
        .sum()
}

fn note(message: &str, theme: Theme) -> Line<'static> {
    Line::styled(format!(" {message}"), theme.dim())
}

fn status_lines(
    status: &HostStatus,
    columns: usize,
    theme: Theme,
    omits_listener: bool,
) -> Vec<Line<'static>> {
    let state = |word: &str, tone: Tone| field("Status", word, theme.tone(tone), columns, theme);
    match status {
        HostStatus::Checking => vec![note("Checking the host…", theme)],
        HostStatus::NotHosting => vec![state("◌ Not hosting", Tone::Muted)],
        HostStatus::Unreachable(kind) => {
            let shown = text::shown(kind, columns);
            vec![note(
                &format!("The host could not be read ({shown}). Trying again."),
                theme,
            )]
        }
        HostStatus::Hosting(info) => hosting_lines(info, columns, theme, omits_listener),
    }
}

fn mode_line(mode: HostMode) -> (&'static str, Tone) {
    match mode {
        HostMode::Native => ("● Hosting in the background", Tone::Good),
        HostMode::Terminal => ("● Hosting in a terminal (foreground)", Tone::Good),
        HostMode::Stopping => ("◐ Stopping", Tone::Warn),
        HostMode::Unknown => ("◐ Hosting (mode not readable)", Tone::Warn),
        HostMode::Interface => ("● Hosting from this interface", Tone::Good),
    }
}

/// What a host started from here is doing before it answers and as it stops.
fn phase_line(state: &State, theme: Theme) -> Option<Line<'static>> {
    let phase = match state.foreground {
        Foreground::Starting { .. } => "Starting the host from this interface…",
        Foreground::Stopping { .. } => "Stopping the host started from this interface…",
        Foreground::Idle | Foreground::Hosting { .. } => return None,
    };
    Some(note(phase, theme))
}

/// What the start of a host started from here reported: how to join it, and advice such as a
/// closed firewall. Under a blank row, the newest of them that fit in `free` rows.
fn reported_lines(
    reported: &[&str],
    theme: Theme,
    width: usize,
    free: usize,
) -> Vec<Line<'static>> {
    if reported.is_empty() || free < 2 {
        return Vec::new();
    }
    let mut lines = vec![Line::default()];
    lines.extend(newest_that_fit(reported, theme, width, free - 1));
    lines
}

/// The tail of what the host reported, oldest first. A host that runs for long reports each
/// change of its addresses, so the newest lines are the true ones and the last to give way;
/// the newest is shown even when it alone needs more than `budget` rows.
fn newest_that_fit(
    reported: &[&str],
    theme: Theme,
    width: usize,
    budget: usize,
) -> Vec<Line<'static>> {
    let mut left = budget;
    let mut kept = Vec::new();
    for text in reported.iter().rev() {
        let line = note(text.trim_start(), theme);
        let needed = rows(std::slice::from_ref(&line), width);
        if needed > left && !kept.is_empty() {
            break;
        }
        left = left.saturating_sub(needed);
        kept.push(line);
        if left == 0 {
            break;
        }
    }
    kept.reverse();
    kept
}

fn hosting_lines(
    info: &HostInfo,
    columns: usize,
    theme: Theme,
    omits_listener: bool,
) -> Vec<Line<'static>> {
    let (word, tone) = mode_line(info.mode);
    let mut lines = vec![field("Status", word, theme.tone(tone), columns, theme)];
    let reported = reported_rows(info, omits_listener, rdx_control::running_control_pane());
    let row = |(label, (words, tone)): &(&str, Words)| {
        field(label, words, theme.tone(*tone), columns, theme)
    };
    lines.extend(reported.iter().map(row));
    lines
}

/// Where a device can reach the host, one endpoint to a row.
fn endpoint_lines(status: &HostStatus, columns: usize, theme: Theme) -> Vec<Line<'static>> {
    let HostStatus::Hosting(info) = status else {
        return Vec::new();
    };
    let endpoints = info.endpoints.iter().enumerate();
    endpoints
        .map(|(index, (transport, address))| {
            let label = if index == 0 { "Endpoints" } else { "" };
            let value = format!("{transport:<10} {address}");
            field(label, &value, Style::default(), columns, theme)
        })
        .collect()
}

/// The endpoints in `budget` rows: all of them, or the first ones and a row that counts the
/// rest. A single row for several endpoints only counts them.
fn fit_endpoints(
    mut lines: Vec<Line<'static>>,
    budget: usize,
    width: usize,
    theme: Theme,
) -> Vec<Line<'static>> {
    if lines.len() <= budget {
        return lines;
    }
    let (count, columns) = (lines.len(), value_columns(width));
    let kept = budget.saturating_sub(1);
    lines.truncate(kept);
    let plain = Style::default();
    let counted = match (budget, kept) {
        (0, _) => return lines,
        (_, 0) => {
            let value = format!("{count} (a taller window lists them)");
            field("Endpoints", &value, plain, columns, theme)
        }
        _ => {
            let more = format!("… and {} more", count - kept);
            field("", &more, plain, columns, theme)
        }
    };
    lines.push(counted);
    lines
}

/// What the host says of itself, in plain words, without the listener's row where a
/// window too short for every row has another that says the same (`is_listener_said`).
fn reported_rows(
    info: &HostInfo,
    omits_listener: bool,
    pane: ControlPane,
) -> Vec<(&'static str, Words)> {
    let mut rows = Vec::new();
    if !omits_listener {
        rows.push(("Listener", host_words::listener(&info.listener)));
    }
    if REPORTS_ACCESS {
        let input = host_words::input_access(&info.accessibility, &info.event_posting);
        let desktop = host_words::desktop(&info.desktop, &info.occupancy);
        rows.extend([
            (
                "Screen capture",
                host_words::permission(&info.screen_capture),
            ),
            (pane.label(), host_words::permission(input)),
            ("Desktop", desktop),
        ]);
    }
    let (pairing, tone) = host_words::pairing(info.pairing);
    rows.push(("Occupancy", host_words::occupancy(&info.occupancy)));
    rows.extend(
        info.guest_links
            .map(|links| ("Guest links", host_words::guest_links(links))),
    );
    rows.push(("Pairing", (pairing.to_owned(), tone)));
    rows
}

/// The keys that apply to the host now, then why others are missing where that is not said
/// above. A key that is not listed still answers with its reason when pressed. They are drawn
/// one to a row where that leaves everything above them in view, then in rows of several, then
/// by the short words of the key hints.
fn fitted_actions(state: &State, theme: Theme, width: usize, room: Room) -> Vec<Line<'static>> {
    let actions = host_actions(state);
    let labels: Vec<Pair> = actions
        .keys
        .iter()
        .map(|key| (key.key, key.label))
        .collect();
    let hints: Vec<Pair> = actions.keys.iter().map(|key| (key.key, key.hint)).collect();
    let with_reason = |mut lines: Vec<Line<'static>>| {
        lines.extend(actions.reason.map(|reason| note(reason, theme)));
        lines
    };
    let forms = [
        with_reason(listed(&labels, theme)),
        with_reason(wrapped(&labels, SEPARATOR, width, theme)),
        with_reason(wrapped(&hints, SEPARATOR, width, theme)),
    ];
    let fits = |form: &Vec<Line>, room: usize| rows(form, width) <= room;
    let roomy = forms.iter().position(|form| fits(form, room.whole));
    let tight = || (1..forms.len()).find(|index| fits(&forms[*index], room.least));
    match roomy.or_else(tight) {
        Some(index) => forms.into_iter().nth(index).unwrap_or_default(),
        // Nothing fits beside the host's state: the hints alone are the least that says it.
        None => fewest_rows(&hints, width, theme),
    }
}

/// The key hints in as few rows as they take: with their separator, or with only a gap
/// between them where that saves a row, which the host's state above them then keeps.
fn fewest_rows(hints: &[Pair], width: usize, theme: Theme) -> Vec<Line<'static>> {
    let separated = wrapped(hints, SEPARATOR, width, theme);
    let packed = wrapped(hints, GAP, width, theme);
    if packed.len() < separated.len() {
        packed
    } else {
        separated
    }
}

/// A key and the words beside it.
type Pair = (&'static str, &'static str);

fn pair_spans((key, words): Pair, theme: Theme) -> [Span<'static>; 2] {
    [
        Span::styled(key, theme.accent()),
        Span::styled(format!(" {words}"), theme.dim()),
    ]
}

fn listed(pairs: &[Pair], theme: Theme) -> Vec<Line<'static>> {
    let line = |(key, words): &Pair| {
        Line::from(vec![
            Span::styled(format!(" {key:<3}"), theme.accent()),
            Span::styled(*words, theme.dim()),
        ])
    };
    pairs.iter().map(line).collect()
}

/// Several keys to a row with `separator` between them, each with its words, and a pair
/// never split between two rows.
fn wrapped(
    pairs: &[Pair],
    separator: &'static str,
    width: usize,
    theme: Theme,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line> = Vec::new();
    for pair in pairs {
        let spans = pair_spans(*pair, theme);
        let needed = text::width(separator) + spans.iter().map(Span::width).sum::<usize>();
        match lines.last_mut() {
            Some(line) if line.width() + needed <= width => {
                line.spans.push(Span::styled(separator, theme.dim()));
                line.spans.extend(spans);
            }
            _ => {
                let mut line = Line::from(" ");
                line.spans.extend(spans);
                lines.push(line);
            }
        }
    }
    lines
}

// Windows reports no permission rows (`REPORTS_ACCESS`), so this module has nothing to test there.
#[cfg(all(test, not(target_os = "windows")))]
mod tests {
    use super::*;
    use rdx_control::HostSnapshot;

    /// The permission row is labelled with the pane this computer's System Settings shows, in
    /// the short form its label column takes.
    #[test]
    fn the_control_row_is_labelled_with_the_pane_this_computer_shows() {
        let instance = "a".repeat(64);
        let info = HostInfo::with_mode(&instance, &HostSnapshot::default(), HostMode::Terminal);
        let labels = |pane| -> Vec<&'static str> {
            reported_rows(&info, false, pane)
                .into_iter()
                .map(|(label, _)| label)
                .collect()
        };
        assert!(labels(ControlPane::DeviceControl).contains(&"Device control"));
        assert!(!labels(ControlPane::DeviceControl).contains(&"Accessibility"));
        assert!(labels(ControlPane::Accessibility).contains(&"Accessibility"));
    }
}
