//! A protected relay's handouts (§2, §5.3 and §5.4 of
//! `docs/superpowers/specs/2026-11-23-guest-route-handout-design.md`): a page's ask at
//! `POST /g/<id>?side=handout`, the host's message on its seat and the page's answer.
//!
//! An ask takes no seat, pairs nothing, asks billing nothing, counts no bytes and sends nothing
//! to a guest seat. It reads the link's slot and never makes one. Whether a guest is seated or
//! paired does not matter (R2).
//!
//! The locks, in their one order: the splice's slots lock, then [`Desk::counts`]. The waiters'
//! lock is never held with either, and none is held across an await.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};

use rdx_guest::LinkId;
use tokio::{
    net::TcpStream,
    sync::Notify,
    time::{sleep_until, Instant},
};

use super::{
    host_id, link_of, pipe_name, write_response, write_status, ClaimHeader, Handouts, Hub,
    IpPrefix, Key, LaneHeader, Length, Out, ProofHeader, Request, RouteHeader, Seat, SeatHeader,
    Slot, TicketHeader, WebGrantHeader, MAX_SLOTS, NO_STORE,
};
use crate::{
    lane::RelayText,
    route::{
        web_route_claim, Authority, HandoutAnswer, HandoutKey, HANDOUTS_PER_LINK, HANDOUT_WAIT,
        HANDOUT_WAITERS, HANDOUT_WINDOW,
    },
    web_grant::RelayGrant,
    web_seat::SeatOf,
};

const JSON: &str = "application/json";
/// Maximum `POST ?side=handout` requests per [`HANDOUT_WINDOW`] per non-loopback IP prefix.
const HANDOUTS_PER_IP: usize = 12;
/// Maximum concurrent waiting handout asks per non-loopback IP prefix.
const MAX_WAITERS_PER_IP: usize = 4;
/// Maximum distinct IP prefixes tracked in the handout rate-limit table.
const MAX_HANDOUT_IPS: usize = 4096;

/// What a relay with handouts keeps for them: its key and authority, the count of each link's
/// handouts, per-IP request rates and the asks that wait for a host.
pub(super) struct Desk {
    key: HandoutKey,
    authority: Authority,
    is_rig: bool,
    /// Taken only with the splice's slots lock held, and after it.
    counts: Mutex<Counts>,
    /// Never taken with another lock held.
    ip_rates: Mutex<IpRates>,
    /// Never taken with another lock held.
    waiters: Mutex<Waiters>,
}

impl Desk {
    pub(super) fn new(handouts: Handouts) -> Self {
        Self {
            key: handouts.key,
            authority: handouts.authority,
            is_rig: handouts.is_rig,
            counts: Mutex::default(),
            ip_rates: Mutex::default(),
            waiters: Mutex::default(),
        }
    }

    pub(super) fn is_rig(&self) -> bool {
        self.is_rig
    }

    /// A host seat of `target` sat down: the ask waiting for it, if any, looks again. The permit
    /// is kept when that ask is not yet waiting, so a seat that sits down between its look and its
    /// wait is never missed.
    pub(super) fn wake(&self, target: Target) {
        let waiters = self.waiters.lock().expect("handout waiters");
        if let Some((waiter, _)) = waiters.by_target.get(&target) {
            waiter.notify_one();
        }
    }

    fn allow_ip(&self, prefix: IpPrefix, now: Instant) -> bool {
        self.ip_rates
            .lock()
            .expect("handout ip rates")
            .allow(prefix, now)
    }
}

/// Bounded sliding-window request rate limiter per non-loopback [`IpPrefix`] for handout asks.
#[derive(Default)]
struct IpRates {
    by_ip: HashMap<IpPrefix, VecDeque<Instant>>,
    order: VecDeque<IpPrefix>,
}

