//! The interface's half of `rdx host access`: the Host tab's line about who this computer's
//! host lets in over Tailscale, and the card behind `t` and `/host access`.
//!
//! The line is read with every read of the host, by the three-way rule of the command
//! (`crate::host_access::rule`): the rule is stated only for a host that is confirmed to
//! keep to it, or when none runs. A host that answered is called an older RDX, or one that
//! could not be checked, only once it had the time the command gives one to save its
//! report. The card lists the owner's devices with what each holds toward this computer and
//! when it was last refused, and under them what the command says after the rule, or the
//! lines that grant access to the device that is selected there. Both name the owner's own
//! devices, so nothing of them goes to the activity log. The card changes nothing: access
//! is given in the Tailscale admin console alone.
use super::app::Effect;
use super::app::HOST_POLL_INTERVAL;
use super::host_status::HostStatus;
use super::model::Tone;
use super::state::{AccessCard, AccessShows, Overlay, State, Waiting};
use super::ui::{layout, text};
use crate::discovery::tailnet;
use crate::host_access::rule::{
    self, host_lookup, Running, Standing, OF_THIS_VERSION, REPORT_WAIT,
};
use crate::host_access::snippet::{self, Refusal, Snippet, Source};
use crate::host_access::view::{self, Grant, Row, View};
use crate::host_access::wait::{self, End, Plan, Seen, Step};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rdx_session::access::{self, HostLookup};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// How the command that prints lines for a device is formed. Said where the lines that are
/// shown name a device that no safe word of a command stands for, one whose name has no
/// room in a row of the card, or devices whose names the command reads differently in a row.
const FOR_A_DEVICE: &str = "rdx host access snippet <device>";
/// What the palette answers to `host access --wait`, which it has no form of: the card waits
/// for the device that is selected.
pub const WAIT_IN_CARD: &str =
    "Select the device in /host access and press w: the card then waits for it.";
/// The card's answer to `w` when no device is selected: the wait is for one named device.
const SELECT_TO_WAIT: &str = "Select a device with ↑↓ first: w then waits for it to be let in.";
/// The card's answer to `w` in a run that `RDX_STATE_DIR` isolates, which reads no host.
const ISOLATED_WAIT: &str = "Waiting for the running host is not done while RDX_STATE_DIR is set.";
/// The card's answer when the lines are asked for and no device is selected. No lines are
/// made then: the ones for every device are never what a missing choice stands for.
const SELECT_FIRST: &str = "Select a device with ↑↓ first: s then shows the lines that grant it.";
/// How a device is named to the lines where its name cannot be typed: `s` leads from the
/// lines, or from why there are none, to the devices, and there to the lines of the
/// selected one.
const SELECT_IT: &str = "press s for the devices and select it there";

/// What a read of the host found about access over Tailscale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reading {
    /// An isolated run reads nothing of the installed RDX.
    Isolated,
    Read {
        standing: Standing,
        /// How many of the owner's devices tried to reach this host and were refused. None
        /// when the list the host keeps could not be read.
        tried: Option<usize>,
        /// What the report that names the running host says its lookup gave, where it found
        /// no Tailscale program to ask, so that it lets nobody in over Tailscale
        /// (`rule::host_lookup`). The card behind `t` says it in the host's words.
        lookup: Option<HostLookup>,
    },
}

/// What a read of the host says of whether one runs, for the three-way rule. Only a read
/// that found none says so: a host that was not read yet, or did not answer, may be there,
/// and the rule is not stated as that of a host nobody asked.
pub(super) fn running(status: &HostStatus) -> Running {
    match status {
        HostStatus::Hosting(info) => Running::Instance(info.instance().to_owned()),
        HostStatus::NotHosting => Running::No,
        HostStatus::Checking | HostStatus::Unreachable(_) => Running::Unreadable,
    }
}

/// This computer's own Tailscale node, kept from one read of the host to the next. Asking
/// Tailscale for it starts a program, and the host is read every few seconds.
#[derive(Default)]
pub struct OwnNode {
    node: OnceLock<String>,
    /// How often the node was wanted, so that a Tailscale that gives none is not asked at
    /// every read.
    wanted: AtomicU32,
}

impl OwnNode {
    /// A Tailscale that gave no node is asked again at every fifth read: about as often as
    /// the device list asks it.
    const ASKED_EVERY: u32 = 5;

    /// The node, once Tailscale has said it.
    fn get(&self) -> Option<&str> {
        let wanted = self.wanted.fetch_add(1, Ordering::Relaxed);
        if self.node.get().is_none() && wanted.is_multiple_of(Self::ASKED_EVERY) {
            if let Ok(read) = tailnet::read() {
                let _ = self.node.set(read.tailnet.this.node);
            }
        }
        self.node.get().map(String::as_str)
    }
}

/// Reads the installed report and list for the host `status` shows. It asks the host
/// nothing: the hosting instance is the one the status read just got. `this` is asked which
/// node this computer is, for the count of the devices that tried (`tried`).
pub fn read(status: &HostStatus, this: &OwnNode) -> Reading {
    if crate::discovery::state_dir_override().is_some() {
        return Reading::Isolated;
    }
    let running = running(status);
    let report = access::report();
    Reading::Read {
        standing: Standing::of(&running, &report),
        tried: tried(this),
        lookup: host_lookup(&running, &report),
    }
}

/// How many devices the card behind `t` shows as refused, which is what the Host tab's
/// line counts and points to. The card leaves out this computer, which a list kept by an
/// earlier build can name (`view::refused_others`), so the count does too. Which node this
/// computer is, is asked only while the list names a device. Until Tailscale has said it,
/// every device of the list is counted, as the card shows every one while Tailscale cannot
/// be read.
fn tried(this: &OwnNode) -> Option<usize> {
    let refused = access::asked().ok()?;
    let this = if refused.is_empty() { None } else { this.get() };
    Some(view::refused_others(&refused, this).count())
}

/// What a read is taken for, of a host that has answered reads for `seen_for`, or of none
/// that answered. A host answers on its control channel a moment before it has saved its
/// report, the first host of a computer before the folder the report goes to exists, and
/// it is read as soon as it has its lease, with every line it prints and with `r`: two
/// reads say nothing of how long it had. So a host that answered is called an older RDX,
/// or one that could not be checked, only once it has answered for as long as the command
/// waits for a report, and until then the line stays as it is before the first read. What
/// needs no report is said at once: a host whose report names it, and that none answered.
pub fn settled(reading: Reading, has_answered: bool, seen_for: Duration) -> Option<Reading> {
    let is_unproven = matches!(
        reading,
        Reading::Read { standing, .. } if standing != Standing::Confirmed
    );
    let may_be_saving = has_answered && is_unproven;
    (!may_be_saving || seen_for >= REPORT_WAIT).then_some(reading)
}

/// The hosting instance a read of the host got, which tells one host from the next.
pub fn instance(status: &HostStatus) -> Option<&str> {
    match status {
        HostStatus::Hosting(info) => Some(info.instance()),
        _ => None,
    }
}

/// The Host tab's words for who is let in, short enough for its narrowest value column, and
/// the tone of the ones that are not simply the rule.
pub fn rule_words(reading: Option<&Reading>) -> (&'static str, Option<Tone>) {
    let Some(reading) = reading else {
        return ("checking…", Some(Tone::Muted));
    };
    let Reading::Read {
        standing, lookup, ..
    } = reading
    else {
        return ("not read (RDX_STATE_DIR is set)", Some(Tone::Muted));
    };
    let warn = Some(Tone::Warn);
    match (standing, lookup) {
        (Standing::Older, _) => ("older host running: admits every device", warn),
        (Standing::Unchecked, _) => ("running host could not be checked", warn),
        (Standing::Confirmed, Some(_)) => (rdx_words::HOST_NO_PROGRAM_SHORT, warn),
        (Standing::NoHost | Standing::Confirmed, _) => ("only granted devices", None),
    }
}

