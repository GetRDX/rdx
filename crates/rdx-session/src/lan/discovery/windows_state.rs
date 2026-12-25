//! Browse bookkeeping for the Windows DNS-SD backend. It holds no native handles, so its
//! admission, scheduling, and completeness rules are tested on every platform.
#![cfg_attr(not(windows), allow(dead_code))]
use super::{policy, Record, Snapshot};
use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddr},
    time::{Duration, Instant},
};

const MAX_SERVICES: usize = 64;
const MAX_QUERIES: usize = 4;
const QUERY_TIMEOUT: Duration = Duration::from_secs(3);
const REFRESH: Duration = Duration::from_secs(5);
const EXPIRY: Duration = Duration::from_secs(15);
/// Windows reports nothing when no service answers, so a new epoch stays incomplete briefly
/// instead of presenting hosts already on the LAN as newly appeared.
const SETTLE: Duration = Duration::from_secs(1);
const SERVICE_SUFFIX: &str = "._rdx._tcp.local";

/// Extracts the instance label from an advertised service name. Advertisements are untrusted,
/// so anything outside the RDX service type or the macOS label rules is ignored.
pub(super) fn instance_label(name: &str) -> Option<String> {
    let name = name.strip_suffix('.').unwrap_or(name);
    let split = name.len().checked_sub(SERVICE_SUFFIX.len())?;
    if !name.is_char_boundary(split) || !name[split..].eq_ignore_ascii_case(SERVICE_SUFFIX) {
        return None;
    }
    let label = &name[..split];
    (!label.is_empty() && label.len() <= 63 && !label.chars().any(char::is_control))
        .then(|| label.to_owned())
}

fn local_host(host: &str) -> bool {
    let host = host.strip_suffix('.').unwrap_or(host);
    host.len() <= 253
        && host.to_ascii_lowercase().ends_with(".local")
        && !host.chars().any(char::is_control)
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Key {
    pub(super) interface: u32,
    pub(super) name: String,
}

/// What one native resolution reported, copied out of the platform structure.
#[derive(Clone, Debug, Default)]
pub(super) struct Resolution {
    /// Zero when the platform did not report the answering interface.
    pub(super) interface: u32,
    pub(super) instance: String,
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) ip: Option<Ipv4Addr>,
    pub(super) txt: Vec<Vec<u8>>,
}

