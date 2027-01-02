//! Version 2 of the viewer's state machine where it differs most from version 1 (the standalone Direct session
//! design, "Media path without ICE"): the host's address list, the probing of its eligible entries, the choice
//! of one, and the probes of cheaper ones while the attempt presents.
//!
//! No address of this module reaches a log, a stat or an event: none of its types can be printed, and what the
//! endpoint tells of its path is the class.

use super::*;
use crate::addr::is_local_network;
use crate::v2::paths::{self, datagram_size_on};
use crate::v2::{PathClass, PathEntry, Via, ROUTED_PENALTY};

/// What an address costs the choice: its class's cost, and ROUTED_PENALTY more when a router stands between
/// this viewer and it. So an entry without a router wins over a routed one of its class whatever their round
/// trips, and the classes keep their order.
fn cost(class: PathClass, is_routed: bool) -> u8 {
    let penalty = if is_routed { ROUTED_PENALTY } else { 0 };
    class.cost().saturating_add(penalty)
}

/// One entry of the host's list as this endpoint may use it.
#[derive(Clone, Copy)]
struct Route {
    class: PathClass,
    address: IpAddr,
    /// The caller's word (`ViewerEndpoint::paths`): the local address this viewer sends from, or None when
    /// the entry is skipped. The endpoint sends to no entry without it.
    local: Option<IpAddr>,
    /// The caller's word too, for an entry a router stands before: the interface its socket is bound to.
    bound: Option<u32>,
}

impl Route {
    fn cost(&self) -> u8 {
        cost(self.class, self.bound.is_some())
    }
}

/// The newest DM_PATHS: its bytes exactly as received, which an answer's keys are bound to, and its entries.
pub(super) struct Listed {
    pub(super) bytes: Vec<u8>,
    routes: Vec<Route>,
}

impl Listed {
    /// The entry for `address`, with the caller's word on it.
    fn route_for(&self, address: IpAddr) -> Option<&Route> {
        self.routes.iter().find(|route| route.address == address)
    }
}

/// One address the handshake probes, with its own socket.
struct Candidate {
    /// Its socket's name, the entry's place in the list.
    slot: u8,
    class: PathClass,
    address: IpAddr,
    local: IpAddr,
    bound: Option<u32>,
    /// The size of a full-size packet on this address (§3.8), under the answer's cap.
    size: usize,
    is_open: bool,
    /// Its socket could not be opened, or reports another local address, or the list no longer offers it.
    is_dropped: bool,
    hellos: u8,
    next_hello_at: i64,
    /// The token of its newest CHALLENGE and its lowest round trip.
    answer: Option<([u8; 16], i64)>,
}

impl Candidate {
    /// HELLOs go on until its CHALLENGE arrived or HELLO_ATTEMPTS went out.
    fn wants_hello(&self) -> bool {
        self.is_open && !self.is_dropped && self.answer.is_none() && self.hellos < HELLO_ATTEMPTS
    }
}

/// VALIDATING: HELLOs to every eligible address, and the choice.
pub(super) struct Probing {
    candidates: Vec<Candidate>,
    /// The host's port, the same on every address.
    port: u16,
    /// The answer's datagram cap.
    cap: u16,
    started_at: i64,
    first_hello_at: Option<i64>,
    /// HELLOs over all addresses, at most HELLOS_PER_ATTEMPT.
    hellos: u32,
    /// PATH_WINDOW after the first valid CHALLENGE.
    window_ends: Option<i64>,
}

/// The address the attempt uses, from ACTIVE on.
#[derive(Clone, Copy)]
pub(super) struct Chosen {
    class: PathClass,
    address: IpAddr,
    /// The interface the attempt's socket is bound to, when a router stands before the address.
    bound: Option<u32>,
    /// The answer's datagram cap, which a spare socket's HELLO is sized under too.
    cap: u16,
    /// The probe socket that became the attempt's own.
    slot: u8,
}

/// A strictly cheaper address the attempt probes from a spare socket while it presents.
struct Spare {
    /// Its socket's name, once the socket is asked for: when its first HELLO is due, not before, so a list
    /// that keeps changing opens no socket that sends nothing.
    slot: Option<u8>,
    address: IpAddr,
    local: IpAddr,
    bound: Option<u32>,
    size: usize,
    is_open: bool,
    /// Which of the UPGRADE_CANDIDATES lanes it probes in. A lane sends one HELLO per UPGRADE_INTERVAL.
    lane: usize,
    next_at: i64,
    /// A HELLO went out this round, and whether its CHALLENGE came.
    is_sent: bool,
    is_answered: bool,
    /// Rounds in a row that were answered.
    streak: u32,
    /// Its route went quiet: it gets no further HELLO, and its socket closes.
    is_quiet: bool,
}

/// What an attempt knows of one routed route: an address a router stands before, by the interface its socket
/// is bound to. It is kept for the attempt's life, whatever the list does meanwhile, so that an address a
/// host lists again and again draws no more than it would have drawn listed once.
struct RoutedRoute {
    address: IpAddr,
    interface: u32,
    /// Upgrade HELLOs sent to it.
    upgrade_hellos: u32,
    /// A CHALLENGE came from it, in the handshake or on a spare socket.
    is_heard: bool,
    /// It never answered and has had its QUIET_AFTER_ROUNDS upgrade HELLOs: no more go to it.
    is_quiet: bool,
}