/// What the running host's own report says its lookup gave, by the last read of the host,
/// where it found no Tailscale program to ask: the card says it in the host's words, and
/// the Devices tab in a row of its own.
pub fn host_lookup_of(state: &State) -> Option<&HostLookup> {
    match &state.host_access {
        Some(Reading::Read {
            standing: Standing::Confirmed,
            lookup,
            ..
        }) => lookup.as_ref(),
        _ => None,
    }
}

/// The Host tab's line about the devices that were refused, when there are any.
pub fn tried_line(reading: Option<&Reading>) -> Option<String> {
    let Some(Reading::Read {
        tried: Some(count), ..
    }) = reading
    else {
        return None;
    };
    match count {
        0 => None,
        1 => Some("1 device tried to reach this host · t shows it".to_owned()),
        _ => Some(format!(
            "{count} devices tried to reach this host · t shows them"
        )),
    }
}

fn load_view(state: &mut State) -> Effect {
    Effect::LoadAccessView {
        seq: state.access.load.begin(),
    }
}

fn load_snippet(state: &mut State, source: Source) -> Effect {
    state.access.snippet = None;
    state.access.snippet_source = Some(source.clone());
    Effect::LoadSnippet {
        seq: state.access.snippet_load.begin(),
        source,
    }
}

/// The card as it opens on what it `shows`: from its first line, with no device selected,
/// and with `answer` where it opens in answer to something.
fn card(shows: AccessShows, answer: Option<&'static str>) -> Overlay {
    Overlay::Access(AccessCard {
        shows,
        offset: 0,
        selected: None,
        answer,
    })
}

/// `t` on the Host tab and `/host access`: opens the card on the devices and reads them.
pub fn open(state: &mut State) -> Vec<Effect> {
    state.overlay = Some(card(AccessShows::Devices, None));
    vec![load_view(state)]
}

/// `/host access snippet` with no device: the devices, among which one is selected for the
/// lines, and how. Like the command it makes no lines for a device that nobody named.
pub fn open_to_select(state: &mut State) -> Vec<Effect> {
    state.overlay = Some(card(AccessShows::Devices, Some(SELECT_FIRST)));
    vec![load_view(state)]
}

/// `/host access snippet <device>…`, `/host access snippet --all`, and `s` and `S` in the card: the
/// lines that grant access to `source`.
pub fn open_snippet(state: &mut State, source: Source) -> Vec<Effect> {
    state.overlay = Some(card(AccessShows::Snippet, None));
    vec![load_snippet(state, source)]
}

/// Takes a read of the devices. The rows a selection counted in are gone with it, and the
/// same place in the new ones can be another device, so nothing stays selected.
pub fn on_view(state: &mut State, seq: u64, view: View) {
    if state.access.load.accept(seq) {
        state.access.view = view;
        if let Some(Overlay::Access(card)) = &mut state.overlay {
            card.selected = None;
        }
        clamp_card(state);
    }
}

pub fn on_snippet(state: &mut State, seq: u64, snippet: Result<Snippet, Refusal>) {
    if state.access.snippet_load.accept(seq) {
        state.access.snippet = Some(snippet.map_err(|refusal| refusal_words(&refusal)));
        clamp_card(state);
    }
}

/// Why there are no lines, as the card says it. A terminal ends two of the reasons in how a
/// name with a blank in it is typed between quotes. The palette parts what is typed at
/// every blank and takes no quotes, so the card ends them in what names such a device here:
/// the name Tailscale gives it, which has no blank, or its row among the devices.
fn refusal_words(refusal: &Refusal) -> String {
    let reason = refusal.reason();
    match refusal {
        Refusal::Plain(_) => reason,
        Refusal::Apart { given: None, .. } => format!("{reason} For its lines, {SELECT_IT}."),
        Refusal::Apart { given: Some(given), .. } => format!("{reason} For its lines, type its Tailscale name ({given}), or {SELECT_IT}."),
        Refusal::Beginning { .. } => format!("{reason} Among several names each is typed whole, and one with a blank in it by its Tailscale name. For the lines of one device, {SELECT_IT}."),
    }
}

/// One line under the card's heading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardLine<'a> {
    Device(&'a Row),
    /// A line of the snippet, or one row of a line that is longer than the card.
    Code(String),
    Note(String),
    Blank,
}

/// The widest the card is drawn, which is as wide as the smallest window: its first line
/// then has room for the longest of the Host tab's wordings of the rule.
pub const CARD_WIDTH: u16 = 60;
/// How much further in a line of the snippet goes on in its next row.
const CONTINUATION: usize = 4;

/// The columns the card's lines have inside it.
fn columns(state: &State) -> usize {
    usize::from(CARD_WIDTH.min(state.size.width)).saturating_sub(3)
}

/// Notes in rows of at most `columns`, each of them whole: the line that says whom the
/// lines grant names every device that was asked for, and a refusal every device a typed
/// word could stand for, so either can be longer than a name or a reason is kept.
fn notes<'a>(lines: impl IntoIterator<Item = &'a str>, columns: usize) -> Vec<CardLine<'static>> {
    let wrapped = lines
        .into_iter()
        .flat_map(|line| text::wrap_whole(line, columns));
    wrapped.map(CardLine::Note).collect()
}

/// Everything the card lists, of which it shows as much as fits and scrolls the rest.
pub fn lines<'a>(state: &'a State, card: &AccessCard) -> Vec<CardLine<'a>> {
    let columns = columns(state);
    match card.shows {
        // Before the first read there is no view, and an empty one would read as "no device".
        AccessShows::Devices if !state.access.load.is_loaded => Vec::new(),
        // Under the devices, what the command says after the rule: someone who looks only
        // here must also read where access is given, and what a missing grant means.
        AccessShows::Devices => {
            let view = &state.access.view;
            let mut lines: Vec<CardLine> = view.rows.iter().map(CardLine::Device).collect();
            let lookup = host_lookup_of(state).map(rule::lookup_lines);
            lines.extend(notes(lookup.into_iter().flatten(), columns));
            lines.extend(notes(view::notes(view), columns));
            lines.extend(notes(OF_THIS_VERSION, columns));
            lines
        }
        AccessShows::Snippet => snippet_card(state, columns),
        AccessShows::Waiting => {
            let mut lines = snippet_card(state, columns);
            lines.push(CardLine::Blank);
            let said = wait_notes(state);
            lines.extend(notes(said.iter().map(String::as_str), columns));
            lines
        }
    }
}

/// The lines that grant access, or why there are none.
fn snippet_card(state: &State, columns: usize) -> Vec<CardLine<'static>> {
    match &state.access.snippet {
        None => Vec::new(),
        Some(Err(reason)) => notes([reason.as_str()], columns),
        Some(Ok(snippet)) => snippet_lines(snippet, columns),
    }
}

/// What the wait says under the lines, in the words of the command (`wait`): how long it
/// goes on, what the last look found, and how it ended when it has.
fn wait_notes(state: &State) -> Vec<String> {
    let Some(waiting) = &state.access.waiting else {
        return Vec::new();
    };
    let plan = Plan::DEFAULT;
    let name = &waiting.name;
    let mut said = vec![format!(
        "Waiting up to {} minutes for {name} to be let in. This only reads. Esc stops waiting.",
        plan.bound.as_secs() / 60
    )];
    match (&waiting.end, &waiting.seen) {
        (Some(End::LetIn), _) => said.push(wait::let_in_line(name)),
        (Some(End::Stopped(why)), seen) => {
            said.push(wait::stopped_line(name, *why, plan, seen.as_ref()));
        }
        (None, Some(seen)) => said.push(seen.words(name)),
        (None, None) => said.push("Looking…".to_owned()),
    }
    said
}

