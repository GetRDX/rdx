//! The listener's selection rules, shared by `rdx join --listen` and the terminal interface:
//! which hosting instances are new, when they are offered, and the lines both say about it.
use crate::discovery::{Candidate, ProbeCompletion};
use crate::installed_viewer::{policy, ManagedTarget};
use rdx_control::ViewerOutcome;
use rdx_session::HostIdentity;
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

/// What the listener says. `rdx join --listen` prints these lines and release verifiers match
/// them, so they must not change.
pub(crate) mod text {
    pub(crate) const CHECKING: &str = "Checking existing hosts.";
    pub(crate) const STARTUP_UNAVAILABLE: &str = "Startup inventory is unavailable. The first successful inventory will establish the baseline.";
    pub(crate) const LAN_PARTIAL: &str =
        "LAN discovery is incomplete. Automatic LAN selection is paused.";
    pub(crate) const LISTENING: &str = "Listening for newly available hosts…";
    pub(crate) const NEW_HOSTS: &str = "New hosts are available:";

    pub(crate) fn skipping(count: usize) -> String {
        format!("Skipping {count} hosting instances available at startup.")
    }

    pub(crate) fn unverified(name: &str) -> String {
        format!("Unverified LAN host {name} appeared.")
    }

    pub(crate) fn connecting(name: &str) -> String {
        format!("Connecting to {name}…")
    }
}

pub(crate) const COALESCE: Duration = Duration::from_millis(350);
#[derive(Clone, Debug)]
pub(crate) enum Choice {
    Tailscale(Candidate),
    Lan(rdx_control::client_owner::wire::DiscoveryRow),
}
impl From<Candidate> for Choice {
    fn from(value: Candidate) -> Self {
        Self::Tailscale(value)
    }
}
impl Choice {
    pub(super) fn name(&self) -> &str {
        match self {
            Self::Tailscale(row) => &row.name,
            Self::Lan(row) => &row.name,
        }
    }
    pub(super) fn target(&self) -> ManagedTarget {
        match self {
            Self::Tailscale(row) => ManagedTarget::Tailscale {
                address: row.address,
                host: row.host.clone(),
            },
            Self::Lan(row) => ManagedTarget::Observed(row.selection),
        }
    }
}

#[derive(Debug, Default)]
enum StartupInventory {
    #[default]
    Pending,
    Captured(HashSet<String>),
}

impl StartupInventory {
    fn capture<'a>(&mut self, nodes: impl Iterator<Item = &'a str>) {
        if matches!(self, Self::Pending) {
            *self = Self::Captured(nodes.map(str::to_owned).collect());
        }
    }

    fn complete(&mut self, node: &str) -> bool {
        match self {
            Self::Pending => false,
            Self::Captured(unresolved) => unresolved.remove(node),
        }
    }
}

#[derive(Debug)]
pub(crate) enum State {
    Baseline,
    Listening,
    Selecting {
        since: Instant,
        candidates: Vec<Candidate>,
    },
    Active(Choice),
    Recovering {
        target: Choice,
        since: Instant,
        retries: u8,
    },
    Draining,
}

/// What the end of the startup check found.
pub(crate) struct Baseline {
    /// No inventory could be read yet, so the first one that can will set the baseline.
    pub is_inventory_pending: bool,
    /// Hosting instances that were already available and are therefore not offered.
    pub skipped: usize,
}

#[derive(Debug)]
pub(crate) struct Listener {
    pub(super) state: State,
    suppressed: HashSet<HostIdentity>,
    startup: StartupInventory,
}
impl Listener {
    pub(crate) fn new(state: State) -> Self {
        Self {
            state,
            suppressed: HashSet::new(),
            startup: StartupInventory::default(),
        }
    }