/// PRESENTING: upgrade probes and their damping.
#[derive(Default)]
pub(super) struct Upgrade {
    spares: Vec<Spare>,
    slots_used: u8,
    /// When each lane last sent its HELLO, whichever address it then probed.
    lane_sent: [Option<i64>; UPGRADE_CANDIDATES],
    /// When the session last moved to a cheaper address, as its owner says (`ViewerEndpoint::upgraded_at`).
    last_at: Option<i64>,
    /// Every routed route this attempt sent a HELLO to.
    routed: Vec<RoutedRoute>,
}

impl Upgrade {
    /// The record of a routed route this attempt sends to, made when the first HELLO goes to it.
    fn routed_route(&mut self, address: IpAddr, interface: u32) -> &mut RoutedRoute {
        let is_it = |route: &RoutedRoute| route.address == address && route.interface == interface;
        let at = self.routed.iter().position(is_it).unwrap_or_else(|| {
            self.routed.push(RoutedRoute {
                address,
                interface,
                upgrade_hellos: 0,
                is_heard: false,
                is_quiet: false,
            });
            self.routed.len() - 1
        });
        &mut self.routed[at]
    }

    /// Whether this route went quiet. A route without a router never does.
    fn is_quiet(&self, address: IpAddr, bound: Option<u32>) -> bool {
        let is_it =
            |route: &&RoutedRoute| route.address == address && Some(route.interface) == bound;
        self.routed
            .iter()
            .find(is_it)
            .is_some_and(|route| route.is_quiet)
    }

    /// A lane no spare probes in. `plan_upgrades` keeps at most UPGRADE_CANDIDATES spares, so there is one.
    fn free_lane(&self) -> usize {
        let is_free = |lane: &usize| self.spares.iter().all(|spare| spare.lane != *lane);
        (0..UPGRADE_CANDIDATES).find(is_free).unwrap_or(0)
    }

    /// When a spare that is added now, in `lane`, sends its first HELLO: no sooner than UPGRADE_INTERVAL after
    /// the lane's last one, whatever address that went to. So the lanes together send UPGRADE_CANDIDATES
    /// HELLOs per UPGRADE_INTERVAL at most however often the list changes, and a host that keeps changing it
    /// gains none. It also keeps SPARE_STAGGER clear of the other lanes' HELLOs.
    fn first_probe_at(&self, now: i64, lane: usize) -> i64 {
        let spaced = self.lane_sent[lane].map_or(now, |at| at + UPGRADE_INTERVAL);
        let mut at = spaced.max(now);
        let planned = self.spares.iter().map(|spare| spare.next_at);
        let others: Vec<i64> = planned
            .chain(self.lane_sent.iter().flatten().copied())
            .collect();
        while let Some(other) = others
            .iter()
            .find(|other| (at - **other).abs() < SPARE_STAGGER)
        {
            at = other + SPARE_STAGGER;
        }
        at
    }

    fn spare_at(&self, slot: u8) -> Option<usize> {
        self.spares
            .iter()
            .position(|spare| spare.slot == Some(slot))
    }
}

/// Probe sockets of the handshake are named by their entry's place, 0 to 5. Spare sockets take names from here
/// on, so one name never means two sockets in one attempt's life.
const SPARE_SLOTS_FROM: u8 = 16;
/// The two HELLOs of one upgrade round go out this far apart: the host answers a new source at most once per
/// REVALIDATION_SPACING, and the second would otherwise never be answered.
const SPARE_STAGGER: i64 = 2 * REVALIDATION_SPACING;
/// A routed route that never answered gets this many upgrade HELLOs in an attempt and then none, however often
/// the list names it. With the handshake's HELLO_ATTEMPTS that is the most datagrams an attempt sends by one
/// route to an address that is not the host's: a viewer away from the host's site sends them into a network
/// that is not the host's.
const QUIET_AFTER_ROUNDS: u32 = 2;

/// One word per entry, a local address of the entry's own family, and only an address of a local network
/// called routed: a tailnet address is reached through its tunnel and by no router of a site.
fn fits(entries: &[PathEntry], eligible: &[Option<Via>]) -> bool {
    eligible.len() == entries.len()
        && entries.iter().zip(eligible).all(|(entry, via)| {
            via.is_none_or(|via| {
                via.local.is_ipv4() == entry.address.is_ipv4()
                    && (!via.is_routed() || is_local_network(entry.address))
            })
        })
}

impl ViewerEngine {
    // ---- the list -------------------------------------------------------------------------------------------------