struct Resolved {
    route: SocketAddr,
    hint: Option<String>,
    expires: Instant,
}
struct Entry {
    id: u64,
    generation: u64,
    next: Instant,
    result: Option<Resolved>,
    settled: bool,
    /// When the name was browsed or last resolved to an admitted route.
    seen: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Query {
    pub(super) key: Key,
    pub(super) id: u64,
    pub(super) generation: u64,
    pub(super) deadline: Instant,
}

pub(super) struct Epoch {
    entries: BTreeMap<Key, Entry>,
    next_id: u64,
    next_generation: u64,
    started: Instant,
    overflow: bool,
}

impl Epoch {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            entries: BTreeMap::new(),
            next_id: 0,
            next_generation: 0,
            started: now,
            overflow: false,
        }
    }
    /// Begins a new native browse. Identities keep counting so a record from an earlier epoch
    /// can never be mistaken for a later one.
    pub(super) fn restart(&mut self, now: Instant) {
        self.entries.clear();
        self.started = now;
        self.overflow = false;
    }
    /// Records that the native layer dropped or could not deliver events.
    pub(super) fn degrade(&mut self) {
        self.overflow = true;
    }
    pub(super) fn browse(&mut self, key: Key, add: bool, now: Instant) {
        if !add {
            self.entries.remove(&key);
            return;
        }
        if self.entries.contains_key(&key) {
            return;
        }
        if self.entries.len() >= MAX_SERVICES {
            self.prune(now);
        }
        if self.entries.len() >= MAX_SERVICES {
            self.overflow = true;
            return;
        }
        let Some(id) = self.next_id.checked_add(1) else {
            self.overflow = true;
            return;
        };
        self.next_id = id;
        self.entries.insert(
            key,
            Entry {
                id,
                generation: 0,
                next: now,
                result: None,
                settled: false,
                seen: now,
            },
        );
    }
    /// Makes room at capacity by forgetting names that have not resolved to an admitted route
    /// for a full expiry period. Windows reports a departure only through a goodbye, so hosts
    /// that vanish without one would otherwise fill the capacity. Below capacity such names
    /// stay, because a pruned live host may not be browsed again until its record expires.
    fn prune(&mut self, now: Instant) {
        self.entries.retain(|_, entry| {
            !entry.settled || entry.result.is_some() || now < entry.seen + EXPIRY
        });
    }
    /// Starts the next due resolution, oldest first, so stale entries cannot starve new ones.
    pub(super) fn begin(&mut self, active: &[Query], now: Instant) -> Option<Query> {
        if active.len() >= MAX_QUERIES {
            return None;
        }
        let key = self
            .entries
            .iter()
            .filter(|(key, entry)| entry.next <= now && !active.iter().any(|q| &q.key == *key))
            .min_by_key(|(_, entry)| (entry.next, entry.id))
            .map(|(key, _)| key.clone())?;
        let Some(generation) = self.next_generation.checked_add(1) else {
            self.overflow = true;
            return None;
        };
        self.next_generation = generation;
        let entry = self.entries.get_mut(&key)?;
        entry.generation = generation;
        entry.next = now + REFRESH;
        Some(Query {
            key,
            id: entry.id,
            generation,
            deadline: now + QUERY_TIMEOUT,
        })
    }
    /// Applies a finished, failed (`None`), or timed-out resolution. Answers that do not match
    /// the browsed scope fail closed; stale generations are ignored.
    pub(super) fn finish(
        &mut self,
        query: &Query,
        resolution: Option<Resolution>,
        eligible: impl Fn(u32, Ipv4Addr) -> bool,
        now: Instant,
    ) {
        let Some(entry) = self
            .entries
            .get_mut(&query.key)
            .filter(|e| e.id == query.id && e.generation == query.generation)
        else {
            return;
        };
        entry.settled = true;
        entry.result = resolution.and_then(|r| admit(&query.key, r, &eligible, now));
        if entry.result.is_some() {
            entry.seen = now;
        }
    }
    pub(super) fn snapshot(
        &mut self,
        now: Instant,
        eligible: impl Fn(u32, Ipv4Addr) -> bool,
    ) -> Snapshot {
        let mut records = Vec::new();
        for (key, entry) in &mut self.entries {
            if entry.result.as_ref().is_some_and(|r| {
                r.expires <= now
                    || !matches!(r.route.ip(), std::net::IpAddr::V4(ip) if eligible(key.interface, ip))
            }) {
                entry.result = None;
            }
            if let Some(result) = &entry.result {
                records.push(Record {
                    id: entry.id,
                    generation: entry.generation,
                    name: key.name.clone(),
                    routes: vec![result.route],
                    key_hint: result.hint.clone(),
                });
            }
        }
        records.sort_by_key(|record| record.id);
        Snapshot {
            records,
            partial: self.overflow
                || now < self.started + SETTLE
                || self.entries.values().any(|entry| !entry.settled),
            error: None,
        }
    }
}