impl IpRates {
    fn allow(&mut self, prefix: IpPrefix, now: Instant) -> bool {
        if let Some(times) = self.by_ip.get_mut(&prefix) {
            while times
                .front()
                .is_some_and(|at| now.saturating_duration_since(*at) >= HANDOUT_WINDOW)
            {
                times.pop_front();
            }
            if times.len() >= HANDOUTS_PER_IP {
                return false;
            }
            times.push_back(now);
            return true;
        }
        if self.by_ip.len() >= MAX_HANDOUT_IPS {
            while let Some(oldest) = self.order.pop_front() {
                if self.by_ip.remove(&oldest).is_some() {
                    break;
                }
            }
        }
        let mut times = VecDeque::with_capacity(HANDOUTS_PER_IP);
        times.push_back(now);
        self.by_ip.insert(prefix, times);
        self.order.push_back(prefix);
        true
    }
}

/// Active handout waiters indexed by target and counted per non-loopback [`IpPrefix`].
#[derive(Default)]
struct Waiters {
    by_target: HashMap<Target, (Arc<Notify>, Option<IpPrefix>)>,
    by_ip: HashMap<IpPrefix, usize>,
}

/// The instants each target was handed out at in the last [`HANDOUT_WINDOW`], by target id and not
/// by its slot, so that a host that leaves and sits down again does not start the count over.
///
/// It holds at most [`MAX_SLOTS`] targets: a new target while that many are counted is handed
/// nothing. That bound is what `route::USED_TICKETS` reckons with: at most HANDOUTS_PER_LINK (6)
/// handouts a target a window, two tickets each, 512 targets, so 2 × 6 × 512 = 6144 tickets at
/// most, each kept 35 s (less than a window) in the direct machine's used set of 8192.
#[derive(Default)]
struct Counts(HashMap<Target, VecDeque<Instant>>);

impl Counts {
    /// Whether `target` may be handed one more at `now`. Every handout older than the window is
    /// forgotten first, and with it every target whose newest is.
    fn has_room(&mut self, target: Target, now: Instant) -> bool {
        self.0.retain(|_, handed| {
            while handed
                .front()
                .is_some_and(|at| now.saturating_duration_since(*at) >= HANDOUT_WINDOW)
            {
                handed.pop_front();
            }
            !handed.is_empty()
        });
        match self.0.get(&target) {
            Some(handed) => handed.len() < HANDOUTS_PER_LINK,
            None => self.0.len() < MAX_SLOTS,
        }
    }