/// A line of the snippet in rows of at most `columns`. One that is longer goes on in the
/// next row and is parted only at its spaces: no string of the snippet holds one, and JSON
/// takes a line break there, so the rows are the lines to paste as much as the line was. A
/// row after the first stands further in, as far as it has room. None where a string is
/// longer than a row: cut or parted, it would not be the string to paste.
fn code_rows(line: &str, columns: usize) -> Option<Vec<CardLine<'static>>> {
    if text::width(line) <= columns {
        return Some(vec![CardLine::Code(line.to_owned())]);
    }
    let indent = line.len() - line.trim_start().len();
    let margin = |row: usize| indent + if row == 0 { 0 } else { CONTINUATION };
    let mut rows: Vec<String> = Vec::new();
    for word in line.split_whitespace() {
        if text::width(word) > columns {
            return None;
        }
        let taken = margin(rows.len().saturating_sub(1)) + 1 + text::width(word);
        match rows.last_mut() {
            Some(row) if text::width(row) + taken <= columns => {
                row.push(' ');
                row.push_str(word);
            }
            _ => rows.push(word.to_owned()),
        }
    }
    let indented = |(row, words): (usize, String)| {
        let room = columns.saturating_sub(text::width(&words));
        CardLine::Code(format!("{}{words}", " ".repeat(margin(row).min(room))))
    };
    Some(rows.into_iter().enumerate().map(indented).collect())
}

/// What prints the lines of `snippet` in a terminal: the command that names what they
/// name or, where they have none or one of its words has no room in a row, how it is
/// formed. With no device the command prints no lines, so it is never said without one. A
/// word that is parted over two rows is not the word to type.
fn command(snippet: &Snippet, columns: usize) -> &str {
    let fits = |command: &&str| command.split(' ').all(|word| text::width(word) <= columns);
    let named = snippet.command.as_deref();
    named.filter(fits).unwrap_or(FOR_A_DEVICE)
}

/// Said under the lines: the interface takes the mouse, so they are easier to copy from a
/// terminal.
fn copy_hint(snippet: &Snippet, columns: usize) -> String {
    let command = command(snippet, columns);
    format!("Copy them from {command} in a terminal.")
}

/// Said in place of the lines when one of their strings has no room in a row of the card.
/// The name Tailscale gives a device can be that long, and the lines are made of it.
fn too_long(snippet: &Snippet, columns: usize) -> String {
    let command = command(snippet, columns);
    format!("A name in these lines is longer than a row of this card, and a name cannot be parted. Run {command} in a terminal for the lines.")
}

fn snippet_lines(snippet: &Snippet, columns: usize) -> Vec<CardLine<'static>> {
    let code = snippet.json.iter().map(|line| code_rows(line, columns));
    let Some(code) = code.collect::<Option<Vec<_>>>() else {
        return notes([too_long(snippet, columns).as_str()], columns);
    };
    // Above the lines for named devices, which devices those are, as the command says it.
    let source = snippet.source_line();
    let mut lines = notes(source.as_deref(), columns);
    if !lines.is_empty() {
        lines.push(CardLine::Blank);
    }
    lines.extend(code.into_iter().flatten());
    lines.push(CardLine::Blank);
    lines.extend(notes(snippet.notes(), columns));
    lines.extend(notes([copy_hint(snippet, columns).as_str()], columns));
    lines
}

/// What the card answers with (`AccessCard::answer`), in rows of the card. They stand where
/// its keys do otherwise, which the line under the screen names as well.
pub fn answer_rows(state: &State, card: &AccessCard) -> Vec<String> {
    let rows = card
        .answer
        .map(|answer| text::wrap_whole(answer, columns(state)));
    rows.unwrap_or_default()
}

/// Lines the card shows at once. An answer of more rows than the one its keys had takes
/// the others from them, so the card with an answer is no taller than without.
pub fn visible_lines(state: &State, card: &AccessCard) -> usize {
    let rows = layout::access_rows(state.size, state.notice_rows());
    let taken = answer_rows(state, card).len().saturating_sub(1);
    rows.saturating_sub(taken).max(1)
}

fn last_offset(state: &State, card: &AccessCard) -> usize {
    lines(state, card)
        .len()
        .saturating_sub(visible_lines(state, card))
}

/// The first line the card shows: where it was scrolled to, no further down than leaves it
/// full, and no further from the selected device than shows it. The room for its lines
/// grows when a notice or the card's own answer ends, or the window grows, and a card that
/// then has room for all of them shows them from the first. The room shrinks when a notice
/// or an answer comes or the window gets smaller, and the card then moves with the selected
/// device: the answer to `s` takes a row itself, and must not take the device it is about
/// out of sight.
pub fn shown_offset(state: &State, card: &AccessCard) -> usize {
    let offset = card.offset.min(last_offset(state, card));
    let visible = visible_lines(state, card);
    selected(state, card).map_or(offset, |row| showing(offset, row, visible))
}

/// The first line of a card of `visible` lines that begins at `offset`, moved just far
/// enough to show `row`.
fn showing(offset: usize, row: usize, visible: usize) -> usize {
    if row < offset {
        row
    } else if row >= offset + visible {
        row + 1 - visible
    } else {
        offset
    }
}

/// Keeps the card on its lines after they changed under it.
fn clamp_card(state: &mut State) {
    let Some(Overlay::Access(card)) = state.overlay else {
        return;
    };
    let offset = shown_offset(state, &card);
    state.overlay = Some(Overlay::Access(AccessCard { offset, ..card }));
}

/// How many of the card's first lines are devices, which are the lines a selection is on.
fn device_rows(state: &State, card: &AccessCard) -> usize {
    match card.shows {
        AccessShows::Devices if state.access.load.is_loaded => state.access.view.rows.len(),
        _ => 0,
    }
}

/// The row of the device that is selected. The card is drawn so that it is in view
/// (`shown_offset`), since `s` makes lines for it and must not name a device that is out of
/// sight. It stays selected until the person moves the card off it (`on_key`) or the
/// devices are read again.
pub fn selected(state: &State, card: &AccessCard) -> Option<usize> {
    let rows = device_rows(state, card);
    card.selected.filter(|row| *row < rows)
}

/// The selection of a card that a key has just moved: none once the card was moved off the
/// selected device. Only a key of the person's takes a device out of view this way.
fn kept_in_view(state: &State, card: &AccessCard) -> Option<usize> {
    let shown = card.offset..card.offset + visible_lines(state, card);
    card.selected.filter(|row| shown.contains(row))
}

/// Selects the device in `row` and moves the card just far enough to show it.
fn select(card: &mut AccessCard, row: usize, visible: usize) {
    card.selected = Some(row);
    card.offset = showing(card.offset, row, visible);
}

/// One step up or down. Among the devices it moves the selection, which begins at the first
/// or last device in view, and the card follows it. Where no device lies that way, as under
/// the last of them and in the snippet, the card itself moves by a line, as far as `last`.
fn step(state: &State, card: &mut AccessCard, is_down: bool, last: usize) {
    let (rows, visible) = (device_rows(state, card), visible_lines(state, card));
    let in_view = card.offset..(card.offset + visible).min(rows);
    let next = match card.selected {
        None if in_view.is_empty() => None,
        None if is_down => Some(in_view.start),
        None => Some(in_view.end - 1),
        Some(row) if is_down => Some(row + 1).filter(|next| *next < rows),
        Some(row) => row.checked_sub(1),
    };
    match next {
        Some(row) => select(card, row, visible),
        None if is_down => card.offset = (card.offset + 1).min(last),
        None => card.offset = card.offset.saturating_sub(1),
    }
}

