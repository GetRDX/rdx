//! What the interface calls a saved pairing. A pairing is stored by its peer key, so its id
//! says nothing to a person: the nickname given on this computer comes first, then, for a
//! computer that controls this one, the name it reported for itself when it joined this
//! computer's host, then a name this computer holds now for that computer as a host, then the
//! automatic name the pairing was given when it was made, and only then a label that says it
//! has none.
//!
//! The reported name is what that computer said of itself, which this computer's host keeps
//! beside its store: untrusted text that passed the rule for a name, so it is shown as a hint
//! like an automatic name, never as an identity, and nothing is chosen by it. It is not saved
//! here, so it is not a name the interface can clear, and neither is an automatic name it
//! hides.
//!
//! The name worked out now comes before the saved automatic one because the saved one may be
//! only the time the computer paired with this one, and a name is saved by id: one computer
//! has the same id as a host this computer joins and as a computer that controls this one.
//! So both of its rows take the name it has as a host. That time reads "Viewer paired", so it
//! is never shown for a computer this one joins as a host: such a pairing has no name until
//! something says what the host is called. A pairing with a host that was only begun is not
//! one this computer joins: its own row does not show that time either, and the row of the
//! computer that controls this one keeps it, because nothing else will ever name it.
//!
//! Nothing here asks the network. An automatic name that was not saved is worked out from what
//! the Devices tab has already loaded. Saved or not, it is only what a computer announced, what
//! the device history remembers or when the pairing was made: it is shown as a hint, never as
//! an identity.
use super::model::{DeviceRow, PairingRow, SourceKind};
use super::state::State;
use crate::devices::{Relationship, Status};
use crate::discovery::LanCheck;
use crate::pairing_names;
use std::net::{IpAddr, SocketAddr};

pub const UNNAMED_VIEWER: &str = "Unnamed viewer";
pub const UNNAMED_HOST: &str = "Unnamed host";
/// Characters of the id kept where a name stands in front of it.
const SHORT_ID: usize = 4;
/// Characters of a name kept in a card's title, which has one row.
const TITLE_NAME: usize = 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shown {
    /// Given by the person, with `n` or `rdx devices name`.
    Nickname(String),
    /// Not given by anybody here: saved when the pairing was made, or worked out from what
    /// this computer knows of the host.
    Automatic(String),
    Unnamed(&'static str),
}

impl Shown {
    /// The name, when there is one.
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Nickname(name) | Self::Automatic(name) => Some(name),
            Self::Unnamed(_) => None,
        }
    }
}

fn is_live_host(row: &PairingRow) -> bool {
    row.saved.relationship == Relationship::JoinableHost && row.saved.status != Status::Forgotten
}

/// A host this computer finished pairing with, and so one it joins.
fn is_paired_host(row: &PairingRow) -> bool {
    row.saved.relationship == Relationship::JoinableHost && row.saved.status == Status::Paired
}

fn route_of(row: &PairingRow) -> Option<SocketAddr> {
    row.address.as_deref()?.parse().ok()
}

/// The one thing in `found`, when everything in it is the same thing. Two different answers
/// mean the name cannot be told, and a wrong name is worse than none.
fn only<T: PartialEq>(mut found: impl Iterator<Item = T>) -> Option<T> {
    let first = found.next()?;
    found.all(|other| other == first).then_some(first)
}

/// The name a host announces on this network, when the Devices list's authenticated check of
/// this pairing answered at its saved address and the network list reports that same pairing.
fn announced(state: &State, route: SocketAddr) -> Option<&str> {
    let handles = state
        .devices
        .items
        .iter()
        .filter_map(|device| match &device.lan {
            Some(LanCheck::Reachable {
                handle,
                route: found,
                ..
            }) if *found == route => Some(*handle),
            _ => None,
        });
    let handle = only(handles)?;
    let named = state
        .nearby_seen
        .iter()
        .filter(|row| row.saved == Some(handle));
    only(named.map(|row| row.name.as_str()))
}

