use super::session::{self, Held, Store};
use rdx_control::client_owner::{wire::*, ConnectionId, SelectionId, WatchId};
use rdx_control::HostInstance;
use rdx_session::{
    lan::{
        discovery::{Browser, LocalNetwork, LocalNetworkWatch, Record, Snapshot},
        ExperimentalLanHelper, PendingHandle, SavedPairing, SavedPairingState,
    },
    AvailabilityTiming,
};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::task::JoinSet;

#[derive(Clone)]
pub(super) struct Baseline {
    pub started: Instant,
    pub causal: Option<(HostInstance, u64)>,
    /// A browse watch lists hosts whenever they began hosting, so it has no timing rule.
    pub is_browse: bool,
}
impl Baseline {
    pub fn permits(
        &self,
        instance: &HostInstance,
        timing: &AvailabilityTiming,
        requested: Instant,
        received: Instant,
    ) -> bool {
        self.is_browse
            || timing.definitely_after(self.started, requested, received)
            || timing.valid
                && timing.available_age_ms.is_some()
                && self.causal.as_ref().is_some_and(|(old, generation)| {
                    old == instance && timing.generation > *generation
                })
    }
}
#[derive(Clone)]
struct Sample {
    route: SocketAddr,
    saved: Option<[u8; 16]>,
    identity: String,
    instance: HostInstance,
    availability: AvailabilityTiming,
    available: bool,
    requested: Instant,
    received: Instant,
}
/// How long a record that gave no answer is listed as silent after the question that found
/// it so. A question that goes unanswered takes its four seconds and the next is asked three
/// seconds later, so a shorter time would take the row away between two of them.
const SILENT_FRESH: Duration = Duration::from_secs(10);
/// How long one probe has for everything it asks.
const PROBE: Duration = Duration::from_secs(4);
/// The most saved pairings the host behind one record is asked as in one probe.
const MAX_ASKED: usize = 4;
/// The most rows a snapshot carries: a terminal refuses one with more.
const MAX_ROWS: usize = 32;
/// A record whose host gave no answer that lists it: not as the saved pairing the record
/// matches, and not to the question an unpaired host is asked.
#[derive(Clone, Copy)]
struct Silent {
    /// The saved pairing the record matches: it stands at the address that pairing was last
    /// joined at, or announces its key. None for a record that matches none.
    saved: Option<[u8; 16]>,
    found: Instant,
}
/// What asking the host behind a record came to.
enum Probed {
    Answered(Sample),
    /// It gave no answer; `Silent::saved` says which saved pairing it did not answer as.
    Silent(Option<[u8; 16]>),
    /// It was asked nothing, because the saved pairings could not be read: nothing says
    /// whether it is the host of one of them, and such a host is never asked as an unpaired
    /// one. No list is whole until a question to it ends otherwise.
    Undecided,
    /// Nothing is said of it: it is this computer's own host, or it is announced at no
    /// address on a network of this computer.
    Nothing,
}
/// What a silent row stands for, which keeps its selection the same from one snapshot to the
/// next: a saved pairing, however many records match it, or a host that matches none, however
/// many records announce it.
#[derive(Clone, PartialEq, Eq, Hash)]
enum SilentKey {
    Pairing([u8; 16]),
    /// By the name and the addresses it is announced with. A viewer on two interfaces of one
    /// network hears of one host on each, as two records that differ in nothing else.
    Unpaired(String, Vec<SocketAddr>),
}
impl SilentKey {
    fn unpaired(record: &Record) -> Self {
        let mut routes = record.routes.clone();
        routes.sort_unstable();
        Self::Unpaired(record.name.clone(), routes)
    }
    fn pairing(&self) -> Option<[u8; 16]> {
        match self {
            Self::Pairing(saved) => Some(*saved),
            Self::Unpaired(..) => None,
        }
    }
}
/// The records whose hosts are announced and gave no answer, each with what its row stands
/// for: one for each saved pairing that no record answered as, and one for each host that
/// matches no pairing and that no record of its name and addresses answered for. What several
/// records stand for is named by the first of them. Those that stand for a pairing come
/// first: they are kept when not all have room.
fn silent_hosts(entries: &HashMap<u64, Entry>, now: Instant) -> Vec<(u64, SilentKey)> {
    let answered: HashSet<SilentKey> = entries.values().flat_map(Entry::answered_for).collect();
    let mut listed: Vec<(u64, SilentKey)> = entries
        .iter()
        .filter_map(|(id, entry)| Some((*id, entry.silent_key(now)?)))
        .filter(|(_, key)| !answered.contains(key))
        .collect();
    listed.sort_unstable_by_key(|(id, _)| *id);
    let mut seen = HashSet::new();
    listed.retain(|(_, key)| seen.insert(key.clone()));
    listed.sort_by_key(|(_, key)| key.pairing().is_none());
    listed
}
struct Entry {
    record: Record,
    generation: u64,
    sample: Option<Sample>,
    /// The host gave no answer the last time it was asked. Never set beside `sample`.
    silent: Option<Silent>,
    /// The saved pairings could not be read the last time the host was to be asked
    /// (`Probed::Undecided`). Never set beside `sample` or `silent`.
    is_undecided: bool,
    probing: bool,
    /// The probe in flight was sent before a session with this host ended, so its answer is
    /// out of date and the host is asked again as soon as it lands.
    should_recheck: bool,
    next: Instant,
}
impl Entry {
    /// Whether the host is to be asked now: its last answer is old enough and no question
    /// to it is on its way.
    fn is_due(&self, now: Instant) -> bool {
        !self.probing && now >= self.next
    }
    fn finish_probe(&mut self, probed: Probed, now: Instant) {
        let wait = if self.should_recheck {
            Duration::ZERO
        } else {
            Duration::from_secs(3)
        };
        self.probing = false;
        self.should_recheck = false;
        self.next = now + wait;
        (self.sample, self.silent, self.is_undecided) = match probed {
            Probed::Answered(sample) => (Some(sample), None, false),
            Probed::Silent(saved) => (None, Some(Silent { saved, found: now }), false),
            Probed::Undecided => (None, None, true),
            Probed::Nothing => (None, None, false),
        };
    }
    /// What a silent row of this record stands for at `now`, while it is to be listed as one.
    fn silent_key(&self, now: Instant) -> Option<SilentKey> {
        let silent = self.silent?;
        let is_fresh = now.saturating_duration_since(silent.found) <= SILENT_FRESH;
        let unpaired = || SilentKey::unpaired(&self.record);
        is_fresh.then(|| silent.saved.map_or_else(unpaired, SilentKey::Pairing))
    }
    /// What no silent row stands for while this record's host answers: the saved pairing it
    /// answers as, and the host of its name and addresses, which has replied whatever it
    /// answered as.
    fn answered_for(&self) -> Vec<SilentKey> {
        let Some(sample) = &self.sample else {
            return Vec::new();
        };
        let paired = sample.saved.map(SilentKey::Pairing);
        let announced = SilentKey::unpaired(&self.record);
        paired.into_iter().chain([announced]).collect()
    }
}
struct Selection {
    entry: u64,
    generation: u64,
    sample: Sample,
    baseline: Baseline,
}
struct Lease {
    id: WatchId,
    started: Instant,
    expires: Instant,
    selections: HashMap<SelectionId, Selection>,
    suppressed: HashSet<(String, HostInstance)>,
    unavailable: HashMap<(String, HostInstance), u64>,
    next_prompt: Instant,
    degraded: bool,
    /// This lease hit its own 64-entry suppression cap; only this lease degrades, never others.
    suppressed_overflow: bool,
    visible: HashSet<SelectionId>,
    /// Lists every available host for as long as it advertises and lets a row be opened again;
    /// a listen lease offers only hosts that became available after it started, each once.
    is_browse: bool,
    /// The terminal asked for an explained list (`ListDetail`). Only such a watch is sent a
    /// cause or a silent row: any other terminal could not read them.
    is_explained: bool,
    /// The terminal asked for a checked list (`ListDetail::Checked`), which is an explained
    /// list as well. Only such a watch is sent what the Local Network check found.
    is_checked: bool,
    /// The selection of each silent row this lease lists.
    silent: HashMap<SilentKey, SelectionId>,
}
impl Lease {
    fn new(id: WatchId, now: Instant, lasts: Duration, is_browse: bool) -> Self {
        Self {
            id,
            started: now,
            expires: now + lasts,
            selections: HashMap::new(),
            suppressed: HashSet::new(),
            unavailable: HashMap::new(),
            next_prompt: now,
            degraded: false,
            suppressed_overflow: false,
            visible: HashSet::new(),
            is_browse,
            is_explained: false,
            is_checked: false,
            silent: HashMap::new(),
        }
    }
    /// The rows of the hosts that are announced and gave no answer, for a browse watch that
    /// asked for an explained list. They say that a computer is there. None of them is in
    /// `selections`, so none can be opened. At most `room` are listed, which is what the
    /// hosts that answered leave of a snapshot: any device can announce a record that
    /// answers nothing, and rows that only say so must neither crowd out nor withhold the
    /// rows that can be opened.
    fn silent_rows(
        &mut self,
        entries: &HashMap<u64, Entry>,
        room: usize,
        now: Instant,
    ) -> Result<Vec<DiscoveryRow>, ErrorCode> {
        if !(self.is_browse && self.is_explained) {
            return Ok(Vec::new());
        }
        let mut listed = silent_hosts(entries, now);
        listed.truncate(room);
        self.silent
            .retain(|key, _| listed.iter().any(|(_, listed)| listed == key));
        let mut rows = Vec::new();
        for (id, key) in listed {
            let selection = match self.silent.get(&key) {
                Some(selection) => *selection,
                None => SelectionId::new().map_err(|_| ErrorCode::Internal)?,
            };
            rows.push(DiscoveryRow {
                selection,
                name: entries[&id].record.name.clone(),
                trust: DiscoveryTrust::Silent,
                saved: key.pairing(),
            });
            self.silent.insert(key, selection);
        }
        Ok(rows)
    }
    /// A browse lease lives as long as its terminal, so a selection whose host has since
    /// restarted or been paired is dropped here; otherwise each such change would leave one
    /// behind until the selection cap emptied the list for good.
    fn prune(&mut self, entries: &HashMap<u64, Entry>) {
        let is_browse = self.is_browse;
        self.selections.retain(|_, selection| {
            let Some(entry) = entries.get(&selection.entry) else {
                return false;
            };
            let is_current = entry.sample.as_ref().is_none_or(|sample| {
                sample.instance == selection.sample.instance
                    && sample.saved == selection.sample.saved
            });
            entry.generation == selection.generation && (!is_browse || is_current)
        });
    }
    /// Remembers that an authenticated host was seen unavailable after the watch began, so its
    /// later availability counts as a transition. False when there is no room to remember it.
    fn note_unavailable(&mut self, sample: &Sample, identity: &(String, HostInstance)) -> bool {
        if sample.saved.is_none() || sample.requested < self.started {
            return true;
        }
        if self.unavailable.len() >= 64 && !self.unavailable.contains_key(identity) {
            return false;
        }
        self.unavailable
            .insert(identity.clone(), sample.availability.generation);
        true
    }
    /// The baseline a sample is listed under, or None while this lease does not offer it.
    fn admit(
        &mut self,
        sample: &Sample,
        identity: &(String, HostInstance),
        now: Instant,
        partial: &mut bool,
    ) -> Option<Baseline> {
        if self.is_browse {
            return sample.available.then_some(Baseline {
                started: self.started,
                causal: None,
                is_browse: true,
            });
        }
        if !sample.available {
            *partial |= !self.note_unavailable(sample, identity);
            return None;
        }
        let baseline = Baseline {
            started: self.started,
            causal: self
                .unavailable
                .get(identity)
                .map(|generation| (sample.instance.clone(), *generation)),
            is_browse: false,
        };
        let is_permitted = baseline.permits(
            &sample.instance,
            &sample.availability,
            sample.requested,
            sample.received,
        );
        let is_prompt_spaced = sample.saved.is_none() && now < self.next_prompt;
        (is_permitted && !is_prompt_spaced).then_some(baseline)
    }
}
#[derive(Default)]
pub(super) struct Discovery {
    browser: Option<Browser>,
    entries: HashMap<u64, Entry>,
    leases: HashMap<ConnectionId, Lease>,
    probes: JoinSet<(u64, u64, Probed)>,
    partial: bool,
    native_partial: bool,
    /// The system refuses the browse: it does not let the viewer use the local network.
    is_denied: bool,
    generation: u64,
    /// Whether macOS lets this viewer use the local network, by its own check. It outlives
    /// the browser, so a terminal that starts a watch again starts no second check.
    local_network: LocalNetworkWatch,
    /// What `local_network` knew at the last tick.
    checked: Option<LocalNetwork>,
}