    /// A DM_PATHS exactly as received, with the caller's word on each entry, in the list's order: the local
    /// address this viewer sends from, or None when the entry is skipped. From this call on it is the newest
    /// list, and the endpoint sends to no address outside it and to no entry without a local address.
    ///
    /// What that means depends on where the attempt stands:
    /// - IDLE, OFFERED: the list is kept. The answer that follows binds the attempt's keys to its bytes and
    ///   probes its eligible entries. The host binds its keys to the list it had sent when it accepted the
    ///   offer, and DM_PATHS and DM_ANSWER travel one ordered channel, so the newest list here when the answer
    ///   arrives is that very list.
    /// - VALIDATING: the keys stay bound to the list the answer found. An address the new list no longer
    ///   offers, skips, or names another local address for is no longer probed; none is added. With none left
    ///   the attempt stops with `superseded`, and its owner offers again against the new list.
    /// - ACTIVE, PRESENTING: when the address in use is no longer offered, is skipped, or is to be sent to from
    ///   another local address than the attempt's socket has, the attempt stops with `superseded`. Otherwise
    ///   it goes on, and the upgrade probes follow the new list.
    /// - FAILED, STOPPED: INVALID_STATE. The list belongs to the next attempt's endpoint.
    ///
    /// A list outside the rules fails the attempt with `invalid_answer`, whatever its state. A word that does
    /// not fit the list (another count, a local address of another family) is no word: the list is the newest
    /// all the same, with every entry skipped.
    pub fn paths(
        &mut self,
        now: i64,
        bytes: &[u8],
        eligible: &[Option<IpAddr>],
    ) -> Result<(), ApiError> {
        let direct = |local: &Option<IpAddr>| local.map(Via::direct);
        let eligible: Vec<Option<Via>> = eligible.iter().map(direct).collect();
        self.paths_via(now, bytes, &eligible)
    }

    /// [`Self::paths`] with the caller's fuller word on each entry: also whether a router stands between this
    /// viewer and the address, and then the interface its socket is bound to. Such an entry costs
    /// ROUTED_PENALTY more than its class in the choice and in the upgrade, its socket is opened bound to that
    /// interface, and one that stays silent is left alone after QUIET_AFTER_ROUNDS upgrade rounds. A word that
    /// calls an address routed that is of no local network does not fit the list. A word that names another
    /// interface for a route, or none where there was one, is another route, as another local address is.
    pub fn paths_via(
        &mut self,
        now: i64,
        bytes: &[u8],
        eligible: &[Option<Via>],
    ) -> Result<(), ApiError> {
        if self.version != DmVersion::V2 || self.state.is_terminal() {
            return Err(ApiError::InvalidState);
        }
        let Ok(entries) = paths::decode(bytes, self.allow_loopback) else {
            self.fail(now, Reason::InvalidAnswer, true);
            return Err(ApiError::InvalidArgument);
        };
        let is_fitting = fits(&entries, eligible);
        let words = eligible.iter().copied().chain(std::iter::repeat(None));
        let routes = entries.iter().zip(words).map(|(entry, via)| {
            let via = via.filter(|_| is_fitting);
            Route {
                class: entry.class,
                address: entry.address,
                local: via.map(|via| via.local),
                bound: via.and_then(|via| via.routed_through),
            }
        });
        self.paths = Some(Listed {
            bytes: bytes.to_vec(),
            routes: routes.collect(),
        });
        self.follow_list(now);
        if is_fitting {
            Ok(())
        } else {
            Err(ApiError::InvalidArgument)
        }
    }

    /// The newest list, applied to what a running attempt still sends (`paths`).
    fn follow_list(&mut self, now: i64) {
        match self.state {
            State::Validating => self.narrow_probing(now),
            State::Active | State::Presenting => self.keep_or_leave(now),
            _ => {}
        }
    }

    /// VALIDATING: every candidate the newest list no longer gives this very route to is dropped.
    fn narrow_probing(&mut self, now: i64) {
        let (Some(listed), Some(probing)) = (self.paths.as_ref(), self.probing.as_mut()) else {
            return;
        };
        for candidate in &mut probing.candidates {
            let own = (Some(candidate.local), candidate.bound);
            let route = listed.route_for(candidate.address);
            let is_kept = route.is_some_and(|route| (route.local, route.bound) == own);
            if !candidate.is_dropped && !is_kept {
                candidate.is_dropped = true;
                self.out.close.push(candidate.slot);
            }
        }
        if probing
            .candidates
            .iter()
            .all(|candidate| candidate.is_dropped)
        {
            self.stop(now, Reason::Superseded);
        } else {
            self.decide(now);
        }
    }

    /// ACTIVE, PRESENTING: the attempt goes on only while the newest list still gives the route its socket has.
    fn keep_or_leave(&mut self, now: i64) {
        let route = self
            .chosen
            .zip(self.paths.as_ref())
            .and_then(|(chosen, listed)| listed.route_for(chosen.address))
            .copied();
        let listed = route.and_then(|route| Some((route.local?, route.bound)));
        let own = self
            .session
            .as_ref()
            .and_then(|session| Some((session.local?, session.bound)));
        // A socket that is bound to an interface, or is not, is that route's alone.
        if listed.is_none() || listed != own {
            // Without CLOSE: that would be three more datagrams to an address the endpoint may no longer send
            // to. The host learns of the end from the DM_STATE on the signaling connection.
            self.stop_with(now, Reason::Superseded, false);
            return;
        }
        self.plan_upgrades(now);
    }

    /// When the session last moved to a cheaper address, on this crate's clock: an endpoint is one attempt, and
    /// the damping of upgrades spans attempts.
    pub fn upgraded_at(&mut self, at: i64) -> Result<(), ApiError> {
        if self.version != DmVersion::V2 {
            return Err(ApiError::InvalidState);
        }
        self.upgrade.last_at = Some(at);
        Ok(())
    }

    /// The class of the address the attempt chose. Never the address.
    pub fn selected_path(&self) -> Option<PathClass> {
        self.chosen.map(|chosen| chosen.class)
    }

    /// Whether a router stands between this viewer and the address the attempt chose. False before the choice.
    pub fn selected_is_routed(&self) -> bool {
        self.chosen.is_some_and(|chosen| chosen.bound.is_some())
    }