/// The name the device history remembers for the computer at that address.
fn remembered(state: &State, address: IpAddr) -> Option<&str> {
    let address = address.to_string();
    let entries = state.devices.items.iter().filter(|device| {
        device.source == SourceKind::PairedLan
            && device.lan.is_none()
            && device.addresses.contains(&address)
    });
    only(entries.map(|device| device.name.as_str()))
}

/// A name for a host this computer joins, from what is already on screen. None when another
/// saved host has the same address: then nothing says which of them a name belongs to.
fn automatic(state: &State, row: &PairingRow) -> Option<String> {
    let route = route_of(row)?;
    let hosts = state
        .pairings
        .items
        .iter()
        .filter(|host| is_live_host(host));
    let sharing = hosts.filter(|host| route_of(host) == Some(route)).count();
    if sharing != 1 {
        return None;
    }
    let name = announced(state, route).or_else(|| remembered(state, route.ip()))?;
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// The name worked out now for the computer `id` as a host this computer joins. None when it
/// is not such a host, and when nothing on screen says what it is called. The name a computer
/// that controls this one reported for itself is read with the saved pairings instead
/// ([`reported`]).
pub fn worked_out(state: &State, id: &str) -> Option<String> {
    let mut rows = state.pairings.items.iter();
    let host = rows.find(|row| row.id == id && is_live_host(row))?;
    automatic(state, host)
}

/// Whether this computer joins the computer `id` as a host. A pairing that was only begun
/// does not make it one: the exchange may never be finished, and its row stays until it is
/// forgotten.
fn is_joined_host(state: &State, id: &str) -> bool {
    let mut rows = state.pairings.items.iter();
    rows.any(|row| row.id == id && is_paired_host(row))
}

/// The automatic name saved for `row`, when it is one to show. The time a computer paired
/// with this one is not shown for a computer this one joins as a host: it would call the
/// host a viewer in both of its rows, and wherever its pairing is spoken of. Nor is it shown
/// in the row of a host whose pairing was only begun, which it would call a viewer too. The
/// saved pairings are read with that time already left off those rows, as `rdx devices`
/// prints them; the lists hold to the same rule for whatever row they are given.
fn saved_automatic(state: &State, row: &PairingRow) -> Option<String> {
    let name = row.automatic.as_ref()?;
    let is_host = is_live_host(row) || is_joined_host(state, &row.id);
    let is_wrong_for_a_host = pairing_names::is_time_of_pairing(name) && is_host;
    (!is_wrong_for_a_host).then(|| name.clone())
}

/// What the Pairings tab shows in its Name column for `row`. What a computer that controls
/// this one reported for itself comes before anything this computer worked out or saved by
/// itself, and a saved automatic name after the one worked out now: it may be the time the
/// same computer paired with this one.
pub fn of_pairing(state: &State, row: &PairingRow) -> Shown {
    if let Some(name) = &row.nickname {
        return Shown::Nickname(name.clone());
    }
    let reported = || row.saved.reported_name.clone();
    let automatic = reported()
        .or_else(|| worked_out(state, &row.id))
        .or_else(|| saved_automatic(state, row));
    automatic.map_or(Shown::Unnamed(unnamed(row)), Shown::Automatic)
}

/// The name `rdx devices` prints for the pairing in `row`, which is how its lines call it: a
/// nickname, else the name the computer reported, else the automatic name that is saved. A
/// name the lists work out now is not one the CLI knows.
pub fn printed(row: &PairingRow) -> Option<&str> {
    let reported = row.saved.reported_name.as_deref();
    let nickname = row.nickname.as_deref();
    nickname.or(reported).or(row.automatic.as_deref())
}

/// The name the computer `id` reported for itself when it joined this computer's host, as a
/// computer that controls this one. None when it reported none, or this computer's host keeps
/// none for it.
pub fn reported<'a>(state: &'a State, id: &str) -> Option<&'a str> {
    let mut rows = state.pairings.items.iter().filter(|row| row.id == id);
    rows.find_map(|row| row.saved.reported_name.as_deref())
}

