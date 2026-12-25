//! The reducer's half of tracking: which Tailscale machines the Devices list and listening
//! look at. With nothing tracked that is every machine of this owner; with any tracked, only
//! those, so a large tailnet is not asked machine by machine for an RDX host it does not run.
//!
//! The choice is made in a card (`t`, `/track`) that lists the machines from the local
//! Tailscale daemon's status alone: no RDX status query is made for it. Each change is saved
//! by a worker at once (`tracked_devices`), and the state here is changed first, so a second
//! key pressed before the save has landed sees the first.
use super::app::Effect;
use super::listen;
use super::model::{in_a_row, SourceKind, Tone, Trackable, TrackingSaved};
use super::state::{Cursor, Overlay, State, TrackCard, TrackQuery, TrackedFile};
use super::tailnet;
use super::ui::layout;
use crate::discovery::{safe_text, tailscale_node};
use crate::tracked_devices::{Change, Tracked, UNCHANGED};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

const NOT_A_TAILSCALE_MACHINE: &str =
    "Only Tailscale machines are tracked. Paired LAN computers are always listed.";
const LOOKING_UP: &str = "Looking that machine up…";
const UNNAMED: &str = "(unnamed)";

/// What Tailscale says of a machine the card lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    Online,
    Offline,
    /// Tailscale lists the machine and does not say.
    Unknown,
    /// A tracked machine the running tailnet does not list.
    NotInTailnet,
    /// A tracked machine, while Tailscale has not been read or cannot be.
    Unread,
}

impl Presence {
    fn of(is_online: Option<bool>) -> Self {
        match is_online {
            Some(true) => Self::Online,
            Some(false) => Self::Offline,
            None => Self::Unknown,
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::Offline => "offline",
            Self::Unknown => "unknown",
            Self::NotInTailnet => "not in tailnet",
            Self::Unread => "",
        }
    }
}

/// One machine in the track card. The name is as Tailscale or the saved file gave it; the
/// card cleans it before it is drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackRow {
    pub node: String,
    pub name: String,
    pub presence: Presence,
    pub is_tracked: bool,
}

/// The name as it is shown and said.
pub fn label(name: &str) -> String {
    let name = safe_text(name);
    if name.trim().is_empty() {
        UNNAMED.to_owned()
    } else {
        name
    }
}

/// The card's rows: this owner's Tailscale machines as last read, and the tracked machines
/// that read did not list, all by name so that a row stays where it is when it is toggled.
pub fn rows(state: &State) -> Vec<TrackRow> {
    let tracking = &state.tracking;
    let listed = tracking.machines.iter().map(|machine| TrackRow {
        node: machine.node.clone(),
        name: machine.name.clone(),
        presence: Presence::of(machine.is_online),
        is_tracked: tracking.tracked.contains(&machine.node),
    });
    let is_listed = |node: &str| tracking.machines.iter().any(|machine| machine.node == node);
    let absent = if is_tailnet_read(state) {
        Presence::NotInTailnet
    } else {
        Presence::Unread
    };
    let saved = tracking.tracked.iter().filter(|(node, _)| !is_listed(node));
    let missing = saved.map(|(node, name)| TrackRow {
        node: node.to_owned(),
        name: name.to_owned(),
        presence: absent,
        is_tracked: true,
    });
    let mut rows: Vec<TrackRow> = listed.chain(missing).collect();
    rows.sort_by(|a, b| {
        let names = a.name.to_lowercase().cmp(&b.name.to_lowercase());
        names.then_with(|| a.node.cmp(&b.node))
    });
    rows
}

/// Whether the card's read of Tailscale came back with this owner's machines. Until it has,
/// nothing is said about a machine it does not list.
pub fn is_tailnet_read(state: &State) -> bool {
    state.tracking.load.is_loaded && state.tracking.load.error.is_none()
}

/// Machines the card shows at once.
pub fn visible_rows(state: &State) -> usize {
    let has_this_computer = state.this_computer.is_some();
    layout::track_rows(state.size, state.notice_rows(), has_this_computer)
}