    /// The routed routes this attempt found silent, each an address and the interface it was tried through,
    /// for its owner to leave alone in the session's later attempts: while it runs, those that answered no
    /// HELLO and have had their QUIET_AFTER_ROUNDS upgrade HELLOs; once it has ended, every one it sent a
    /// HELLO to that never answered.
    pub fn silent_routed(&self) -> Vec<(IpAddr, u32)> {
        let has_ended = self.state.is_terminal();
        let is_silent = |route: &&RoutedRoute| route.is_quiet || (has_ended && !route.is_heard);
        let silent = self.upgrade.routed.iter().filter(is_silent);
        silent
            .map(|route| (route.address, route.interface))
            .collect()
    }

    /// Nothing is probed for an attempt that ended. The runtime closes every socket with the last one.
    pub(super) fn end_probes(&mut self) {
        self.probing = None;
        self.upgrade.spares.clear();
    }

    // ---- probing --------------------------------------------------------------------------------------------------

    /// After an accepted answer ("Probe"): one socket per entry the caller found eligible, each with the
    /// datagram size of its address under the answer's cap.
    ///
    /// With no eligible entry the attempt fails here, before a socket is asked for or a packet is sealed. The
    /// reason is `socket_error`: none of the host's addresses is one this computer may send to as its
    /// network stands, which is this computer's network and no fault of the host's UDP port. It is retried,
    /// where `bind_failed` would end the session after two and `no_hello` would lower the datagram cap.
    pub(super) fn start_probing(&mut self, now: i64, port: u16, cap: u16) {
        let candidates = self.candidates(now, cap);
        if candidates.is_empty() {
            self.session = None;
            self.fail(now, Reason::SocketError, true);
            return;
        }
        let sockets = candidates.iter().map(|candidate| ProbeSocket {
            slot: candidate.slot,
            target: SocketAddr::new(candidate.address, port),
            local: candidate.local,
            interface: candidate.bound,
        });
        self.out.open.extend(sockets);
        self.probing = Some(Probing {
            candidates,
            port,
            cap,
            started_at: now,
            first_hello_at: None,
            hellos: 0,
            window_ends: None,
        });
        self.set_state(now, State::Validating, Reason::None);
    }

    /// The eligible entries of the newest list, each named by its place in it.
    fn candidates(&self, now: i64, cap: u16) -> Vec<Candidate> {
        let routes = self.paths.iter().flat_map(|listed| &listed.routes);
        routes
            .enumerate()
            .filter_map(|(index, route)| {
                Some(Candidate {
                    slot: index as u8,
                    class: route.class,
                    address: route.address,
                    local: route.local?,
                    bound: route.bound,
                    size: datagram_size_on(route.address, cap) as usize,
                    is_open: false,
                    is_dropped: false,
                    hellos: 0,
                    next_hello_at: now,
                    answer: None,
                })
            })
            .collect()
    }

    /// The place of the candidate with the socket `slot`, while it is still probed.
    fn candidate_at(&self, slot: u8) -> Option<usize> {
        let candidates = &self.probing.as_ref()?.candidates;
        candidates
            .iter()
            .position(|candidate| candidate.slot == slot && !candidate.is_dropped)
    }

    /// The runtime opened (or could not open) a probe socket. One that could not be opened, or that reports
    /// another local address than its entry was found eligible for, is an entry that is skipped.
    pub fn probe_opened(&mut self, now: i64, slot: u8, ok: bool) {
        let Some(index) = self.candidate_at(slot) else {
            self.spare_opened(slot, ok);
            return;
        };
        if !ok {
            self.drop_candidate(now, index, false);
            return;
        }
        if let Some(probing) = self.probing.as_mut() {
            probing.candidates[index].is_open = true;
        }
        self.send_probe_hello(now, index);
    }

    fn spare_opened(&mut self, slot: u8, ok: bool) {
        match (self.upgrade.spare_at(slot), ok) {
            (Some(index), true) => self.upgrade.spares[index].is_open = true,
            (Some(index), false) => {
                self.upgrade.spares.remove(index);
            }
            // A socket nothing waits for any more.
            (None, true) => self.out.close.push(slot),
            (None, false) => {}
        }
    }

    /// §5.16 for a probe's send. One that failed for good (too large for its route, an error that is not
    /// temporary) ends that address's probing; one that fails for now is simply the HELLO that was lost.
    pub fn on_probe_report(&mut self, now: i64, slot: u8, report: SendReport) {
        // Only the handshake's own routes: a spare's fragmentation needed says nothing of the route an attempt
        // presents on, whose silence it would otherwise label path_mtu.
        if self.candidate_at(slot).is_some() {
            self.note_too_large(now, &report);
            if report.final_error() == Some(SendErrorClass::TooLarge) {
                self.too_large_at = Some(now);
            }
        }
        let is_final = matches!(
            report.final_error(),
            Some(SendErrorClass::TooLarge | SendErrorClass::AddressGone | SendErrorClass::Other)
        );
        if is_final {
            self.probe_failed(now, slot);
        }
    }

    /// A probe socket failed for good (a send too large for its route, an error that is not temporary): its
    /// address is not used.
    pub fn probe_failed(&mut self, now: i64, slot: u8) {
        if let Some(index) = self.candidate_at(slot) {
            self.drop_candidate(now, index, true);
            return;
        }
        if let Some(index) = self.upgrade.spare_at(slot) {
            self.upgrade.spares.remove(index);
            self.out.close.push(slot);
        }
    }