/// The name saved for the pairing `id`, typed or automatic. `rdx devices` prints it, unless
/// it is automatic and that computer reported a name. The lists may show another: a name
/// worked out now comes before a saved automatic one.
pub fn saved_name<'a>(state: &'a State, id: &str) -> Option<&'a str> {
    let mut rows = state.pairings.items.iter().filter(|row| row.id == id);
    rows.find_map(|row| row.nickname.as_deref().or(row.automatic.as_deref()))
}

/// Whether the lists show a name saved for the pairing `id`, typed or automatic: one that
/// clearing takes off the screen. An automatic name behind the name a computer reported is
/// saved and not shown. Clearing it would change nothing on screen, and what is saved there
/// is mostly the time that computer paired, which cannot be given again.
pub fn has_name_to_clear(state: &State, id: &str) -> bool {
    let mut rows = state.pairings.items.iter().filter(|row| row.id == id);
    rows.any(|row| {
        let is_hidden = row.saved.reported_name.is_some();
        row.nickname.is_some() || (row.automatic.is_some() && !is_hidden)
    })
}

/// Whether the lists show an automatic name that is saved for the pairing `id`: one that
/// stays when a newer one could not be saved in its place.
pub fn has_saved_automatic(state: &State, id: &str) -> bool {
    let mut rows = state.pairings.items.iter().filter(|row| row.id == id);
    rows.any(|row| saved_automatic(state, row).is_some())
}

fn unnamed(row: &PairingRow) -> &'static str {
    match row.saved.relationship {
        Relationship::ControlsThisComputer => UNNAMED_VIEWER,
        Relationship::JoinableHost => UNNAMED_HOST,
    }
}

/// What a card or a notice calls the pairing `id`: its name, or the label of a pairing
/// without one, so the id never stands alone. None for an id that is not listed.
pub fn called(state: &State, id: &str) -> Option<String> {
    let named = of_id(state, id);
    named.or_else(|| unnamed_of_id(state, id).map(str::to_owned))
}

/// The label of the pairing `id` when neither of its rows has a name. A computer saved in
/// both roles is spoken of as the host: the row of a computer that controls this one is
/// listed first, and what is said of the pairing as a whole, such as the last line of a
/// forget, is about the host this computer joins.
fn unnamed_of_id(state: &State, id: &str) -> Option<&'static str> {
    let rows = || state.pairings.items.iter().filter(|row| row.id == id);
    if rows().any(is_live_host) {
        return Some(UNNAMED_HOST);
    }
    rows().next().map(unnamed)
}

/// What a sentence about the pairing `id` as a host this computer joins, or began to pair
/// with, calls it: the name its row as a host shows, or the label of a host without one.
/// That is what `called` says too, unless only its row as a computer that controls this one
/// has a name: the time that computer paired, which the host's row leaves off. None for a
/// pairing that is not listed as a host.
pub fn called_as_host(state: &State, id: &str) -> Option<String> {
    let mut rows = state.pairings.items.iter();
    let host = rows.find(|row| row.id == id && is_live_host(row))?;
    let shown = of_pairing(state, host);
    Some(shown.name().unwrap_or(UNNAMED_HOST).to_owned())
}

/// The name of the pairing `id`, in whichever role has one.
pub fn of_id(state: &State, id: &str) -> Option<String> {
    let rows = state.pairings.items.iter().filter(|row| row.id == id);
    rows.map(|row| of_pairing(state, row))
        .find_map(|shown| shown.name().map(str::to_owned))
}

/// A name with enough of the id to tell two pairings of the same name apart: `Studio (18d8…)`.
pub fn with_short_id(name: &str, id: &str) -> String {
    let short: String = id.chars().take(SHORT_ID).collect();
    let mut kept: String = name.chars().take(TITLE_NAME).collect();
    if name.chars().count() > TITLE_NAME {
        kept.push('…');
    }
    format!("{kept} ({short}…)")
}

/// The name of the saved pairing behind a Paired LAN row of the Devices list, which the list
/// itself knows only by its address. None for any other row, and when no name is known.
pub fn of_device(state: &State, device: &DeviceRow) -> Option<String> {
    let shown = shown_of_device(state, device)?;
    shown.name().map(str::to_owned)
}