    /// The nodes of the first inventory that could be read; later ones change nothing.
    pub(crate) fn capture_inventory<'a>(&mut self, nodes: impl Iterator<Item = &'a str>) {
        self.startup.capture(nodes);
    }

    /// Never offers this hosting instance again.
    pub(crate) fn suppress(&mut self, host: HostIdentity) {
        self.suppressed.insert(host);
    }

    pub(crate) fn is_selecting(&self) -> bool {
        matches!(self.state, State::Selecting { .. })
    }

    /// Ends the startup check, once: from here on a newly seen instance is offered.
    pub(crate) fn end_baseline(&mut self) -> Option<Baseline> {
        if !matches!(self.state, State::Baseline) {
            return None;
        }
        self.state = State::Listening;
        Some(Baseline {
            is_inventory_pending: matches!(self.startup, StartupInventory::Pending),
            skipped: self.suppressed.len(),
        })
    }

    pub(crate) fn complete(&mut self, completion: ProbeCompletion, now: Instant) {
        let startup_node = self.startup.complete(&completion.node);
        if let Some(candidate) = completion.available {
            if startup_node {
                self.suppressed.insert(candidate.host);
            } else {
                self.observe(candidate, now);
            }
        }
    }

    fn observe(&mut self, candidate: Candidate, now: Instant) {
        if self.suppressed.contains(&candidate.host) {
            return;
        }
        match &mut self.state {
            State::Baseline => {
                self.suppressed.insert(candidate.host);
            }
            State::Listening => {
                self.state = State::Selecting {
                    since: now,
                    candidates: vec![candidate],
                }
            }
            State::Selecting { candidates, .. } => {
                if let Some(previous) = candidates.iter_mut().find(|row| row.host == candidate.host)
                {
                    *previous = candidate;
                } else if candidates.len() < 64 {
                    candidates.push(candidate);
                }
            }
            State::Active(_) | State::Recovering { .. } | State::Draining => (),
        }
    }
    pub(crate) fn selection_ready(&self, now: Instant) -> bool {
        matches!(&self.state, State::Selecting { since, .. } if now.duration_since(*since) >= COALESCE)
    }
    pub(crate) fn candidates(&mut self) -> Vec<Candidate> {
        match std::mem::replace(&mut self.state, State::Listening) {
            State::Selecting { candidates, .. } => candidates,
            state => {
                self.state = state;
                Vec::new()
            }
        }
    }
    pub(super) fn ended(&mut self, outcome: ViewerOutcome, now: Instant) -> bool {
        let next = match &self.state {
            State::Active(target) if outcome == ViewerOutcome::ConnectionLost => {
                State::Recovering {
                    target: target.clone(),
                    since: now,
                    retries: 0,
                }
            }
            State::Recovering {
                target,
                since,
                retries,
            } if outcome == ViewerOutcome::ConnectionLost
                && now.duration_since(*since) < policy::RECOVERY_WINDOW
                && *retries < policy::MAX_RETRIES =>
            {
                State::Recovering {
                    target: target.clone(),
                    since: *since,
                    retries: *retries,
                }
            }
            _ => State::Draining,
        };
        self.state = next;
        matches!(self.state, State::Recovering { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn candidate(node: &str, instance: char) -> Candidate {
        Candidate {
            address: "192.0.2.1:49379".parse().unwrap(),
            name: "Synthetic host".into(),
            host: HostIdentity {
                node: node.into(),
                instance: instance.to_string().repeat(64).parse().unwrap(),
            },
        }
    }
    fn listener() -> Listener {
        Listener::new(State::Baseline)
    }

    #[test]
    fn baseline_suppresses_only_completed_instances_and_restarts_are_eligible() {
        let now = Instant::now();
        let mut state = listener();
        state.observe(candidate("one", 'a'), now);
        assert_eq!(state.suppressed.len(), 1);
        state.state = State::Listening;
        state.observe(candidate("one", 'a'), now);
        assert!(matches!(state.state, State::Listening));
        state.observe(candidate("one", 'b'), now);
        state.observe(candidate("unknown_during_baseline", 'a'), now);
        assert_eq!(state.candidates().len(), 2);
    }
    #[test]
    fn coalescing_deduplicates_instances_and_preserves_distinct_picker_options() {
        let now = Instant::now();
        let mut state = listener();
        state.state = State::Listening;
        state.observe(candidate("one", 'a'), now);
        let mut changed_address = candidate("one", 'a');
        changed_address.address = "192.0.2.2:49379".parse().unwrap();
        state.observe(changed_address, now + Duration::from_millis(300));
        state.observe(candidate("two", 'a'), now + Duration::from_millis(300));
        assert!(!state.selection_ready(now + Duration::from_millis(349)));
        assert!(state.selection_ready(now + COALESCE));
        let rows = state.candidates();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].address.to_string(), "192.0.2.2:49379");
    }
    #[test]
    fn active_and_draining_states_ignore_new_observations() {
        for state in [State::Active(candidate("one", 'a').into()), State::Draining] {
            let mut listener = Listener::new(state);
            listener.observe(candidate("two", 'b'), Instant::now());
            assert!(listener.candidates().is_empty());
            assert!(listener.suppressed.is_empty());
        }
    }
    #[test]
    fn recovery_has_three_fresh_attempts_and_keeps_the_exact_identity() {
        let now = Instant::now();
        let selected = candidate("one", 'a');
        let mut state = Listener::new(State::Active(selected.clone().into()));
        assert!(state.ended(ViewerOutcome::ConnectionLost, now));
        for retries in 1..=3 {
            let State::Recovering {
                target,
                retries: count,
                ..
            } = &mut state.state
            else {
                panic!()
            };
            assert!(matches!(target, Choice::Tailscale(row) if row.host==selected.host));
            *count = retries;
            state.observe(candidate("another", 'b'), now);
            assert_eq!(
                state.ended(
                    ViewerOutcome::ConnectionLost,
                    now + Duration::from_secs(retries.into())
                ),
                retries < 3
            );
        }
        assert!(matches!(state.state, State::Draining));
        state.state = State::Recovering {
            target: selected.into(),
            since: now,
            retries: 0,
        };
        assert!(!state.ended(ViewerOutcome::ConnectionLost, now + policy::RECOVERY_WINDOW));
    }
    #[test]
    fn intentional_remote_fatal_and_uncertain_outcomes_never_recover() {
        for outcome in [
            ViewerOutcome::IntentionalDisconnect,
            ViewerOutcome::RemoteEnded,
            ViewerOutcome::Fatal,
            ViewerOutcome::CleanupUncertain,
        ] {
            let now = Instant::now();
            for current in [
                State::Active(candidate("one", 'a').into()),
                State::Recovering {
                    target: candidate("one", 'a').into(),
                    since: now,
                    retries: 1,
                },
            ] {
                let mut state = Listener::new(current);
                assert!(!state.ended(outcome, now));
                assert!(matches!(state.state, State::Draining));
            }
        }
    }
}