fn is_plain(key: &KeyEvent) -> bool {
    !key.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
}

/// A key while the card is open. The card owns every key, so `r` reads it again and does not
/// refresh the tabs. It was taken out of the state for the key and is put back unless the
/// key closed it. No key changes who the host lets in: the card has nothing to save.
pub fn on_key(state: &mut State, mut card: AccessCard, key: KeyEvent) -> Vec<Effect> {
    // A key moves the card from where it is drawn, and ends the answer to the key before
    // it: the card then has the rows it has without one.
    card.offset = shown_offset(state, &card);
    card.selected = selected(state, &card);
    card.answer = None;
    let last = last_offset(state, &card);
    let page = visible_lines(state, &card);
    match key.code {
        KeyCode::Esc | KeyCode::Enter => {
            state.access.waiting = None;
            return Vec::new();
        }
        KeyCode::Up | KeyCode::Char('k') => step(state, &mut card, false, last),
        KeyCode::Down | KeyCode::Char('j') => step(state, &mut card, true, last),
        KeyCode::PageUp => card.offset = card.offset.saturating_sub(page),
        KeyCode::PageDown => card.offset = (card.offset + page).min(last),
        KeyCode::Home => card.offset = 0,
        KeyCode::End => card.offset = last,
        KeyCode::Char('s') if is_plain(&key) => return switch_view(state, card),
        KeyCode::Char('w') if is_plain(&key) && card.shows == AccessShows::Devices => {
            return start_wait(state, card)
        }
        KeyCode::Char('S') if is_plain(&key) && card.shows == AccessShows::Devices => {
            return open_snippet(state, Source::Everyone)
        }
        KeyCode::Char('r') if is_plain(&key) => return reload(state, card),
        _ => {}
    }
    card.selected = kept_in_view(state, &card);
    state.overlay = Some(Overlay::Access(card));
    Vec::new()
}

/// `s`: from the devices to the lines that grant the selected one, and back. With no device
/// selected no lines are made, and the card says how to select one. The lines are asked for
/// by the device's node: the devices were read a while ago, and a name of the row could by
/// now stand for another device. Where no lines are made the card says why itself
/// (`AccessCard::answer`), with the selected device still in view.
fn switch_view(state: &mut State, card: AccessCard) -> Vec<Effect> {
    if matches!(card.shows, AccessShows::Snippet | AccessShows::Waiting) {
        state.access.waiting = None;
        return open(state);
    }
    let row = card
        .selected
        .and_then(|row| state.access.view.rows.get(row));
    let answer = match row.map(|row| row.node.clone()) {
        Some(Some(node)) => return open_snippet(state, Source::Node(node)),
        Some(None) => snippet::NOT_NAMED,
        None => SELECT_FIRST,
    };
    let answer = Some(answer);
    state.overlay = Some(Overlay::Access(AccessCard { answer, ..card }));
    Vec::new()
}

/// `r`: reads again what the card shows.
fn reload(state: &mut State, card: AccessCard) -> Vec<Effect> {
    state.overlay = Some(Overlay::Access(card));
    match card.shows {
        AccessShows::Devices => vec![load_view(state)],
        AccessShows::Snippet => {
            let asked = state.access.snippet_source.clone();
            let read = asked.map(|source| load_snippet(state, source));
            read.into_iter().collect()
        }
        // A wait looks at its own pace, which a key does not hasten.
        AccessShows::Waiting => Vec::new(),
    }
}

/// `w` among the devices: the lines that grant the selected device, as `s` shows them, and
/// under them a wait until the host on this computer lets it in (`wait`). Like the command
/// it reads only, looks no faster than `wait::INTERVAL` and goes on for at most
/// `wait::BOUND`. Esc, or `s` back to the devices, ends it. The device is asked for by its
/// node, as `s` does, and the host is what this interface's own reads of the host show.
fn start_wait(state: &mut State, card: AccessCard) -> Vec<Effect> {
    let answer = |state: &mut State, answer| {
        state.overlay = Some(Overlay::Access(AccessCard {
            answer: Some(answer),
            ..card
        }));
        Vec::new()
    };
    // An isolated run reads no host, whatever the interface has read so far.
    let is_isolated = crate::discovery::state_dir_override().is_some();
    if is_isolated || state.host_access == Some(Reading::Isolated) {
        return answer(state, ISOLATED_WAIT);
    }
    let row = card
        .selected
        .and_then(|row| state.access.view.rows.get(row));
    let (node, name) = match row {
        None => return answer(state, SELECT_TO_WAIT),
        Some(Row { node: None, .. }) => return answer(state, snippet::NOT_NAMED),
        Some(Row {
            node: Some(node),
            name,
            ..
        }) => (node.clone(), name.clone()),
    };
    state.overlay = Some(self::card(AccessShows::Waiting, None));
    let lines = load_snippet(state, Source::Node(node.clone()));
    let first = Effect::WaitGrant {
        seq: state.access.wait_load.begin(),
        node: node.clone(),
    };
    let now = state.now;
    state.access.waiting = Some(Waiting {
        node,
        name,
        began: now,
        next_look: now,
        seen: None,
        end: None,
    });
    vec![lines, first]
}

/// What the local Tailscale showed of the device that is waited for. With what this
/// interface's own read of the host shows, that is what one look finds (`Seen`); a host that
/// has not been read yet is a host that could not be checked, and never a success. Then the
/// wait goes on, or ends, as the command's does.
pub fn on_wait(state: &mut State, seq: u64, grant: Grant) {
    let now = state.now;
    // Only a read of the host from the last two of its polls: a host that stopped since is
    // not one that is confirmed, and its last standing is no ground for "let in".
    let recent = |at: Instant| now.saturating_duration_since(at) <= HOST_POLL_INTERVAL * 2;
    let (standing, asks_no_tailscale) = match (&state.host_access, state.host_access_at) {
        (
            Some(Reading::Read {
                standing, lookup, ..
            }),
            Some(at),
        ) if recent(at) => (*standing, lookup.is_some()),
        _ => (Standing::Unchecked, false),
    };
    let pane = &mut state.access;
    let Some(waiting) = &mut pane.waiting else {
        return;
    };
    if !pane.wait_load.accept(seq) {
        return;
    }
    let seen = Seen {
        standing,
        grant,
        asks_no_tailscale,
    };
    waiting.seen = Some(seen);
    let elapsed = now.saturating_duration_since(waiting.began);
    match wait::next(Plan::DEFAULT, elapsed, &seen) {
        Step::LetIn => waiting.end = Some(End::LetIn),
        Step::Stopped(why) => waiting.end = Some(End::Stopped(why)),
        Step::Pause(span) => waiting.next_look = now + span,
    }
    clamp_card(state);
}

