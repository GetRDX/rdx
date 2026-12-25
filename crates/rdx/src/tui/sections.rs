//! The Devices tab's list as stacked groups: Local, Tailscale, Not responding and Offline. A
//! group the person hid (`rdx devices groups`) shows only how many rows it holds. One computer
//! reached two ways has a row in two groups instead of two look-alike rows in one list, and
//! what cannot be reached now is out of the way. This is a view of what was loaded: nothing
//! here takes a row out of `State::devices`, which the pairing names and `/join <address>`
//! still read whole.
#[cfg(test)]
use super::model::StatusKind;
use super::model::{DeviceRow, SourceKind};
use super::names;
use super::state::{Cursor, Entry, EntryKey, State};
use super::ui::layout::{self, DevicesAreas, GroupNeeds, GROUPS};
#[cfg(test)]
use crate::discovery::LanCheck;
use ratatui::layout::{Position, Rect};
#[cfg(test)]
use rdx_control::HostInstance;

pub use rdx_devices::rows::{lists_remembered, reach, Group};

fn locate(counts: [usize; GROUPS], index: usize) -> Option<(Group, usize)> {
    let mut before = 0;
    for group in Group::ALL {
        let count = counts[group.index()];
        if index < before + count {
            return Some((group, index - before));
        }
        before += count;
    }
    None
}

/// The position in the whole list of a group's first row.
fn start(counts: [usize; GROUPS], group: Group) -> usize {
    counts[..group.index()].iter().sum()
}

/// The rows of the Devices list by group, worked out from the state each time it is asked for,
/// so it cannot be stale.
pub struct Sections<'a> {
    groups: [Vec<Entry<'a>>; GROUPS],
    /// For each hidden group, how many rows it holds.
    hidden: [Option<usize>; GROUPS],
}

impl<'a> Sections<'a> {
    pub fn of(state: &'a State) -> Self {
        use rdx_devices::rows::ListedEntry;
        let groups =
            rdx_devices::rows::sections(&state.devices.items, &state.nearby, &state.silent).map(
                |rows| {
                    rows.into_iter()
                        .map(|row| match row {
                            ListedEntry::Device(device) => Entry::Device(device),
                            ListedEntry::Nearby(nearby) => Entry::Nearby(nearby),
                            ListedEntry::Silent(silent) => Entry::Silent(silent),
                        })
                        .collect()
                },
            );
        let mut sections = Self {
            groups,
            hidden: [None; GROUPS],
        };
        for group in state.devices.hidden.groups() {
            let rows = std::mem::take(&mut sections.groups[group.index()]);
            sections.hidden[group.index()] = Some(rows.len());
        }
        sections
    }

    /// How many rows `group` holds, where the person hid it.
    pub fn hidden(&self, group: Group) -> Option<usize> {
        self.hidden[group.index()]
    }

    pub fn rows(&self, group: Group) -> &[Entry<'a>] {
        &self.groups[group.index()]
    }

    pub fn counts(&self) -> [usize; GROUPS] {
        Group::ALL.map(|group| self.rows(group).len())
    }

    pub fn start(&self, group: Group) -> usize {
        start(self.counts(), group)
    }

    /// The row at a position in reading order.
    pub fn get(&self, index: usize) -> Option<Entry<'a>> {
        let (group, position) = locate(self.counts(), index)?;
        self.rows(group).get(position).copied()
    }

    /// Where the row `key` names is now, whichever group lists it.
    pub fn position(&self, key: &EntryKey) -> Option<usize> {
        let mut entries = self.groups.iter().flatten();
        entries.position(|entry| match (entry, key) {
            (Entry::Device(device), EntryKey::Device(id)) => device.id == *id,
            (Entry::Nearby(row), EntryKey::Nearby(selection)) => row.selection == *selection,
            (Entry::Silent(row), EntryKey::Nearby(selection)) => row.selection == *selection,
            _ => false,
        })
    }
}

pub fn twin<'a>(state: &'a State, device: &DeviceRow) -> Option<&'a DeviceRow> {
    rdx_devices::rows::twin(&state.devices.items, device)
}

/// What the detail pane says of a row whose computer has a row in the other group too.
pub fn also_line(state: &State, device: &DeviceRow) -> Option<String> {
    let twin = twin(state, device)?;
    Some(match twin.source {
        SourceKind::PairedLan => {
            let named = names::of_device(state, twin);
            let name = named.as_deref().unwrap_or(&twin.name);
            rdx_words::also_local(name)
        }
        SourceKind::Tailscale => rdx_words::also_tailscale(&twin.name),
    })
}