    /// An address the handshake can no longer use. With none left the attempt has nowhere to send, as when no
    /// entry was eligible.
    fn drop_candidate(&mut self, now: i64, index: usize, close: bool) {
        let Some(probing) = self.probing.as_mut() else {
            return;
        };
        probing.candidates[index].is_dropped = true;
        if close {
            self.out.close.push(probing.candidates[index].slot);
        }
        if probing
            .candidates
            .iter()
            .all(|candidate| candidate.is_dropped)
        {
            let reason = self.silent_path(Reason::SocketError);
            self.fail(now, reason, true);
        } else {
            self.decide(now);
        }
    }

    /// One HELLO to a candidate, of its address's size: at most HELLO_ATTEMPTS to one address and
    /// HELLOS_PER_ATTEMPT in all.
    fn send_probe_hello(&mut self, now: i64, index: usize) {
        let Some(probing) = self.probing.as_mut() else {
            return;
        };
        let candidate = &mut probing.candidates[index];
        if probing.hellos >= HELLOS_PER_ATTEMPT || candidate.hellos >= HELLO_ATTEMPTS {
            return;
        }
        let hello = Hello {
            viewer_send_us: now,
            attempt: candidate.hellos,
        };
        candidate.hellos += 1;
        candidate.next_hello_at = now + HELLO_INTERVAL;
        let (slot, size) = (candidate.slot, candidate.size);
        if let Some(interface) = candidate.bound {
            self.upgrade.routed_route(candidate.address, interface);
        }
        probing.hellos += 1;
        probing.first_hello_at.get_or_insert(now);
        if let Some(packet) = self.seal(now, HELLO, &hello.encode(), size - OVERHEAD, false) {
            self.out.probes.push((slot, packet));
        }
    }

    /// One datagram that reached a probe socket. Only a CHALLENGE means anything there: during the handshake it
    /// says its address answers, and on a spare socket that a cheaper address is reachable. It is never
    /// answered from there. The CHALLENGE_ACK goes out once, on the address the attempt chooses, since the
    /// host takes the first one it gets as the attempt's address.
    ///
    /// A datagram the runtime read from the chosen address's socket before it learned of the choice belongs to
    /// the attempt itself, and is taken as that.
    pub fn on_probe_datagram(&mut self, now: i64, arrival: i64, slot: u8, bytes: &mut [u8]) {
        if self.chosen.is_some_and(|chosen| chosen.slot == slot) {
            self.on_datagram(now, arrival, bytes);
            return;
        }
        if self.state.is_terminal()
            || self.state < State::Validating
            || self.fault_drops(now, bytes.len())
        {
            return;
        }
        let Some(challenge) = self.probe_challenge(now, bytes) else {
            return;
        };
        let rtt = arrival
            .saturating_sub(challenge.echoed_viewer_send_us)
            .max(0);
        if self.state == State::Validating {
            self.on_probe_challenge(now, slot, challenge.token, rtt);
        } else {
            self.on_spare_challenge(now, slot);
        }
    }

    /// The CHALLENGE in a datagram from a probe socket, by the receive checks of §5.4. None for anything else.
    fn probe_challenge(&mut self, now: i64, bytes: &mut [u8]) -> Option<Challenge> {
        if bytes.get(1).copied() != Some(CHALLENGE) {
            return None;
        }
        let length = bytes.len();
        let (session, offer) = (self.session.as_mut()?, self.offer.as_ref()?);
        let opened = open_packet(
            bytes,
            Direction::HostToViewer,
            offer.viewer_conn_id,
            session.datagram_size,
            &session.keys.receive,
            &mut session.replay,
        );
        let Some((header, body)) = opened else {
            self.counters.packets_rejected += 1;
            return None;
        };
        self.counters.packets_received += 1;
        self.counters.bytes_received += length as u64;
        if header.packet_type != CHALLENGE {
            return None;
        }
        let challenge = Challenge::decode(body);
        if challenge.is_none() {
            self.fail(now, Reason::InternalError, true);
        }
        challenge
    }

    fn on_probe_challenge(&mut self, now: i64, slot: u8, token: [u8; 16], rtt: i64) {
        let Some(index) = self.candidate_at(slot) else {
            return;
        };
        let Some(probing) = self.probing.as_mut() else {
            return;
        };
        let candidate = &mut probing.candidates[index];
        let lowest = candidate
            .answer
            .map_or(rtt, |(_, earlier)| earlier.min(rtt));
        candidate.answer = Some((token, lowest));
        let heard = (candidate.address, candidate.bound);
        probing.window_ends.get_or_insert(now + PATH_WINDOW);
        if let (address, Some(interface)) = heard {
            self.upgrade.routed_route(address, interface).is_heard = true;
        }
        self.decide(now);
    }