/// The next look of a wait, when it is due and none is under way. A wait ends with its card,
/// however the card closed.
pub fn on_tick(state: &mut State) -> Vec<Effect> {
    let is_waiting_card = matches!(
        state.overlay,
        Some(Overlay::Access(AccessCard {
            shows: AccessShows::Waiting,
            ..
        }))
    );
    if !is_waiting_card {
        state.access.waiting = None;
        return Vec::new();
    }
    let now = state.now;
    let pane = &mut state.access;
    let Some(waiting) = &pane.waiting else {
        return Vec::new();
    };
    if waiting.end.is_some() || pane.wait_load.is_in_flight || now < waiting.next_look {
        return Vec::new();
    }
    let node = waiting.node.clone();
    vec![Effect::WaitGrant {
        seq: pane.wait_load.begin(),
        node,
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_access::view::Grant;
    use crate::tui::app::{init, update, Msg};
    use crate::tui::host_status::{HostInfo, HostMode};
    use crate::tui::state::Tab;
    use ratatui::layout::Size;
    use rdx_control::HostSnapshot;
    use std::time::{Duration, Instant};

    const READ: Reading = Reading::Read {
        standing: Standing::Confirmed,
        tried: Some(0),
        lookup: None,
    };

    fn host(seed: char, occupancy: &str) -> HostStatus {
        let snapshot = HostSnapshot {
            listener: "listening".into(),
            occupancy: occupancy.into(),
            ..HostSnapshot::default()
        };
        let instance = seed.to_string().repeat(64);
        let info = HostInfo::with_mode(&instance, &snapshot, HostMode::Native);
        HostStatus::Hosting(Box::new(info))
    }

    /// A read of the host lands: what it found, and what the same read says of access.
    fn host_read(state: &mut State, status: HostStatus, access: Reading) {
        let seq = state.host_load.begin();
        let read = Msg::Host {
            seq,
            status,
            lan_hosting: None,
            lan_running: crate::host_lan::Answer::Keeps,
            media: crate::tui::media_route::Read::off_without_host(),
            audio: crate::tui::host_audio::Read::off_without_host(),
            mic: crate::tui::host_mic::Read::off_without_host(),
            p2p: crate::tui::host_p2p::Read::off_without_host(),
            access,
        };
        update(state, read);
    }

    /// The Host tab over a host that is confirmed to keep to the rule.
    fn start() -> State {
        let (mut state, _) = init(Instant::now(), Size::new(80, 24));
        state.tab = Tab::Host;
        host_read(&mut state, host('a', "vacant"), READ);
        state
    }

    fn key(state: &mut State, code: KeyCode) -> Vec<Effect> {
        let at = state.now;
        let key = KeyEvent::new(code, KeyModifiers::NONE);
        update(state, Msg::Key { key, at })
    }

    fn command(state: &mut State, input: &str) -> Vec<Effect> {
        key(state, KeyCode::Char('/'));
        for c in input.chars() {
            key(state, KeyCode::Char(c));
        }
        key(state, KeyCode::Enter)
    }

    fn card(state: &State) -> AccessCard {
        match state.overlay {
            Some(Overlay::Access(card)) => card,
            ref other => panic!("expected the access card, found {other:?}"),
        }
    }

    /// Where the card stands: the device that is selected, and its first line.
    fn at(state: &State) -> (Option<usize>, usize) {
        let card = card(state);
        (card.selected, card.offset)
    }

    /// As many devices, each with the node by which the lines are asked for it.
    fn view(devices: usize) -> View {
        let row = |index: usize| Row {
            name: format!("Synthetic host {index}"),
            own_name: Some(format!("Synthetic host {index}")),
            node: Some(format!("node-{index}")),
            grant: Grant::NotGranted,
            tried: None,
        };
        View {
            rows: (0..devices).map(row).collect(),
            ..View::default()
        }
    }

    fn viewed(state: &mut State, seq: u64, devices: usize) {
        let view = view(devices);
        update(state, Msg::AccessView { seq, view });
    }

    /// The read of the lines that grant the devices these names stand for.
    fn lines_for(seq: u64, names: &[&str]) -> Effect {
        let names = names.iter().map(ToString::to_string).collect();
        let source = Source::Devices(names);
        Effect::LoadSnippet { seq, source }
    }

    /// The read of the lines that grant the device with this node.
    fn lines_of(seq: u64, node: &str) -> Effect {
        let source = Source::Node(node.into());
        Effect::LoadSnippet { seq, source }
    }

    /// What the card says in answer to the last key, where that key made no lines.
    fn answer(state: &State) -> Option<&'static str> {
        card(state).answer
    }

    /// The lines the card has room for as it stands.
    fn room(state: &State) -> usize {
        visible_lines(state, &card(state))
    }

    /// What the card's notes say, the rows of each as one text.
    fn said(listed: &[CardLine]) -> String {
        let notes = listed.iter().filter_map(|line| match line {
            CardLine::Note(note) => Some(note.as_str()),
            _ => None,
        });
        notes.collect::<Vec<_>>().join(" ")
    }

    /// The rule is stated when no host runs, so only a read that found none may be taken
    /// for that: a host that was not read, or did not answer, is one of which nothing is
    /// known.
    #[test]
    fn only_a_read_that_found_no_host_is_taken_for_no_host() {
        for (status, expected) in [
            (HostStatus::NotHosting, Running::No),
            (HostStatus::Checking, Running::Unreadable),
            (
                HostStatus::Unreachable("timed out".into()),
                Running::Unreadable,
            ),
            (host('a', "vacant"), Running::Instance("a".repeat(64))),
        ] {
            assert_eq!(running(&status), expected, "{status:?}");
        }
    }

    #[test]
    fn t_on_the_host_tab_opens_the_card_and_reads_the_devices_without_a_log_entry() {
        let mut state = start();
        let effects = key(&mut state, KeyCode::Char('t'));
        assert_eq!(effects, [Effect::LoadAccessView { seq: 1 }]);
        assert_eq!(card(&state).shows, AccessShows::Devices);
        // Nothing is known of the devices until the first read lands, so nothing is said of
        // them: not that there are none, either.
        assert!(lines(&state, &card(&state)).is_empty());
        // A read that was asked for before the newest one changes nothing.
        viewed(&mut state, 0, 3);
        assert!(state.access.view.rows.is_empty());
        viewed(&mut state, 1, 3);
        assert_eq!(state.access.view.rows.len(), 3);
        // Under the devices the card says what the command says after the rule: where
        // access is given, and what a host without its grant means for a computer that is
        // reached only through RDX.
        let after_the_rule = crate::host_access::rule::lines(Standing::Confirmed)[1..].join(" ");
        let listed = lines(&state, &card(&state));
        let is_device = |line: &CardLine| matches!(line, CardLine::Device(_));
        assert!(listed[..3].iter().all(is_device), "{listed:?}");
        assert_eq!(said(&listed), after_the_rule);
        // A read that found no device says so, also while the next read is under way.
        key(&mut state, KeyCode::Char('r'));
        viewed(&mut state, 2, 0);
        key(&mut state, KeyCode::Char('r'));
        let none = CardLine::Note("No other device of yours is in Tailscale.".into());
        assert_eq!(lines(&state, &card(&state))[0], none);
        // The names of the owner's devices stay out of the activity log.
        assert!(state.log.is_empty());
        assert!(key(&mut state, KeyCode::Esc).is_empty());
        assert!(state.overlay.is_none());
    }

    /// The card opens with no device selected. A step selects one in view and moves on from
    /// there, and the card follows the selection. A device that a key moves the card off is
    /// selected no longer, and neither is any once the devices were read again: the same
    /// row can then be another device.
    #[test]
    fn a_step_selects_a_device_in_view_and_the_card_follows_the_selection() {
        const DEVICES: usize = 100;
        let mut state = start();
        key(&mut state, KeyCode::Char('t'));
        viewed(&mut state, 1, DEVICES);
        let visible = room(&state);
        // The card ends past the last device, in what it says under the devices.
        let all = lines(&state, &card(&state)).len();
        assert!((DEVICES + 1..DEVICES + visible).contains(&all), "{all}");
        assert_eq!(at(&state), (None, 0));
        key(&mut state, KeyCode::Down);
        assert_eq!(at(&state), (Some(0), 0));
        key(&mut state, KeyCode::Up);
        assert_eq!(at(&state), (Some(0), 0));
        for _ in 0..visible {
            key(&mut state, KeyCode::Down);
        }
        assert_eq!(at(&state), (Some(visible), 1));
        // The end of the card is another page, where the first step up selects the last
        // device, and a step down from it leaves it selected: the card has no line further
        // down to move to.
        key(&mut state, KeyCode::End);
        assert_eq!(at(&state), (None, all - visible));
        key(&mut state, KeyCode::Up);
        key(&mut state, KeyCode::Down);
        assert_eq!(at(&state), (Some(DEVICES - 1), all - visible));
        // A taller window shows more lines, so the card is drawn from further up, and a
        // key moves it from there.
        update(&mut state, Msg::Resize(80, 40));
        let visible = room(&state);
        key(&mut state, KeyCode::Up);
        assert_eq!(at(&state), (Some(DEVICES - 2), all - visible));
        key(&mut state, KeyCode::PageUp);
        assert_eq!(at(&state), (None, all - 2 * visible));
        // Fewer devices than before: the card stays on its lines.
        key(&mut state, KeyCode::Down);
        let reread = key(&mut state, KeyCode::Char('r'));
        assert_eq!(reread, [Effect::LoadAccessView { seq: 2 }]);
        viewed(&mut state, 2, 2);
        assert_eq!(at(&state), (None, 0));
    }

    /// `s` makes the lines for the device that is selected, and for none where none is: the
    /// lines for every device are never what a missing choice stands for. It asks for them
    /// by the device's node and by no name of the row, since Tailscale is read again when
    /// they are made, and so does `r` on the lines. Where it makes none the card says why
    /// itself, until the next key, and leaves the strip above the prompt as it is. Nothing
    /// in the card saves a rule, so no other key runs a command.
    #[test]
    fn s_shows_the_lines_for_the_selected_device_and_says_to_select_one_where_none_is() {
        let mut state = start();
        key(&mut state, KeyCode::Char('t'));
        for devices in [None, Some(3)] {
            if let Some(devices) = devices {
                viewed(&mut state, 1, devices);
            }
            assert!(key(&mut state, KeyCode::Char('s')).is_empty());
            assert_eq!(answer(&state), Some(SELECT_FIRST));
            assert_eq!(card(&state).shows, AccessShows::Devices);
        }
        key(&mut state, KeyCode::Down);
        assert_eq!((answer(&state), state.notice.is_some()), (None, false));
        key(&mut state, KeyCode::Down);
        let second = "node-1";
        assert_eq!(key(&mut state, KeyCode::Char('s')), [lines_of(1, second)]);
        assert_eq!(card(&state).shows, AccessShows::Snippet);
        // `r` reads the same lines again, and `s` goes back to the devices.
        assert_eq!(key(&mut state, KeyCode::Char('r')), [lines_of(2, second)]);
        let devices = key(&mut state, KeyCode::Char('s'));
        assert_eq!(devices, [Effect::LoadAccessView { seq: 2 }]);
        assert_eq!(at(&state), (None, 0));

        // A device that nothing names to the lines gets none, and is said to.
        let mut unnamed = view(2);
        unnamed.rows[0].node = None;
        let seq = 2;
        update(&mut state, Msg::AccessView { seq, view: unnamed });
        key(&mut state, KeyCode::Down);
        assert!(key(&mut state, KeyCode::Char('s')).is_empty());
        assert_eq!(answer(&state), Some(snippet::NOT_NAMED));
        // The devices are read again under a selection: the row may be another device now.
        key(&mut state, KeyCode::Down);
        assert_eq!(card(&state).selected, Some(1));
        key(&mut state, KeyCode::Char('r'));
        viewed(&mut state, 3, 2);
        assert!(key(&mut state, KeyCode::Char('s')).is_empty());
        assert_eq!(answer(&state), Some(SELECT_FIRST));
        for letter in ['g', 'a', 'y'] {
            assert!(key(&mut state, KeyCode::Char(letter)).is_empty());
        }
        assert!(state.running.is_none() && state.log.is_empty());
        assert_eq!(card(&state).shows, AccessShows::Devices);
    }

    /// `S` among the devices makes the lines for every member device, as `/host access snippet
    /// --all` does, with no device selected: the one key for the source that names no device.
    /// It is asked for like the command asks, and it is a key of the devices only, as `w` is.
    #[test]
    fn capital_s_shows_the_lines_for_every_member_device_from_the_devices_alone() {
        let every = || Effect::LoadSnippet {
            seq: 1,
            source: Source::Everyone,
        };
        let mut state = start();
        key(&mut state, KeyCode::Char('t'));
        viewed(&mut state, 1, 3);
        assert_eq!(key(&mut state, KeyCode::Char('S')), [every()]);
        assert_eq!(card(&state).shows, AccessShows::Snippet);
        assert_eq!(state.access.snippet_source, Some(Source::Everyone));
        // The command and the key ask for the same lines.
        let mut by_command = start();
        assert_eq!(
            command(&mut by_command, "host access snippet --all"),
            [every()]
        );
        // Neither the lines nor a modified key ask again.
        assert!(key(&mut state, KeyCode::Char('S')).is_empty());
        let ctrl = KeyEvent::new(KeyCode::Char('S'), KeyModifiers::CONTROL);
        let mut devices = start();
        key(&mut devices, KeyCode::Char('t'));
        let at = devices.now;
        assert!(update(&mut devices, Msg::Key { key: ctrl, at }).is_empty());
        assert_eq!(card(&devices).shows, AccessShows::Devices);
    }

    /// The card's answer takes a row from its lines: the answer to `s` on a device that
    /// nothing names is two rows where the card's keys had one. So does a notice of two
    /// rows in the strip above the prompt. The device in the card's last row is then still
    /// the selected one and still in view, and the next step goes on from it, not from the
    /// first row the card shows. That step ends the answer, and the card has its row back.
    #[test]
    fn what_takes_a_row_from_the_card_leaves_the_selected_device_selected_and_in_view() {
        const TWO_ROWS: &str = "A notice of the strip above the prompt that is long enough to take two of its rows in a window of 80 columns.";
        let mut state = start();
        key(&mut state, KeyCode::Char('t'));
        let visible = room(&state);
        let mut devices = view(100);
        devices.rows[visible - 1].node = None;
        let seq = 1;
        update(&mut state, Msg::AccessView { seq, view: devices });
        for _ in 0..visible {
            key(&mut state, KeyCode::Down);
        }
        assert_eq!(at(&state), (Some(visible - 1), 0));
        assert!(key(&mut state, KeyCode::Char('s')).is_empty());
        assert_eq!(answer(&state), Some(snippet::NOT_NAMED));
        assert_eq!(room(&state), visible - 1);
        let drawn = card(&state);
        assert_eq!(selected(&state, &drawn), Some(visible - 1));
        assert_eq!(shown_offset(&state, &drawn), 1);
        key(&mut state, KeyCode::Down);
        assert_eq!((at(&state), room(&state)), ((Some(visible), 1), visible));

        state.notify(TWO_ROWS, Tone::Warn);
        assert_eq!(room(&state), visible - 1);
        let drawn = card(&state);
        assert_eq!(selected(&state, &drawn), Some(visible));
        assert_eq!(shown_offset(&state, &drawn), 2);
        key(&mut state, KeyCode::Down);
        assert_eq!(at(&state), (Some(visible + 1), 3));
    }

    #[test]
    fn the_card_says_whose_access_its_lines_grant_and_how_they_are_copied() {
        let mut state = start();
        let every = Effect::LoadSnippet {
            seq: 1,
            source: Source::Everyone,
        };
        assert_eq!(command(&mut state, "host access snippet --all"), [every]);
        assert_eq!(card(&state).shows, AccessShows::Snippet);
        assert!(lines(&state, &card(&state)).is_empty());
        let read = Snippet {
            json: (0..60).map(|line| format!("\"line-{line}\"")).collect(),
            source: Source::Everyone,
            command: Some("rdx host access snippet --all".into()),
        };
        let snippet_read = Msg::AccessSnippet {
            seq: 1,
            snippet: Ok(read.clone()),
        };
        update(&mut state, snippet_read);
        let listed = lines(&state, &card(&state));
        assert_eq!(listed[0], CardLine::Code("\"line-0\"".into()));
        // Under the lines stands the command that prints these lines, where they can be
        // copied: with no device the command prints none.
        let copied_from = |command: &str| format!("Copy them from {command} in a terminal.");
        let every = copied_from("rdx host access snippet --all");
        assert!(said(&listed).contains(&every), "{listed:?}");
        // Lines for named devices say first which devices those are, as the command does.
        let for_one = Snippet {
            source: Source::Devices(vec!["den-v6 (Den v6)".into()]),
            command: Some("rdx host access snippet den-v6".into()),
            ..read
        };
        state.access.snippet = Some(Ok(for_one.clone()));
        let source = "They grant access to one device: den-v6 (Den v6).";
        let listed = lines(&state, &card(&state));
        assert_eq!(listed[0], CardLine::Note(source.into()));
        assert_eq!(listed[2], CardLine::Code("\"line-0\"".into()));
        let one = copied_from("rdx host access snippet den-v6");
        assert!(said(&listed).contains(&one), "{listed:?}");
        // A device that no safe word of a command names: how the command is formed.
        let unnamed = Snippet {
            command: None,
            ..for_one
        };
        state.access.snippet = Some(Ok(unnamed));
        let formed = copied_from("rdx host access snippet <device>");
        let listed = lines(&state, &card(&state));
        assert!(said(&listed).contains(&formed), "{listed:?}");
        // The lines have no device to select: a step moves the card.
        key(&mut state, KeyCode::Down);
        assert_eq!(at(&state), (None, 1));
        assert!(state.log.is_empty());
    }

    /// The palette takes the words of the command. With no device named it makes no lines,
    /// like the command, and opens the devices to select one from. The words that once let
    /// in every device save nothing.
    #[test]
    fn the_palette_opens_the_card_and_asks_for_the_lines_of_the_devices_it_names() {
        let mut state = start();
        let opened = command(&mut state, "host access");
        assert_eq!(opened, [Effect::LoadAccessView { seq: 1 }]);
        assert_eq!(card(&state).shows, AccessShows::Devices);
        key(&mut state, KeyCode::Esc);

        let named = lines_for(1, &["Studio", "garden-shed"]);
        let asked = command(&mut state, "host access snippet Studio garden-shed");
        assert_eq!(asked, [named]);
        assert_eq!(card(&state).shows, AccessShows::Snippet);
        key(&mut state, KeyCode::Esc);

        let unnamed = command(&mut state, "host access snippet");
        assert_eq!(unnamed, [Effect::LoadAccessView { seq: 2 }]);
        assert_eq!(card(&state).shows, AccessShows::Devices);
        // The card says how a device is selected, also once the devices have been read.
        viewed(&mut state, 2, 3);
        assert_eq!(answer(&state), Some(SELECT_FIRST));
        key(&mut state, KeyCode::Esc);

        for input in ["host access all", "host access granted"] {
            assert!(command(&mut state, input).is_empty(), "{input}");
            assert!(state.overlay.is_none() && state.running.is_none());
        }
    }

    /// A terminal answers the words of a name that were typed apart, and a beginning among
    /// several names, with how a name is typed between quotes. The palette parts what is
    /// typed at every blank and takes no quotes, so the card ends those answers in what
    /// names the device here: its Tailscale name where it has one, or its row, to which
    /// `s` leads.
    #[test]
    fn the_card_answers_names_the_palette_parted_with_no_word_about_quotes() {
        const APART: &str =
            "Office Mac is one device's name, and words typed apart name one device each.";
        let mut state = start();
        let asked = command(&mut state, "host access snippet Office Mac");
        assert_eq!(asked, [lines_for(1, &["Office", "Mac"])]);
        let apart = |given: Option<&str>| Refusal::Apart {
            name: "Office Mac".into(),
            given: given.map(str::to_owned),
        };
        let beginning = Refusal::Beginning {
            typed: "Stu".into(),
            begun: "Studio".into(),
        };
        for (refusal, reason, names_it) in [
            (apart(Some("office-mac")), APART, "For its lines, type its Tailscale name (office-mac), or press s for the devices and select it there."),
            (apart(None), APART, "For its lines, press s for the devices and select it there."),
            (beginning, "Stu is only the beginning of a name (Studio).", "and one with a blank in it by its Tailscale name. For the lines of one device, press s for the devices and select it there."),
        ] {
            let snippet = Err(refusal);
            update(&mut state, Msg::AccessSnippet { seq: 1, snippet });
            let said = said(&lines(&state, &card(&state)));
            assert!(said.starts_with(reason) && said.ends_with(names_it), "{said}");
            assert!(!said.contains("quote"), "{said}");
        }
        let devices = key(&mut state, KeyCode::Char('s'));
        assert_eq!(devices, [Effect::LoadAccessView { seq: 1 }]);
    }

    /// A host is read again as soon as it has its lease, with every line it prints and with
    /// `r`, so two reads say nothing of how long it had to save its report. Until it had
    /// that long, a host that answered is neither called older for a missing report nor
    /// unchecked for one that cannot be read: the first host of a computer answers before
    /// the folder its report goes to exists.
    #[test]
    fn a_host_that_answered_is_judged_by_its_report_only_once_it_was_seen_as_long_as_the_command_waits(
    ) {
        let without_report = |standing| Reading::Read {
            standing,
            tried: Some(0),
            lookup: None,
        };
        let almost = REPORT_WAIT - Duration::from_millis(1);
        for unproven in [Standing::Older, Standing::Unchecked].map(without_report) {
            let (mut state, _) = init(Instant::now(), Size::new(80, 24));
            let first_seen = state.now;
            let read_after = |state: &mut State, seen_for: Duration| {
                update(state, Msg::Tick(first_seen + seen_for));
                host_read(state, host('a', "vacant"), unproven.clone());
                state.host_access.clone()
            };
            for seen_for in [Duration::ZERO, Duration::ZERO, almost] {
                assert_eq!(read_after(&mut state, seen_for), None, "{seen_for:?}");
            }
            assert_eq!(read_after(&mut state, REPORT_WAIT), Some(unproven.clone()));
            // Another host took its place: it is not judged by the one before it.
            host_read(&mut state, host('b', "vacant"), unproven.clone());
            assert_eq!(state.host_access, None, "{unproven:?}");
        }
        // A report that names the host is believed at once, and so is the lack of a host.
        let (mut state, _) = init(Instant::now(), Size::new(80, 24));
        host_read(&mut state, host('c', "vacant"), READ);
        assert_eq!(state.host_access, Some(READ));
        host_read(&mut state, HostStatus::NotHosting, Reading::Isolated);
        assert_eq!(state.host_access, Some(Reading::Isolated));
        // A host that did not answer has no report to wait for: that is said at once.
        let unchecked = without_report(Standing::Unchecked);
        let unreachable = HostStatus::Unreachable("timed out".into());
        host_read(&mut state, unreachable, unchecked.clone());
        assert_eq!(state.host_access, Some(unchecked));
    }

    fn looks(effects: &[Effect]) -> Vec<&Effect> {
        let is_look = |effect: &&Effect| matches!(effect, Effect::WaitGrant { .. });
        effects.iter().filter(is_look).collect()
    }

    fn tick(state: &mut State, after: Duration) -> Vec<Effect> {
        let at = state.access.waiting.as_ref().map_or(state.now, |w| w.began);
        update(state, Msg::Tick(at + after))
    }

    fn look_of(seq: u64) -> Effect {
        Effect::WaitGrant {
            seq,
            node: "node-1".into(),
        }
    }

    /// The card waits for the device that is selected, looks every ten seconds and no
    /// sooner, and ends with the device let in only where the host is confirmed; the bound
    /// ends it otherwise, and the card closing ends it as well.
    #[test]
    fn w_waits_for_the_selected_device_at_the_commands_pace_and_ends_as_the_command_does() {
        let waiting_card = || {
            let mut state = start();
            key(&mut state, KeyCode::Char('t'));
            viewed(&mut state, 1, 3);
            // No device is selected: nothing is waited for, and the card says so.
            assert!(key(&mut state, KeyCode::Char('w')).is_empty());
            assert_eq!(answer(&state), Some(SELECT_TO_WAIT));
            assert!(state.access.waiting.is_none());
            key(&mut state, KeyCode::Down);
            key(&mut state, KeyCode::Down);
            let began = key(&mut state, KeyCode::Char('w'));
            assert_eq!(began, [lines_of(1, "node-1"), look_of(1)]);
            assert_eq!(card(&state).shows, AccessShows::Waiting);
            state
        };

        // Granted, beside a host whose report names it: let in, and no look follows.
        let mut state = waiting_card();
        update(
            &mut state,
            Msg::AccessWait {
                seq: 1,
                grant: Grant::NotGranted,
            },
        );
        let waiting = state.access.waiting.as_ref().unwrap();
        assert!(waiting.end.is_none());
        assert!(looks(&tick(&mut state, Duration::from_secs(9))).is_empty());
        assert_eq!(
            looks(&tick(&mut state, Duration::from_secs(10))),
            [&look_of(2)]
        );
        // A look under way is not asked again.
        assert!(looks(&tick(&mut state, Duration::from_secs(11))).is_empty());
        // The interface reads the host on its own poll, and the look is judged by a recent one.
        host_read(&mut state, host('a', "vacant"), READ);
        update(
            &mut state,
            Msg::AccessWait {
                seq: 2,
                grant: Grant::Granted,
            },
        );
        assert_eq!(state.access.waiting.as_ref().unwrap().end, Some(End::LetIn));
        assert!(looks(&tick(&mut state, Duration::from_secs(60))).is_empty());
        let said = wait_notes(&state);
        assert_eq!(said.last().unwrap(), &wait::let_in_line("Synthetic host 1"));

        // The same grant beside a host that is not confirmed is no success, and the wait
        // goes on until the bound, which ends it with what was last seen.
        for standing in [Standing::Older, Standing::Unchecked, Standing::NoHost] {
            let mut state = waiting_card();
            state.host_access = Some(Reading::Read {
                standing,
                tried: None,
                lookup: None,
            });
            update(
                &mut state,
                Msg::AccessWait {
                    seq: 1,
                    grant: Grant::Granted,
                },
            );
            assert!(
                state.access.waiting.as_ref().unwrap().end.is_none(),
                "{standing:?}"
            );
            assert_eq!(looks(&tick(&mut state, Duration::from_secs(10))).len(), 1);
            let at_bound = wait::BOUND;
            tick(&mut state, at_bound);
            update(
                &mut state,
                Msg::AccessWait {
                    seq: 2,
                    grant: Grant::Granted,
                },
            );
            let end = state.access.waiting.as_ref().unwrap().end;
            assert_eq!(end, Some(End::Stopped(wait::Stop::Bound)), "{standing:?}");
            let said = wait_notes(&state).join(" ");
            assert!(
                said.contains("Stopped waiting after 10 minutes. Nothing was confirmed."),
                "{said}"
            );
            assert!(looks(&tick(&mut state, at_bound + Duration::from_secs(20))).is_empty());
        }

        // Esc ends the wait with the card, and nothing is looked at afterwards.
        let mut state = waiting_card();
        assert!(key(&mut state, KeyCode::Esc).is_empty());
        assert!(state.overlay.is_none() && state.access.waiting.is_none());
        let later = state.now + Duration::from_secs(30);
        assert!(looks(&update(&mut state, Msg::Tick(later))).is_empty());
        // So does `s`, back to the devices.
        let mut state = waiting_card();
        assert_eq!(
            key(&mut state, KeyCode::Char('s')),
            [Effect::LoadAccessView { seq: 2 }]
        );
        assert!(state.access.waiting.is_none());
        assert_eq!(card(&state).shows, AccessShows::Devices);
        // A late answer of the wait that ended is not a look of the next one.
        viewed(&mut state, 2, 3);
        key(&mut state, KeyCode::Down);
        key(&mut state, KeyCode::Down);
        assert_eq!(
            key(&mut state, KeyCode::Char('w')),
            [lines_of(2, "node-1"), look_of(2)]
        );
        update(
            &mut state,
            Msg::AccessWait {
                seq: 1,
                grant: Grant::Granted,
            },
        );
        assert!(state.access.waiting.as_ref().unwrap().seen.is_none());
        // The names stay out of the activity log.
        assert!(state.log.is_empty());
    }

    /// The host is what the interface's own read of it shows, and only a recent one: none, or
    /// one older than two polls of the host, is a host that could not be checked, so a host
    /// that stopped cannot yield "is now let in". Whatever grant is shown, an unreadable or
    /// unknown one is no success.
    #[test]
    fn a_look_is_judged_by_a_recent_read_of_the_host_and_only_a_grant_is_a_grant() {
        use crate::tui::app::HOST_POLL_INTERVAL;
        let waiting = || {
            let mut state = start();
            key(&mut state, KeyCode::Char('t'));
            viewed(&mut state, 1, 3);
            key(&mut state, KeyCode::Down);
            key(&mut state, KeyCode::Down);
            key(&mut state, KeyCode::Char('w'));
            state
        };
        let seen = |state: &State| state.access.waiting.as_ref().unwrap().seen.unwrap();
        let end = |state: &State| state.access.waiting.as_ref().unwrap().end;
        let answer = |state: &mut State, grant| update(state, Msg::AccessWait { seq: 1, grant });

        // A recent read of a confirmed host and a grant: let in.
        let mut fresh = waiting();
        answer(&mut fresh, Grant::Granted);
        assert_eq!(end(&fresh), Some(End::LetIn));

        // The host was read a poll or two ago: still the host's standing.
        let mut recent = waiting();
        recent.now += HOST_POLL_INTERVAL * 2;
        answer(&mut recent, Grant::Granted);
        assert_eq!(end(&recent), Some(End::LetIn));

        // Older than that, or never read, it could not be checked: no success.
        let mut stale = waiting();
        stale.now += HOST_POLL_INTERVAL * 2 + Duration::from_secs(1);
        answer(&mut stale, Grant::Granted);
        assert_eq!(seen(&stale).standing, Standing::Unchecked);
        assert_eq!(end(&stale), None);
        let mut unread = waiting();
        unread.host_access = None;
        unread.host_access_at = None;
        answer(&mut unread, Grant::Granted);
        assert_eq!(seen(&unread).standing, Standing::Unchecked);
        assert_eq!(end(&unread), None);

        // A grant this version cannot read, and none known, let nobody in.
        for grant in [Grant::NotUnderstood, Grant::Unknown, Grant::NotGranted] {
            let mut state = waiting();
            answer(&mut state, grant);
            assert_eq!(seen(&state).grant, grant);
            assert_eq!(end(&state), None, "{grant:?}");
        }
    }

    /// A run that `RDX_STATE_DIR` isolates reads no host, so there is nothing to wait for.
    #[test]
    fn w_waits_for_nothing_in_an_isolated_run() {
        let mut state = start();
        host_read(&mut state, HostStatus::NotHosting, Reading::Isolated);
        key(&mut state, KeyCode::Char('t'));
        viewed(&mut state, 1, 2);
        key(&mut state, KeyCode::Down);
        assert!(key(&mut state, KeyCode::Char('w')).is_empty());
        assert_eq!(answer(&state), Some(ISOLATED_WAIT));
        assert!(state.access.waiting.is_none());
    }
}