fn lines_wanted(group: Group, count: usize, is_hidden: bool) -> u16 {
    // Local and Tailscale say in one line that they are empty; an empty Offline or Not
    // responding says nothing. A hidden group says in one line how many it holds.
    let lines = match group {
        _ if is_hidden => 1,
        Group::NotResponding | Group::Offline => count,
        Group::Local | Group::Tailscale => count.max(1),
    };
    u16::try_from(lines).unwrap_or(u16::MAX)
}

/// What the list's geometry depends on: how much each group has to show and which holds the
/// cursor.
pub fn needs(state: &State, sections: &Sections<'_>) -> GroupNeeds {
    let counts = sections.counts();
    let focus = locate(counts, state.devices.selected).map_or(0, |(group, _)| group.index());
    GroupNeeds {
        lines: Group::ALL.map(|group| {
            let is_hidden = sections.hidden(group).is_some();
            lines_wanted(group, counts[group.index()], is_hidden)
        }),
        focus,
        has_tracking_line: state.tracking_hint().is_some(),
    }
}

/// Where the Devices tab is drawn at the current size, for the mouse and the scrolling: the
/// same geometry the drawing uses.
pub fn areas(state: &State) -> DevicesAreas {
    let screen = Rect::new(0, 0, state.size.width, state.size.height);
    let body = layout::areas(screen, state.notice_rows()).body;
    layout::devices(body, state.notes(), needs(state, &Sections::of(state)))
}

/// Keeps the cursor on a row and each group scrolled inside its rows, with the cursor's row in
/// view. Run after anything that changes the rows, the cursor, or the space they are drawn in.
pub fn settle(state: &mut State) {
    let counts = Sections::of(state).counts();
    let last = counts.iter().sum::<usize>().saturating_sub(1);
    state.devices.selected = state.devices.selected.min(last);
    let located = locate(counts, state.devices.selected);
    let areas = areas(state);
    for group in Group::ALL {
        let index = group.index();
        let offset = state.devices.offsets[index];
        let held = located.filter(|(holder, _)| *holder == group);
        // A group without the cursor only keeps its scroll inside its rows.
        let selected = held.map_or(offset, |(_, position)| position);
        let mut cursor = Cursor { selected, offset };
        cursor.clamp(counts[index], usize::from(areas.groups[index].rows.height));
        state.devices.offsets[index] = cursor.offset;
    }
}

pub fn select(state: &mut State, index: usize) {
    state.devices.selected = index;
    settle(state);
}

/// Up, Down, Home and End: one cursor walks the groups in reading order.
pub fn move_by(state: &mut State, delta: isize) {
    select(state, state.devices.selected.saturating_add_signed(delta));
}

fn group_at(
    areas: &DevicesAreas,
    at: Position,
    area: fn(&layout::GroupArea) -> Rect,
) -> Option<Group> {
    let mut groups = Group::ALL.into_iter();
    groups.find(|group| area(&areas.groups[group.index()]).contains(at))
}

/// A click selects the row under it; a heading, a border and empty space select nothing.
pub fn click(state: &mut State, column: u16, row: u16) {
    let areas = areas(state);
    let Some(group) = group_at(&areas, Position::new(column, row), |area| area.rows) else {
        return;
    };
    let counts = Sections::of(state).counts();
    let line = usize::from(row - areas.groups[group.index()].rows.y);
    let position = state.devices.offsets[group.index()] + line;
    if position < counts[group.index()] {
        select(state, start(counts, group) + position);
    }
}

/// Where a run of wheel turns began, and the group that was under the pointer then. A turn
/// that brings the cursor to another group gives that group more rows, so the same place on
/// the screen can belong to a different group after it. The run stays with the group it began
/// over until the pointer moves or anything else is pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WheelRun {
    at: Position,
    group: Group,
}

/// The group a wheel turn at `at` is about: the one the run of turns there began over, or the
/// one under the pointer now.
fn wheel_group(state: &State, at: Position) -> Option<Group> {
    let run = state.devices.wheel.filter(|run| run.at == at);
    let begun = run.map(|run| run.group);
    begun.or_else(|| group_at(&areas(state), at, |area| area.frame))
}