    /// "Choice": at once when an address of the lowest cost still probed has answered, since nothing cheaper
    /// can; otherwise when PATH_WINDOW ends. The lowest cost among the answered, ties by the lower round trip.
    fn decide(&mut self, now: i64) {
        let Some(probing) = self.probing.as_mut() else {
            return;
        };
        let probed = || {
            probing
                .candidates
                .iter()
                .filter(|candidate| !candidate.is_dropped)
        };
        let cost_of = |candidate: &Candidate| cost(candidate.class, candidate.bound.is_some());
        let cheapest = probed().map(cost_of).min();
        let best = probed()
            .filter_map(|candidate| {
                let (_, rtt) = candidate.answer?;
                Some((cost_of(candidate), rtt, candidate.slot))
            })
            .min();
        let is_window_over = probing.window_ends.is_some_and(|at| now >= at);
        let choice = match best {
            Some((cost, _, slot)) if is_window_over || Some(cost) == cheapest => Some(slot),
            // The one address that had answered is no longer probed: the handshake's own timeout counts again.
            None if is_window_over => {
                probing.window_ends = None;
                None
            }
            _ => None,
        };
        if let Some(slot) = choice {
            self.choose(now, slot);
        }
    }

    /// The attempt takes the address of `slot`: its socket, its datagram size, and the one CHALLENGE_ACK.
    fn choose(&mut self, now: i64, slot: u8) {
        let Some(probing) = self.probing.take() else {
            return;
        };
        let candidates = &probing.candidates;
        let chosen = candidates
            .iter()
            .find(|candidate| candidate.slot == slot)
            .and_then(|candidate| Some((candidate, candidate.answer?)));
        let (Some((candidate, (token, rtt))), Some(session)) = (chosen, self.session.as_mut())
        else {
            self.fail(now, Reason::InternalError, true);
            return;
        };
        session.datagram_size = candidate.size;
        session.negotiated_datagram_size = candidate.size;
        session.target = Some(SocketAddr::new(candidate.address, probing.port));
        session.local = Some(candidate.local);
        session.bound = candidate.bound;
        let shard_size = candidate.size - OVERHEAD - SHARD_HEADER_LEN;
        let mut reassembly = Reassembly::new(shard_size, session.codec);
        reassembly.require_initial_idr();
        self.reassembly = Some(reassembly);
        self.chosen = Some(Chosen {
            class: candidate.class,
            address: candidate.address,
            bound: candidate.bound,
            cap: probing.cap,
            slot,
        });
        self.out.adopt = Some(slot);
        self.become_active(now, token, rtt);
    }

    /// ACTIVE on the chosen address, as a version 1 attempt is on its first CHALLENGE (§6.1).
    fn become_active(&mut self, now: i64, token: [u8; 16], rtt: i64) {
        self.send_challenge_ack(now, token);
        self.rtt_sample(rtt);
        self.handshake.token = Some(token);
        self.handshake.active_at = now;
        self.last_fullsize_at = now;
        self.last_host_at = now;
        self.set_state(now, State::Active, Reason::None);
        self.send_periodic_ping(now);
    }

    /// When the handshake needs its timer: the next HELLO, and the window's end or the handshake's.
    pub(super) fn probing_deadline(&self) -> Option<i64> {
        let probing = self.probing.as_ref()?;
        let since = probing.first_hello_at.unwrap_or(probing.started_at);
        let waits = probing.window_ends.unwrap_or(since + HANDSHAKE_TIMEOUT);
        let hello = probing
            .candidates
            .iter()
            .filter(|candidate| probing.hellos < HELLOS_PER_ATTEMPT && candidate.wants_hello())
            .map(|candidate| candidate.next_hello_at)
            .min();
        Some(hello.map_or(waits, |hello| hello.min(waits)))
    }

