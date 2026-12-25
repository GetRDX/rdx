//! How the Devices list follows a change of the local Tailscale (the Tailscale integration
//! design, §4.7). A change says only that Tailscale may have something new; what the list
//! does about it is read, not believed: one status read, which moves a machine between
//! offline and not, updates how it is reached, and asks a machine that came online for its
//! RDX status at once instead of at the next timed pass. The timed pass stays as it is and is
//! the whole mechanism where Tailscale gives no changes.
//!
//! Bounds: changes arrive at most once a second (`rdx_session::Changes`) and at most one
//! read runs; one that arrives meanwhile is one more read afterwards, so a flood is one read
//! at a time. A read waits for a timed pass that is under way, so the two never ask hosts
//! together. A machine is asked on coming online at most once in `ASK_AGAIN_AFTER`, however
//! often it goes offline and online.
use super::app::{reselect, Effect, REFRESH_INTERVAL};
use super::model::{DeviceRow, SourceKind, StatusKind, TailnetRows};
use super::state::{LoadState, State};
use crate::discovery::tailscale_node;
use rdx_devices::settle::{follow, settle_answer};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// The least time between two checks of one machine that came online.
pub const ASK_AGAIN_AFTER: Duration = REFRESH_INTERVAL;

/// What the interface keeps of following Tailscale's changes.
#[derive(Debug, Default)]
pub struct Follow {
    pub load: LoadState,
    /// A change came while a read was under way or a pass was asking hosts.
    is_pending: bool,
    /// When each machine was last asked because it came online.
    asked_at: BTreeMap<String, Instant>,
}

/// Tailscale said something changed.
pub fn on_changed(state: &mut State) -> Vec<Effect> {
    state.tailnet.is_pending = true;
    start(state)
}

/// A read for a change ended. A read that failed says nothing: the timed pass reports a
/// Tailscale that cannot be read, once and in its own place.
pub fn on_read(state: &mut State, seq: u64, result: Result<TailnetRows, String>) -> Vec<Effect> {
    if !state.tailnet.load.accept(seq) {
        return Vec::new();
    }
    if let Ok(read) = result {
        merge(state, read);
    }
    start(state)
}

/// A timed pass ended: the read that waited for it can go on.
pub fn resume(state: &mut State) -> Vec<Effect> {
    start(state)
}

/// A pass over the devices that something other than the timer asked for: `r`, a save that
/// changes what the list shows, a pairing made. While a read for a change of Tailscale is
/// asking hosts, the pass is left due and the next tick after the read starts it, as the
/// timed pass waits: asked beside the read, the same host would be asked twice and an older
/// answer could land over a newer one.
pub fn begin_pass(state: &mut State) -> Option<Effect> {
    if state.tailnet.load.is_in_flight {
        state.next_refresh = state.now;
        return None;
    }
    Some(Effect::LoadDevices {
        seq: state.devices.load.begin(),
    })
}

/// Starts the read that a change asked for, once no read and no pass is under way.
fn start(state: &mut State) -> Vec<Effect> {
    let is_busy = state.tailnet.load.is_in_flight || state.devices.load.is_in_flight;
    if !state.tailnet.is_pending || is_busy || state.is_shutting_down() {
        return Vec::new();
    }
    state.tailnet.is_pending = false;
    let was_offline = offline_machines(state);
    vec![Effect::ReadTailnet {
        seq: state.tailnet.load.begin(),
        was_offline,
    }]
}

/// The Tailscale machines the list shows offline, which the status may now show online,
/// except those asked for coming online within `ASK_AGAIN_AFTER`.
fn offline_machines(state: &mut State) -> Vec<String> {
    let now = state.now;
    let asked_at = &mut state.tailnet.asked_at;
    asked_at.retain(|_, at| now.saturating_duration_since(*at) < ASK_AGAIN_AFTER);
    let is_offline =
        |row: &&DeviceRow| row.source == SourceKind::Tailscale && row.status == StatusKind::Offline;
    let rows = state.devices.items.iter().filter(is_offline);
    let nodes = rows.filter_map(|row| tailscale_node(&row.id));
    nodes
        .filter(|node| !state.tailnet.asked_at.contains_key(*node))
        .map(str::to_owned)
        .collect()
}