/// The wire's name for what the Local Network check found.
fn answer(checked: LocalNetwork) -> LocalNetworkAnswer {
    match checked {
        LocalNetwork::Allowed => LocalNetworkAnswer::Allowed,
        LocalNetwork::Denied => LocalNetworkAnswer::Denied,
        LocalNetwork::Unanswered => LocalNetworkAnswer::Unanswered,
    }
}
impl Discovery {
    pub fn active(&self, connection: ConnectionId) -> bool {
        self.leases.contains_key(&connection)
    }
    pub fn start(
        &mut self,
        connection: ConnectionId,
        mode: Option<DiscoveryMode>,
        list: Option<ListDetail>,
        now: Instant,
    ) -> Result<WatchId, ErrorCode> {
        let is_browse = mode == Some(DiscoveryMode::Browse);
        let is_checked = list == Some(ListDetail::Checked);
        let is_explained = is_checked || list == Some(ListDetail::Explained);
        if let Some(lease) = self.leases.get_mut(&connection) {
            if lease.is_browse != is_browse
                || lease.is_explained != is_explained
                || lease.is_checked != is_checked
            {
                return Err(ErrorCode::InvalidRequest);
            }
            lease.expires = now + Duration::from_secs(5);
            return Ok(lease.id);
        }
        if self.leases.len() >= 4 {
            return Err(ErrorCode::Busy);
        }
        if self.browser.is_none() {
            self.browser = Some(Browser::start().map_err(|_| ErrorCode::Unavailable)?);
        }
        let id = WatchId::new().map_err(|_| ErrorCode::Internal)?;
        let mut lease = Lease::new(id, now, Duration::from_secs(5), is_browse);
        lease.is_explained = is_explained;
        lease.is_checked = is_checked;
        self.leases.insert(connection, lease);
        // Only a terminal that can be told what the check found has it made: it announces
        // something on the network, and nothing else would read its answer.
        if is_checked {
            self.local_network.begin();
        }
        Ok(id)
    }
    /// A watch for `connection` as `start` leaves it for a terminal that asked for no
    /// explained list, without the network browser `start` would begin.
    #[cfg(test)]
    pub fn watch_for_test(
        &mut self,
        connection: ConnectionId,
        is_browse: bool,
        now: Instant,
    ) -> WatchId {
        let id = WatchId::new().unwrap();
        let lease = Lease::new(id, now, Duration::from_secs(120), is_browse);
        self.leases.insert(connection, lease);
        id
    }
    pub fn stop(&mut self, connection: ConnectionId, watch: WatchId) -> Result<(), ErrorCode> {
        if self
            .leases
            .get(&connection)
            .is_none_or(|lease| lease.id != watch)
        {
            return Err(ErrorCode::InvalidRequest);
        }
        self.remove(connection);
        Ok(())
    }
    pub fn remove(&mut self, connection: ConnectionId) {
        self.leases.remove(&connection);
        if self.leases.is_empty() {
            self.browser.take();
            self.entries.clear();
            self.probes.abort_all();
            self.partial = false;
            // What the browser said last is not what the next one will say.
            self.native_partial = false;
            self.is_denied = false;
        }
    }
    pub fn expire(&mut self, now: Instant) -> Vec<ConnectionId> {
        let expired: Vec<_> = self
            .leases
            .iter()
            .filter_map(|(connection, lease)| (lease.expires <= now).then_some(*connection))
            .collect();
        for connection in &expired {
            self.remove(*connection);
        }
        expired
    }
    pub fn tick(&mut self, helper: &Store) {
        let Some(browser) = &self.browser else {
            return;
        };
        let now = Instant::now();
        let snapshot = browser.snapshot();
        self.native_partial = snapshot.partial;
        self.is_denied = snapshot.is_denied();
        self.note_local_network(&snapshot);
        self.entries
            .retain(|id, _| snapshot.records.iter().any(|record| record.id == *id));
        for record in snapshot.records {
            let changed = self.entries.get(&record.id).is_none_or(|entry| {
                entry.record.routes != record.routes
                    || entry.record.key_hint != record.key_hint
                    || entry.record.name != record.name
            });
            if changed {
                self.generation = self.generation.saturating_add(1);
                if self.generation == u64::MAX {
                    self.partial = true;
                    return;
                }
                self.entries.insert(
                    record.id,
                    Entry {
                        record,
                        generation: self.generation,
                        sample: None,
                        silent: None,
                        is_undecided: false,
                        probing: false,
                        should_recheck: false,
                        next: now,
                    },
                );
            }
        }
        self.collect_probes(now);
        // The interfaces are read only when a host is about to be asked, not at every tick.
        if self.entries.values().any(|entry| entry.is_due(now)) {
            self.ask_due(helper, &rdx_session::lan::discovery::own_addresses(), now);
        }
    }
    /// Keeps what is known of the Local Network check, with what the browser just said, and
    /// checks again for a list that came back whole and empty, where a terminal will be told.
    fn note_local_network(&mut self, snapshot: &Snapshot) {
        let is_asked = self.leases.values().any(|lease| lease.is_checked);
        if is_asked && !snapshot.partial && snapshot.records.is_empty() {
            self.local_network.found_nothing();
        }
        self.checked = self.local_network.answer(Some(snapshot));
    }
    /// Takes what the questions that have ended came to. One that was called off because the
    /// last watch ended failed at nothing: it is read here only once another watch has
    /// begun, and says nothing of that watch's list. One that broke off by itself leaves
    /// the list incomplete, since nothing says what it was about to answer.
    fn collect_probes(&mut self, now: Instant) {
        while let Some(result) = self.probes.try_join_next() {
            match result {
                Ok((id, generation, probed)) => {
                    let entry = self.entries.get_mut(&id);
                    if let Some(entry) = entry.filter(|entry| entry.generation == generation) {
                        entry.finish_probe(probed, now);
                    }
                }
                Err(error) if error.is_cancelled() => {}
                Err(_) => self.partial = true,
            }
        }
    }
    /// Asks the hosts that are due, the longest-waiting first, as many as may be asked at
    /// once. The host of the computer this viewer runs on (`is_this_computer`, by `own`, this
    /// computer's addresses) is asked nothing. It keeps no answer, so it is a row of no
    /// watch: neither listed by a browse watch nor offered by a listen watch.
    fn ask_due(&mut self, helper: &Store, own: &[IpAddr], now: Instant) {
        let mut due: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.is_due(now))
            .map(|(id, entry)| (*id, entry.next))
            .collect();
        due.sort_by_key(|(id, next)| (*next, *id));
        for (id, _) in due {
            let entry = self.entries.get_mut(&id).unwrap();
            if is_this_computer(&entry.record, own) {
                entry.finish_probe(Probed::Nothing, now);
                continue;
            }
            if self.probes.len() >= 4 {
                break;
            }
            entry.probing = true;
            let generation = entry.generation;
            let record = entry.record.clone();
            let helper = helper.clone();
            self.probes
                .spawn(async move { (id, generation, probe(helper, record).await) });
        }
    }
    /// A session with the host at `route` just ended, so what that host said while it was in
    /// use is out of date. It is asked again at the next tick, not up to three seconds later,
    /// which is how soon a browse watch lists it again. An answer still on its way was given
    /// during the session, so it does not count as the new one.
    pub fn recheck(&mut self, route: SocketAddr, now: Instant) {
        let at_route = |entry: &&mut Entry| entry.record.routes.contains(&route);
        for entry in self.entries.values_mut().filter(at_route) {
            entry.should_recheck = entry.probing;
            entry.next = now;
        }
    }
    pub fn snapshot(
        &mut self,
        connection: ConnectionId,
        watch: WatchId,
        now: Instant,
    ) -> Result<TerminalEvent, ErrorCode> {
        let lease = self
            .leases
            .get_mut(&connection)
            .filter(|lease| lease.id == watch && lease.expires > now)
            .ok_or(ErrorCode::Expired)?;
        lease.expires = now + Duration::from_secs(5);
        lease.prune(&self.entries);
        let mut rows = Vec::new();
        // A record that could not be asked may be the host of a saved pairing or any other:
        // the list is not whole without it, until a question to it ends otherwise.
        let is_undecided = self.entries.values().any(|entry| entry.is_undecided);
        let mut partial =
            self.partial || self.native_partial || is_undecided || lease.suppressed_overflow;
        let mut identities = HashSet::new();
        for (id, entry) in &self.entries {
            let Some(sample) = &entry.sample else {
                continue;
            };
            if now.saturating_duration_since(sample.received) > Duration::from_secs(6) {
                continue;
            }
            let identity = (sample.identity.clone(), sample.instance.clone());
            if lease.suppressed.contains(&identity) {
                continue;
            }
            let Some(baseline) = lease.admit(sample, &identity, now, &mut partial) else {
                continue;
            };
            if !identities.insert(identity) {
                continue;
            }
            if rows.len() >= MAX_ROWS {
                partial = true;
                break;
            }
            let existing = lease.selections.iter_mut().find(|(_, value)| {
                value.entry == *id
                    && value.generation == entry.generation
                    && value.sample.instance == sample.instance
                    && value.sample.saved == sample.saved
            });
            let selection = if let Some((selection, value)) = existing {
                value.sample = sample.clone();
                value.baseline = baseline;
                *selection
            } else {
                if lease.selections.len() >= 64 {
                    partial = true;
                    break;
                }
                let selection = SelectionId::new().map_err(|_| ErrorCode::Internal)?;
                lease.selections.insert(
                    selection,
                    Selection {
                        entry: *id,
                        generation: entry.generation,
                        sample: sample.clone(),
                        baseline,
                    },
                );
                selection
            };
            rows.push(DiscoveryRow {
                selection,
                name: entry.record.name.clone(),
                trust: if sample.saved.is_some() {
                    DiscoveryTrust::Saved
                } else {
                    DiscoveryTrust::Unverified
                },
                saved: sample.saved.filter(|_| lease.is_browse),
            });
        }
        if partial {
            rows.clear();
            lease.visible.clear();
        } else {
            // Only the rows of hosts that answered can be opened.
            lease.visible = rows.iter().map(|row| row.selection).collect();
            let room = MAX_ROWS - rows.len();
            rows.extend(lease.silent_rows(&self.entries, room, now)?);
        }
        lease.degraded = partial;
        let is_denied = partial && lease.is_explained && self.is_denied;
        let checked = self.checked.filter(|_| lease.is_checked);
        Ok(TerminalEvent::DiscoverySnapshot {
            watch,
            rows,
            partial,
            cause: is_denied.then_some(DiscoveryCause::LocalNetworkDenied),
            local_network: checked.map(answer),
        })
    }
    pub fn select(
        &mut self,
        connection: ConnectionId,
        watch: WatchId,
        selection: SelectionId,
        now: Instant,
    ) -> Result<(Target, Baseline), ErrorCode> {
        if self.partial || self.native_partial {
            return Err(ErrorCode::Unavailable);
        }
        let lease = self
            .leases
            .get_mut(&connection)
            .filter(|lease| lease.id == watch && lease.expires > now)
            .ok_or(ErrorCode::Expired)?;
        if lease.degraded || !lease.visible.contains(&selection) {
            return Err(ErrorCode::Unavailable);
        }
        let selected = lease.selections.get(&selection).ok_or(ErrorCode::Expired)?;
        if lease.suppressed.contains(&(
            selected.sample.identity.clone(),
            selected.sample.instance.clone(),
        )) {
            return Err(ErrorCode::Expired);
        }
        if self.entries.get(&selected.entry).is_none_or(|entry| {
            entry.generation != selected.generation
                || !entry.record.routes.contains(&selected.sample.route)
                || entry.sample.as_ref().is_none_or(|sample| {
                    !sample.available
                        || sample.identity != selected.sample.identity
                        || sample.instance != selected.sample.instance
                        || sample.saved != selected.sample.saved
                })
        }) || now.saturating_duration_since(selected.sample.received) > Duration::from_secs(10)
            || !lease.is_browse && selected.sample.saved.is_none() && now < lease.next_prompt
        {
            return Err(ErrorCode::Expired);
        }
        // A browse row stays listed and can be opened again, to retry a mistyped code or to
        // rejoin; a listen lease offers each hosting run once and spaces unverified prompts.
        if !lease.is_browse {
            let identity = (
                selected.sample.identity.clone(),
                selected.sample.instance.clone(),
            );
            if !lease.suppressed.contains(&identity) {
                if lease.suppressed.len() >= 64 {
                    lease.suppressed_overflow = true;
                    lease.degraded = true;
                    return Err(ErrorCode::Unavailable);
                }
                lease.suppressed.insert(identity);
            }
            if selected.sample.saved.is_none() {
                lease.next_prompt = now + Duration::from_secs(10);
            }
        }
        Ok((
            Target::Lan {
                route: selected.sample.route.to_string(),
                saved: selected.sample.saved,
                expected_instance: Some(selected.sample.instance.clone()),
            },
            selected.baseline.clone(),
        ))
    }
    pub fn authenticated(
        &mut self,
        connection: ConnectionId,
        peer: &rdx_session::PeerIdentity,
        instance: &HostInstance,
    ) {
        let rdx_session::PeerIdentity::Lan(key) = peer else {
            return;
        };
        // Only a listen lease hides a host it was admitted to; a browse row can be rejoined.
        if let Some(lease) = self
            .leases
            .get_mut(&connection)
            .filter(|lease| !lease.is_browse)
        {
            let identity = (
                rdx_session::lan::discovery::key_digest(key.as_bytes()),
                instance.clone(),
            );
            if !lease.suppressed.contains(&identity) {
                if lease.suppressed.len() >= 64 {
                    lease.suppressed_overflow = true;
                    lease.degraded = true;
                    return;
                }
                lease.suppressed.insert(identity);
            }
        }
    }
    pub fn dismiss(
        &mut self,
        connection: ConnectionId,
        watch: WatchId,
        selection: SelectionId,
        now: Instant,
    ) -> Result<(), ErrorCode> {
        let lease = self
            .leases
            .get_mut(&connection)
            .filter(|lease| lease.id == watch && lease.expires > now)
            .ok_or(ErrorCode::Expired)?;
        if let Some(selected) = lease.selections.get(&selection) {
            let identity = (
                selected.sample.identity.clone(),
                selected.sample.instance.clone(),
            );
            if !lease.suppressed.contains(&identity) {
                if lease.suppressed.len() >= 64 {
                    lease.suppressed_overflow = true;
                    lease.degraded = true;
                    return Err(ErrorCode::Unavailable);
                }
                lease.suppressed.insert(identity);
            }
        }
        Ok(())
    }
}
/// Whether a discovered record is the host of the computer this viewer runs on. A viewer
/// offers other computers: opening this one would join the desktop it is shown on. The
/// record is known by where it leads and never by its name, which another computer can
/// announce too: a route at one of this computer's own addresses reaches this computer and
/// nothing else. A computer on Wi-Fi and Ethernet is announced once on each, under another
/// address, and both records lead here. `own` holds this computer's addresses.
fn is_this_computer(record: &Record, own: &[IpAddr]) -> bool {
    let mut routes = record.routes.iter();
    routes.any(|route| own.contains(&route.ip()))
}