fn load(state: &mut State) -> Effect {
    Effect::LoadTrackable {
        seq: state.tracking.load.begin(),
    }
}

/// `t` on the Devices tab and `/track`: opens the card and reads Tailscale for it.
pub fn open(state: &mut State) -> Vec<Effect> {
    state.overlay = Some(Overlay::Track(TrackCard {
        cursor: Cursor::default(),
    }));
    vec![load(state)]
}

/// What a worker read replaces what is known here, unless a change made here is still being
/// saved: the read may be from before it.
pub fn adopt(state: &mut State, read: Option<Tracked>) {
    if state.tracking.saves > 0 {
        return;
    }
    let (tracked, file) = match read {
        Some(tracked) => (tracked, TrackedFile::Read),
        None => (Tracked::default(), TrackedFile::Unreadable),
    };
    state.tracking.tracked = tracked;
    state.tracking.file = file;
    // The line that says what is scanned takes a row from the list when it appears.
    state.clamp_cursors();
}

/// Keeps the card's highlight on a row after the rows changed under it.
fn clamp_card(state: &mut State) {
    let (len, visible) = (rows(state).len(), visible_rows(state));
    if let Some(Overlay::Track(card)) = &mut state.overlay {
        card.cursor.clamp(len, visible);
    }
}

/// The read the card, `/track <name>` or `/untrack <name>` asked for has arrived.
pub fn on_loaded(state: &mut State, seq: u64, read: Trackable) -> Vec<Effect> {
    if !state.tracking.load.accept(seq) {
        return Vec::new();
    }
    let (machines, error) = match read.machines {
        Ok(machines) => (machines, None),
        // The card and the notice of `/track <name>` each have a row for it.
        Err(unread) => (Vec::new(), Some(in_a_row(&unread).to_owned())),
    };
    state.tracking.machines = machines;
    state.tracking.load.error = error;
    adopt(state, read.tracked);
    clamp_card(state);
    match state.tracking.query.take() {
        Some(TrackQuery::Track(typed)) => track_named(state, &typed),
        Some(TrackQuery::Untrack(typed)) => untrack_named(state, &typed),
        None => Vec::new(),
    }
}

/// Hands one change to the worker and makes it here first. Listening has to start over when
/// the change gives it machines to probe that it has not seen: one added to the tracked
/// machines, or every machine again once the last tracked one is removed.
fn request(state: &mut State, change: Change, done: String) -> Vec<Effect> {
    if state.tracking.file == TrackedFile::Unreadable {
        state.notify(UNCHANGED, Tone::Warn);
        return Vec::new();
    }
    let was_empty = state.tracking.tracked.is_empty();
    if let Err(reason) = state.tracking.tracked.apply(&change) {
        state.notify(reason, Tone::Warn);
        return Vec::new();
    }
    let is_empty = state.tracking.tracked.is_empty();
    let widens = match change {
        Change::Add { .. } => !was_empty,
        Change::Remove { .. } => is_empty,
    };
    state.tracking.is_listen_stale |= widens && state.listen.is_some();
    state.tracking.saves += 1;
    state.notify(done, Tone::Good);
    vec![Effect::SaveTracking(change)]
}

fn add(state: &mut State, node: &str, name: &str) -> Vec<Effect> {
    let mut done = format!("Tracking {}.", label(name));
    if state.tracking.tracked.is_empty() {
        done.push_str(" Only tracked machines are scanned now.");
    }
    let change = Change::Add {
        node: node.to_owned(),
        name: name.to_owned(),
    };
    request(state, change, done)
}

fn remove(state: &mut State, node: &str, name: &str) -> Vec<Effect> {
    let mut done = format!("No longer tracking {}.", label(name));
    if state.tracking.tracked.len() == 1 {
        done.push_str(" Nothing is tracked now, so every machine is scanned.");
    }
    let change = Change::Remove {
        node: node.to_owned(),
    };
    request(state, change, done)
}