    fn count(&mut self, target: Target, now: Instant) {
        self.0.entry(target).or_default().push_back(now);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Target {
    Link(LinkId),
    Web(SeatOf),
}

/// `POST /g/<id>?side=handout` or `POST /w/<host>?side=handout`. Not found on a relay without
/// handouts; the pre-flight refused; not found for a path that names no link or (when Web Connect
/// is configured) host; a bad request in any other form than §5.3's; a Web Connect ask requires a
/// verified `WebGrant` in `x-rdx-web-grant` matching `host` (400 if absent/malformed, 403 if
/// invalid/expired/mismatched); else the answer, after a wait for a host where none is seated.
pub(super) async fn ask(
    stream: TcpStream,
    policy: &str,
    hub: &Hub,
    request: &Request<'_>,
    ip_prefix: Option<IpPrefix>,
) -> std::io::Result<()> {
    let Some(desk) = hub.role.handouts() else {
        return write_status(stream, policy, 404, "Not Found", &[]).await;
    };
    if hub
        .meter
        .as_ref()
        .is_some_and(|meter| meter.client_ip_header().is_some())
        && request.client_ip.address().is_none()
    {
        return write_status(stream, policy, 400, "Bad Request", &[]).await;
    }
    if request.method == "OPTIONS" {
        return write_status(stream, policy, 405, "Method Not Allowed", &[]).await;
    }
    let target = if let Some(id) = link_of(request.path) {
        if !is_ask(request) || !matches!(request.web_grant, WebGrantHeader::Absent) {
            return write_status(stream, policy, 400, "Bad Request", &[]).await;
        }
        Target::Link(id)
    } else if let Some(web) = hub.web.as_ref() {
        let Some(host) = request.path.strip_prefix("/w/").and_then(host_id) else {
            return write_status(stream, policy, 404, "Not Found", &[]).await;
        };
        if !is_ask(request) {
            return write_status(stream, policy, 400, "Bad Request", &[]).await;
        }
        let WebGrantHeader::One(grant_bytes) = &request.web_grant else {
            return write_status(stream, policy, 400, "Bad Request", &[]).await;
        };
        let checked = RelayGrant::check(grant_bytes, &web.key, SystemTime::now())
            .ok()
            .filter(|checked| checked.host == host);
        let Some(checked) = checked else {
            return write_status(stream, policy, 403, "Forbidden", &[]).await;
        };
        Target::Web(SeatOf {
            holder: checked.holder,
            host: checked.host,
        })
    } else {
        return write_status(stream, policy, 404, "Not Found", &[]).await;
    };
    if let Some(prefix) = ip_prefix {
        if !desk.allow_ip(prefix, Instant::now()) {
            let answer = HandoutAnswer::NoHandout.text();
            return write_response(stream, policy, 200, "OK", JSON, NO_STORE, answer.as_bytes())
                .await;
        }
    }
    let answer = answer(hub, desk, target, &stream, ip_prefix).await.text();
    write_response(stream, policy, 200, "OK", JSON, NO_STORE, answer.as_bytes()).await
}

/// A `POST` with exactly one `x-rdx-route: 1`, no `Upgrade`, no body and none of a seat's or a
/// lane's headers. Its body, if it sent one regardless, is never read.
fn is_ask(request: &Request<'_>) -> bool {
    request.method == "POST"
        && !request.has_upgrade_header
        && request.route_header == RouteHeader::One
        && request.length != Length::Other
        && !request.has_transfer_encoding
        && matches!(request.ticket, TicketHeader::Absent)
        && matches!(request.claim, ClaimHeader::Absent)
        && matches!(request.seat, SeatHeader::Absent)
        && request.lane_header == LaneHeader::Absent
        && matches!(request.proof, ProofHeader::Absent)
}

/// The answer to an ask of `id`: handed out at once where a host is seated, else once one sits
/// down within [`HANDOUT_WAIT`], else none. Past the waiters a relay holds, or a second for one
/// link, none at once; and none once the page hangs up.
async fn answer(
    hub: &Hub,
    desk: &Desk,
    target: Target,
    stream: &TcpStream,
    ip_prefix: Option<IpPrefix>,
) -> HandoutAnswer {
    let deadline = Instant::now() + HANDOUT_WAIT;
    if let Some(said) = hand_target(hub, desk, target) {
        return said;
    }
    let Some(waiter) = Waiter::register(desk, target, ip_prefix) else {
        return HandoutAnswer::NoHandout;
    };
    // Registered before each look, so a host that sits down after it wakes this wait.
    loop {
        if let Some(said) = hand_target(hub, desk, target) {
            return said;
        }
        tokio::select! {
            biased;
            () = waiter.notify.notified() => {}
            () = sleep_until(deadline) => return HandoutAnswer::NoHandout,
            () = hung_up(stream) => return HandoutAnswer::NoHandout,
        }
    }
}

fn hand_target(hub: &Hub, desk: &Desk, target: Target) -> Option<HandoutAnswer> {
    match target {
        Target::Link(id) => hand(hub, desk, id),
        Target::Web(of) => hand_web(hub, desk, of),
    }
}

/// Hands out signed direct-machine route tickets for a waiting, route-capable Web Connect standby
/// matching the exact verified `(holder, host)` pair, binding the host ticket's claim to
/// `web_route_claim(holder, host)`.
fn hand_web(hub: &Hub, desk: &Desk, of: SeatOf) -> Option<HandoutAnswer> {
    let Some(drawn) = Drawn::draw() else {
        return Some(HandoutAnswer::NoHandout);
    };
    let web = hub.web.as_ref()?;
    let state = web.state.lock().expect("web standbys");
    let standby = state
        .standbys
        .get(&of)
        .filter(|standby| !*standby.seat.stop.borrow() && standby.seat.is_route_capable)?;
    let target = Target::Web(of);
    let now = Instant::now();
    let mut counts = desk.counts.lock().expect("handout counts");
    if !counts.has_room(target, now) {
        return Some(HandoutAnswer::NoHandout);
    }
    let claim = web_route_claim(of.holder, of.host);
    let handout = desk.key.mint(
        LinkId::from_bytes(of.host),
        drawn.handout,
        claim,
        drawn.issued_ms,
    );
    counts.count(target, now);
    let message = RelayText::Handout {
        authority: desk.authority.clone(),
        ticket: handout.host,
    };
    if standby.handout_tx.try_send(message.text()).is_err() {
        return Some(HandoutAnswer::NoHandout);
    }
    Some(HandoutAnswer::Handout {
        authority: desk.authority.clone(),
        ticket: handout.guest,
    })
}

/// Once the asker's connection has ended. Bytes it sent after its request (it should send none)
/// are left unread, and the wait then runs its course.
async fn hung_up(stream: &TcpStream) {
    let mut probe = [0u8; 1];
    match stream.peek(&mut probe).await {
        Ok(0) | Err(_) => {}
        Ok(_) => std::future::pending().await,
    }
}

/// An ask's place among those waiting, given back when it is dropped, however its wait ends.
struct Waiter<'a> {
    desk: &'a Desk,
    target: Target,
    notify: Arc<Notify>,
}

impl<'a> Waiter<'a> {
    /// A place, unless [`HANDOUT_WAITERS`] wait already, one waits for `target`, or `ip_prefix`
    /// already holds [`MAX_WAITERS_PER_IP`] waiting asks.
    fn register(desk: &'a Desk, target: Target, ip_prefix: Option<IpPrefix>) -> Option<Self> {
        let mut waiters = desk.waiters.lock().expect("handout waiters");
        if waiters.by_target.len() >= HANDOUT_WAITERS || waiters.by_target.contains_key(&target) {
            return None;
        }
        if let Some(prefix) = ip_prefix {
            if waiters.by_ip.get(&prefix).copied().unwrap_or(0) >= MAX_WAITERS_PER_IP {
                return None;
            }
            *waiters.by_ip.entry(prefix).or_insert(0) += 1;
        }
        let notify = Arc::new(Notify::new());
        waiters
            .by_target
            .insert(target, (Arc::clone(&notify), ip_prefix));
        Some(Self {
            desk,
            target,
            notify,
        })
    }
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        let mut waiters = self
            .desk
            .waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let is_own = waiters
            .by_target
            .get(&self.target)
            .is_some_and(|(own, _)| Arc::ptr_eq(own, &self.notify));
        if is_own {
            if let Some((_, Some(prefix))) = waiters.by_target.remove(&self.target) {
                if let Some(count) = waiters.by_ip.get_mut(&prefix) {
                    *count -= 1;
                    if *count == 0 {
                        waiters.by_ip.remove(&prefix);
                    }
                }
            }
        }
    }
}