/// Whether `record` is taken for the host of the saved pairing `saved`: it stands at the
/// address that pairing was last joined at, or announces its key. Neither is proof, and both
/// go stale, so a match only decides what the host is asked: such a host is asked as that
/// pairing and never as an unpaired one.
fn is_match(record: &Record, saved: &SavedPairing) -> bool {
    let digest = || rdx_session::lan::discovery::key_digest(saved.peer_key());
    saved.state() == SavedPairingState::Approved
        && (record.routes.contains(&saved.route_hint())
            || record
                .key_hint
                .as_ref()
                .is_some_and(|hint| *hint == digest()))
}

/// A saved pairing a record is taken for (`is_match`), as much of it as a probe asks with.
#[derive(Clone)]
struct Match {
    handle: PendingHandle,
    /// What a host that answers as this pairing is known by: the digest of its key.
    identity: String,
}
impl Match {
    fn of(saved: &SavedPairing) -> Self {
        Self {
            handle: saved.handle(),
            identity: rdx_session::lan::discovery::key_digest(saved.peer_key()),
        }
    }
}

/// What a probe does about the host behind a record.
enum Asking {
    /// It asks nothing, and this is what it comes to.
    Nothing(Probed),
    /// It asks at these addresses whether the host answers as one of the saved pairings the
    /// record matches.
    Paired(Vec<SocketAddr>),
    /// It asks at these addresses what any device may ask.
    Unpaired(Vec<SocketAddr>),
}

/// What a probe does about a record announced at `routes` that is taken for the saved
/// pairings `matches`, which are None when the pairings could not be read. `is_eligible`
/// says which addresses lie on a network of this computer, and every one of them is asked:
/// a computer on Wi-Fi and Ethernet can be announced at both addresses in one record and
/// answer at only one. A record that matches a saved pairing is only ever asked as a
/// pairing, and is silent where that is not asked or not answered: a host that stands where
/// a paired one stood is not offered a new pairing from a list. For the same reason nothing
/// at all is asked while the pairings cannot be read.
fn asking(
    matches: Option<&[Match]>,
    routes: &[SocketAddr],
    is_eligible: impl Fn(&SocketAddr) -> bool,
) -> Asking {
    let Some(matches) = matches else {
        return Asking::Nothing(Probed::Undecided);
    };
    let eligible: Vec<SocketAddr> = routes.iter().copied().filter(is_eligible).collect();
    // Not on a network of this computer any more: it is not asked, and so not called silent.
    if eligible.is_empty() {
        return Asking::Nothing(Probed::Nothing);
    }
    let Some(first) = matches.first() else {
        return Asking::Unpaired(eligible);
    };
    // More pairings than are asked in one go: none is, and the record is still listed.
    if matches.len() > MAX_ASKED {
        return Asking::Nothing(Probed::Silent(Some(*first.handle.bytes())));
    }
    Asking::Paired(eligible)
}