fn admit(
    key: &Key,
    resolution: Resolution,
    eligible: &impl Fn(u32, Ipv4Addr) -> bool,
    now: Instant,
) -> Option<Resolved> {
    if (resolution.interface != 0 && resolution.interface != key.interface)
        || instance_label(&resolution.instance).as_deref() != Some(key.name.as_str())
        || !local_host(&resolution.host)
        || resolution.port != crate::PUBLIC_PORT
    {
        return None;
    }
    let ip = resolution.ip.filter(|ip| eligible(key.interface, *ip))?;
    let hint = policy::parse_txt_fields(&resolution.txt)?;
    Some(Resolved {
        route: SocketAddr::new(ip.into(), crate::PUBLIC_PORT),
        hint,
        expires: now + EXPIRY,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAN: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 40);

    fn key(name: &str) -> Key {
        Key {
            interface: 7,
            name: name.into(),
        }
    }
    fn only_lan(interface: u32, ip: Ipv4Addr) -> bool {
        interface == 7 && ip == LAN
    }
    fn resolution(name: &str) -> Resolution {
        Resolution {
            interface: 7,
            instance: format!("{name}._rdx._tcp.local"),
            host: "fixture.local".into(),
            port: crate::PUBLIC_PORT,
            ip: Some(LAN),
            txt: vec![
                b"v=1".to_vec(),
                format!("key={}", "a".repeat(64)).into_bytes(),
            ],
        }
    }
    fn resolved_epoch(now: Instant) -> (Epoch, Query) {
        let mut epoch = Epoch::new(now);
        epoch.browse(key("fixture"), true, now);
        let query = epoch.begin(&[], now).unwrap();
        (epoch, query)
    }

    #[test]
    fn instance_labels_require_the_rdx_service_type_and_label_rules() {
        assert_eq!(
            instance_label("Fixture Host._rdx._tcp.local").as_deref(),
            Some("Fixture Host")
        );
        assert_eq!(
            instance_label("fixture._RDX._TCP.LOCAL.").as_deref(),
            Some("fixture")
        );
        for name in [
            "fixture._other._tcp.local",
            "._rdx._tcp.local",
            "_rdx._tcp.local",
            "fixture\n._rdx._tcp.local",
            "fixture._rdx._tcp.example.invalid",
        ] {
            assert_eq!(instance_label(name), None, "{name}");
        }
        assert_eq!(
            instance_label(&format!("{}._rdx._tcp.local", "x".repeat(64))),
            None
        );
        assert!(instance_label(&format!("{}._rdx._tcp.local", "x".repeat(63))).is_some());
        assert_eq!(instance_label("é._rdx._tcp.loca"), None);
    }

    #[test]
    fn resolved_routes_carry_the_key_hint_and_the_browsed_scope() {
        let now = Instant::now();
        let (mut epoch, query) = resolved_epoch(now);
        epoch.finish(&query, Some(resolution("fixture")), only_lan, now);
        let snapshot = epoch.snapshot(now + SETTLE, only_lan);
        assert!(!snapshot.partial);
        assert_eq!(snapshot.records.len(), 1);
        let record = &snapshot.records[0];
        assert_eq!(record.name, "fixture");
        assert_eq!(
            record.routes,
            vec![SocketAddr::new(LAN.into(), crate::PUBLIC_PORT)]
        );
        assert_eq!(record.key_hint, Some("a".repeat(64)));
    }

    #[test]
    fn mismatched_or_unsafe_answers_never_become_routes() {
        let cases: [fn(&mut Resolution); 8] = [
            |r| r.interface = 8,
            |r| r.instance = "other._rdx._tcp.local".into(),
            |r| r.host = "fixture.example.invalid".into(),
            |r| r.port = crate::PUBLIC_PORT + 1,
            |r| r.ip = None,
            |r| r.ip = Some(Ipv4Addr::new(192, 0, 2, 41)),
            |r| r.txt = vec![b"v=2".to_vec()],
            |r| r.txt.push(vec![b'x'; 256]),
        ];
        for mutate in cases {
            let now = Instant::now();
            let (mut epoch, query) = resolved_epoch(now);
            let mut answer = resolution("fixture");
            mutate(&mut answer);
            epoch.finish(&query, Some(answer), only_lan, now);
            let snapshot = epoch.snapshot(now + SETTLE, only_lan);
            assert!(snapshot.records.is_empty());
            assert!(!snapshot.partial, "a settled rejection is complete");
        }
    }

    #[test]
    fn unreported_interface_is_scoped_by_the_browse() {
        let now = Instant::now();
        let (mut epoch, query) = resolved_epoch(now);
        let mut answer = resolution("fixture");
        answer.interface = 0;
        epoch.finish(&query, Some(answer), only_lan, now);
        assert_eq!(epoch.snapshot(now, only_lan).records.len(), 1);
    }

    #[test]
    fn completeness_waits_for_settling_and_first_resolutions() {
        let now = Instant::now();
        let mut epoch = Epoch::new(now);
        assert!(epoch.snapshot(now, only_lan).partial);
        assert!(!epoch.snapshot(now + SETTLE, only_lan).partial);
        epoch.browse(key("fixture"), true, now);
        assert!(epoch.snapshot(now + SETTLE, only_lan).partial);
        let query = epoch.begin(&[], now).unwrap();
        epoch.finish(&query, None, only_lan, now);
        assert!(!epoch.snapshot(now + SETTLE, only_lan).partial);
    }

    #[test]
    fn stale_generations_and_removed_entries_are_ignored() {
        let now = Instant::now();
        let (mut epoch, stale) = resolved_epoch(now);
        let current = epoch.begin(&[], now + REFRESH).unwrap();
        epoch.finish(&stale, Some(resolution("fixture")), only_lan, now);
        assert!(epoch.snapshot(now, only_lan).records.is_empty());
        epoch.finish(&current, Some(resolution("fixture")), only_lan, now);
        assert_eq!(epoch.snapshot(now, only_lan).records.len(), 1);
        epoch.browse(key("fixture"), false, now);
        assert!(epoch.snapshot(now, only_lan).records.is_empty());
        epoch.browse(key("fixture"), true, now);
        let fresh = epoch.begin(&[], now).unwrap();
        assert_ne!(fresh.id, current.id);
        epoch.finish(&current, Some(resolution("fixture")), only_lan, now);
        assert!(epoch.snapshot(now, only_lan).records.is_empty());
    }

    #[test]
    fn routes_expire_and_follow_interface_eligibility() {
        let now = Instant::now();
        let (mut epoch, query) = resolved_epoch(now);
        epoch.finish(&query, Some(resolution("fixture")), only_lan, now);
        assert!(epoch.snapshot(now, |_, _| false).records.is_empty());
        let (mut epoch, query) = resolved_epoch(now);
        epoch.finish(&query, Some(resolution("fixture")), only_lan, now);
        assert!(epoch.snapshot(now + EXPIRY, only_lan).records.is_empty());
    }

    #[test]
    fn scheduling_is_bounded_fair_and_capacity_degrades() {
        let now = Instant::now();
        let mut epoch = Epoch::new(now);
        for id in 0..MAX_SERVICES + 1 {
            epoch.browse(key(&format!("fixture-{id}")), true, now);
        }
        assert!(epoch.snapshot(now + SETTLE, only_lan).partial);
        let mut active = Vec::new();
        while let Some(query) = epoch.begin(&active, now) {
            active.push(query);
        }
        assert_eq!(active.len(), MAX_QUERIES);
        let ids: Vec<_> = active.iter().map(|q| q.id).collect();
        assert_eq!(ids, vec![1, 2, 3, 4]);
        for query in active.drain(..) {
            epoch.finish(&query, None, only_lan, now);
        }
        let next = epoch.begin(&active, now).unwrap();
        assert_eq!(next.id, 5);
        assert!(epoch.begin(&[], now + REFRESH).is_some());
    }

    #[test]
    fn identities_do_not_repeat_between_epochs() {
        let now = Instant::now();
        let (mut epoch, first) = resolved_epoch(now);
        epoch.degrade();
        epoch.restart(now);
        assert!(!epoch.snapshot(now + SETTLE, only_lan).partial);
        epoch.browse(key("fixture"), true, now);
        let second = epoch.begin(&[], now).unwrap();
        assert_ne!(second.id, first.id);
        assert_ne!(second.generation, first.generation);
        epoch.finish(&first, Some(resolution("fixture")), only_lan, now);
        assert!(epoch.snapshot(now, only_lan).records.is_empty());
    }

    #[test]
    fn overflow_marks_snapshot_partial_without_dropping_valid_records() {
        let now = Instant::now();
        let (mut epoch, query) = resolved_epoch(now);
        epoch.finish(&query, Some(resolution("fixture")), only_lan, now);
        for id in 0..=MAX_SERVICES {
            epoch.browse(key(&format!("burst-{id}")), true, now);
        }
        let snapshot = epoch.snapshot(now + SETTLE, only_lan);
        assert!(
            snapshot.partial,
            "dropped excess services must mark partial"
        );
        assert_eq!(
            snapshot.records.len(),
            1,
            "already-discovered valid records must not be wiped on overflow"
        );
        assert_eq!(snapshot.records[0].name, "fixture");
        let later = now + Duration::from_secs(3600);
        epoch.restart(later);
        epoch.browse(key("fixture"), true, later);
        let query = epoch.begin(&[], later).unwrap();
        epoch.finish(&query, Some(resolution("fixture")), only_lan, later);
        let snapshot = epoch.snapshot(later + SETTLE, only_lan);
        assert_eq!(snapshot.records.len(), 1);
        assert!(!snapshot.partial);
    }

    #[test]
    fn names_that_stop_resolving_are_pruned_and_make_room() {
        let now = Instant::now();
        let mut epoch = Epoch::new(now);
        for id in 0..MAX_SERVICES {
            epoch.browse(key(&format!("gone-{id}")), true, now);
        }
        let mut at = now;
        while at < now + EXPIRY {
            while let Some(query) = epoch.begin(&[], at) {
                epoch.finish(&query, None, only_lan, at);
            }
            at += REFRESH;
        }
        epoch.browse(key("fixture"), true, at);
        let query = epoch.begin(&[], at).unwrap();
        epoch.finish(&query, Some(resolution("fixture")), only_lan, at);
        let snapshot = epoch.snapshot(at, only_lan);
        assert_eq!(snapshot.records.len(), 1);
        assert!(!snapshot.partial, "dead names must not exhaust capacity");
        assert!(
            epoch.begin(&[], at).is_none(),
            "pruned names are not resolved"
        );
    }

    #[test]
    fn hosts_that_stop_resolving_briefly_return_below_capacity() {
        let now = Instant::now();
        let (mut epoch, query) = resolved_epoch(now);
        epoch.finish(&query, Some(resolution("fixture")), only_lan, now);
        let mut at = now + REFRESH;
        while at <= now + EXPIRY + REFRESH {
            let query = epoch
                .begin(&[], at)
                .expect("the name stays in the rotation");
            epoch.finish(&query, None, only_lan, at);
            assert!(epoch.snapshot(at, only_lan).records.is_empty());
            at += REFRESH;
        }
        let query = epoch
            .begin(&[], at)
            .expect("the name stays in the rotation");
        epoch.finish(&query, Some(resolution("fixture")), only_lan, at);
        assert_eq!(epoch.snapshot(at, only_lan).records.len(), 1);
    }

    #[test]
    fn hosts_that_keep_resolving_are_never_pruned() {
        let now = Instant::now();
        let (mut epoch, mut query) = resolved_epoch(now);
        let mut at = now;
        for _ in 0..10 {
            epoch.finish(&query, Some(resolution("fixture")), only_lan, at);
            at += REFRESH;
            assert_eq!(epoch.snapshot(at, only_lan).records.len(), 1);
            query = epoch.begin(&[], at).unwrap();
        }
    }

    #[test]
    fn duplicate_announcements_keep_one_identity() {
        let now = Instant::now();
        let mut epoch = Epoch::new(now);
        epoch.browse(key("fixture"), true, now);
        epoch.browse(key("fixture"), true, now);
        let first = epoch.begin(&[], now).unwrap();
        assert!(epoch.begin(std::slice::from_ref(&first), now).is_none());
        let other = Key {
            interface: 9,
            name: "fixture".into(),
        };
        epoch.browse(other, true, now);
        assert_eq!(epoch.begin(&[first], now).unwrap().id, 2);
    }
}