/// The answer while `id`'s slot has a host seat, or `None` while it has none (no slot either).
///
/// Check, count, mint and the host's message are one step under the splice's slots lock: the
/// host's message is in its writer's queue before the page's answer is made, and ahead of any
/// stop, which still drains it to the host. Two signatures are the only work done under it.
fn hand(hub: &Hub, desk: &Desk, id: LinkId) -> Option<HandoutAnswer> {
    let Some(drawn) = Drawn::draw() else {
        return Some(HandoutAnswer::NoHandout);
    };
    let slots = hub.slots.lock().expect("splice slots");
    let slot = slots.get(&Key::Link(id))?;
    let host = slot.host.as_ref()?;
    Some(hand_to(desk, id, slot, host, drawn, Instant::now()))
}

/// §5.3's order for a present host seat: its conditions, the link's count, the mint, then the
/// host's message with `try_send`. A message that does not fit answers none, and its mint still
/// counts; one refused before the mint does not.
fn hand_to(
    desk: &Desk,
    id: LinkId,
    slot: &Slot,
    host: &Seat,
    drawn: Drawn,
    now: Instant,
) -> HandoutAnswer {
    let Some(claim) = claim_of(slot, host) else {
        return HandoutAnswer::NoHandout;
    };
    let target = Target::Link(id);
    let mut counts = desk.counts.lock().expect("handout counts");
    if !counts.has_room(target, now) {
        return HandoutAnswer::NoHandout;
    }
    let handout = desk.key.mint(id, drawn.handout, claim, drawn.issued_ms);
    counts.count(target, now);
    let message = RelayText::Handout {
        authority: desk.authority.clone(),
        ticket: handout.host,
    };
    if host.tx.try_send(Out::Text(message.text())).is_err() {
        return HandoutAnswer::NoHandout;
    }
    HandoutAnswer::Handout {
        authority: desk.authority.clone(),
        ticket: handout.guest,
    }
}