/// What the host behind `record` answers now. One that matches a saved pairing is asked as
/// that pairing, at the addresses it is announced at now: where it was saved is only a hint
/// from the last join, and an answer saves the address that gave it.
async fn probe(shared: Store, record: Record) -> Probed {
    let requested = Instant::now();
    let deadline = tokio::time::Instant::now() + PROBE;
    let read = matching(&shared, &record, deadline).await;
    let matches = read.as_ref().map(|(_, matches)| matches.as_slice());
    let is_eligible = |route: &SocketAddr| rdx_session::lan::discovery::eligible_route(*route);
    match (asking(matches, &record.routes, is_eligible), &read) {
        (Asking::Nothing(probed), _) => probed,
        (Asking::Unpaired(routes), _) => {
            let ask = |known_by, route, until| answer_unpaired(known_by, route, until, requested);
            probe_unpaired(&routes, deadline, ask).await
        }
        (Asking::Paired(routes), Some((helper, matches))) => {
            let ask =
                |saved, route, until| answer_as((**helper).clone(), saved, route, until, requested);
            probe_paired(matches, &routes, deadline, ask).await
        }
        // A record is asked as a pairing only when the pairings were read.
        (Asking::Paired(_), None) => Probed::Undecided,
    }
}

/// The saved pairings `record` is taken for, with what asks a host as one of them. None
/// when the pairings could not be read by `deadline`.
async fn matching(
    shared: &Store,
    record: &Record,
    deadline: tokio::time::Instant,
) -> Option<(Held, Vec<Match>)> {
    let helper = session::helper(shared, deadline).await.ok()?;
    let saved = helper.saved_pairings(deadline).await.ok()?;
    let matching = saved.iter().filter(|saved| is_match(record, saved));
    // One more than are asked is enough to know that there are too many.
    let matches = matching.take(MAX_ASKED + 1).map(Match::of).collect();
    Some((helper, matches))
}

/// What the host behind a record answers as one of the saved pairings `matches`, which
/// `ask` asks it at one of `routes` until a given time: the first answer, and silent as the
/// first of the pairings when there is none. Each address has an equal share of the time
/// that is left when its turn comes (`share`), so one that leads nowhere does not use up
/// what the next one needs, and the last or the only one has all that is left. Every pairing
/// is asked at an address before the next address is asked: a host that is there turns a
/// pairing that is not its own down at once.
async fn probe_paired<Asked>(
    matches: &[Match],
    routes: &[SocketAddr],
    deadline: tokio::time::Instant,
    mut ask: impl FnMut(Match, SocketAddr, tokio::time::Instant) -> Asked,
) -> Probed
where
    Asked: Future<Output = Option<Sample>>,
{
    for (asked, route) in routes.iter().enumerate() {
        let now = tokio::time::Instant::now();
        let until = share(deadline, now, routes.len() - asked);
        for saved in matches {
            if let Some(sample) = ask(saved.clone(), *route, until).await {
                return Probed::Answered(sample);
            }
        }
    }
    Probed::Silent(matches.first().map(|saved| *saved.handle.bytes()))
}

/// Until when an address is asked from `now`: for its equal share of the time left before
/// `deadline` among the `left` addresses that are still to be asked, itself among them.
fn share(
    deadline: tokio::time::Instant,
    now: tokio::time::Instant,
    left: usize,
) -> tokio::time::Instant {
    let left = u32::try_from(left).unwrap_or(u32::MAX).max(1);
    now + deadline.saturating_duration_since(now) / left
}

/// What the host at `route` answers by `until` as the saved pairing `saved`, to a probe that
/// began at `requested`. None when it gives no answer as that pairing.
async fn answer_as(
    helper: Arc<ExperimentalLanHelper>,
    saved: Match,
    route: SocketAddr,
    until: tokio::time::Instant,
    requested: Instant,
) -> Option<Sample> {
    let observed = helper.query_status(saved.handle, route, until).await;
    let observed = observed.ok()?;
    let status = observed.status();
    Some(Sample {
        route,
        saved: Some(*saved.handle.bytes()),
        identity: saved.identity,
        instance: observed.target().instance().clone(),
        availability: status.availability.clone(),
        available: status.available(),
        requested,
        received: Instant::now(),
    })
}

/// What the host behind a record that matches no saved pairing answers to the question any
/// device may ask, which `ask` asks it at one of `routes` until a given time, as the host
/// known by a given name (`unverified`): the first answer, and silent when there is none. The
/// addresses share the time as in `probe_paired`, so a host that answers at its second
/// address is listed, and not called silent for the first.
async fn probe_unpaired<Asked>(
    routes: &[SocketAddr],
    deadline: tokio::time::Instant,
    mut ask: impl FnMut(String, SocketAddr, tokio::time::Instant) -> Asked,
) -> Probed
where
    Asked: Future<Output = Option<Sample>>,
{
    let known_by = unverified(routes);
    for (asked, route) in routes.iter().enumerate() {
        let now = tokio::time::Instant::now();
        let until = share(deadline, now, routes.len() - asked);
        if let Some(sample) = ask(known_by.clone(), *route, until).await {
            return Probed::Answered(sample);
        }
    }
    Probed::Silent(None)
}

/// What a host that matches no saved pairing is known by: every address its record is asked
/// at, whichever of them answered. A watch tells one such host from another by it, and a
/// listen watch offers a hosting run of it once. Named by the address that answered, a host
/// announced at two addresses would be another host whenever the other address answered:
/// offered again, and listed twice by a viewer that hears of it on two interfaces. The
/// hosting run alone does not tell hosts apart either: it is only what an unpaired host says
/// of itself, and a device that said the same would take that host's place in the list.
fn unverified(routes: &[SocketAddr]) -> String {
    let mut routes = routes.to_vec();
    routes.sort_unstable();
    let routes: Vec<String> = routes.iter().map(SocketAddr::to_string).collect();
    format!("unverified:{}", routes.join(","))
}