#[cfg(test)]
mod boundary_tests {
    use super::*;

    fn host(node: &str, instance: char) -> Candidate {
        Candidate {
            address: "192.0.2.1:49379".parse().unwrap(),
            name: node.into(),
            host: HostIdentity {
                node: node.into(),
                instance: instance.to_string().repeat(64).parse().unwrap(),
            },
        }
    }
    fn complete(listener: &mut Listener, node: &str, available: Option<Candidate>) {
        listener.complete(
            ProbeCompletion {
                node: node.into(),
                available,
                is_refused: false,
            },
            Instant::now(),
        );
    }
    fn baseline() -> Listener {
        Listener::new(State::Baseline)
    }

    #[test]
    fn startup_nodes_beyond_the_first_batch_keep_their_guard_until_probe_completion() {
        let mut listener = baseline();
        let nodes: Vec<_> = (0..12).map(|id| format!("node{id}")).collect();
        listener.startup.capture(nodes.iter().map(String::as_str));
        for node in nodes.iter().take(4) {
            complete(&mut listener, node, None);
        }
        listener.state = State::Listening;
        complete(&mut listener, "node8", Some(host("node8", 'a')));
        assert!(listener.candidates().is_empty());
        assert!(listener.suppressed.contains(&host("node8", 'a').host));
        complete(&mut listener, "node8", Some(host("node8", 'a')));
        assert!(listener.candidates().is_empty());
        complete(&mut listener, "node8", Some(host("node8", 'b')));
        assert_eq!(listener.candidates().len(), 1);
    }

    #[test]
    fn a_completed_failed_probe_allows_the_users_later_first_host_start() {
        let mut listener = baseline();
        listener.startup.capture(["not_hosting"].into_iter());
        complete(&mut listener, "not_hosting", None);
        listener.state = State::Listening;
        complete(&mut listener, "not_hosting", Some(host("not_hosting", 'a')));
        assert_eq!(listener.candidates().len(), 1);
        assert!(listener.suppressed.is_empty());
    }

    #[test]
    fn inventory_failure_defers_conservative_capture_without_reseeding_later_peers() {
        let mut listener = baseline();
        listener.state = State::Listening;
        assert!(matches!(listener.startup, StartupInventory::Pending));
        listener
            .startup
            .capture(["present_when_inventory_recovers"].into_iter());
        complete(
            &mut listener,
            "present_when_inventory_recovers",
            Some(host("present_when_inventory_recovers", 'a')),
        );
        assert!(listener.candidates().is_empty());
        listener
            .startup
            .capture(["present_when_inventory_recovers", "new_peer"].into_iter());
        complete(&mut listener, "new_peer", Some(host("new_peer", 'b')));
        assert_eq!(listener.candidates().len(), 1);
    }

    #[test]
    fn the_startup_check_ends_once_and_reports_what_it_skipped() {
        let mut listener = baseline();
        complete(&mut listener, "one", Some(host("one", 'a')));
        let ended = listener.end_baseline().unwrap();
        assert!(ended.is_inventory_pending);
        assert_eq!(ended.skipped, 1);
        assert!(listener.end_baseline().is_none());

        let mut listener = baseline();
        listener.capture_inventory(["one"].into_iter());
        let ended = listener.end_baseline().unwrap();
        assert!(!ended.is_inventory_pending);
        assert_eq!(ended.skipped, 0);
    }
}