/// The worker answered a change. Once it has answered them all, what the file holds is what
/// is known, the Devices list is read again, and listening starts over if it has to.
pub fn on_saved(state: &mut State, saved: TrackingSaved) -> Vec<Effect> {
    state.tracking.saves = state.tracking.saves.saturating_sub(1);
    if let Some(reason) = saved.error {
        state.notify(reason, Tone::Bad);
    }
    if state.tracking.saves > 0 {
        return Vec::new();
    }
    adopt(state, saved.tracked);
    clamp_card(state);
    let mut effects = reload_devices(state);
    effects.extend(settle_listening(state));
    effects
}

/// Listing devices opens the pairing store, which a running command may be waiting to get.
fn reload_devices(state: &mut State) -> Vec<Effect> {
    if state.is_store_released() {
        return Vec::new();
    }
    tailnet::begin_pass(state).into_iter().collect()
}

/// Starts listening over when the tracked machines grew under it. It waits for the saves, so
/// that the probes of the new turn read what was saved, and for the card to close, so that
/// several changes made in it start listening over once.
pub fn settle_listening(state: &mut State) -> Vec<Effect> {
    let is_card_open = matches!(state.overlay, Some(Overlay::Track(_)));
    if !state.tracking.is_listen_stale || state.tracking.saves > 0 || is_card_open {
        return Vec::new();
    }
    state.tracking.is_listen_stale = false;
    listen::restart(state)
}

fn is_plain(key: &KeyEvent) -> bool {
    !key.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
}

/// A key while the card is open. The card owns every key, so `r` removes here and does not
/// refresh. It was taken out of the state for the key and is put back unless the key closed it.
pub fn on_key(state: &mut State, mut card: TrackCard, key: KeyEvent) -> Vec<Effect> {
    let listed = rows(state);
    let visible = visible_rows(state);
    let mut effects = Vec::new();
    match key.code {
        KeyCode::Esc | KeyCode::Enter => return settle_listening(state),
        KeyCode::Up | KeyCode::Char('k') => card.cursor.move_by(-1, listed.len(), visible),
        KeyCode::Down | KeyCode::Char('j') => card.cursor.move_by(1, listed.len(), visible),
        KeyCode::Home => card.cursor.select(0, listed.len(), visible),
        KeyCode::End => card.cursor.select(usize::MAX, listed.len(), visible),
        KeyCode::Char(c @ ('a' | 'r' | ' ')) if is_plain(&key) => {
            let wanted = match c {
                'a' => Some(true),
                'r' => Some(false),
                _ => None,
            };
            effects = choose(state, listed.get(card.cursor.selected), wanted);
        }
        _ => {}
    }
    // Removing a machine the tailnet no longer lists takes its row away.
    card.cursor.clamp(rows(state).len(), visible);
    state.overlay = Some(Overlay::Track(card));
    effects
}

/// `a`, `r` or Space on a row: `wanted` is None for the toggle.
fn choose(state: &mut State, row: Option<&TrackRow>, wanted: Option<bool>) -> Vec<Effect> {
    let Some(row) = row else {
        return Vec::new();
    };
    match (wanted.unwrap_or(!row.is_tracked), row.is_tracked) {
        (true, false) => add(state, &row.node, &row.name),
        (false, true) => remove(state, &row.node, &row.name),
        (true, true) => {
            state.notify(already_tracked(&row.name), Tone::Muted);
            Vec::new()
        }
        (false, false) => {
            state.notify(format!("{} is not tracked.", label(&row.name)), Tone::Muted);
            Vec::new()
        }
    }
}

fn already_tracked(name: &str) -> String {
    format!("{} is already tracked.", label(name))
}

/// The selected row of the Devices list as a tracked machine: its node id and its name.
fn selected_machine(state: &State) -> Result<(String, String), String> {
    let device = state.selected_device();
    let machine = device
        .filter(|device| device.source == SourceKind::Tailscale)
        .and_then(|device| Some((tailscale_node(&device.id)?, device.name.as_str())));
    let Some((node, name)) = machine else {
        return Err(NOT_A_TAILSCALE_MACHINE.to_owned());
    };
    if !state.tracking.tracked.contains(node) {
        let hint = "Press t to choose which machines to scan.";
        return Err(format!("{} is not tracked. {hint}", label(name)));
    }
    Ok((node.to_owned(), name.to_owned()))
}