/// The claim key a host seat is handed out for: one that is not stopping, sent exactly one
/// `x-rdx-route: 1`, and carries the claim identity its slot pinned.
fn claim_of(slot: &Slot, host: &Seat) -> Option<[u8; 32]> {
    if *host.stop.borrow() || !host.is_route_capable {
        return None;
    }
    let (pinned, seated) = (slot.identity?, host.identity?);
    let is_pinned =
        pinned.public_key == seated.public_key && pinned.generation == seated.generation;
    is_pinned.then_some(seated.public_key)
}

/// A handout's id from the system's random source and its time on this machine's wall clock,
/// drawn before the slots lock is taken.
struct Drawn {
    handout: [u8; 16],
    issued_ms: u64,
}

impl Drawn {
    fn draw() -> Option<Self> {
        let handout = pipe_name()?;
        let since = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        let issued_ms = u64::try_from(since.as_millis()).ok()?;
        Some(Self { handout, issued_ms })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use rdx_guest::GuestLink;
    use tokio::sync::{mpsc, watch};

    use super::*;
    use crate::{
        relay_claim::RelayIdentity,
        route::{RouteSide, RouteTicket},
        splice::{lanes::SeatLane, Role, SeatId},
    };

    /// A relay with handouts whose link holds a capable host seat with the pinned claim, the
    /// seat's writer queue holding `room` messages, and that queue's far end.
    fn relay(room: usize) -> (Hub, LinkId, mpsc::Receiver<Out>) {
        let id = GuestLink::mint().unwrap().id();
        let identity = RelayIdentity {
            public_key: [0x42; 32],
            generation: 1,
        };
        let (tx, rx) = mpsc::channel(room);
        let host = Seat {
            id: SeatId(pipe_name().unwrap()),
            identity: Some(identity),
            tx,
            stop: watch::channel(false).0,
            close_code: Arc::default(),
            ip: None,
            host_prefix: None,
            lane: SeatLane::default(),
            is_route_capable: true,
        };
        let slot = Slot {
            identity: Some(identity),
            host: Some(host),
            ..Slot::default()
        };
        let handouts = Handouts {
            key: HandoutKey::from_seed([0x30; 32]),
            authority: Authority::parse("192.0.2.7:4433").unwrap(),
            is_rig: false,
        };
        let hub = Hub {
            slots: Mutex::new(HashMap::from([(Key::Link(id), slot)])),
            meter: None,
            carriers: None,
            stun_addr: None,
            web: None,
            role: Role::Proxied {
                handouts: Some(Box::new(Desk::new(handouts))),
            },
        };
        (hub, id, rx)
    }

    fn handed(hub: &Hub, id: LinkId) -> HandoutAnswer {
        hand(hub, hub.role.handouts().unwrap(), id).expect("a host seat")
    }

    /// The host's ticket in the message waiting in its queue.
    fn queued(rx: &mut mpsc::Receiver<Out>) -> Option<RouteTicket> {
        match rx.try_recv().ok()? {
            Out::Text(text) => match RelayText::parse(&text)? {
                RelayText::Handout { ticket, .. } => Some(ticket),
                _ => None,
            },
            Out::Binary(_) => None,
        }
    }

    /// The host's message is in its writer's queue by the time the page's answer exists, and
    /// both carry the same handout, one ticket a side.
    #[tokio::test]
    async fn the_hosts_message_is_queued_before_the_pages_answer_is_made() {
        let (hub, id, mut rx) = relay(1);
        let HandoutAnswer::Handout { ticket: guest, .. } = handed(&hub, id) else {
            panic!("a handout");
        };
        let host = queued(&mut rx).expect("the host's message, queued");
        assert_eq!(host.side(), RouteSide::Host);
        assert_eq!(guest.side(), RouteSide::Guest);
        assert_eq!(host.handout(), guest.handout());
    }

    /// A host's message that does not fit its seat's queue answers no handout, and that mint
    /// still counts: five more are handed this window, not six.
    #[tokio::test]
    async fn a_full_host_queue_answers_no_handout_and_its_mint_still_counts() {
        let (hub, id, mut rx) = relay(1);
        let host = |hub: &Hub| {
            let slots = hub.slots.lock().unwrap();
            slots[&Key::Link(id)].host.as_ref().unwrap().tx.clone()
        };
        host(&hub)
            .try_send(Out::Binary(bytes::Bytes::from_static(&[1])))
            .unwrap();
        assert!(matches!(handed(&hub, id), HandoutAnswer::NoHandout));
        assert!(matches!(rx.try_recv(), Ok(Out::Binary(_))));
        assert!(rx.try_recv().is_err(), "a message past the queue");
        for round in 1..HANDOUTS_PER_LINK {
            assert!(
                matches!(handed(&hub, id), HandoutAnswer::Handout { .. }),
                "handout {round}"
            );
            assert!(queued(&mut rx).is_some());
        }
        assert!(matches!(handed(&hub, id), HandoutAnswer::NoHandout));
        assert!(rx.try_recv().is_err(), "a message without a handout");
    }

    /// Handout asks are rate-limited to `HANDOUTS_PER_IP` per window per IP prefix (IPv4 `/32`
    /// and IPv6 `/64`), and concurrent waiters are capped at `MAX_WAITERS_PER_IP` per prefix so
    /// one source cannot exhaust `HANDOUT_WAITERS`.
    #[test]
    fn handout_ip_rate_limit_and_per_ip_waiter_cap_isolate_prefixes() {
        let handouts = Handouts {
            key: HandoutKey::from_seed([0x30; 32]),
            authority: Authority::parse("192.0.2.7:4433").unwrap(),
            is_rig: false,
        };
        let desk = Desk::new(handouts);
        let now = Instant::now();
        let v6_a = IpPrefix::of("2001:db8:1:2::1".parse().unwrap());
        let v6_b = IpPrefix::of("2001:db8:1:2::2".parse().unwrap());
        let other = IpPrefix::of("198.51.100.5".parse().unwrap());
        assert_eq!(v6_a, v6_b);

        for i in 0..HANDOUTS_PER_IP {
            let prefix = if i % 2 == 0 { v6_a } else { v6_b };
            assert!(desk.allow_ip(prefix, now), "request {i}");
        }
        assert!(!desk.allow_ip(v6_a, now), "13th request in same /64");
        assert!(desk.allow_ip(other, now), "other IP unaffected");
        assert!(
            desk.allow_ip(v6_a, now + HANDOUT_WINDOW),
            "allowed again after HANDOUT_WINDOW"
        );

        let mut held = Vec::new();
        for _ in 0..MAX_WAITERS_PER_IP {
            let id = GuestLink::mint().unwrap().id();
            held.push(
                Waiter::register(&desk, Target::Link(id), Some(v6_a))
                    .expect("within per-IP waiter cap"),
            );
        }
        let extra = GuestLink::mint().unwrap().id();
        assert!(
            Waiter::register(&desk, Target::Link(extra), Some(v6_b)).is_none(),
            "5th waiter in same /64 refused"
        );
        let other_id = GuestLink::mint().unwrap().id();
        let other_waiter = Waiter::register(&desk, Target::Link(other_id), Some(other));
        assert!(other_waiter.is_some(), "other IP waiter unaffected");
        held.pop();
        assert!(
            Waiter::register(&desk, Target::Link(extra), Some(v6_b)).is_some(),
            "slot released when waiter drops"
        );
    }
}