/// Puts what the status shows into the rows the list already has. A machine of the status
/// that the list does not show is left to the timed pass.
fn merge(state: &mut State, read: TailnetRows) {
    let previous = state.selected_key();
    let State {
        devices,
        refusing,
        let_in,
        tailnet,
        now,
        ..
    } = &mut *state;
    for fresh in read.rows {
        let Some(node) = tailscale_node(&fresh.id).map(str::to_owned) else {
            continue;
        };
        let Some(row) = devices.items.iter_mut().find(|row| row.id == fresh.id) else {
            continue;
        };
        if read.asked.contains(&node) {
            tailnet.asked_at.insert(node.clone(), *now);
            *row = fresh;
            settle_answer(row, &node, (refusing, let_in), *now);
        } else {
            follow(row, fresh);
        }
    }
    state.list_nearby();
    reselect(state, previous);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::Status;
    use crate::tui::app::{update, Msg};
    use crate::tui::model::SourceKind;
    use ratatui::layout::Size;
    use std::collections::BTreeSet;

    fn row(node: &str, status: StatusKind) -> DeviceRow {
        DeviceRow {
            id: format!("tailscale:{node}"),
            name: format!("Machine {node}"),
            status,
            status_label: match status {
                StatusKind::Offline => Status::Offline.label(),
                StatusKind::Available => Status::Available.label(),
                StatusKind::NotAllowed => Status::NotAllowed.label(),
                _ => Status::Unknown.label(),
            },
            is_answered: matches!(status, StatusKind::Available | StatusKind::NotAllowed),
            source: SourceKind::Tailscale,
            observation: None,
            lan: None,
            join_target: Some(format!("192.0.2.{}", node.len())),
            addresses: Vec::new(),
            last_seen: None,
            route_line: None,
            handshake_line: None,
            was_rdx_host: false,
            host: None,
        }
    }

    fn state_with(rows: Vec<DeviceRow>) -> (State, Instant) {
        let now = Instant::now();
        let mut state = State::new(now, Size::new(80, 24));
        state.now = now;
        state.devices.items = rows;
        (state, now)
    }

    fn read_of(effects: &[Effect]) -> Option<(u64, Vec<String>)> {
        effects.iter().find_map(|effect| match effect {
            Effect::ReadTailnet { seq, was_offline } => Some((*seq, was_offline.clone())),
            _ => None,
        })
    }

    fn rows_read(rows: Vec<DeviceRow>, asked: &[&str]) -> Result<TailnetRows, String> {
        let asked: BTreeSet<_> = asked.iter().map(|node| (*node).to_owned()).collect();
        Ok(TailnetRows { rows, asked })
    }

    fn lists_offline(effects: &[Effect], nodes: &[&str]) {
        let (_, offline) = read_of(effects).expect("a read was asked for");
        assert_eq!(offline, nodes);
    }

    #[test]
    fn a_change_starts_one_read_naming_the_machines_listed_offline_and_the_rest_wait_for_it() {
        let mut lan = row("lan", StatusKind::Offline);
        lan.source = SourceKind::PairedLan;
        lan.id = "paired:lan".into();
        let rows = vec![
            row("a", StatusKind::Offline),
            row("b", StatusKind::Available),
            lan,
        ];
        let (mut state, _) = state_with(rows);
        let first = update(&mut state, Msg::TailnetChanged);
        lists_offline(&first, &["a"]);
        // A flood while the read runs is one more read afterwards, and not one each.
        for _ in 0..5 {
            assert!(read_of(&update(&mut state, Msg::TailnetChanged)).is_none());
        }
        let (seq, _) = read_of(&first).unwrap();
        let done = update(
            &mut state,
            Msg::Tailnet {
                seq,
                result: rows_read(Vec::new(), &[]),
            },
        );
        let (next, _) = read_of(&done).expect("the change that came meanwhile is read");
        assert_ne!(next, seq);
        let done = update(
            &mut state,
            Msg::Tailnet {
                seq: next,
                result: rows_read(Vec::new(), &[]),
            },
        );
        assert!(read_of(&done).is_none());
    }

    #[test]
    fn a_change_waits_for_a_pass_that_is_asking_hosts() {
        let (mut state, _) = state_with(vec![row("a", StatusKind::Offline)]);
        let pass = state.devices.load.begin();
        assert!(read_of(&update(&mut state, Msg::TailnetChanged)).is_none());
        let result = Ok(crate::tui::model::DeviceList {
            rows: vec![row("a", StatusKind::Offline)],
            warnings: Vec::new(),
            tracked: None,
        });
        let landed = update(&mut state, Msg::Devices { seq: pass, result });
        lists_offline(&landed, &["a"]);
    }

    #[test]
    fn a_timed_pass_waits_for_a_read_that_is_asking_hosts() {
        let (mut state, now) = state_with(vec![row("a", StatusKind::Offline)]);
        state.devices.load.accept(state.devices.load.latest());
        let (seq, _) = read_of(&update(&mut state, Msg::TailnetChanged)).unwrap();
        let is_pass = |effects: &[Effect]| {
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::LoadDevices { .. }))
        };
        let due = now + REFRESH_INTERVAL + Duration::from_secs(1);
        assert!(!is_pass(&update(&mut state, Msg::Tick(due))));
        update(
            &mut state,
            Msg::Tailnet {
                seq,
                result: rows_read(Vec::new(), &[]),
            },
        );
        assert!(is_pass(&update(&mut state, Msg::Tick(due))));
    }

    /// A pass that a person asks for (`r`) or that a saved change calls for must not ask
    /// hosts beside a read that a change of Tailscale asked for: the same host would be asked
    /// twice and the older answer could land over the newer. It is left due, and the next tick
    /// after the read starts it.
    #[test]
    fn a_pass_asked_for_while_a_read_is_asking_hosts_waits_for_it() {
        use crate::tracked_devices::Tracked;
        use crate::tui::model::TrackingSaved;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let refresh = |state: &mut State| {
            let key = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE);
            update(state, Msg::Key { key, at: state.now })
        };
        let saved = |state: &mut State| {
            let saved = TrackingSaved {
                tracked: Some(Tracked::default()),
                error: None,
            };
            update(state, Msg::TrackingSaved(saved))
        };
        let is_pass = |effects: &[Effect]| {
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::LoadDevices { .. }))
        };
        for (name, ask) in [
            ("r", &refresh as &dyn Fn(&mut State) -> Vec<Effect>),
            ("a saved change", &saved),
        ] {
            let (mut state, now) = state_with(vec![row("a", StatusKind::Offline)]);
            state.devices.load.accept(state.devices.load.latest());
            let (seq, _) = read_of(&update(&mut state, Msg::TailnetChanged)).unwrap();
            assert!(
                !is_pass(&ask(&mut state)),
                "{name}: a pass began beside the read"
            );
            update(
                &mut state,
                Msg::Tailnet {
                    seq,
                    result: rows_read(Vec::new(), &[]),
                },
            );
            let next = update(&mut state, Msg::Tick(now + Duration::from_millis(1)));
            assert!(is_pass(&next), "{name}: the pass was dropped");
        }
    }

    #[test]
    fn the_status_moves_machines_between_offline_and_not_and_keeps_what_a_host_answered() {
        let (mut state, _) = state_with(vec![
            row("a", StatusKind::Offline),
            row("b", StatusKind::Available),
            row("c", StatusKind::Available),
        ]);
        let (seq, _) = read_of(&update(&mut state, Msg::TailnetChanged)).unwrap();
        let mut a = row("a", StatusKind::Unknown);
        a.route_line = Some("Connected directly over Tailscale".into());
        let mut b = row("b", StatusKind::Offline);
        b.last_seen = Some("Offline since".into());
        let mut c = row("c", StatusKind::Unknown);
        c.was_rdx_host = true;
        update(
            &mut state,
            Msg::Tailnet {
                seq,
                result: rows_read(vec![a, b, c], &[]),
            },
        );
        let shown = |node: &str| {
            let row = state
                .devices
                .items
                .iter()
                .find(|row| row.id.ends_with(node))
                .unwrap();
            (row.status, row.status_label, row.is_answered)
        };
        // Online but not asked: nothing is known of it until a pass asks.
        assert_eq!(shown("a"), (StatusKind::Unknown, "Unknown", false));
        assert_eq!(shown("b"), (StatusKind::Offline, "Offline", false));
        // Still online: what its host answered stays.
        assert_eq!(shown("c"), (StatusKind::Available, "Available", true));
        let items = &state.devices.items;
        assert_eq!(
            items[0].route_line.as_deref(),
            Some("Connected directly over Tailscale")
        );
        assert_eq!(items[1].last_seen.as_deref(), Some("Offline since"));
        assert!(items[2].was_rdx_host);
    }

    #[test]
    fn a_machine_that_came_online_takes_its_answer_and_is_not_asked_again_within_the_interval() {
        let (mut state, now) = state_with(vec![row("a", StatusKind::Offline)]);
        let (seq, _) = read_of(&update(&mut state, Msg::TailnetChanged)).unwrap();
        update(
            &mut state,
            Msg::Tailnet {
                seq,
                result: rows_read(vec![row("a", StatusKind::Available)], &["a"]),
            },
        );
        assert_eq!(state.devices.items[0].status, StatusKind::Available);
        // It goes offline and online again at once: the read after that does not name it.
        state.devices.items[0].status = StatusKind::Offline;
        let soon = update(&mut state, Msg::TailnetChanged);
        lists_offline(&soon, &[]);
        let (seq, _) = read_of(&soon).unwrap();
        update(
            &mut state,
            Msg::Tailnet {
                seq,
                result: rows_read(Vec::new(), &[]),
            },
        );
        state.now = now + ASK_AGAIN_AFTER;
        let later = update(&mut state, Msg::TailnetChanged);
        lists_offline(&later, &["a"]);
    }

    #[test]
    fn a_host_that_refused_the_check_is_left_unasked_and_a_refusal_older_than_a_join_is_not_one() {
        let (mut state, _) = state_with(vec![row("a", StatusKind::Offline)]);
        let (seq, _) = read_of(&update(&mut state, Msg::TailnetChanged)).unwrap();
        let refused = row("a", StatusKind::NotAllowed);
        let result = rows_read(vec![refused.clone()], &["a"]);
        let effects = update(&mut state, Msg::Tailnet { seq, result });
        assert_eq!(state.devices.items[0].status, StatusKind::NotAllowed);
        assert!(
            effects.contains(&Effect::LeaveUnasked(vec!["a".to_owned()])),
            "{effects:?}"
        );

        // A join was let in by that host after the check began: the refusal says nothing.
        let (mut state, _) = state_with(vec![row("a", StatusKind::Offline)]);
        let (seq, _) = read_of(&update(&mut state, Msg::TailnetChanged)).unwrap();
        state.let_in.insert("a".to_owned(), 0);
        let effects = update(
            &mut state,
            Msg::Tailnet {
                seq,
                result: rows_read(vec![refused], &["a"]),
            },
        );
        assert_eq!(state.devices.items[0].status, StatusKind::Unknown);
        assert!(!effects
            .iter()
            .any(|effect| matches!(effect, Effect::LeaveUnasked(_))));
    }

    #[test]
    fn a_read_that_failed_changes_nothing_and_says_nothing() {
        let (mut state, _) = state_with(vec![row("a", StatusKind::Available)]);
        let (seq, _) = read_of(&update(&mut state, Msg::TailnetChanged)).unwrap();
        let before = state.devices.items.clone();
        update(
            &mut state,
            Msg::Tailnet {
                seq,
                result: Err("Tailscale status is unavailable.".into()),
            },
        );
        assert_eq!(state.devices.items, before);
        assert!(state.notice.is_none() && state.devices.load.error.is_none());
        assert!(state.warnings.is_empty());
        // A read that was superseded is dropped whole.
        let (next, _) = read_of(&update(&mut state, Msg::TailnetChanged)).unwrap();
        update(
            &mut state,
            Msg::Tailnet {
                seq: next + 1,
                result: rows_read(vec![row("a", StatusKind::Offline)], &[]),
            },
        );
        assert_eq!(state.devices.items, before);
    }
}