/// Whether `u` would untrack the selected row of the Devices list.
pub fn is_selected_tracked(state: &State) -> bool {
    selected_machine(state).is_ok()
}

/// `u` on the Devices tab. It asks nothing first: `a` in the card, or `/track`, brings the
/// machine back.
pub fn untrack_selected(state: &mut State) -> Vec<Effect> {
    match selected_machine(state) {
        Ok((node, name)) => remove(state, &node, &name),
        Err(reason) => {
            state.notify(reason, Tone::Muted);
            Vec::new()
        }
    }
}

/// `/track <name>` and `/untrack <name>`: the name is looked up in a fresh read of Tailscale
/// and of the tracked machines, because the Devices list holds only the tracked ones.
pub fn by_name(state: &mut State, query: TrackQuery) -> Vec<Effect> {
    state.tracking.query = Some(query);
    state.notify(LOOKING_UP, Tone::Muted);
    vec![load(state)]
}

/// Which machine a typed name stands for.
#[derive(Debug, PartialEq, Eq)]
enum Pick {
    One {
        node: String,
        name: String,
    },
    None,
    /// The names of the machines it could be.
    Many(Vec<String>),
}

/// The one machine `typed` names: the machine with exactly that name, or else the only one
/// whose name begins with it. Case is ignored.
fn pick<'a>(machines: impl Iterator<Item = (&'a str, &'a str)>, typed: &str) -> Pick {
    let typed = typed.to_lowercase();
    let begins: Vec<(&str, &str)> = machines
        .filter(|(_, name)| name.to_lowercase().starts_with(&typed))
        .collect();
    let is_exact = |(_, name): &(&str, &str)| name.to_lowercase() == typed;
    let exact: Vec<(&str, &str)> = begins.iter().copied().filter(is_exact).collect();
    let found = if exact.is_empty() { begins } else { exact };
    match found.as_slice() {
        [] => Pick::None,
        [(node, name)] => Pick::One {
            node: (*node).to_owned(),
            name: (*name).to_owned(),
        },
        many => Pick::Many(many.iter().map(|(_, name)| label(name)).collect()),
    }
}

fn ambiguous(typed: &str, names: &[String]) -> String {
    format!(
        "{typed} matches more than one machine: {}. Type more of the name, or press t to choose.",
        names.join(", ")
    )
}

fn track_named(state: &mut State, typed: &str) -> Vec<Effect> {
    if let Some(reason) = state.tracking.load.error.clone() {
        state.notify(reason, Tone::Warn);
        return Vec::new();
    }
    let machines = state.tracking.machines.iter();
    let named = machines.map(|machine| (machine.node.as_str(), machine.name.as_str()));
    let text = match pick(named, typed) {
        Pick::One { node, name } if !state.tracking.tracked.contains(&node) => {
            return add(state, &node, &name)
        }
        Pick::One { name, .. } => already_tracked(&name),
        Pick::None => format!("No Tailscale machine of yours is named {typed}."),
        Pick::Many(names) => ambiguous(typed, &names),
    };
    state.notify(text, Tone::Warn);
    Vec::new()
}