/// The wheel moves the cursor inside the group it is over, and brings it to that group's first
/// visible row when it is elsewhere. Away from the groups it walks all of them, like the keys.
pub fn wheel(state: &mut State, column: u16, row: u16, delta: isize) {
    let at = Position::new(column, row);
    let group = wheel_group(state, at);
    state.devices.wheel = group.map(|group| WheelRun { at, group });
    let Some(group) = group else {
        return move_by(state, delta);
    };
    let counts = Sections::of(state).counts();
    let Some(last) = counts[group.index()].checked_sub(1) else {
        return;
    };
    let position = match locate(counts, state.devices.selected) {
        Some((holder, position)) if holder == group => position.saturating_add_signed(delta),
        _ => state.devices.offsets[group.index()],
    };
    select(state, start(counts, group) + position.min(last));
}

/// Whether the selected row is among the rows its group draws at the current size.
#[cfg(test)]
pub fn is_selection_in_view(state: &State) -> bool {
    let counts = Sections::of(state).counts();
    let Some((group, position)) = locate(counts, state.devices.selected) else {
        return false;
    };
    let rows = usize::from(areas(state).groups[group.index()].rows.height);
    let offset = state.devices.offsets[group.index()];
    (offset..offset + rows).contains(&position)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::REMEMBERED_WARNING;
    use crate::tui::model::{NearbyRow, NearbyTrust, Observation};
    use ratatui::layout::Size;
    use rdx_control::client_owner::SelectionId;
    use rdx_session::HostIdentity;
    use std::time::Instant;

    fn machine(name: &str, status: StatusKind) -> DeviceRow {
        DeviceRow {
            id: format!("tailscale:{name}"),
            name: name.into(),
            status,
            status_label: "RDX not responding",
            is_answered: false,
            source: SourceKind::Tailscale,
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

    fn instance(seed: char) -> HostInstance {
        seed.to_string().repeat(64).parse().unwrap()
    }

    /// A Tailscale machine whose status check answered from the hosting instance `seed`.
    fn answering(name: &str, seed: char) -> DeviceRow {
        let mut row = machine(name, StatusKind::Available);
        row.observation = Some(Observation {
            host: HostIdentity {
                node: name.into(),
                instance: instance(seed),
            },
            address: "192.0.2.1:49379".parse().unwrap(),
        });
        row
    }

    /// A saved pairing with what its check found, or a remembered entry when there was none.
    fn pairing(name: &str, address: &str, check: Option<LanCheck>) -> DeviceRow {
        let mut row = machine(name, StatusKind::Unknown);
        row.id = format!("lan:{name}");
        row.source = SourceKind::PairedLan;
        row.addresses = vec![address.into()];
        row.lan = check;
        row
    }

    fn reachable(seed: char, address: &str) -> Option<LanCheck> {
        Some(LanCheck::Reachable {
            handle: [seed as u8; 16],
            route: format!("{address}:49379").parse().unwrap(),
            instance: instance(seed),
        })
    }

    fn state(devices: Vec<DeviceRow>) -> State {
        let mut state = State::new(Instant::now(), Size::new(80, 24));
        state.devices.items = devices;
        state
    }

    fn listed(state: &State, group: Group) -> Vec<String> {
        let sections = Sections::of(state);
        let rows = sections.rows(group).iter();
        rows.map(|entry| match entry {
            Entry::Device(device) => device.name.clone(),
            Entry::Nearby(row) => row.name.clone(),
            Entry::Silent(row) => row.name.clone(),
        })
        .collect()
    }

    #[test]
    fn each_row_is_listed_once_in_the_group_its_reach_puts_it_in_and_a_silent_host_has_its_own() {
        let mut state = state(vec![
            machine("up", StatusKind::Available),
            machine("busy", StatusKind::InUse),
            machine("silent", StatusKind::NotResponding),
            machine("unchecked", StatusKind::Unknown),
            machine("down", StatusKind::Offline),
            pairing("answering", "192.0.2.4", reachable('a', "192.0.2.4")),
            pairing("unfinished", "192.0.2.5", Some(LanCheck::Pending)),
            pairing("uncheckable", "192.0.2.6", Some(LanCheck::Unavailable)),
            pairing("gone", "192.0.2.7", Some(LanCheck::Unreachable)),
            pairing("old", "192.0.2.8", None),
        ]);
        state.nearby = vec![NearbyRow {
            selection: SelectionId::from_bytes([7; 32]),
            name: "stranger".into(),
            trust: NearbyTrust::Unverified,
            saved: None,
        }];
        assert_eq!(
            listed(&state, Group::Local),
            ["answering", "uncheckable", "stranger"]
        );
        assert_eq!(
            listed(&state, Group::Tailscale),
            ["up", "busy", "unchecked"]
        );
        assert_eq!(listed(&state, Group::NotResponding), ["silent"]);
        assert_eq!(
            listed(&state, Group::Offline),
            ["down", "unfinished", "gone", "old"]
        );
    }

    /// A hidden group lists no row, so the cursor never stands in it, and it keeps how many
    /// rows it holds for the line that stands in its place.
    #[test]
    fn a_hidden_group_lists_no_row_and_keeps_its_count() {
        let mut state = state(vec![
            machine("up", StatusKind::Available),
            machine("silent", StatusKind::NotResponding),
            machine("down", StatusKind::Offline),
        ]);
        state.devices.hidden =
            rdx_devices::device_groups::Hidden::NONE.with(Group::NotResponding, true);
        let sections = Sections::of(&state);
        assert!(sections.rows(Group::NotResponding).is_empty());
        assert_eq!(sections.hidden(Group::NotResponding), Some(1));
        assert_eq!(sections.hidden(Group::Offline), None);
        assert_eq!(
            sections.get(1),
            sections.rows(Group::Offline).first().copied()
        );
        let needs = needs(&state, &sections);
        assert_eq!(needs.lines[Group::NotResponding.index()], 1);
    }

    /// The discovery warnings under a list of `devices` that came with the one about
    /// remembered entries and one more.
    fn warned(devices: Vec<DeviceRow>) -> (State, Vec<String>) {
        let mut state = state(devices);
        state.warnings = vec![REMEMBERED_WARNING.into(), "Another warning.".into()];
        let shown = state.shown_warnings().cloned().collect();
        (state, shown)
    }

    #[test]
    fn a_remembered_entry_is_left_out_only_behind_a_pairing_that_answered_at_its_address() {
        let old = || pairing("old", "192.0.2.4", None);
        let answered = pairing("saved", "192.0.2.4", reachable('a', "192.0.2.4"));
        let (represented, shown) = warned(vec![answered, old()]);
        assert_eq!(listed(&represented, Group::Local), ["saved"]);
        assert!(listed(&represented, Group::Offline).is_empty());
        // No row is a remembered entry, so the warning about them is not shown either, and
        // no line is kept for it.
        assert_eq!(shown, ["Another warning."]);
        assert_eq!(represented.notes(), 1);

        let silent = pairing("saved", "192.0.2.4", Some(LanCheck::Unreachable));
        let (unanswered, shown) = warned(vec![silent, old()]);
        assert_eq!(listed(&unanswered, Group::Offline), ["saved", "old"]);
        assert_eq!(shown, [REMEMBERED_WARNING, "Another warning."]);

        let elsewhere = pairing("saved", "192.0.2.9", reachable('a', "192.0.2.9"));
        let (other_address, shown) = warned(vec![elsewhere, old()]);
        assert_eq!(listed(&other_address, Group::Offline), ["old"]);
        assert_eq!(shown.len(), 2);
    }

    #[test]
    fn two_rows_are_linked_by_their_hosting_instance_and_never_by_a_name_or_an_address() {
        let mut studio = answering("Studio", 'a');
        studio.addresses = vec!["192.0.2.4".into()];
        let same_host = pairing("192.0.2.9", "192.0.2.9", reachable('a', "192.0.2.9"));
        let linked = state(vec![studio.clone(), same_host.clone()]);
        let (tailscale, saved) = (&linked.devices.items[0], &linked.devices.items[1]);
        assert_eq!(
            also_line(&linked, tailscale).as_deref(),
            Some("Also reachable on this network as 192.0.2.9")
        );
        assert_eq!(
            also_line(&linked, saved).as_deref(),
            Some("Also on Tailscale as Studio")
        );

        // The same name at the same address, hosted by another instance.
        let namesake = pairing("Studio", "192.0.2.4", reachable('b', "192.0.2.4"));
        let unlinked = state(vec![studio.clone(), namesake]);
        assert!(unlinked
            .devices
            .items
            .iter()
            .all(|row| twin(&unlinked, row).is_none()));

        // Two saved pairings claim the instance: nothing says which row is the computer, so
        // none of the three is marked, the pairings no more than the Tailscale machine.
        let second = pairing("192.0.2.10", "192.0.2.10", reachable('a', "192.0.2.10"));
        let doubled = state(vec![studio, same_host, second]);
        for row in &doubled.devices.items {
            assert_eq!(twin(&doubled, row), None, "{}", row.name);
            assert_eq!(also_line(&doubled, row), None, "{}", row.name);
        }
    }
}