/// What the host at `route` answers by `until` to the question any device may ask, of a
/// probe that began at `requested`: an answer of the host that is known by `known_by`. None
/// when it gives no answer.
async fn answer_unpaired(
    known_by: String,
    route: SocketAddr,
    until: tokio::time::Instant,
    requested: Instant,
) -> Option<Sample> {
    let timing = rdx_session::lan::timing::query(route, until).await.ok()?;
    Some(Sample {
        route,
        saved: None,
        identity: known_by,
        instance: timing.instance,
        availability: timing.availability,
        available: timing.available,
        requested,
        received: Instant::now(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_control::client_owner::Owner;
    fn fixture() -> (Discovery, ConnectionId, WatchId, Instant) {
        lease(false)
    }
    fn lease(is_browse: bool) -> (Discovery, ConnectionId, WatchId, Instant) {
        let now = Instant::now();
        let mut owner = Owner::new().unwrap();
        let connection = owner.accept_terminal(now).unwrap();
        let mut discovery = Discovery::default();
        let watch = discovery.watch_for_test(connection, is_browse, now);
        (discovery, connection, watch, now)
    }
    fn entry(id: u64, identity: &str, now: Instant) -> Entry {
        let route = "192.0.2.40:49379".parse().unwrap();
        Entry {
            record: Record {
                id,
                generation: 1,
                name: "Synthetic host".into(),
                routes: vec![route],
                key_hint: None,
            },
            generation: 1,
            probing: false,
            should_recheck: false,
            next: now,
            silent: None,
            is_undecided: false,
            sample: Some(Sample {
                route,
                saved: Some([1; 16]),
                identity: identity.into(),
                instance: "a".repeat(64).parse().unwrap(),
                availability: AvailabilityTiming {
                    generation: 2,
                    available_age_ms: Some(100),
                    uncertainty_ms: 10,
                    valid: true,
                },
                available: true,
                requested: now + Duration::from_secs(1),
                received: now + Duration::from_secs(1),
            }),
        }
    }
    fn selections(event: TerminalEvent) -> Vec<SelectionId> {
        let TerminalEvent::DiscoverySnapshot { rows, .. } = event else {
            panic!()
        };
        rows.into_iter().map(|row| row.selection).collect()
    }
    #[test]
    fn renewed_snapshots_refresh_selection_sample_and_identity_rows_coalesce() {
        let (mut registry, connection, watch, now) = fixture();
        registry.entries.insert(1, entry(1, "saved-key", now));
        registry.entries.insert(2, entry(2, "saved-key", now));
        let first = selections(
            registry
                .snapshot(connection, watch, now + Duration::from_secs(1))
                .unwrap(),
        );
        assert_eq!(first.len(), 1);
        for elapsed in 2..=15 {
            for entry in registry.entries.values_mut() {
                let sample = entry.sample.as_mut().unwrap();
                sample.requested = now + Duration::from_secs(elapsed);
                sample.received = sample.requested;
                sample.availability.available_age_ms = Some(elapsed * 1000 - 900);
            }
            let rows = selections(
                registry
                    .snapshot(connection, watch, now + Duration::from_secs(elapsed))
                    .unwrap(),
            );
            assert_eq!(rows, first);
        }
        assert!(registry
            .select(connection, watch, first[0], now + Duration::from_secs(15))
            .is_ok());
    }
    #[test]
    fn retained_selection_cannot_bypass_partial_snapshot_or_cross_connection() {
        let (mut registry, connection, watch, now) = fixture();
        registry.entries.insert(1, entry(1, "one", now));
        let first = selections(
            registry
                .snapshot(connection, watch, now + Duration::from_secs(1))
                .unwrap(),
        )[0];
        for id in 2..=33 {
            registry
                .entries
                .insert(id, entry(id, &format!("key{id}"), now));
        }
        let event = registry
            .snapshot(connection, watch, now + Duration::from_secs(1))
            .unwrap();
        assert!(
            matches!(event,TerminalEvent::DiscoverySnapshot {partial:true,ref rows,..} if rows.is_empty())
        );
        assert!(registry
            .select(connection, watch, first, now + Duration::from_secs(1))
            .is_err());
        assert!(registry
            .select(
                connection,
                WatchId::new().unwrap(),
                first,
                now + Duration::from_secs(1)
            )
            .is_err());
    }
    #[test]
    fn a_second_watch_cannot_use_cached_pre_watch_unavailability_as_causality() {
        let (mut registry, connection, watch, now) = fixture();
        let mut old = entry(1, "saved-key", now);
        let sample = old.sample.as_mut().unwrap();
        sample.available = false;
        sample.availability.available_age_ms = None;
        sample.requested = now - Duration::from_secs(2);
        sample.received = now - Duration::from_secs(1);
        registry.entries.insert(1, old);
        assert!(selections(registry.snapshot(connection, watch, now).unwrap()).is_empty());
        let sample = registry
            .entries
            .get_mut(&1)
            .unwrap()
            .sample
            .as_mut()
            .unwrap();
        sample.available = true;
        sample.availability.generation = 3;
        sample.availability.available_age_ms = Some(3000);
        sample.requested = now + Duration::from_secs(1);
        sample.received = sample.requested;
        assert!(selections(
            registry
                .snapshot(connection, watch, now + Duration::from_secs(1))
                .unwrap()
        )
        .is_empty());
    }
    #[test]
    fn post_watch_authenticated_transition_can_be_causal_but_untrusted_transition_cannot() {
        for saved in [true, false] {
            let (mut registry, connection, watch, now) = fixture();
            let mut old = entry(1, "key", now);
            let sample = old.sample.as_mut().unwrap();
            sample.available = false;
            sample.availability.available_age_ms = None;
            sample.saved = saved.then_some([1; 16]);
            registry.entries.insert(1, old);
            registry
                .snapshot(connection, watch, now + Duration::from_secs(1))
                .unwrap();
            let sample = registry
                .entries
                .get_mut(&1)
                .unwrap()
                .sample
                .as_mut()
                .unwrap();
            sample.available = true;
            sample.availability.generation = 3;
            sample.availability.available_age_ms = Some(5000);
            sample.requested = now + Duration::from_secs(2);
            sample.received = sample.requested;
            let rows = selections(
                registry
                    .snapshot(connection, watch, now + Duration::from_secs(2))
                    .unwrap(),
            );
            assert_eq!(rows.len(), usize::from(saved));
        }
    }

    fn rows(event: TerminalEvent) -> Vec<DiscoveryRow> {
        let TerminalEvent::DiscoverySnapshot { rows, .. } = event else {
            panic!()
        };
        rows
    }
    /// A host that was already hosting long before the watch began.
    fn long_running(id: u64, saved: Option<[u8; 16]>, now: Instant) -> Entry {
        let mut entry = entry(id, &format!("key{id}"), now);
        let sample = entry.sample.as_mut().unwrap();
        sample.saved = saved;
        sample.availability.available_age_ms = Some(3_600_000);
        entry
    }
    #[test]
    fn browse_lists_a_host_that_was_hosting_before_the_watch_and_listen_does_not() {
        for is_browse in [false, true] {
            let (mut registry, connection, watch, now) = lease(is_browse);
            registry
                .entries
                .insert(1, long_running(1, Some([7; 16]), now));
            registry.entries.insert(2, long_running(2, None, now));
            let mut listed = rows(
                registry
                    .snapshot(connection, watch, now + Duration::from_secs(1))
                    .unwrap(),
            );
            listed.sort_by_key(|row| row.saved);
            let saved: Vec<_> = listed.iter().map(|row| row.saved).collect();
            let expected = if is_browse {
                vec![None, Some([7; 16])]
            } else {
                Vec::new()
            };
            assert_eq!(saved, expected);
        }
    }
    #[test]
    fn listen_rows_never_carry_the_saved_handle() {
        let (mut registry, connection, watch, now) = lease(false);
        registry.entries.insert(1, entry(1, "saved-key", now));
        let listed = rows(
            registry
                .snapshot(connection, watch, now + Duration::from_secs(1))
                .unwrap(),
        );
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].trust, DiscoveryTrust::Saved);
        assert_eq!(listed[0].saved, None);
    }
    fn lan_peer() -> (rdx_session::PeerIdentity, String) {
        // The DER prefix of an Ed25519 public key, then the RFC 8032 test vector 1 key.
        let mut key = vec![
            0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
        ];
        key.extend([
            0xd7, 0x5a, 0x98, 0x01, 0x82, 0xb1, 0x0a, 0xb7, 0xd5, 0x4b, 0xfe, 0xd3, 0xc9, 0x64,
            0x07, 0x3a, 0x0e, 0xe1, 0x72, 0xf3, 0xda, 0xa6, 0x23, 0x25, 0xaf, 0x02, 0x1a, 0x68,
            0xf7, 0x07, 0x51, 0x1a,
        ]);
        let digest = rdx_session::lan::discovery::key_digest(&key);
        let peer = serde_json::from_value(serde_json::json!({ "lan": key })).unwrap();
        (peer, digest)
    }
    #[test]
    fn a_browse_row_opens_again_after_a_session_and_a_listen_row_is_offered_once() {
        for is_browse in [true, false] {
            let (mut registry, connection, watch, now) = lease(is_browse);
            let (peer, digest) = lan_peer();
            registry.entries.insert(1, entry(1, &digest, now));
            let at = now + Duration::from_secs(1);
            let first = selections(registry.snapshot(connection, watch, at).unwrap());
            assert!(registry.select(connection, watch, first[0], at).is_ok());
            let instance = "a".repeat(64).parse().unwrap();
            registry.authenticated(connection, &peer, &instance);
            let again = selections(registry.snapshot(connection, watch, at).unwrap());
            if is_browse {
                assert_eq!(again, first);
            } else {
                assert!(again.is_empty());
            }
            let reopened = registry.select(connection, watch, first[0], at);
            assert_eq!(reopened.is_ok(), is_browse);
        }
    }
    #[test]
    fn an_unverified_browse_row_can_be_reopened_at_once_for_a_mistyped_code() {
        for is_browse in [true, false] {
            let (mut registry, connection, watch, now) = lease(is_browse);
            let mut unverified = entry(1, "unverified:192.0.2.40:49379", now);
            unverified.sample.as_mut().unwrap().saved = None;
            registry.entries.insert(1, unverified);
            let mut other = entry(2, "unverified:192.0.2.41:49379", now);
            other.sample.as_mut().unwrap().saved = None;
            registry.entries.insert(2, other);
            let at = now + Duration::from_secs(1);
            let listed = selections(registry.snapshot(connection, watch, at).unwrap());
            assert_eq!(listed.len(), 2);
            let (target, baseline) = registry.select(connection, watch, listed[0], at).unwrap();
            assert!(matches!(target, Target::Lan { saved: None, .. }));
            assert_eq!(baseline.is_browse, is_browse);
            let later = at + Duration::from_secs(2);
            let relisted = selections(registry.snapshot(connection, watch, later).unwrap());
            // A listen lease hides every unverified row until its prompt spacing has passed.
            assert_eq!(relisted.len(), if is_browse { 2 } else { 0 });
            let reopened = registry.select(connection, watch, listed[0], later);
            assert_eq!(reopened.is_ok(), is_browse);
        }
    }
    #[test]
    fn a_browse_lease_survives_more_host_restarts_than_it_can_hold_selections() {
        let (mut registry, connection, watch, now) = lease(true);
        registry.entries.insert(1, entry(1, "saved-key", now));
        for restart in 0..70u8 {
            let sample = registry.entries.get_mut(&1).unwrap();
            let sample = sample.sample.as_mut().unwrap();
            sample.instance = format!("{restart:02x}").repeat(32).parse().unwrap();
            let event = registry
                .snapshot(connection, watch, now + Duration::from_secs(1))
                .unwrap();
            assert!(
                matches!(&event, TerminalEvent::DiscoverySnapshot { partial: false, rows, .. } if rows.len() == 1),
                "restart {restart}"
            );
        }
    }
    #[test]
    fn a_partial_browse_snapshot_lists_nothing_and_opens_nothing_and_a_dismissed_row_is_hidden() {
        let (mut registry, connection, watch, now) = lease(true);
        let at = now + Duration::from_secs(1);
        registry.entries.insert(1, long_running(1, None, now));
        registry.entries.insert(2, long_running(2, None, now));
        let listed = selections(registry.snapshot(connection, watch, at).unwrap());
        assert_eq!(listed.len(), 2);
        registry.dismiss(connection, watch, listed[0], at).unwrap();
        let remaining = selections(registry.snapshot(connection, watch, at).unwrap());
        assert_eq!(remaining, vec![listed[1]]);
        for id in 3..=40 {
            registry.entries.insert(id, long_running(id, None, now));
        }
        let event = registry.snapshot(connection, watch, at).unwrap();
        assert!(
            matches!(event, TerminalEvent::DiscoverySnapshot { partial: true, ref rows, .. } if rows.is_empty())
        );
        assert!(registry.select(connection, watch, listed[1], at).is_err());
    }
    #[test]
    fn a_host_whose_session_ended_is_asked_again_at_once_and_other_hosts_are_not() {
        let (mut discovery, _, _, now) = lease(true);
        let later = now + Duration::from_secs(3);
        let elsewhere: SocketAddr = "192.0.2.41:49379".parse().unwrap();
        for (id, is_probing) in [(1, false), (2, true), (3, false)] {
            let mut listed = entry(id, "used", now);
            (listed.probing, listed.next) = (is_probing, later);
            discovery.entries.insert(id, listed);
        }
        discovery.entries.get_mut(&3).unwrap().record.routes = vec![elsewhere];
        let used = discovery.entries[&1].record.routes[0];
        discovery.recheck(used, now);
        assert_eq!(discovery.entries[&1].next, now);
        assert_eq!(discovery.entries[&3].next, later);

        // The answer still on its way was given during the session, so another is asked for
        // as soon as it lands; the answer after that waits the usual interval.
        let landed = now + Duration::from_secs(1);
        let asked = discovery.entries.get_mut(&2).unwrap();
        asked.finish_probe(Probed::Nothing, landed);
        assert_eq!((asked.probing, asked.next), (false, landed));
        asked.finish_probe(Probed::Nothing, landed);
        assert_eq!(asked.next, landed + Duration::from_secs(3));
    }
    /// The computer the viewer runs on hosts too, and is on two networks: it is
    /// announced once on each, as entries 1 and 2. Another computer announces the same name
    /// from elsewhere, as entry 3. All three have answered, as this computer's own host
    /// does while its addresses cannot be read.
    fn hosting_on_two_networks_beside_a_namesake(registry: &mut Discovery, now: Instant) {
        let routes = ["192.0.2.22:49379", "192.0.2.21:49379", "192.0.2.40:49379"];
        for (id, route) in (1..).zip(routes) {
            let mut announced = entry(id, &format!("key{id}"), now);
            announced.record.routes = vec![route.parse().unwrap()];
            registry.entries.insert(id, announced);
        }
    }
    /// The entries a question is on its way to, after the hosts that are due were asked by
    /// a viewer on a computer with the addresses `own`. No question is sent: nothing here
    /// waits for one, and each is called off.
    fn asked(registry: &mut Discovery, own: &[IpAddr], now: Instant) -> Vec<u64> {
        registry.ask_due(&Store::Kept(Default::default()), own, now);
        registry.probes.abort_all();
        let asked = registry.entries.iter().filter(|(_, entry)| entry.probing);
        let mut asked: Vec<u64> = asked.map(|(id, _)| *id).collect();
        asked.sort_unstable();
        asked
    }
    #[tokio::test]
    async fn this_computers_own_host_is_asked_nothing_and_is_a_row_of_no_watch() {
        let own: Vec<IpAddr> = vec!["192.0.2.21".parse().unwrap(), "192.0.2.22".parse().unwrap()];
        for is_browse in [true, false] {
            let (mut registry, connection, watch, now) = lease(is_browse);
            hosting_on_two_networks_beside_a_namesake(&mut registry, now);
            let at = now + Duration::from_secs(1);
            let listed = rows(registry.snapshot(connection, watch, at).unwrap());
            assert_eq!(listed.len(), 3);

            assert_eq!(asked(&mut registry, &own, at), [3]);
            let listed = rows(registry.snapshot(connection, watch, at).unwrap());
            assert_eq!(listed.len(), 1, "browse watch: {is_browse}");
            assert!(registry.entries[&3].sample.is_some());
        }
        // With no address of its own to go by, nothing is taken for this computer.
        let (mut registry, _, _, now) = lease(true);
        hosting_on_two_networks_beside_a_namesake(&mut registry, now);
        assert_eq!(asked(&mut registry, &[], now), [1, 2, 3]);
    }
    #[test]
    fn a_watch_keeps_the_mode_it_was_started_in() {
        for is_browse in [true, false] {
            let (mut registry, connection, watch, now) = lease(is_browse);
            let same = is_browse.then_some(DiscoveryMode::Browse);
            let other = (!is_browse).then_some(DiscoveryMode::Browse);
            let explained = Some(ListDetail::Explained);
            let checked = Some(ListDetail::Checked);
            // Asking for another kind of list on the same connection is refused as well: the
            // terminal reads its rows as the kind it first asked for.
            for (mode, list) in [(other, None), (same, explained), (same, checked)] {
                assert_eq!(
                    registry.start(connection, mode, list, now).err(),
                    Some(ErrorCode::InvalidRequest)
                );
            }
            assert_eq!(
                registry.start(connection, same, None, now).ok(),
                Some(watch)
            );
        }
    }

    /// A browse watch whose terminal asked for an explained list, as `rdx tui` does.
    fn explained() -> (Discovery, ConnectionId, WatchId, Instant) {
        let (mut registry, connection, watch, now) = lease(true);
        registry.leases.get_mut(&connection).unwrap().is_explained = true;
        (registry, connection, watch, now)
    }
    /// A browse watch started as a terminal starts one that asks for a checked list. On macOS
    /// that makes the owner's check, whose announcement ends as the registry is dropped.
    fn checked() -> (Discovery, ConnectionId, WatchId, Instant) {
        let now = Instant::now();
        let mut owner = Owner::new().unwrap();
        let connection = owner.accept_terminal(now).unwrap();
        let mut registry = Discovery::default();
        let (browse, list) = (Some(DiscoveryMode::Browse), Some(ListDetail::Checked));
        let watch = registry.start(connection, browse, list, now).unwrap();
        (registry, connection, watch, now)
    }
    /// The record `id` once its host gave no answer at `now`: as the pairing `saved`, or to
    /// the question an unpaired host is asked.
    fn silent(id: u64, saved: Option<[u8; 16]>, now: Instant) -> Entry {
        let mut entry = entry(id, "unanswered", now);
        entry.finish_probe(Probed::Silent(saved), now);
        entry
    }
    fn json(event: &TerminalEvent) -> String {
        let mut bytes = Vec::new();
        write_terminal_event(&mut bytes, event).unwrap();
        String::from_utf8(bytes.split_off(6)).unwrap()
    }
    /// A snapshot without rows as every terminal was sent it before lists were explained.
    fn plain(watch: WatchId, partial: bool) -> String {
        let hex = |byte: &u8| format!("{byte:02x}");
        let watch: String = watch.as_bytes().iter().map(hex).collect();
        format!(
            r#"{{"kind":"discovery_snapshot","watch":"{watch}","rows":[],"partial":{partial}}}"#
        )
    }

    /// The host is announced and matches a saved pairing, and its authenticated check gets no
    /// answer: a pairing of another key saved at its address, or one that stopped answering.
    #[test]
    fn a_host_that_gives_no_answer_as_its_saved_pairing_is_listed_as_silent_and_never_opened() {
        let (mut registry, connection, watch, now) = explained();
        registry.entries.insert(1, silent(1, Some([7; 16]), now));
        let listed = rows(registry.snapshot(connection, watch, now).unwrap());
        assert_eq!(listed.len(), 1, "the announced host is not listed");
        let row = &listed[0];
        assert_eq!(row.name, "Synthetic host");
        // Never as the paired host, and never as one a code would pair.
        assert_eq!(row.trust, DiscoveryTrust::Silent);
        assert_eq!(row.saved, Some([7; 16]));
        let again = rows(registry.snapshot(connection, watch, now).unwrap());
        assert_eq!(again[0].selection, row.selection);
        let opened = registry.select(connection, watch, row.selection, now);
        assert_eq!(opened.err(), Some(ErrorCode::Unavailable));
    }

    /// `entry`, announced at an address of its own in place of the one every fixture shares.
    fn elsewhere(mut entry: Entry, last: u64) -> Entry {
        entry.record.routes = vec![format!("198.51.100.{last}:49379").parse().unwrap()];
        entry
    }

    /// What the watch `on` lists at `at`: of each row the saved pairing it names and what it
    /// says of the host, the rows that name no pairing first.
    fn listing(
        registry: &mut Discovery,
        (connection, watch): (ConnectionId, WatchId),
        at: Instant,
    ) -> Vec<(Option<[u8; 16]>, DiscoveryTrust)> {
        let rows = rows(registry.snapshot(connection, watch, at).unwrap());
        let mut listing: Vec<_> = rows.iter().map(|row| (row.saved, row.trust)).collect();
        listing.sort_by_key(|(saved, _)| *saved);
        listing
    }

    /// A viewer on two interfaces of one network hears of each host on both, as two records
    /// of one name and one address.
    #[test]
    fn a_silent_row_stands_once_for_its_host_and_gives_way_to_a_record_that_answers_as_it() {
        let (mut registry, connection, watch, now) = explained();
        let on = (connection, watch);
        // A paired host, and at another address one that matches no pairing.
        registry.entries.insert(1, silent(1, Some([7; 16]), now));
        registry.entries.insert(2, silent(2, Some([7; 16]), now));
        for id in [3, 4] {
            let unpaired = elsewhere(silent(id, None, now), 3);
            registry.entries.insert(id, unpaired);
        }
        let (silent_row, paired) = (DiscoveryTrust::Silent, Some([7; 16]));
        let unanswered = [(None, silent_row), (paired, silent_row)];
        assert_eq!(listing(&mut registry, on, now), unanswered);

        let mut answering = entry(2, "saved-key", now);
        answering.sample.as_mut().unwrap().saved = paired;
        registry.entries.insert(2, answering);
        let answered = [(None, silent_row), (paired, DiscoveryTrust::Saved)];
        assert_eq!(listing(&mut registry, on, now), answered);

        // What a host last failed to answer is not said of it for ever. The terminal went
        // on polling meanwhile, which is what keeps its watch.
        let later = now + SILENT_FRESH + Duration::from_secs(1);
        registry.leases.get_mut(&connection).unwrap().expires = later + Duration::from_secs(1);
        assert!(listing(&mut registry, on, later).is_empty());
    }

    /// One of the two records of a host that matches no pairing is answered: the host has
    /// replied, and its other record does not say beside it that it has not.
    #[test]
    fn a_silent_row_of_an_unpaired_host_gives_way_to_a_record_of_it_that_answers() {
        let (mut registry, connection, watch, now) = explained();
        let unanswered = elsewhere(silent(3, None, now), 3);
        registry.entries.insert(3, unanswered);
        let mut needs_code = elsewhere(entry(4, "unverified", now), 3);
        needs_code.sample.as_mut().unwrap().saved = None;
        registry.entries.insert(4, needs_code);
        let answered = [(None, DiscoveryTrust::Unverified)];
        assert_eq!(listing(&mut registry, (connection, watch), now), answered);
    }

    /// `rdx join --listen` and every terminal from before lists were explained decode
    /// strictly: a silent row or a cause would end their connection.
    #[test]
    fn a_watch_that_did_not_ask_is_sent_no_silent_row_and_no_cause_in_the_bytes_it_always_got() {
        for is_browse in [true, false] {
            let (mut registry, connection, watch, now) = lease(is_browse);
            registry.entries.insert(1, silent(1, Some([7; 16]), now));
            registry.entries.insert(2, silent(2, None, now));
            let whole = registry.snapshot(connection, watch, now).unwrap();
            assert_eq!(json(&whole), plain(watch, false), "browse: {is_browse}");
            (registry.native_partial, registry.is_denied) = (true, true);
            let partial = registry.snapshot(connection, watch, now).unwrap();
            assert_eq!(json(&partial), plain(watch, true), "browse: {is_browse}");
        }
        // A listen watch offers hosts to join, so it has no silent row even when it asked.
        let (mut registry, connection, watch, now) = lease(false);
        registry.leases.get_mut(&connection).unwrap().is_explained = true;
        registry.entries.insert(1, silent(1, Some([7; 16]), now));
        let whole = registry.snapshot(connection, watch, now).unwrap();
        assert_eq!(json(&whole), plain(watch, false));
    }

    #[test]
    fn a_watch_that_asked_is_told_when_the_system_refuses_the_browse_and_only_then() {
        let (mut registry, connection, watch, now) = explained();
        let cause = |registry: &mut Discovery| {
            let event = registry.snapshot(connection, watch, now).unwrap();
            let TerminalEvent::DiscoverySnapshot {
                rows,
                partial,
                cause,
                ..
            } = event
            else {
                panic!()
            };
            assert!(rows.is_empty());
            (partial, cause)
        };
        (registry.native_partial, registry.is_denied) = (true, true);
        let denied = Some(DiscoveryCause::LocalNetworkDenied);
        assert_eq!(cause(&mut registry), (true, denied));
        // Incomplete for a reason the owner has no name for.
        registry.is_denied = false;
        assert_eq!(cause(&mut registry), (true, None));
        registry.native_partial = false;
        assert_eq!(cause(&mut registry), (false, None));
    }

    /// What the Local Network check found reaches only a watch that asked for a checked
    /// list, on a whole list as on an incomplete one. Every other terminal decodes strictly,
    /// and an explained list keeps the bytes it had before the check.
    #[test]
    fn only_a_watch_that_asked_for_a_checked_list_is_told_what_the_check_found() {
        let local_network = |registry: &mut Discovery, connection, watch, now| {
            let event = registry.snapshot(connection, watch, now).unwrap();
            let TerminalEvent::DiscoverySnapshot { local_network, .. } = event else {
                panic!()
            };
            local_network
        };
        let (mut registry, connection, watch, now) = explained();
        registry.checked = Some(LocalNetwork::Unanswered);
        assert_eq!(local_network(&mut registry, connection, watch, now), None);
        let whole = registry.snapshot(connection, watch, now).unwrap();
        assert_eq!(json(&whole), plain(watch, false));
        let (mut registry, connection, watch, now) = checked();
        for (checked, expected) in [
            (LocalNetwork::Allowed, LocalNetworkAnswer::Allowed),
            (LocalNetwork::Denied, LocalNetworkAnswer::Denied),
            (LocalNetwork::Unanswered, LocalNetworkAnswer::Unanswered),
        ] {
            registry.checked = Some(checked);
            let told = local_network(&mut registry, connection, watch, now);
            assert_eq!(told, Some(expected));
        }
        registry.native_partial = true;
        let told = local_network(&mut registry, connection, watch, now);
        assert_eq!(told, Some(LocalNetworkAnswer::Unanswered));
        registry.checked = None;
        assert_eq!(local_network(&mut registry, connection, watch, now), None);
    }

    /// What the browser says is the newer word on what macOS allows: a browse it refuses
    /// says denied, and one that hears of a host says allowed, whatever a check found. Only
    /// macOS checks: elsewhere a checked watch is told nothing of the local network.
    #[cfg(target_os = "macos")]
    #[test]
    fn what_the_browser_says_is_what_a_checked_watch_is_told_of_the_local_network() {
        let (mut registry, connection, watch, now) = checked();
        let refused = Snapshot {
            records: Vec::new(),
            partial: true,
            error: Some(rdx_session::lan::discovery::POLICY_DENIED),
        };
        registry.note_local_network(&refused);
        assert_eq!(registry.checked, Some(LocalNetwork::Denied));
        let found = Snapshot {
            records: vec![entry(1, "synthetic", now).record],
            partial: false,
            error: None,
        };
        registry.note_local_network(&found);
        let event = registry.snapshot(connection, watch, now).unwrap();
        let allowed = Some(LocalNetworkAnswer::Allowed);
        assert!(matches!(
            event,
            TerminalEvent::DiscoverySnapshot { local_network, .. } if local_network == allowed
        ));
    }

    async fn broken() -> (u64, u64, Probed) {
        panic!("a synthetic failure of a question")
    }
    /// Lets the questions that are called off or broken end, and reads them as a tick does.
    async fn settle(registry: &mut Discovery, now: Instant) {
        for _ in 0..100 {
            if registry.probes.is_empty() {
                return;
            }
            tokio::task::yield_now().await;
            registry.collect_probes(now);
        }
        panic!("a question did not end");
    }

    /// The owner lingers for a few seconds after its last terminal left, and `rdx tui` that is
    /// started again in that time reaches the same owner.
    #[tokio::test]
    async fn a_watch_that_starts_on_a_lingering_owner_gets_a_whole_list() {
        let (mut registry, connection, watch, now) = lease(true);
        registry.entries.insert(1, entry(1, "key", now));
        registry.ask_due(&Store::Kept(Default::default()), &[], now);
        assert_eq!(registry.probes.len(), 1);
        (registry.native_partial, registry.is_denied) = (true, true);
        // The last watch ends with a question on its way, which is called off.
        registry.stop(connection, watch).unwrap();
        let watch = registry.watch_for_test(connection, true, now);
        settle(&mut registry, now).await;
        let event = registry.snapshot(connection, watch, now).unwrap();
        assert_eq!(json(&event), plain(watch, false));

        // A question that broke off by itself is not one that was called off: nothing says
        // what it was about to answer, so the list is not offered as whole.
        registry.probes.spawn(broken());
        settle(&mut registry, now).await;
        let event = registry.snapshot(connection, watch, now).unwrap();
        assert_eq!(json(&event), plain(watch, true));
    }

    /// The saved pairings cannot be read: another RDX process holds them, or the read took
    /// too long. Nothing then says which of the announced hosts is a paired one, so none is
    /// asked anything, and an empty list would say that nothing is there.
    #[test]
    fn a_list_is_not_whole_while_a_host_could_not_be_asked_and_is_whole_once_it_was() {
        for (mut registry, connection, watch, now) in [explained(), lease(true), lease(false)] {
            let at = now + Duration::from_secs(1);
            registry.entries.insert(1, long_running(1, None, now));
            registry.entries.insert(2, entry(2, "unasked", now));
            let unasked = registry.entries.get_mut(&2).unwrap();
            unasked.finish_probe(Probed::Undecided, at);
            // In the bytes every terminal reads, and without the host that did answer: a
            // list that may be missing a computer is not offered as all of them.
            let event = registry.snapshot(connection, watch, at).unwrap();
            assert_eq!(json(&event), plain(watch, true));

            // The next question to it is answered, and that is all it takes.
            let answered = entry(2, "answered", now).sample.unwrap();
            let asked = registry.entries.get_mut(&2).unwrap();
            asked.finish_probe(Probed::Answered(answered), at);
            let event = registry.snapshot(connection, watch, at).unwrap();
            let is_whole =
                matches!(event, TerminalEvent::DiscoverySnapshot { partial, .. } if !partial);
            assert!(is_whole);
        }
    }

    /// Any device on the network can announce records that answer nothing. They are rows
    /// that only say a computer is there, and take what room the hosts that answered leave.
    #[test]
    fn hosts_that_give_no_answer_neither_withhold_the_list_nor_crowd_out_one_that_answers() {
        let (mut registry, connection, watch, now) = explained();
        let at = now + Duration::from_secs(1);
        for id in 1..=30 {
            registry.entries.insert(id, long_running(id, None, now));
        }
        for id in 31..=70 {
            let unanswered = elsewhere(silent(id, None, at), id);
            registry.entries.insert(id, unanswered);
        }
        // The one that matches a saved pairing was announced last.
        registry.entries.insert(71, silent(71, Some([7; 16]), at));
        let listed = rows(registry.snapshot(connection, watch, at).unwrap());
        let is_silent = |row: &&DiscoveryRow| row.trust == DiscoveryTrust::Silent;
        assert_eq!(listed.len(), MAX_ROWS);
        assert_eq!(listed.iter().filter(is_silent).count(), 2);
        let has_paired = listed.iter().any(|row| row.saved == Some([7; 16]));
        assert!(has_paired, "the silent host of a saved pairing gave way");
        let answering = listed.iter().find(|row| !is_silent(row)).unwrap();
        let opened = registry.select(connection, watch, answering.selection, at);
        assert!(opened.is_ok(), "a host that answers cannot be opened");

        // A full list of hosts that answer has no room for the others, and stays whole.
        for id in 31..=32 {
            registry.entries.insert(id, long_running(id, None, now));
        }
        let listed = rows(registry.snapshot(connection, watch, at).unwrap());
        assert_eq!(listed.len(), MAX_ROWS);
        assert_eq!(listed.iter().filter(is_silent).count(), 0);
    }

    /// The saved pairing whose handle is made of `byte`.
    fn pairing(byte: u8) -> Match {
        let handle = serde_json::to_value([byte; 16]).unwrap();
        Match {
            handle: serde_json::from_value(handle).unwrap(),
            identity: format!("key{byte}"),
        }
    }
    fn routes() -> [SocketAddr; 2] {
        ["192.0.2.40:49379", "198.51.100.40:49379"].map(|route| route.parse().unwrap())
    }

    #[test]
    fn a_record_of_a_saved_pairing_is_asked_only_as_a_pairing_and_nothing_while_none_is_read() {
        let [first, second] = routes();
        let (routes, everywhere) = ([first, second], |_: &SocketAddr| true);
        let only_second = |route: &SocketAddr| *route == second;
        let one = [pairing(7)];
        let five: Vec<Match> = (1..=5).map(pairing).collect();
        // The pairings cannot be read: the host may be a paired one, so it is asked nothing,
        // least of all the question that could end in a new pairing.
        let unread = asking(None, &routes, everywhere);
        assert!(matches!(unread, Asking::Nothing(Probed::Undecided)));
        // A match is asked as its pairing at every address on a network of this computer.
        let matched = asking(Some(&one), &routes, only_second);
        assert!(matches!(matched, Asking::Paired(asked) if asked == [second]));
        let nowhere = asking(Some(&one), &routes, |_| false);
        assert!(matches!(nowhere, Asking::Nothing(Probed::Nothing)));
        // More matches than are asked in one go: listed as silent, for the first of them.
        let many = asking(Some(&five), &routes, everywhere);
        assert!(matches!(many, Asking::Nothing(Probed::Silent(Some(saved))) if saved == [1; 16]));
        let most = asking(Some(&five[..MAX_ASKED]), &routes, everywhere);
        assert!(matches!(most, Asking::Paired(asked) if asked == routes));
        // Only a record that matches no pairing is asked what any device may ask, and it too
        // at every address on a network of this computer, not just at its first.
        let unmatched = asking(Some(&[]), &routes, everywhere);
        assert!(matches!(unmatched, Asking::Unpaired(asked) if asked == routes));
        let elsewhere = asking(Some(&[]), &routes, only_second);
        assert!(matches!(elsewhere, Asking::Unpaired(asked) if asked == [second]));
        let unreachable = asking(Some(&[]), &routes, |_| false);
        assert!(matches!(unreachable, Asking::Nothing(Probed::Nothing)));
    }

    /// A host that answers at `live`, `delay` after it is asked: as the pairing `known`,
    /// with every other pairing turned down there at once, and to what any device may ask.
    /// Any other address leads nowhere: a question to it takes all the time it is given.
    #[derive(Clone, Copy)]
    struct Host {
        live: SocketAddr,
        known: u8,
        delay: Duration,
    }
    impl Host {
        async fn ask(
            self,
            saved: Match,
            route: SocketAddr,
            until: tokio::time::Instant,
        ) -> Option<Sample> {
            let handle = *saved.handle.bytes();
            if route == self.live && handle != [self.known; 16] {
                return None;
            }
            let mut sample = self.answer(saved.identity, route, until).await?;
            sample.saved = Some(handle);
            Some(sample)
        }
        /// What it answers at `route` by `until` to the question any device may ask, as the
        /// host known by `known_by`.
        async fn answer(
            self,
            known_by: String,
            route: SocketAddr,
            until: tokio::time::Instant,
        ) -> Option<Sample> {
            let answers = tokio::time::Instant::now() + self.delay;
            if route != self.live || answers > until {
                tokio::time::sleep_until(until).await;
                return None;
            }
            tokio::time::sleep_until(answers).await;
            let mut sample = entry(1, &known_by, Instant::now()).sample?;
            (sample.route, sample.saved) = (route, None);
            Some(sample)
        }
    }
    /// What a probe that has all its time left comes to for a record at `routes` that
    /// matches `matches`, and how long it took.
    async fn asked_as(matches: &[Match], routes: &[SocketAddr], host: Host) -> (Probed, Duration) {
        let started = tokio::time::Instant::now();
        let ask = |saved, route, until| host.ask(saved, route, until);
        let probed = probe_paired(matches, routes, started + PROBE, ask).await;
        (probed, started.elapsed())
    }
    fn answered(probed: &Probed) -> Option<(SocketAddr, Option<[u8; 16]>)> {
        match probed {
            Probed::Answered(sample) => Some((sample.route, sample.saved)),
            _ => None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_paired_host_at_its_only_address_has_the_whole_time_to_answer() {
        let [live, _] = routes();
        let slow = Host {
            live,
            known: 7,
            delay: Duration::from_secs(3),
        };
        let (probed, _) = asked_as(&[pairing(7)], &[live], slow).await;
        assert_eq!(answered(&probed), Some((live, Some([7; 16]))));
    }

    /// Two saved pairings match the record: one that went stale at the host's address, and
    /// the host's own. The record's first address leads nowhere.
    #[tokio::test(start_paused = true)]
    async fn an_address_that_leads_nowhere_leaves_the_next_one_time_for_every_pairing() {
        let [dead, live] = routes();
        let matches = [pairing(1), pairing(2)];
        let host = Host {
            live,
            known: 2,
            delay: Duration::from_millis(100),
        };
        let (probed, _) = asked_as(&matches, &[dead, live], host).await;
        assert_eq!(answered(&probed), Some((live, Some([2; 16]))));

        // No address answers: silent as the first pairing, in no more than a probe's time.
        let (probed, took) = asked_as(&matches, &[dead, dead], host).await;
        assert!(matches!(probed, Probed::Silent(Some(saved)) if saved == [1; 16]));
        assert_eq!(took, PROBE);
    }

    /// A computer on Wi-Fi and Ethernet that is announced at both addresses in one record,
    /// matches no saved pairing, and answers only at the second.
    #[tokio::test(start_paused = true)]
    async fn an_unpaired_host_that_answers_at_its_second_address_is_not_called_silent() {
        let [dead, live] = routes();
        let host = Host {
            live,
            known: 0,
            delay: Duration::from_millis(100),
        };
        let ask = |known_by, route, until| host.answer(known_by, route, until);
        let started = tokio::time::Instant::now();
        let probed = probe_unpaired(&[dead, live], started + PROBE, ask).await;
        assert_eq!(answered(&probed), Some((live, None)));

        // No address answers: silent, in no more than a probe's time.
        let started = tokio::time::Instant::now();
        let probed = probe_unpaired(&[dead, dead], started + PROBE, ask).await;
        assert!(matches!(probed, Probed::Silent(None)));
        assert_eq!(started.elapsed(), PROBE);
    }

    /// Asks the record `id`, which matches no saved pairing, at the addresses it is announced
    /// at, of a host that answers only at `live`, and takes what that came to at `at`.
    async fn ask_unpaired(registry: &mut Discovery, id: u64, live: SocketAddr, at: Instant) {
        let host = Host {
            live,
            known: 0,
            delay: Duration::from_millis(100),
        };
        let routes = registry.entries[&id].record.routes.clone();
        let deadline = tokio::time::Instant::now() + PROBE;
        let ask = |known_by, route, until| host.answer(known_by, route, until);
        let mut probed = probe_unpaired(&routes, deadline, ask).await;
        if let Probed::Answered(sample) = &mut probed {
            (sample.requested, sample.received) = (at, at);
        }
        let asked = registry.entries.get_mut(&id).unwrap();
        asked.finish_probe(probed, at);
    }

    /// The record `id` of a computer on Wi-Fi and Ethernet that is announced at both addresses
    /// in one record and matches no saved pairing.
    fn at_both_addresses(id: u64, now: Instant) -> Entry {
        let mut announced = entry(id, "unasked", now);
        announced.record.routes = routes().to_vec();
        announced
    }

    /// The host answers now at the one address and now at the other, and `rdx join --listen`
    /// offers a hosting run of it once.
    #[tokio::test(start_paused = true)]
    async fn a_listen_watch_offers_an_unpaired_host_once_whichever_of_its_addresses_answers() {
        let [first, second] = routes();
        let (mut registry, connection, watch, now) = lease(false);
        registry.entries.insert(1, at_both_addresses(1, now));
        let at = now + Duration::from_secs(1);
        ask_unpaired(&mut registry, 1, first, at).await;
        let offered = selections(registry.snapshot(connection, watch, at).unwrap());
        assert_eq!(offered.len(), 1);
        let (target, _) = registry.select(connection, watch, offered[0], at).unwrap();
        assert!(matches!(target, Target::Lan { route, .. } if route == first.to_string()));
        // The time between two prompts has passed, with the terminal polling as it does to
        // keep its watch, and the host answers at its other address.
        let later = at + Duration::from_secs(11);
        registry.leases.get_mut(&connection).unwrap().expires = later + Duration::from_secs(1);
        ask_unpaired(&mut registry, 1, second, later).await;
        let again = selections(registry.snapshot(connection, watch, later).unwrap());
        assert!(again.is_empty(), "the same hosting run was offered again");
    }

    /// A viewer on two interfaces of one network hears of the host twice, and the two
    /// questions are answered at different addresses.
    #[tokio::test(start_paused = true)]
    async fn a_browse_watch_lists_an_unpaired_host_once_whichever_of_its_addresses_answers() {
        let [first, second] = routes();
        let (mut registry, connection, watch, now) = lease(true);
        registry.entries.insert(1, at_both_addresses(1, now));
        registry.entries.insert(2, at_both_addresses(2, now));
        ask_unpaired(&mut registry, 1, first, now).await;
        ask_unpaired(&mut registry, 2, second, now).await;
        let listed = rows(registry.snapshot(connection, watch, now).unwrap());
        assert_eq!(listed.len(), 1);
    }

    /// One lease overflowing 64 suppressed entries degrades only itself without poisoning another
    /// terminal's watch; re-dismissing an already-suppressed entry at 64 succeeds; expired
    /// leases cannot dismiss.
    #[test]
    fn suppression_overflow_is_isolated_per_lease_and_dismiss_checks_expiry_and_duplicates() {
        let now = Instant::now();
        let mut owner = Owner::new().unwrap();
        let conn_a = owner.accept_terminal(now).unwrap();
        let conn_b = owner.accept_terminal(now).unwrap();
        let mut registry = Discovery::default();
        let watch_a = registry.watch_for_test(conn_a, false, now);
        let watch_b = registry.watch_for_test(conn_b, false, now);
        let at = now + Duration::from_secs(1);
        registry.entries.insert(1, entry(1, "one", now));
        registry.entries.insert(2, entry(2, "two", now));
        let listed_a = selections(registry.snapshot(conn_a, watch_a, at).unwrap());
        let listed_b = selections(registry.snapshot(conn_b, watch_b, at).unwrap());
        assert_eq!(listed_a.len(), 2);
        assert_eq!(listed_b.len(), 2);

        // Dismiss one entry on conn_a, then fill conn_a's suppressed set to 64.
        registry.dismiss(conn_a, watch_a, listed_a[0], at).unwrap();
        {
            let lease_a = registry.leases.get_mut(&conn_a).unwrap();
            for index in 0..63u8 {
                let instance: HostInstance = format!("{index:02x}").repeat(32).parse().unwrap();
                lease_a
                    .suppressed
                    .insert((format!("pad-{index}"), instance));
            }
            assert_eq!(lease_a.suppressed.len(), 64);
        }

        // Duplicate dismiss at 64 succeeds without degrading.
        assert_eq!(registry.dismiss(conn_a, watch_a, listed_a[0], at), Ok(()));
        assert!(!registry.leases[&conn_a].degraded);

        // New entry at 64 overflows conn_a only.
        assert_eq!(
            registry.dismiss(conn_a, watch_a, listed_a[1], at),
            Err(ErrorCode::Unavailable)
        );
        assert!(!registry.partial);
        assert!(registry.leases[&conn_a].degraded);
        assert!(matches!(
            registry.snapshot(conn_a, watch_a, at).unwrap(),
            TerminalEvent::DiscoverySnapshot { partial: true, ref rows, .. } if rows.is_empty()
        ));

        // conn_b remains completely healthy and selectable.
        let snap_b = registry.snapshot(conn_b, watch_b, at).unwrap();
        assert!(matches!(
            snap_b,
            TerminalEvent::DiscoverySnapshot { partial: false, ref rows, .. } if rows.len() == 2
        ));
        assert!(registry.select(conn_b, watch_b, listed_b[0], at).is_ok());

        // Expired lease cannot dismiss.
        let expired_at = registry.leases[&conn_b].expires + Duration::from_secs(1);
        assert_eq!(
            registry.dismiss(conn_b, watch_b, listed_b[1], expired_at),
            Err(ErrorCode::Expired)
        );
    }
}