    pub(super) fn probing_timers(&mut self, now: i64) {
        let Some(probing) = self.probing.as_ref() else {
            return;
        };
        let since = probing.first_hello_at.unwrap_or(probing.started_at);
        match probing.window_ends {
            Some(at) if now >= at => {
                self.decide(now);
                return;
            }
            // Nothing answered on any address: the design's `no_hello`.
            None if now - since >= HANDSHAKE_TIMEOUT => {
                self.fail(now, self.silent_path(Reason::NoHello), true);
                return;
            }
            _ => {}
        }
        let due: Vec<usize> = probing
            .candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| candidate.wants_hello() && now >= candidate.next_hello_at)
            .map(|(index, _)| index)
            .collect();
        for index in due {
            self.send_probe_hello(now, index);
        }
    }

    /// Tests: what a datagram on a probe socket may change.
    #[cfg(test)]
    pub(super) fn probing_digest(&self) -> Option<(usize, Option<i64>)> {
        let probing = self.probing.as_ref()?;
        let answered = probing.candidates.iter().filter(|c| c.answer.is_some());
        Some((answered.count(), probing.window_ends))
    }

    // ---- upgrade probes -------------------------------------------------------------------------------------------

    /// The routes worth moving to ("Upgrade"): at most UPGRADE_CANDIDATES eligible entries strictly cheaper than
    /// the address in use, the cheapest first, each with the local address to probe it from and the interface
    /// its socket is bound to. An entry reached through a router costs more than its class, here as in the
    /// choice, and a routed route that went quiet is no longer wanted. The same address without a router is
    /// another route, and is wanted as any is.
    fn wanted_spares(&self) -> Vec<(IpAddr, IpAddr, Option<u32>)> {
        let (Some(chosen), Some(listed)) = (self.chosen, self.paths.as_ref()) else {
            return Vec::new();
        };
        let in_use = cost(chosen.class, chosen.bound.is_some());
        let mut cheaper: Vec<(u8, IpAddr, IpAddr, Option<u32>)> = listed
            .routes
            .iter()
            .filter(|route| route.cost() < in_use)
            .filter(|route| !self.upgrade.is_quiet(route.address, route.bound))
            .filter_map(|route| Some((route.cost(), route.address, route.local?, route.bound)))
            .collect();
        // The list is ascending by class, so a routed entry can stand before a cheaper one of its class.
        cheaper.sort_by_key(|(cost, ..)| *cost);
        let wanted = cheaper.into_iter().take(UPGRADE_CANDIDATES);
        wanted
            .map(|(_, address, local, bound)| (address, local, bound))
            .collect()
    }

    /// The spares the newest list calls for: the sockets of those it no longer does close, and each new one
    /// is planned. A new one's socket opens when its first HELLO is due.
    pub(super) fn plan_upgrades(&mut self, now: i64) {
        if self.state != State::Presenting {
            return;
        }
        let wanted = self.wanted_spares();
        let (kept, closed): (Vec<Spare>, Vec<Spare>) = std::mem::take(&mut self.upgrade.spares)
            .into_iter()
            .partition(|spare| wanted.contains(&(spare.address, spare.local, spare.bound)));
        self.upgrade.spares = kept;
        self.out
            .close
            .extend(closed.iter().filter_map(|spare| spare.slot));
        for (address, local, bound) in wanted {
            let is_open = self
                .upgrade
                .spares
                .iter()
                .any(|spare| spare.address == address);
            if !is_open {
                self.add_spare(now, address, local, bound);
            }
        }
    }

    /// One more spare, in a lane no other spare has, with its first HELLO when the lane is free for one.
    fn add_spare(&mut self, now: i64, address: IpAddr, local: IpAddr, bound: Option<u32>) {
        let Some(chosen) = self.chosen else {
            return;
        };
        let lane = self.upgrade.free_lane();
        let next_at = self.upgrade.first_probe_at(now, lane);
        self.upgrade.spares.push(Spare {
            slot: None,
            address,
            local,
            bound,
            size: datagram_size_on(address, chosen.cap) as usize,
            is_open: false,
            lane,
            next_at,
            is_sent: false,
            is_answered: false,
            streak: 0,
            is_quiet: false,
        });
    }

    /// Asks for the socket of a spare whose first HELLO is due. Names are never used twice in an attempt, and
    /// a spare that finds none left stays without a socket.
    fn open_spare(&mut self, now: i64, index: usize) {
        let port = self.session.as_ref().and_then(|session| session.target);
        let name = SPARE_SLOTS_FROM.checked_add(self.upgrade.slots_used);
        let spare = &mut self.upgrade.spares[index];
        let (Some(port), Some(slot)) = (port.map(|target| target.port()), name) else {
            spare.next_at = now + UPGRADE_INTERVAL;
            return;
        };
        spare.slot = Some(slot);
        self.upgrade.slots_used += 1;
        self.out.open.push(ProbeSocket {
            slot,
            target: SocketAddr::new(spare.address, port),
            local: spare.local,
            interface: spare.bound,
        });
    }

    /// One HELLO to each spare whose round is due, every UPGRADE_INTERVAL. They are no part of the handshake's
    /// HELLOs and its bound: at most UPGRADE_CANDIDATES go out per round.
    pub(super) fn upgrade_timers(&mut self, now: i64) {
        if self.state != State::Presenting {
            return;
        }
        for index in 0..self.upgrade.spares.len() {
            let spare = &self.upgrade.spares[index];
            match (now >= spare.next_at, spare.slot, spare.is_open) {
                (true, None, _) => self.open_spare(now, index),
                (true, Some(_), true) => self.probe_spare(now, index),
                _ => {}
            }
        }
        self.let_quiet_spares_go();
        self.maybe_upgrade(now);
    }

    /// The spares whose routes went quiet this turn: their sockets close.
    fn let_quiet_spares_go(&mut self) {
        let (quiet, kept): (Vec<Spare>, Vec<Spare>) = std::mem::take(&mut self.upgrade.spares)
            .into_iter()
            .partition(|spare| spare.is_quiet);
        self.upgrade.spares = kept;
        for spare in quiet {
            self.out.close.extend(spare.slot);
        }
    }

    /// A spare's next round. One that went unanswered ends the address's run, and a routed route that never
    /// answered this attempt gets no round once QUIET_AFTER_ROUNDS upgrade HELLOs went to it: the count is the
    /// route's, so a spare that a list took away and brought back starts no new one.
    fn probe_spare(&mut self, now: i64, index: usize) {
        let (address, bound) = {
            let spare = &self.upgrade.spares[index];
            (spare.address, spare.bound)
        };
        if let Some(interface) = bound {
            let route = self.upgrade.routed_route(address, interface);
            if !route.is_heard && route.upgrade_hellos >= QUIET_AFTER_ROUNDS {
                route.is_quiet = true;
                self.upgrade.spares[index].is_quiet = true;
                return;
            }
            route.upgrade_hellos += 1;
        }
        let spare = &mut self.upgrade.spares[index];
        if spare.is_sent && !spare.is_answered {
            spare.streak = 0;
        }
        spare.is_sent = true;
        spare.is_answered = false;
        spare.next_at = now + UPGRADE_INTERVAL;
        let (Some(slot), size, lane) = (spare.slot, spare.size, spare.lane) else {
            return;
        };
        self.upgrade.lane_sent[lane] = Some(now);
        let hello = Hello {
            viewer_send_us: now,
            attempt: 0,
        };
        if let Some(packet) = self.seal(now, HELLO, &hello.encode(), size - OVERHEAD, false) {
            self.out.probes.push((slot, packet));
        }
    }

    fn on_spare_challenge(&mut self, now: i64, slot: u8) {
        let Some(index) = self.upgrade.spare_at(slot) else {
            return;
        };
        let spare = &mut self.upgrade.spares[index];
        if spare.is_sent && !spare.is_answered {
            spare.is_answered = true;
            spare.streak += 1;
        }
        if let (address, Some(interface)) = (spare.address, spare.bound) {
            self.upgrade.routed_route(address, interface).is_heard = true;
        }
        self.maybe_upgrade(now);
    }

    fn is_upgrade_reachable(&self) -> bool {
        let spares = &self.upgrade.spares;
        spares.iter().any(|spare| spare.streak >= UPGRADE_ROUNDS)
    }

    /// When the damping lets the attempt move: UPGRADE_MIN_AGE after it started, and UPGRADE_SPACING after the
    /// session's last upgrade.
    fn upgrade_allowed_at(&self) -> Option<i64> {
        let started = self.offer.as_ref()?.sent_at;
        let last = self.upgrade.last_at;
        let spaced = last.map_or(i64::MIN, |at| at.saturating_add(UPGRADE_SPACING));
        Some((started + UPGRADE_MIN_AGE).max(spaced))
    }

    /// When the upgrade probes need the timer: each spare's next round, and the end of the damping once an
    /// address is reachable.
    pub(super) fn upgrade_deadline(&self) -> Option<i64> {
        if self.state != State::Presenting {
            return None;
        }
        // A spare whose socket was asked for and is not open yet has nothing to do until it is.
        let is_waiting = |spare: &&Spare| spare.slot.is_none() || spare.is_open;
        let spares = self.upgrade.spares.iter().filter(is_waiting);
        let round = spares.map(|spare| spare.next_at).min();
        let allowed = self
            .upgrade_allowed_at()
            .filter(|_| self.is_upgrade_reachable());
        [round, allowed].into_iter().flatten().min()
    }

    /// A cheaper address answered UPGRADE_ROUNDS rounds in a row and the damping allows: the attempt stops with
    /// `superseded`, which is not a failure, and its owner starts the next one.
    fn maybe_upgrade(&mut self, now: i64) {
        if self.state == State::Presenting
            && self.is_upgrade_reachable()
            && self.upgrade_allowed_at().is_some_and(|at| now >= at)
        {
            self.stop(now, Reason::Superseded);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;
    use std::sync::Arc;

    use crate::consts::{DATAGRAM_LAN, SECOND};
    use crate::host::engine::{EngineConfig, HostEngine};
    use crate::host::HostInputSink;
    use crate::net::SendErrorClass;
    use crate::reason::Reason;
    use crate::sim::world::{viewer_address, FakeInterfaces, Side, World};
    use crate::v2::{PathClass, PathEntry};
    use crate::viewer::engine::{State, ViewerEngine};

    fn v2_world_single_wired() -> World {
        let host_ip = IpAddr::from([10, 0, 2, 10]);
        let entries = [PathEntry {
            class: PathClass::Wired,
            address: host_ip,
        }];
        let mut world = World::clean(7);
        world.standalone = true;
        let input: Arc<dyn HostInputSink> = world.sink.clone();
        let mut host = HostEngine::standalone(
            EngineConfig {
                enabled: true,
                allow_loopback: false,
                encoders: crate::CodecSet::H264_ONLY,
            },
            Some(input),
        );
        host.set_binding([0xb1; 32]).expect("binding");
        world.host = host;
        world.viewer = ViewerEngine::standalone(true, false);
        world.interfaces = FakeInterfaces(vec![host_ip]);
        world.eligible = vec![(host_ip, viewer_address(0).ip())];
        world
            .host
            .set_paths(world.now, &entries)
            .expect("valid paths");
        world.run_for(0);
        world
    }

    /// Regression for S2#16: when local-MTU `EMSGSIZE` (`SendErrorClass::TooLarge`) drops the last
    /// candidate during v2 probing, `drop_candidate` must classify the failure as `Reason::PathMtu`
    /// via `silent_path(Reason::SocketError)` so the retry policy steps `datagram_cap` down (1400 -> 1200).
    /// Non-MTU socket errors (e.g. `AddressGone`) continue to report `Reason::SocketError`.
    #[test]
    fn probe_local_mtu_too_large_fails_with_path_mtu_not_socket_error() {
        let mut too_large = v2_world_single_wired();
        too_large.send_errors = Some(Box::new(|_, side, _| {
            (side == Side::Viewer).then_some(SendErrorClass::TooLarge)
        }));
        too_large.offer_standalone([0xb1; 32], DATAGRAM_LAN);
        too_large.run_for(SECOND);
        assert_eq!(too_large.state(), State::Failed);
        assert_eq!(too_large.viewer.reason, Reason::PathMtu);

        let mut gone = v2_world_single_wired();
        gone.send_errors = Some(Box::new(|_, side, _| {
            (side == Side::Viewer).then_some(SendErrorClass::AddressGone)
        }));
        gone.offer_standalone([0xb1; 32], DATAGRAM_LAN);
        gone.run_for(SECOND);
        assert_eq!(gone.state(), State::Failed);
        assert_eq!(gone.viewer.reason, Reason::SocketError);
    }
}