/// The same name with who gave it, for where an automatic name is drawn apart from a nickname.
pub fn shown_of_device(state: &State, device: &DeviceRow) -> Option<Shown> {
    if let Some(name) = state.machine_names.of(&device.id) {
        return Some(Shown::Nickname(name.to_owned()));
    }
    if device.source != SourceKind::PairedLan || device.lan.is_none() {
        return None;
    }
    let address: IpAddr = device.addresses.first()?.parse().ok()?;
    let hosts = state.pairings.items.iter().filter(|row| is_live_host(row));
    let mut behind = hosts.filter(|row| route_of(row).map(|route| route.ip()) == Some(address));
    let row = behind.next().filter(|_| behind.next().is_none())?;
    Some(of_pairing(state, row)).filter(|shown| shown.name().is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::Pairing;
    use crate::tui::model::{NearbyRow, NearbyTrust, StatusKind};
    use ratatui::layout::Size;
    use rdx_control::client_owner::SelectionId;
    use std::time::Instant;

    const ROUTE: &str = "192.0.2.4:49379";

    fn pairing(id: &str, relationship: Relationship, address: Option<&str>) -> PairingRow {
        PairingRow::from_pairing(&Pairing {
            id: id.into(),
            relationship,
            status: Status::Paired,
            address: address.map(str::to_owned),
            name: None,
            name_kind: None,
            reported_name: None,
            handle: None,
        })
    }

    fn host(id: &str, address: &str) -> PairingRow {
        pairing(id, Relationship::JoinableHost, Some(address))
    }

    fn device(id: &str, name: &str, address: &str, lan: Option<LanCheck>) -> DeviceRow {
        DeviceRow {
            id: id.into(),
            name: name.into(),
            status: StatusKind::Available,
            status_label: "Available",
            is_answered: false,
            source: SourceKind::PairedLan,
            observation: None,
            lan,
            join_target: Some(address.into()),
            addresses: vec![address.into()],
            last_seen: None,
            host: None,
            route_line: None,
            handshake_line: None,
            was_rdx_host: false,
        }
    }

    fn reachable(handle: u8, route: &str) -> Option<LanCheck> {
        Some(LanCheck::Reachable {
            handle: [handle; 16],
            route: route.parse().unwrap(),
            instance: "a1".repeat(32).parse().unwrap(),
        })
    }

    fn nearby(name: &str, handle: u8, selection: u8) -> NearbyRow {
        NearbyRow {
            selection: SelectionId::from_bytes([selection; 32]),
            name: name.into(),
            trust: NearbyTrust::Paired,
            saved: Some([handle; 16]),
        }
    }

    fn state(pairings: Vec<PairingRow>, devices: Vec<DeviceRow>, nearby: Vec<NearbyRow>) -> State {
        let mut state = State::new(Instant::now(), Size::new(80, 24));
        state.pairings.items = pairings;
        state.devices.items = devices;
        state.nearby_seen = nearby;
        state
    }

    #[test]
    fn a_tailscale_machine_shows_the_name_given_on_this_computer() {
        let mut machine = device("tailscale:nAbC1", "studio-mac", "192.0.2.9", None);
        machine.source = SourceKind::Tailscale;
        let mut state = state(Vec::new(), vec![machine], Vec::new());
        let listed = state.devices.items[0].clone();
        assert_eq!(shown_of_device(&state, &listed), None);
        let dir = crate::state_file::test_support::TempDir::new();
        let names = rdx_devices::device_names::set(&dir.0, "tailscale:nAbC1", Some("Studio"));
        state.machine_names = names.unwrap();
        assert_eq!(
            shown_of_device(&state, &listed),
            Some(Shown::Nickname("Studio".into()))
        );
    }

    #[test]
    fn a_nickname_comes_before_anything_this_computer_worked_out() {
        let mut named = host("a1b2c3d4e5f6", ROUTE);
        named.nickname = Some("Studio".into());
        let state = state(
            vec![named],
            vec![device(
                "lan:01",
                "192.0.2.4",
                "192.0.2.4",
                reachable(1, ROUTE),
            )],
            vec![nearby("Announced name", 1, 1)],
        );
        let row = &state.pairings.items[0];
        assert_eq!(of_pairing(&state, row), Shown::Nickname("Studio".into()));
        assert_eq!(of_id(&state, "a1b2c3d4e5f6").as_deref(), Some("Studio"));
        let listed = &state.devices.items[0];
        assert_eq!(of_device(&state, listed).as_deref(), Some("Studio"));
    }

    #[test]
    fn a_joined_host_takes_the_name_it_announces_through_its_checked_pairing() {
        let state = state(
            vec![host("a1b2c3d4e5f6", ROUTE)],
            vec![device(
                "lan:01",
                "192.0.2.4",
                "192.0.2.4",
                reachable(1, ROUTE),
            )],
            vec![nearby("Synthetic host", 1, 1), nearby("Another", 2, 2)],
        );
        let row = &state.pairings.items[0];
        assert_eq!(
            of_pairing(&state, row),
            Shown::Automatic("Synthetic host".into())
        );
        let listed = &state.devices.items[0];
        assert_eq!(of_device(&state, listed).as_deref(), Some("Synthetic host"));
    }

    #[test]
    fn a_joined_host_takes_the_name_the_device_history_remembers_for_its_address() {
        let state = state(
            vec![host("a1b2c3d4e5f6", ROUTE)],
            vec![device("paired:fixture", "Saved fixture", "192.0.2.4", None)],
            Vec::new(),
        );
        let row = &state.pairings.items[0];
        assert_eq!(
            of_pairing(&state, row),
            Shown::Automatic("Saved fixture".into())
        );
        // The history entry is not a row of a saved pairing: it keeps its own name.
        assert_eq!(of_device(&state, &state.devices.items[0]), None);
    }

    #[test]
    fn nothing_is_guessed_when_the_evidence_is_missing_or_points_two_ways() {
        let unchecked = device(
            "lan:01",
            "192.0.2.4",
            "192.0.2.4",
            Some(LanCheck::Unreachable),
        );
        let cases = [
            // The pairing's check did not answer, so no handle ties it to an announcement.
            state(
                vec![host("a1b2c3d4e5f6", ROUTE)],
                vec![unchecked],
                vec![nearby("Synthetic host", 1, 1)],
            ),
            // Two saved hosts share the address.
            state(
                vec![host("a1b2c3d4e5f6", ROUTE), host("0f0f0f0f0f0f", ROUTE)],
                vec![device(
                    "lan:01",
                    "192.0.2.4",
                    "192.0.2.4",
                    reachable(1, ROUTE),
                )],
                vec![nearby("Synthetic host", 1, 1)],
            ),
            // Two announcements claim the pairing under different names.
            state(
                vec![host("a1b2c3d4e5f6", ROUTE)],
                vec![device(
                    "lan:01",
                    "192.0.2.4",
                    "192.0.2.4",
                    reachable(1, ROUTE),
                )],
                vec![nearby("One name", 1, 1), nearby("Other name", 1, 2)],
            ),
            // Two history entries remember the address under different names.
            state(
                vec![host("a1b2c3d4e5f6", ROUTE)],
                vec![
                    device("paired:one", "One name", "192.0.2.4", None),
                    device("paired:two", "Other name", "192.0.2.4", None),
                ],
                Vec::new(),
            ),
        ];
        for state in &cases {
            let row = &state.pairings.items[0];
            assert_eq!(of_pairing(state, row), Shown::Unnamed(UNNAMED_HOST));
            assert_eq!(of_device(state, &state.devices.items[0]), None);
        }
    }

    #[test]
    fn a_name_saved_when_the_pairing_was_made_shows_as_automatic_until_one_is_typed() {
        let saved = |kind| {
            PairingRow::from_pairing(&Pairing {
                id: "77aa88bb99cc".into(),
                relationship: Relationship::ControlsThisComputer,
                status: Status::Paired,
                address: None,
                name: Some("Viewer paired 1 Oct 14:02".into()),
                name_kind: Some(kind),
                reported_name: None,
                handle: None,
            })
        };
        let name = || "Viewer paired 1 Oct 14:02".to_owned();
        let cases = [
            (
                crate::pairing_names::Kind::Automatic,
                Shown::Automatic(name()),
            ),
            (crate::pairing_names::Kind::Typed, Shown::Nickname(name())),
        ];
        for (kind, shown) in cases {
            let state = state(vec![saved(kind)], Vec::new(), Vec::new());
            assert_eq!(of_pairing(&state, &state.pairings.items[0]), shown);
            // Either can be cleared, and either is what a card calls the pairing.
            assert!(has_name_to_clear(&state, "77aa88bb99cc"));
            assert_eq!(called(&state, "77aa88bb99cc"), Some(name()));
        }
    }

    const TIMED: &str = "Viewer paired 1 Oct 14:02";

    /// One computer in both roles, as the saved pairings are read: its row as a computer that
    /// controls this one is listed first. Neither row carries a name, also while the time it
    /// paired with this one is saved under its id: a read leaves that time off a host this
    /// computer joins.
    fn paired_both_ways() -> Vec<PairingRow> {
        let viewer = pairing("a1b2c3d4e5f6", Relationship::ControlsThisComputer, None);
        vec![viewer, host("a1b2c3d4e5f6", ROUTE)]
    }

    #[test]
    fn a_computer_paired_both_ways_shows_the_name_it_has_as_a_host_in_both_roles() {
        let checked = device("lan:01", "192.0.2.4", "192.0.2.4", reachable(1, ROUTE));
        let hosting = state(
            paired_both_ways(),
            vec![checked],
            vec![nearby("Synthetic host", 1, 1)],
        );
        for row in &hosting.pairings.items {
            let shown = of_pairing(&hosting, row);
            assert_eq!(shown, Shown::Automatic("Synthetic host".into()));
        }
        let label = called(&hosting, "a1b2c3d4e5f6");
        assert_eq!(label.as_deref(), Some("Synthetic host"));
        let listed = of_device(&hosting, &hosting.devices.items[0]);
        assert_eq!(listed.as_deref(), Some("Synthetic host"));

        // While nothing says what the host is called it has no name, in either of its rows.
        let silent = state(paired_both_ways(), Vec::new(), Vec::new());
        let shown = silent.pairings.items.iter();
        let shown: Vec<Shown> = shown.map(|row| of_pairing(&silent, row)).collect();
        let unnamed = [UNNAMED_VIEWER, UNNAMED_HOST].map(Shown::Unnamed);
        assert_eq!(shown, unnamed);
        assert_eq!(of_id(&silent, "a1b2c3d4e5f6"), None);
        // A card or a notice about it speaks of the host: its row as a computer that
        // controls this one is listed first, and forgetting it ends with what it was as a host.
        let label = called(&silent, "a1b2c3d4e5f6");
        assert_eq!(label.as_deref(), Some(UNNAMED_HOST));
        // No name the lists show is saved for it, so its card has none to clear.
        assert!(!has_name_to_clear(&silent, "a1b2c3d4e5f6"));

        // A name the host announced when it was paired is one it keeps while it is silent.
        let mut announced = paired_both_ways();
        for row in &mut announced {
            row.automatic = Some("Synthetic den".into());
        }
        let silent = state(announced, Vec::new(), Vec::new());
        for row in &silent.pairings.items {
            let shown = of_pairing(&silent, row);
            assert_eq!(shown, Shown::Automatic("Synthetic den".into()));
        }
    }

    #[test]
    fn the_lists_keep_the_time_a_computer_paired_off_a_host_whatever_its_rows_carry() {
        // A defensive rule. A read of the saved pairings already leaves that time off both
        // rows of a host this computer joins, as `rdx devices` prints them, so rows like
        // these are not what the lists are given. They hold to the rule all the same: the
        // time would call the host a viewer wherever its pairing is spoken of.
        let mut rows = paired_both_ways();
        for row in &mut rows {
            row.automatic = Some(TIMED.into());
        }
        let state = state(rows, Vec::new(), Vec::new());
        let shown = state.pairings.items.iter();
        let shown: Vec<Shown> = shown.map(|row| of_pairing(&state, row)).collect();
        assert_eq!(shown, [UNNAMED_VIEWER, UNNAMED_HOST].map(Shown::Unnamed));
        assert!(!has_saved_automatic(&state, "a1b2c3d4e5f6"));
    }

    #[test]
    fn a_pairing_that_was_only_begun_does_not_take_the_time_from_a_computer_that_paired() {
        // This computer began pairing with it as a host and never finished: it does not join
        // it, and nothing will say what it is called. Its row as a computer that controls
        // this one keeps the time it paired, which a read gives to that row alone. The row
        // of the unfinished pairing is a host's, and is not called a viewer.
        let mut rows = paired_both_ways();
        rows[0].automatic = Some(TIMED.into());
        rows[1].saved.status = Status::Pending;
        let state = state(rows, Vec::new(), Vec::new());
        let shown = state.pairings.items.iter();
        let shown: Vec<Shown> = shown.map(|row| of_pairing(&state, row)).collect();
        let expected = [Shown::Automatic(TIMED.into()), Shown::Unnamed(UNNAMED_HOST)];
        assert_eq!(shown, expected);
        assert_eq!(called(&state, "a1b2c3d4e5f6").as_deref(), Some(TIMED));
    }

    #[test]
    fn a_computer_that_controls_this_one_has_no_name_until_it_reports_one_or_is_given_one() {
        let viewer = pairing("77aa88bb99cc", Relationship::ControlsThisComputer, None);
        let mut state = state(
            vec![viewer],
            vec![device("paired:fixture", "Saved fixture", "192.0.2.4", None)],
            vec![nearby("Synthetic host", 1, 1)],
        );
        let row = &state.pairings.items[0];
        assert_eq!(of_pairing(&state, row), Shown::Unnamed(UNNAMED_VIEWER));
        assert_eq!(of_id(&state, "77aa88bb99cc"), None);
        // A card still says what the pairing is, so its id never stands alone.
        let label = called(&state, "77aa88bb99cc");
        assert_eq!(label.as_deref(), Some(UNNAMED_VIEWER));
        assert_eq!(called(&state, "ffffffffffff"), None);
        assert_eq!(with_short_id("Studio", "18d8d129deb1"), "Studio (18d8…)");
        let long = with_short_id(&"x".repeat(40), "18d8d129deb1");
        assert_eq!(long, format!("{}… (18d8…)", "x".repeat(TITLE_NAME)));

        // What it reported for itself is a hint, before the time this computer saw it pair.
        let row = &mut state.pairings.items[0];
        row.saved.reported_name = Some("studio-mac".into());
        row.automatic = Some(TIMED.into());
        let row = &state.pairings.items[0];
        assert_eq!(
            of_pairing(&state, row),
            Shown::Automatic("studio-mac".into())
        );
        assert_eq!(
            called(&state, "77aa88bb99cc").as_deref(),
            Some("studio-mac")
        );
        // Only the time is saved here, behind the reported name: no name shown can be cleared.
        assert_eq!(saved_name(&state, "77aa88bb99cc"), Some(TIMED));
        assert!(!has_name_to_clear(&state, "77aa88bb99cc"));
        // A nickname given here wins.
        state.pairings.items[0].nickname = Some("Den".into());
        let row = &state.pairings.items[0];
        assert_eq!(of_pairing(&state, row), Shown::Nickname("Den".into()));
    }

    #[test]
    fn a_computer_paired_both_ways_shows_what_it_reported_only_where_it_controls_this_one() {
        let checked = device("lan:01", "192.0.2.4", "192.0.2.4", reachable(1, ROUTE));
        let mut rows = paired_both_ways();
        rows[0].saved.reported_name = Some("studio-mac".into());
        let state = state(rows, vec![checked], vec![nearby("Synthetic host", 1, 1)]);
        let shown: Vec<Shown> = state
            .pairings
            .items
            .iter()
            .map(|row| of_pairing(&state, row))
            .collect();
        let expected = ["studio-mac", "Synthetic host"].map(|name| Shown::Automatic(name.into()));
        assert_eq!(shown, expected);
        // A sentence about it as a host goes by what it is as a host.
        let host = called_as_host(&state, "a1b2c3d4e5f6");
        assert_eq!(host.as_deref(), Some("Synthetic host"));
    }
}