fn untrack_named(state: &mut State, typed: &str) -> Vec<Effect> {
    let text = match pick(state.tracking.tracked.iter(), typed) {
        Pick::One { node, name } => return remove(state, &node, &name),
        Pick::None => format!("No tracked machine is named {typed}."),
        Pick::Many(names) => ambiguous(typed, &names),
    };
    state.notify(text, Tone::Warn);
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::{Machine, Unread};
    use crate::tui::app::{init, update, Msg};
    use crate::tui::listen_worker::ProbeCommand;
    use crate::tui::model::{DeviceList, DeviceRow, StatusKind};
    use crate::tui::session::SessionCommand;
    use crate::tui::state::Tab;
    use ratatui::layout::Size;
    use std::time::Instant;

    fn tracked(machines: &[(&str, &str)]) -> Tracked {
        let mut tracked = Tracked::default();
        for (node, name) in machines {
            tracked.apply(&adding(node, name)).unwrap();
        }
        tracked
    }

    fn adding(node: &str, name: &str) -> Change {
        Change::Add {
            node: node.into(),
            name: name.into(),
        }
    }

    fn removing(node: &str) -> Change {
        Change::Remove { node: node.into() }
    }

    fn device(id: &str, name: &str, source: SourceKind) -> DeviceRow {
        DeviceRow {
            id: id.into(),
            name: name.into(),
            status: StatusKind::Unknown,
            status_label: "Unknown",
            is_answered: false,
            source,
            observation: None,
            lan: None,
            join_target: None,
            addresses: Vec::new(),
            last_seen: None,
            host: None,
            route_line: None,
            handshake_line: None,
            was_rdx_host: false,
        }
    }

    fn devices(state: &mut State, saved: Option<Tracked>) {
        let list = DeviceList {
            rows: vec![
                device("tailscale:node-b", "Studio", SourceKind::Tailscale),
                device("lan:0101", "192.0.2.7", SourceKind::PairedLan),
            ],
            warnings: Vec::new(),
            tracked: saved,
        };
        let seq = state.devices.load.begin();
        let result = Ok(list);
        update(state, Msg::Devices { seq, result });
    }

    /// The interface with its first device list, made while `saved` was tracked.
    fn start(saved: &[(&str, &str)]) -> State {
        let (mut state, _) = init(Instant::now(), Size::new(80, 24));
        devices(&mut state, Some(tracked(saved)));
        state
    }

    fn tailnet() -> Vec<Machine> {
        let machine = |node: &str, name: &str, is_online| Machine {
            node: node.into(),
            name: name.into(),
            is_online,
        };
        vec![
            machine("node-a", "Synthetic host", Some(true)),
            machine("node-b", "Studio", Some(false)),
            machine("node-c", "Studio annex", None),
        ]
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

    /// Answers the read that `effects` asked for.
    fn read(
        state: &mut State,
        effects: &[Effect],
        machines: Result<Vec<Machine>, Unread>,
        saved: Option<Tracked>,
    ) -> Vec<Effect> {
        let [Effect::LoadTrackable { seq }] = effects else {
            panic!("no read of Tailscale was asked for: {effects:?}");
        };
        let read = Trackable {
            machines,
            tracked: saved,
        };
        update(state, Msg::Trackable { seq: *seq, read })
    }

    fn open_card(state: &mut State, saved: &[(&str, &str)]) {
        let effects = key(state, KeyCode::Char('t'));
        read(state, &effects, Ok(tailnet()), Some(tracked(saved)));
    }

    /// The card open over the fixture tailnet, with `saved` tracked.
    fn card(saved: &[(&str, &str)]) -> State {
        let mut state = start(saved);
        open_card(&mut state, saved);
        state
    }

    fn saved(state: &mut State, machines: &[(&str, &str)]) -> Vec<Effect> {
        let saved = TrackingSaved {
            tracked: Some(tracked(machines)),
            error: None,
        };
        update(state, Msg::TrackingSaved(saved))
    }

    fn shown(state: &State) -> Vec<(String, &'static str, bool)> {
        let rows = rows(state).into_iter();
        rows.map(|row| (row.name, row.presence.word(), row.is_tracked))
            .collect()
    }

    fn notice(state: &State) -> &str {
        &state.notice.as_ref().expect("a notice").text
    }

    fn is_card_open(state: &State) -> bool {
        matches!(state.overlay, Some(Overlay::Track(_)))
    }

    #[test]
    fn t_opens_the_card_over_tailscale_alone_and_lists_tracked_machines_that_left() {
        let mut state = start(&[("node-b", "Studio"), ("node-gone", "Old studio")]);
        let effects = key(&mut state, KeyCode::Char('t'));
        // One read of the local daemon, and no status check of any machine.
        assert_eq!(effects, vec![Effect::LoadTrackable { seq: 1 }]);
        assert!(is_card_open(&state));
        // Until that read lands, only what is tracked is known, and not where it is.
        let waiting = [("Old studio".into(), "", true), ("Studio".into(), "", true)];
        assert_eq!(shown(&state), waiting);
        let saved = tracked(&[("node-b", "Studio"), ("node-gone", "Old studio")]);
        assert!(read(&mut state, &effects, Ok(tailnet()), Some(saved)).is_empty());
        let listed = [
            ("Old studio".into(), "not in tailnet", true),
            ("Studio".into(), "offline", true),
            ("Studio annex".into(), "unknown", false),
            ("Synthetic host".into(), "online", false),
        ];
        assert_eq!(shown(&state), listed);
    }

    #[test]
    fn the_card_adds_removes_and_toggles_the_highlighted_machine_and_saves_each_change() {
        let mut state = card(&[]);
        // Studio is highlighted first.
        let effects = key(&mut state, KeyCode::Char('a'));
        assert_eq!(
            effects,
            vec![Effect::SaveTracking(adding("node-b", "Studio"))]
        );
        assert!(notice(&state).starts_with("Tracking Studio. Only tracked machines"));
        assert!(key(&mut state, KeyCode::Char('a')).is_empty());
        assert_eq!(notice(&state), "Studio is already tracked.");

        key(&mut state, KeyCode::Char('j'));
        let effects = key(&mut state, KeyCode::Char(' '));
        let annex = adding("node-c", "Studio annex");
        assert_eq!(effects, vec![Effect::SaveTracking(annex)]);
        assert_eq!(state.tracking.tracked.len(), 2);
        // The second press sees the first, though no save has been answered yet.
        let effects = key(&mut state, KeyCode::Char(' '));
        assert_eq!(effects, vec![Effect::SaveTracking(removing("node-c"))]);
        assert!(key(&mut state, KeyCode::Char('r')).is_empty());
        assert_eq!(notice(&state), "Studio annex is not tracked.");

        key(&mut state, KeyCode::Up);
        let effects = key(&mut state, KeyCode::Char('r'));
        assert_eq!(effects, vec![Effect::SaveTracking(removing("node-b"))]);
        assert!(notice(&state).contains("Nothing is tracked now, so every machine is scanned."));
        assert!(state.tracking.tracked.is_empty() && is_card_open(&state));
    }

    #[test]
    fn the_card_owns_every_key_until_escape_or_enter_closes_it() {
        for close in [KeyCode::Esc, KeyCode::Enter] {
            let mut state = card(&[("node-b", "Studio")]);
            state.is_join_available = true;
            // Elsewhere these refresh, switch tabs, listen, open the palette and the help.
            for code in ['r', '2', 'w', '/', '?', 'l', 'u', 't'].map(KeyCode::Char) {
                let effects = key(&mut state, code);
                let is_remove = effects == vec![Effect::SaveTracking(removing("node-b"))];
                assert!(effects.is_empty() || is_remove, "{code:?}: {effects:?}");
                assert!(is_card_open(&state), "{code:?}");
            }
            assert_eq!(state.tab, Tab::Devices);
            assert!(state.listen.is_none() && !state.devices.load.is_in_flight);
            assert!(key(&mut state, close).is_empty());
            assert_eq!(state.overlay, None);
        }
    }

    #[test]
    fn a_removed_machine_that_left_the_tailnet_leaves_the_card_and_the_highlight_stays_on_a_row() {
        let mut state = card(&[("node-zz", "Zulu")]);
        key(&mut state, KeyCode::End);
        key(&mut state, KeyCode::Char('r'));
        assert_eq!(shown(&state).len(), 3);
        let Some(Overlay::Track(card)) = &state.overlay else {
            panic!("the card closed");
        };
        assert_eq!(card.cursor.selected, 2);
    }

    #[test]
    fn the_devices_reload_once_every_change_was_saved_and_an_earlier_read_undoes_nothing() {
        let mut state = card(&[]);
        key(&mut state, KeyCode::Char('a'));
        key(&mut state, KeyCode::Char('j'));
        key(&mut state, KeyCode::Char('a'));
        // A device list that was read before the changes says nothing is tracked.
        devices(&mut state, Some(Tracked::default()));
        assert_eq!(state.tracking.tracked.len(), 2);
        assert!(saved(&mut state, &[("node-b", "Studio")]).is_empty());
        assert_eq!(state.tracking.tracked.len(), 2);
        let both = [("node-b", "Studio"), ("node-c", "Studio annex")];
        let effects = saved(&mut state, &both);
        assert!(matches!(effects[..], [Effect::LoadDevices { .. }]));
        assert_eq!(state.tracking.tracked, tracked(&both));
        assert_eq!(
            state.tracking_hint().as_deref(),
            Some("2 tracked · t to change")
        );
    }

    #[test]
    fn a_change_that_could_not_be_saved_says_why_and_an_unreadable_file_is_never_changed() {
        let mut state = card(&[]);
        key(&mut state, KeyCode::Char('a'));
        let failed = TrackingSaved {
            tracked: None,
            error: Some(UNCHANGED.into()),
        };
        update(&mut state, Msg::TrackingSaved(failed));
        assert_eq!(notice(&state), UNCHANGED);
        assert!(state.tracking.tracked.is_empty());
        assert_eq!(state.tracking_hint(), None);
        state.notice = None;
        assert!(key(&mut state, KeyCode::Char('a')).is_empty());
        assert_eq!(notice(&state), UNCHANGED);
    }

    #[test]
    fn u_untracks_the_selected_tailscale_machine_and_says_why_another_row_cannot_be() {
        let mut state = start(&[("node-b", "Studio")]);
        let effects = key(&mut state, KeyCode::Char('u'));
        assert_eq!(effects, vec![Effect::SaveTracking(removing("node-b"))]);
        assert!(notice(&state).starts_with("No longer tracking Studio."));
        assert_eq!(state.overlay, None);
        assert!(key(&mut state, KeyCode::Char('u')).is_empty());
        assert!(notice(&state).starts_with("Studio is not tracked. Press t"));
        key(&mut state, KeyCode::Down);
        assert!(key(&mut state, KeyCode::Char('u')).is_empty());
        assert_eq!(notice(&state), NOT_A_TAILSCALE_MACHINE);
    }

    #[test]
    fn a_typed_name_stands_for_the_machine_of_that_name_or_the_only_one_that_begins_with_it() {
        let tailnet = tailnet();
        let machines = || {
            let machines = tailnet.iter();
            machines.map(|machine| (machine.node.as_str(), machine.name.as_str()))
        };
        let one = |node: &str, name: &str| Pick::One {
            node: node.into(),
            name: name.into(),
        };
        assert_eq!(pick(machines(), "STUDIO"), one("node-b", "Studio"));
        assert_eq!(pick(machines(), "studio a"), one("node-c", "Studio annex"));
        assert_eq!(pick(machines(), "syn"), one("node-a", "Synthetic host"));
        let both = vec!["Studio".to_owned(), "Studio annex".to_owned()];
        assert_eq!(pick(machines(), "stu"), Pick::Many(both));
        assert_eq!(pick(machines(), "annex"), Pick::None);
    }

    #[test]
    fn track_and_untrack_by_name_read_tailscale_first_and_say_when_no_one_machine_is_meant() {
        let mut state = start(&[]);
        let effects = command(&mut state, "track syn");
        assert!(!is_card_open(&state));
        let effects = read(
            &mut state,
            &effects,
            Ok(tailnet()),
            Some(Tracked::default()),
        );
        let host = adding("node-a", "Synthetic host");
        assert_eq!(effects, vec![Effect::SaveTracking(host)]);

        let answers = [
            (
                "track stu",
                "stu matches more than one machine: Studio, Studio annex.",
            ),
            (
                "track nobody",
                "No Tailscale machine of yours is named nobody.",
            ),
            ("track synthetic host", "Synthetic host is already tracked."),
            ("untrack studio", "No tracked machine is named studio."),
        ];
        for (input, answer) in answers {
            let effects = command(&mut state, input);
            let saved = Some(tracked(&[("node-a", "Synthetic host")]));
            saved_nothing(&mut state, &effects, saved);
            assert!(
                notice(&state).starts_with(answer),
                "{input}: {}",
                notice(&state)
            );
        }
        // A machine that left the tailnet is untracked by the name it was saved under.
        let effects = command(&mut state, "untrack old");
        let gone = Some(tracked(&[("node-gone", "Old studio")]));
        let effects = read(
            &mut state,
            &effects,
            Err(rdx_words::TAILSCALE_NOT_RUNNING.into()),
            gone,
        );
        assert_eq!(effects, vec![Effect::SaveTracking(removing("node-gone"))]);
        let effects = command(&mut state, "track syn");
        saved_nothing(&mut state, &effects, None);
        assert_eq!(notice(&state), rdx_words::TAILSCALE_NOT_RUNNING);
    }

    /// Answers a read with a tailnet that is there, or not when nothing could be read, and
    /// expects nothing to be saved.
    fn saved_nothing(state: &mut State, effects: &[Effect], saved: Option<Tracked>) {
        let machines = match &saved {
            Some(_) => Ok(tailnet()),
            None => Err(rdx_words::TAILSCALE_NOT_RUNNING.into()),
        };
        // Saves made earlier in the test were never answered, so the read keeps what is known.
        state.tracking.saves = 0;
        assert!(read(state, effects, machines, saved).is_empty());
    }

    fn listen(state: &mut State) {
        state.is_join_available = true;
        key(state, KeyCode::Char('w'));
        let result = Ok(());
        update(state, Msg::ListenWatch { run: 1, result });
    }

    #[test]
    fn a_machine_tracked_while_listening_starts_listening_over_once_the_card_is_closed() {
        let mut state = start(&[("node-a", "Synthetic host")]);
        listen(&mut state);
        open_card(&mut state, &[("node-a", "Synthetic host")]);
        key(&mut state, KeyCode::Char('a'));
        let both = [("node-a", "Synthetic host"), ("node-b", "Studio")];
        let effects = saved(&mut state, &both);
        assert!(matches!(effects[..], [Effect::LoadDevices { .. }]));
        assert_eq!(state.listen.as_ref().map(|listen| listen.run), Some(1));

        let effects = key(&mut state, KeyCode::Esc);
        let stop = Effect::Session(SessionCommand::StopListening);
        let probe = Effect::Listen(ProbeCommand::Run { run: 2 });
        let watch = Effect::Session(SessionCommand::Listen { run: 2 });
        assert_eq!(effects, vec![stop, probe, watch]);
        assert!(notice(&state).contains("auto-join starts over"));
        // Nothing is left to start over for.
        key(&mut state, KeyCode::Char('t'));
        assert!(key(&mut state, KeyCode::Esc).is_empty());
    }

    #[test]
    fn narrowing_what_listening_probes_keeps_its_turn() {
        // The first tracked machine only drops the others, which listening already knew.
        let mut state = start(&[]);
        listen(&mut state);
        open_card(&mut state, &[]);
        key(&mut state, KeyCode::Char('a'));
        saved(&mut state, &[("node-b", "Studio")]);
        assert!(key(&mut state, KeyCode::Esc).is_empty());
        // Removing the last one brings every machine back, so that does start over.
        key(&mut state, KeyCode::Char('u'));
        let effects = saved(&mut state, &[]);
        assert!(effects.contains(&Effect::Session(SessionCommand::StopListening)));
        assert_eq!(state.listen.as_ref().map(|listen| listen.run), Some(2));
    }
}
