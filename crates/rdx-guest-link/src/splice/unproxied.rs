//! The direct machine (`--unproxied`; §3.2 and §6 of
//! `docs/superpowers/specs/2026-11-23-guest-route-handout-design.md`). It serves only a guest
//! link's host, guest and lane seats; it seats a host or a guest only on a route ticket that
//! passes §3.2's six checks, and pairs a guest only with a host of the same handout (§6.5).
//! Everything else is not found. It serves no page and meets no Web Connect session. Nothing
//! here admits anyone: the pipe copies bytes, and the host's `judge` admits the guest.
//!
//! The locks: the splice's slots lock and [`Direct::used`] are never held together, and neither
//! is held across an await. A seat's room among the slots is judged under the slots lock before
//! its ticket is spent under the used set's lock, so a ticket refused for want of room is not
//! spent; the seat then sits down under the slots lock, which judges the room once more.

use std::{
    collections::{BTreeSet, HashMap},
    net::IpAddr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use futures_util::StreamExt;
use rdx_guest::LinkId;
use tokio::{
    net::TcpStream,
    sync::{mpsc, oneshot, watch},
    time::{sleep_until, timeout, Instant},
};
use tokio_tungstenite::{
    tungstenite::{
        protocol::{frame::coding::CloseCode, CloseFrame},
        Message,
    },
    WebSocketStream,
};

use super::{
    closer, guest_ip, has_room, host_id, lanes, limits, link_of, next_binary, non_loopback_prefix,
    peer, pipe_name, refuse, release, run, take_seat, unpaired_host_has_room, upgrade,
    write_status, Billed, ClaimHeader, ClientIp, Hub, IpPrefix, Key, LaneHeader, Lanes, Out,
    Pairing, PipeCounts, Request, RouteTicketHeader, Seat, SeatHeader, SeatId, SeatLane, Seated,
    Side, Slot, Standby, TicketHeader, Verdict, WebGrantHeader, GRANT_TIME, MAX_STANDBYS,
    WEB_CLOSE_BUSY, WEB_CLOSE_GRANT, WEB_CLOSE_OFFLINE, WEB_CLOSE_REFUSED,
};
use crate::{
    relay_claim::{RelayClaim, RelayIdentity},
    route::{
        web_route_claim, AcceptedKeys, Checked, RouteSide, RouteTicket, TicketRefusal,
        NO_HOST_WAIT, ROUTE_CLOSE_BUSY, ROUTE_CLOSE_NO_HOST, ROUTE_CLOSE_TICKET, TICKET_TIME,
        UNPAIRED_HOST_WAIT, USED_TICKETS,
    },
    web_grant::{RelayGrant, GRANT_LEN},
    web_seat::SeatOf,
};

/// What a direct machine keeps: the handout keys it accepts, its clock and check 6's used set.
pub(super) struct Direct {
    accepted: AcceptedKeys,
    clock: Clock,
    /// Never taken with the splice's slots lock held, nor held while it is taken.
    used: Mutex<Used>,
}

impl Direct {
    /// The clock starts here, as the splice does.
    pub(super) fn new(accepted: AcceptedKeys) -> Self {
        Self {
            accepted,
            clock: Clock::start(wall_ms()),
            used: Mutex::default(),
        }
    }

    /// Checks 1 to 5 for a seat of `side` on `id`, by one reading of the clock.
    fn pass(
        &self,
        ticket: &RouteTicket,
        side: RouteSide,
        id: LinkId,
        claim: Option<[u8; 32]>,
    ) -> Result<Checked, TicketRefusal> {
        let now_ms = self.clock.now();
        let started_ms = self.clock.started_ms();
        ticket.check(side, id, claim, &self.accepted, now_ms, started_ms)
    }

    /// Check 5b once more and check 6 with the insertion, as one step under the used set's lock,
    /// by a reading of the clock taken under it. A reading taken before the lock could be earlier
    /// than one another spend pruned the ticket's pair by, and the ticket would be taken as new;
    /// the clock never goes backward, so the reading under the lock is never earlier than that.
    fn spend(&self, checked: &Checked) -> Taken {
        let pair = Pair::of(checked);
        let expires_ms = checked.expires_ms();
        let mut used = self.used.lock().expect("used route tickets");
        let now_ms = self.clock.now();
        if now_ms >= expires_ms {
            return Taken::Expired;
        }
        used.take(pair, expires_ms, now_ms)
    }
}

/// The machine's wall clock in milliseconds since the epoch, held so that it never goes
/// backward within a run: a wall clock that steps back holds `now` where it was until it passes
/// it again, so a pair pruned from the used set is refused by check 5 for the rest of the run.
struct Clock {
    started_ms: u64,
    last_ms: AtomicU64,
}

impl Clock {
    /// `started`: the run's first `now`.
    fn start(wall_ms: u64) -> Self {
        Self {
            started_ms: wall_ms,
            last_ms: AtomicU64::new(wall_ms),
        }
    }

    fn started_ms(&self) -> u64 {
        self.started_ms
    }

    fn now(&self) -> u64 {
        self.held(wall_ms())
    }

    /// The later of the wall clock's reading and the last `now`, which it then is.
    fn held(&self, wall_ms: u64) -> u64 {
        self.last_ms
            .fetch_max(wall_ms, Ordering::AcqRel)
            .max(wall_ms)
    }
}

/// The wall clock in milliseconds since the epoch. A clock before the epoch reads as the epoch,
/// where every real ticket is too far ahead, and one past `u64` milliseconds as the last of
/// them, where every ticket has expired: either refuses.
fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

/// What the used set keeps of a ticket: its handout and its side.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
struct Pair {
    handout: [u8; 16],
    side: u8,
}

impl Pair {
    fn of(checked: &Checked) -> Self {
        let side = match checked.side() {
            RouteSide::Host => 1,
            RouteSide::Guest => 2,
        };
        Self {
            handout: checked.handout(),
            side,
        }
    }
}

/// What check 6 came to.
#[derive(Debug, PartialEq, Eq)]
enum Taken {
    /// Not used before: now it is.
    Fresh,
    Used,
    /// The set holds [`USED_TICKETS`], none of them expired.
    Full,
    /// Check 5b's answer by the reading taken under the used set's lock: the ticket expired
    /// after checks 1 to 5 passed it.
    Expired,
}

/// Check 6's set: the pair of each ticket taken, kept until the ticket's expiry and never
/// evicted before it, since that would let the ticket be used again. At most
/// [`USED_TICKETS`].
#[derive(Default)]
struct Used {
    expiries: HashMap<Pair, u64>,
    /// The same pairs by their expiry, so a pruning reads only the expired ones.
    by_expiry: BTreeSet<(u64, Pair)>,
}

impl Used {
    /// Takes `pair`, good until `expires_ms`, at `now_ms`: first every pair whose expiry `now_ms`
    /// reached goes, then a used pair or a full set refuses it.
    fn take(&mut self, pair: Pair, expires_ms: u64, now_ms: u64) -> Taken {
        self.prune(now_ms);
        if self.expiries.contains_key(&pair) {
            return Taken::Used;
        }
        if self.expiries.len() >= USED_TICKETS {
            return Taken::Full;
        }
        self.expiries.insert(pair, expires_ms);
        self.by_expiry.insert((expires_ms, pair));
        Taken::Fresh
    }

    fn prune(&mut self, now_ms: u64) {
        while let Some(&(expires_ms, pair)) = self.by_expiry.first() {
            if now_ms < expires_ms {
                break;
            }
            self.by_expiry.pop_first();
            self.expiries.remove(&pair);
        }
    }
}

/// Why a ticket that read is refused: as a ticket (a host's 403, a guest's 4001), or for want of
/// room among the slots or in the used set (503, 4029).
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    Ticket,
    Busy,
}

impl Refusal {
    fn guest_code(&self) -> u16 {
        match self {
            Self::Ticket => ROUTE_CLOSE_TICKET,
            Self::Busy => ROUTE_CLOSE_BUSY,
        }
    }
}

/// §3.2's checks 1 to 5 for a seat of `side` on `id`, then the room among the slots, then check 6
/// with the insertion: the handout the seat is of. A ticket refused for any of them, or for want of
/// room, is not spent. A splice that is no direct machine refuses every ticket.
fn admit(
    hub: &Hub,
    id: LinkId,
    side: RouteSide,
    ticket: &RouteTicket,
    claim: Option<[u8; 32]>,
    host_prefix: Option<IpPrefix>,
) -> Result<[u8; 16], Refusal> {
    let direct = hub.role.direct().ok_or(Refusal::Ticket)?;
    let checked = direct
        .pass(ticket, side, id, claim)
        .map_err(|_| Refusal::Ticket)?;
    let is_roomy = {
        let slots = hub.slots.lock().expect("splice slots");
        has_room(&slots, Key::Link(id), Instant::now())
            && (side != RouteSide::Host
                || unpaired_host_has_room(&slots, Key::Link(id), host_prefix))
    };
    if !is_roomy {
        return Err(Refusal::Busy);
    }
    match direct.spend(&checked) {
        Taken::Fresh => Ok(checked.handout()),
        Taken::Used | Taken::Expired => Err(Refusal::Ticket),
        Taken::Full => Err(Refusal::Busy),
    }
}

/// What a request to a direct machine asks for (§6.2): a seat or a lane of a guest link, a Web
/// Connect direct handout seat (only when the machine holds a Web Connect grant key), or anything
/// else, which is not found.
pub(super) enum Asked {
    NotFound,
    Lane(LinkId, lanes::LaneAsk),
    Host(LinkId, HostAsk),
    Guest(LinkId, GuestAsk),
    WebHost([u8; 16], WebHostAsk),
    WebGuest([u8; 16], GuestAsk),
}

impl Asked {
    /// Only a WebSocket upgrade by `GET` to `/g/<id>` (host/guest/lane) or `/w/<host>`
    /// (host/guest, served only when `hub.web` is configured) is accepted.
    pub(super) fn of(request: Request<'_>) -> Self {
        if request.is_handout || !request.upgrade || request.method != "GET" {
            return Self::NotFound;
        }
        if let Some(host) = request.path.strip_prefix("/w/").and_then(host_id) {
            if request.is_lane {
                return Self::NotFound;
            }
            let Request {
                side,
                ticket,
                claim,
                seat,
                web_grant,
                route_ticket,
                lane_header,
                client_ip,
                ..
            } = request;
            return match side {
                None => Self::NotFound,
                Some(Side::Host) => Self::WebHost(
                    host,
                    WebHostAsk {
                        seat,
                        web_grant,
                        route_ticket,
                        claim,
                        ticket,
                        lane_header,
                    },
                ),
                Some(Side::Guest) => Self::WebGuest(
                    host,
                    GuestAsk {
                        claim,
                        route_ticket,
                        ticket,
                        seat,
                        web_grant,
                        client_ip,
                    },
                ),
            };
        }
        let Some(id) = link_of(request.path) else {
            return Self::NotFound;
        };
        if request.is_lane {
            return Self::Lane(id, lanes::LaneAsk::of(request));
        }
        let Request {
            side,
            ticket,
            claim,
            seat,
            web_grant,
            route_ticket,
            lane_header,
            client_ip,
            ..
        } = request;
        match side {
            None => Self::NotFound,
            Some(Side::Host) => Self::Host(
                id,
                HostAsk {
                    claim,
                    route_ticket,
                    ticket,
                    seat,
                    web_grant,
                    lane_header,
                    client_ip,
                },
            ),
            Some(Side::Guest) => Self::Guest(
                id,
                GuestAsk {
                    claim,
                    route_ticket,
                    ticket,
                    seat,
                    web_grant,
                    client_ip,
                },
            ),
        }
    }
}

/// A host seat's headers (§6.3). `x-rdx-route` is not minded here.
pub(super) struct HostAsk {
    claim: ClaimHeader,
    route_ticket: RouteTicketHeader,
    ticket: TicketHeader,
    seat: SeatHeader,
    web_grant: WebGrantHeader,
    lane_header: LaneHeader,
    client_ip: ClientIp,
}

/// A host seat whose headers are in form.
struct HostSeat {
    claim: RelayClaim,
    route_ticket: RouteTicket,
    ticket: Option<String>,
    is_lane_capable: bool,
    client_ip: ClientIp,
}

impl HostAsk {
    /// Exactly one claim and one route ticket, no web seat or web grant, and exactly one usage
    /// ticket on a metered machine (none or one on one that is not).
    fn seat(self, is_unmetered: bool) -> Option<HostSeat> {
        let (
            ClaimHeader::One(claim),
            RouteTicketHeader::One(route_ticket),
            SeatHeader::Absent,
            WebGrantHeader::Absent,
        ) = (self.claim, self.route_ticket, self.seat, self.web_grant)
        else {
            return None;
        };
        let ticket = match self.ticket {
            TicketHeader::One(ticket) => Some(ticket),
            TicketHeader::Absent if is_unmetered => None,
            _ => return None,
        };
        Some(HostSeat {
            claim,
            route_ticket,
            ticket,
            is_lane_capable: self.lane_header == LaneHeader::One,
            client_ip: self.client_ip,
        })
    }
}

/// A guest seat's headers (§6.4).
pub(super) struct GuestAsk {
    claim: ClaimHeader,
    route_ticket: RouteTicketHeader,
    ticket: TicketHeader,
    seat: SeatHeader,
    web_grant: WebGrantHeader,
    client_ip: ClientIp,
}

impl GuestAsk {
    /// None of a host's headers, and no route ticket: a guest's comes as its first message.
    fn is_plain(&self) -> bool {
        matches!(self.claim, ClaimHeader::Absent)
            && matches!(self.route_ticket, RouteTicketHeader::Absent)
            && matches!(self.ticket, TicketHeader::Absent)
            && matches!(self.seat, SeatHeader::Absent)
            && matches!(self.web_grant, WebGrantHeader::Absent)
    }
}

/// A Web Connect host's direct seat headers: exactly one `x-rdx-web-seat`, one
/// `x-rdx-route-ticket`, no guest-link claim, usage ticket, or web grant.
pub(super) struct WebHostAsk {
    seat: SeatHeader,
    web_grant: WebGrantHeader,
    route_ticket: RouteTicketHeader,
    claim: ClaimHeader,
    ticket: TicketHeader,
    lane_header: LaneHeader,
}

impl WebHostAsk {
    fn seat(self) -> Option<(String, RouteTicket, bool)> {
        let (
            SeatHeader::One(seat),
            RouteTicketHeader::One(route_ticket),
            ClaimHeader::Absent,
            TicketHeader::Absent,
            WebGrantHeader::Absent,
        ) = (
            self.seat,
            self.route_ticket,
            self.claim,
            self.ticket,
            self.web_grant,
        )
        else {
            return None;
        };
        Some((seat, route_ticket, self.lane_header == LaneHeader::One))
    }
}

/// A request to a direct machine, as [`Asked::of`] read it.
pub(super) async fn handle(
    stream: TcpStream,
    buf: Vec<u8>,
    from: IpAddr,
    asked: Asked,
    hub: Arc<Hub>,
    policy: &str,
) -> std::io::Result<()> {
    match asked {
        Asked::NotFound => write_status(stream, policy, 404, "Not Found", &[]).await,
        // One with no WebTransport endpoint reads `side=lane` as any splice without one does.
        Asked::Lane(id, asked) if hub.carriers.is_some() => {
            lanes::lane(stream, buf, policy, hub, id, asked).await
        }
        Asked::Lane(..) => write_status(stream, policy, 400, "Bad Request", &[]).await,
        Asked::Host(id, asked) => host(stream, buf, from, id, asked, hub, policy).await,
        Asked::Guest(id, asked) => guest(stream, buf, from, id, asked, hub, policy).await,
        Asked::WebHost(host, asked) if hub.web.is_some() => {
            web_host(stream, buf, host, asked, hub, policy).await
        }
        Asked::WebGuest(host, asked) if hub.web.is_some() => {
            web_guest(stream, buf, from, host, asked, hub, policy).await
        }
        Asked::WebHost(..) | Asked::WebGuest(..) => {
            write_status(stream, policy, 404, "Not Found", &[]).await
        }
    }
}

/// Checks and spends a Web Connect route ticket without touching guest-link slots.
fn admit_web(
    hub: &Hub,
    host: [u8; 16],
    side: RouteSide,
    ticket: &RouteTicket,
    claim: Option<[u8; 32]>,
) -> Result<[u8; 16], Refusal> {
    let direct = hub.role.direct().ok_or(Refusal::Ticket)?;
    let checked = direct
        .pass(ticket, side, LinkId::from_bytes(host), claim)
        .map_err(|_| Refusal::Ticket)?;
    if side == RouteSide::Host {
        let web = hub.web.as_ref().ok_or(Refusal::Ticket)?;
        if web
            .direct_standbys
            .lock()
            .expect("direct web standbys")
            .len()
            >= MAX_STANDBYS
        {
            return Err(Refusal::Busy);
        }
    }
    match direct.spend(&checked) {
        Taken::Fresh => Ok(checked.handout()),
        Taken::Used | Taken::Expired => Err(Refusal::Ticket),
        Taken::Full => Err(Refusal::Busy),
    }
}

/// Direct Web Connect host standby: validates signed `x-rdx-web-seat`, checks & spends its signed
/// `RouteTicket` bound to `web_route_claim(holder, host)`, then waits up to `UNPAIRED_HOST_WAIT`
/// for the browser of the exact same `(handout, holder, host)`.
async fn web_host(
    stream: TcpStream,
    buf: Vec<u8>,
    host: [u8; 16],
    asked: WebHostAsk,
    hub: Arc<Hub>,
    policy: &str,
) -> std::io::Result<()> {
    let Some(web) = hub.web.as_ref() else {
        return write_status(stream, policy, 404, "Not Found", &[]).await;
    };
    let Some((seat_text, route_ticket, is_lane_capable)) = asked.seat() else {
        return write_status(stream, policy, 400, "Bad Request", &[]).await;
    };
    let seat = SeatOf::check(&seat_text, &web.key, std::time::SystemTime::now())
        .filter(|s| s.host == host);
    let Some(of) = seat else {
        return write_status(stream, policy, 403, "Forbidden", &[]).await;
    };
    let claim = web_route_claim(of.holder, of.host);
    let handout = match admit_web(&hub, host, RouteSide::Host, &route_ticket, Some(claim)) {
        Ok(handout) => handout,
        Err(Refusal::Ticket) => return write_status(stream, policy, 403, "Forbidden", &[]).await,
        Err(Refusal::Busy) => {
            return write_status(stream, policy, 503, "Service Unavailable", &[]).await;
        }
    };
    let socket = upgrade(stream, buf, limits()).await?;
    let (tx, rx) = mpsc::channel(super::QUEUE);
    let (stop, stop_rx) = watch::channel(false);
    let Some(seat_id) = pipe_name().map(SeatId) else {
        return Ok(());
    };
    let (assign, mut assigned) = oneshot::channel();
    let (handout_tx, _handout_rx) = mpsc::channel(1);
    let close_code = Arc::new(std::sync::OnceLock::new());
    let entry_key = (handout, of);
    let inserted = {
        let mut standbys = web.direct_standbys.lock().expect("direct web standbys");
        if standbys.len() >= MAX_STANDBYS || standbys.contains_key(&entry_key) {
            false
        } else {
            standbys.insert(
                entry_key,
                Standby {
                    seat: Seat {
                        id: seat_id,
                        identity: None,
                        tx,
                        stop,
                        close_code: Arc::clone(&close_code),
                        ip: None,
                        host_prefix: None,
                        lane: SeatLane::new(is_lane_capable),
                        is_route_capable: false,
                    },
                    assign,
                    handout_tx,
                },
            );
            true
        }
    };
    if !inserted {
        close_with(socket, ROUTE_CLOSE_BUSY).await;
        return Ok(());
    }
    web.direct_notify.notify_waiters();
    let (write, mut read) = socket.split();
    let mut stopped = stop_rx.clone();
    let wait = tokio::time::sleep(UNPAIRED_HOST_WAIT);
    tokio::pin!(wait);
    let key = loop {
        tokio::select! {
            biased;
            key = &mut assigned => break key.ok(),
            _ = async { drop(stopped.wait_for(|s| *s).await) } => break None,
            () = &mut wait => break None,
            incoming = read.next() => match incoming {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                _ => break None,
            },
        }
    };
    let Some(key) = key else {
        let still_waiting = {
            let mut standbys = web.direct_standbys.lock().expect("direct web standbys");
            let is_own = standbys
                .get(&entry_key)
                .is_some_and(|standby| standby.seat.id == seat_id);
            if is_own {
                standbys.remove(&entry_key);
            }
            is_own
        };
        if !still_waiting {
            assigned.close();
            if let Ok(key) = assigned.try_recv() {
                release(&hub, key, Side::Host, seat_id);
            }
        }
        return Ok(());
    };
    run(
        hub,
        key,
        Side::Host,
        seat_id,
        write,
        read,
        rx,
        stop_rx,
        close_code,
    )
    .await;
    Ok(())
}

/// Direct Web Connect browser seat: reads 1st binary message (`RouteTicket`), checks & spends it,
/// reads 2nd binary message (`WebGrant`), validates `RelayGrant` for `host`, pairs with the
/// matching `(handout, holder, host)` direct standby (waiting up to `NO_HOST_WAIT`), asks billing,
/// and forwards `WebGrant` to the host so the host validates the grant & OPAQUE password itself.
async fn web_guest(
    stream: TcpStream,
    buf: Vec<u8>,
    from: IpAddr,
    host: [u8; 16],
    asked: GuestAsk,
    hub: Arc<Hub>,
    policy: &str,
) -> std::io::Result<()> {
    let Some(web) = hub.web.as_ref() else {
        return write_status(stream, policy, 404, "Not Found", &[]).await;
    };
    if !asked.is_plain() {
        return write_status(stream, policy, 400, "Bad Request", &[]).await;
    }
    let ip_header = hub
        .meter
        .as_ref()
        .and_then(|meter| meter.client_ip_header());
    let ip = guest_ip(asked.client_ip, ip_header, from);
    let mut socket = upgrade(stream, buf, limits()).await?;
    let first = timeout(TICKET_TIME, next_binary(&mut socket))
        .await
        .ok()
        .flatten();
    let handout = match first
        .as_deref()
        .and_then(RouteTicket::from_bytes)
        .ok_or(Refusal::Ticket)
        .and_then(|ticket| admit_web(&hub, host, RouteSide::Guest, &ticket, None))
    {
        Ok(handout) => handout,
        Err(refusal) => {
            close_with(socket, refusal.guest_code()).await;
            return Ok(());
        }
    };
    let (write, mut read) = socket.split();
    let Ok(Some(grant)) = timeout(GRANT_TIME, next_binary(&mut read)).await else {
        refuse(write, WEB_CLOSE_GRANT).await;
        return Ok(());
    };
    let checked = (grant.len() == GRANT_LEN)
        .then(|| RelayGrant::check(&grant, &web.key, std::time::SystemTime::now()).ok())
        .flatten()
        .filter(|checked| checked.host == host);
    let Some(checked) = checked else {
        refuse(write, WEB_CLOSE_GRANT).await;
        return Ok(());
    };
    let entry_key = (
        handout,
        SeatOf {
            holder: checked.holder,
            host: checked.host,
        },
    );
    let deadline = Instant::now() + NO_HOST_WAIT;
    let has_standby = loop {
        let notified = web.direct_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if web
            .direct_standbys
            .lock()
            .expect("direct web standbys")
            .contains_key(&entry_key)
        {
            break true;
        }
        tokio::select! {
            biased;
            () = notified => {}
            () = sleep_until(deadline) => break false,
        }
    };
    if !has_standby {
        refuse(write, WEB_CLOSE_OFFLINE).await;
        return Ok(());
    }
    let (Some(pipe), Some(seat_id)) = (pipe_name(), pipe_name().map(SeatId)) else {
        return Ok(());
    };
    let place = match &hub.meter {
        None => None,
        Some(meter) => {
            let Some(place) = meter.reserve() else {
                refuse(write, WEB_CLOSE_BUSY).await;
                return Ok(());
            };
            let verdict = meter.paired(Billed::Web { grant: &grant }, &pipe, ip).await;
            if verdict != Verdict::Allowed {
                refuse(write, WEB_CLOSE_REFUSED).await;
                return Ok(());
            }
            Some(place)
        }
    };
    let standby = web
        .direct_standbys
        .lock()
        .expect("direct web standbys")
        .remove(&entry_key);
    let Some(standby) = standby else {
        refuse(write, WEB_CLOSE_OFFLINE).await;
        return Ok(());
    };
    let (tx, rx) = mpsc::channel(super::QUEUE);
    let (stop, stop_rx) = watch::channel(false);
    let close_code = Arc::new(std::sync::OnceLock::new());
    let key = Key::Web(pipe);
    let (is_handed, offer) = {
        let mut slots = hub.slots.lock().expect("splice slots");
        let counts = Arc::new(PipeCounts::default());
        let is_handed = standby
            .seat
            .tx
            .try_send(Out::Binary(Bytes::copy_from_slice(&grant)))
            .is_ok();
        if is_handed {
            counts
                .copied
                .fetch_add(grant.len() as u64, Ordering::Relaxed);
        }
        if let (Some(meter), Some(place)) = (&hub.meter, place) {
            let close = closer(Arc::downgrade(&hub), key, pipe);
            meter.register(
                place,
                Billed::Web { grant: &grant },
                &pipe,
                Arc::clone(&counts),
                close,
            );
        }
        let guest = Seat {
            id: seat_id,
            identity: None,
            tx,
            stop,
            close_code: Arc::clone(&close_code),
            ip,
            host_prefix: None,
            lane: SeatLane::default(),
            is_route_capable: false,
        };
        slots.insert(
            key,
            Slot {
                host: Some(standby.seat),
                guest: Some(guest),
                pairing: Some(Pairing {
                    pipe,
                    allowed: true,
                    lanes: Lanes::new(Arc::clone(&counts)),
                    counts,
                }),
                ..Slot::default()
            },
        );
        let offer = if is_handed {
            slots
                .get_mut(&key)
                .and_then(|slot| lanes::offer(&hub, key, slot, Instant::now()))
        } else {
            None
        };
        (is_handed, offer)
    };
    if !is_handed || standby.assign.send(key).is_err() {
        release(&hub, key, Side::Guest, seat_id);
        return Ok(());
    }
    if let Some(offer) = offer {
        offer.deliver();
    }
    run(
        hub,
        key,
        Side::Guest,
        seat_id,
        write,
        read,
        rx,
        stop_rx,
        close_code,
    )
    .await;
    Ok(())
}

/// §6.3: a host's seat. All before the upgrade: its headers (400), its claim for `id` and its
/// ticket's checks (403), the room among the slots (503) and check 6 (403 for a used ticket,
/// 503 for a full set). Then it sits down under §6.5's rule.
async fn host(
    stream: TcpStream,
    buf: Vec<u8>,
    from: IpAddr,
    id: LinkId,
    asked: HostAsk,
    hub: Arc<Hub>,
    policy: &str,
) -> std::io::Result<()> {
    let Some(seat) = asked.seat(hub.meter.is_none()) else {
        return write_status(stream, policy, 400, "Bad Request", &[]).await;
    };
    let Some(identity) = seat.claim.verify(id) else {
        return write_status(stream, policy, 403, "Forbidden", &[]).await;
    };
    let ip_header = hub
        .meter
        .as_ref()
        .and_then(|meter| meter.client_ip_header());
    let host_prefix = guest_ip(seat.client_ip, ip_header, from).and_then(non_loopback_prefix);
    let claim = Some(identity.public_key);
    let handout = match admit(
        &hub,
        id,
        RouteSide::Host,
        &seat.route_ticket,
        claim,
        host_prefix,
    ) {
        Ok(handout) => handout,
        Err(Refusal::Ticket) => return write_status(stream, policy, 403, "Forbidden", &[]).await,
        Err(Refusal::Busy) => {
            return write_status(stream, policy, 503, "Service Unavailable", &[]).await
        }
    };
    let socket = upgrade(stream, buf, limits()).await?;
    let lane = SeatLane::new(seat.is_lane_capable);
    let ticket = seat.ticket;
    let at = Some(handout);
    peer(
        hub,
        id,
        Side::Host,
        Some(identity),
        ticket,
        None,
        host_prefix,
        lane,
        false,
        at,
        socket,
    )
    .await;
    Ok(())
}

/// §6.4: a guest's seat. Its headers before the upgrade (400); after it, its first binary
/// message within [`TICKET_TIME`] must be its ticket, which then passes §3.2's checks, the room
/// among the slots and check 6, and sits down under §6.5's rule. Anything else closes it with
/// [`ROUTE_CLOSE_TICKET`], or [`ROUTE_CLOSE_BUSY`] for want of room. The ticket is neither
/// handed on nor counted: the guest's next message is the pipe's first.
async fn guest(
    stream: TcpStream,
    buf: Vec<u8>,
    from: IpAddr,
    id: LinkId,
    asked: GuestAsk,
    hub: Arc<Hub>,
    policy: &str,
) -> std::io::Result<()> {
    if !asked.is_plain() {
        return write_status(stream, policy, 400, "Bad Request", &[]).await;
    }
    let ip_header = hub
        .meter
        .as_ref()
        .and_then(|meter| meter.client_ip_header());
    let ip = guest_ip(asked.client_ip, ip_header, from);
    let mut socket = upgrade(stream, buf, limits()).await?;
    let first = timeout(TICKET_TIME, next_binary(&mut socket))
        .await
        .ok()
        .flatten();
    let admitted = first
        .as_deref()
        .and_then(RouteTicket::from_bytes)
        .ok_or(Refusal::Ticket)
        .and_then(|ticket| admit(&hub, id, RouteSide::Guest, &ticket, None, None));
    match admitted {
        Ok(handout) => {
            let lane = SeatLane::default();
            let at = Some(handout);
            peer(
                hub,
                id,
                Side::Guest,
                None,
                None,
                ip,
                None,
                lane,
                false,
                at,
                socket,
            )
            .await;
        }
        Err(refusal) => close_with(socket, refusal.guest_code()).await,
    }
    Ok(())
}

/// Sends a Close frame with `code` and lets the connection go.
pub(super) async fn close_with<S>(mut socket: WebSocketStream<S>, code: u16)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let frame = CloseFrame {
        code: CloseCode::from(code),
        reason: "".into(),
    };
    let _ = socket.close(Some(frame)).await;
}

/// What kept a seat that was admitted from sitting down.
#[derive(Debug)]
pub(super) enum Unseated {
    /// The slot's rule refused it.
    Refused,
    /// No slot is free or can be freed.
    Busy,
}

impl Unseated {
    /// The code a seat that could not sit down is closed with: on a direct machine a guest is
    /// told why (§6.4); a host, and every seat elsewhere, gets a close with none.
    pub(super) fn code(&self, side: Side, is_direct: bool) -> Option<u16> {
        match (side, is_direct, self) {
            (Side::Guest, true, Self::Refused) => Some(ROUTE_CLOSE_TICKET),
            (Side::Guest, true, Self::Busy) => Some(ROUTE_CLOSE_BUSY),
            _ => None,
        }
    }
}

/// §6.5: `seat` of handout `handout` sits down in `id`'s slot, if the slot's rule lets it, as
/// `take_seat` seats it; the slot then takes `handout`.
#[allow(clippy::too_many_arguments)]
pub(super) fn sit(
    slots: &mut HashMap<Key, Slot>,
    id: LinkId,
    side: Side,
    seat: Seat,
    ticket: Option<String>,
    pipe: [u8; 16],
    is_unmetered: bool,
    handout: [u8; 16],
) -> Result<Seated, Unseated> {
    let key = Key::Link(id);
    if !has_room(slots, key, Instant::now())
        || (side == Side::Host && !unpaired_host_has_room(slots, key, seat.host_prefix))
    {
        return Err(Unseated::Busy);
    }
    if let Some(slot) = slots.get_mut(&key) {
        match side {
            Side::Host => make_way_for_host(slot, seat.identity, handout)?,
            Side::Guest => guest_may_sit(slot, handout)?,
        }
    }
    let seated = take_seat(slots, id, side, seat, ticket, pipe, is_unmetered, true)
        .ok_or(Unseated::Refused)?;
    if let Some(slot) = slots.get_mut(&key) {
        slot.handout = Some(handout);
    }
    Ok(seated)
}

/// §6.5's host cases. In a slot with no seats, or one of the same handout, `take_seat`'s rule
/// alone decides. In a slot of another handout the host must first pass the generation rule
/// against the identity the slot pins; only then is the slot's guest, if any, told
/// [`ROUTE_CLOSE_NO_HOST`], and a guest alone is let go here, since `take_seat` retires only a
/// slot that holds a host or a pipe. A host that fails the rule touches nothing.
fn make_way_for_host(
    slot: &mut Slot,
    identity: Option<RelayIdentity>,
    handout: [u8; 16],
) -> Result<(), Unseated> {
    let has_seats = slot.host.is_some() || slot.guest.is_some();
    if !has_seats || slot.handout == Some(handout) {
        return Ok(());
    }
    if !super::admits_host(slot, identity) {
        return Err(Unseated::Refused);
    }
    if let Some(guest) = &slot.guest {
        let _ = guest.close_code.set(ROUTE_CLOSE_NO_HOST);
    }
    if slot.host.is_none() {
        slot.retire();
    }
    Ok(())
}

/// §6.5's guest cases: it sits down in a slot with no seats, or in one of its own handout that
/// holds no guest, and nowhere else.
fn guest_may_sit(slot: &Slot, handout: [u8; 16]) -> Result<(), Unseated> {
    let is_empty = slot.host.is_none() && slot.guest.is_none();
    let is_own = slot.handout == Some(handout) && slot.guest.is_none();
    if is_empty || is_own {
        Ok(())
    } else {
        Err(Unseated::Refused)
    }
}

/// §6.6's waits, from the moment a seat sat down: a guest with no host of its handout is closed
/// with [`ROUTE_CLOSE_NO_HOST`] after [`NO_HOST_WAIT`], and a host with no guest with no code
/// after [`UNPAIRED_HOST_WAIT`]. The wait ends with the seat. At its end the seat is closed only
/// if, under the slots lock, it is still the same seat and still alone.
pub(super) fn wait_alone(
    hub: &Arc<Hub>,
    id: LinkId,
    side: Side,
    seat_id: SeatId,
    mut stop: watch::Receiver<bool>,
) {
    let (wait, code) = match side {
        Side::Guest => (NO_HOST_WAIT, Some(ROUTE_CLOSE_NO_HOST)),
        Side::Host => (UNPAIRED_HOST_WAIT, None),
    };
    let deadline = Instant::now() + wait;
    let hub = Arc::downgrade(hub);
    tokio::spawn(async move {
        tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => return,
            () = sleep_until(deadline) => {}
        }
        if let Some(hub) = hub.upgrade() {
            close_if_alone(&hub, id, side, seat_id, code);
        }
    });
}

fn close_if_alone(hub: &Hub, id: LinkId, side: Side, seat_id: SeatId, code: Option<u16>) {
    let slots = hub.slots.lock().expect("splice slots");
    let Some(slot) = slots.get(&Key::Link(id)) else {
        return;
    };
    let Some(seat) = slot.seat(side).filter(|seat| seat.id == seat_id) else {
        return;
    };
    let peer = match side {
        Side::Host => slot.guest.as_ref(),
        Side::Guest => slot.host.as_ref(),
    };
    if peer.is_some() {
        return;
    }
    if let Some(code) = code {
        let _ = seat.close_code.set(code);
    }
    let _ = seat.stop.send(true);
}

/// A direct machine's host seat is let go: while the pipe is not allowed, its guest is told
/// [`ROUTE_CLOSE_NO_HOST`] (§6.6). Once it is, the guest's close is today's.
pub(super) fn host_leaves(slot: &Slot) {
    let is_allowed = slot.pairing.as_ref().is_some_and(|pairing| pairing.allowed);
    if let (false, Some(guest)) = (is_allowed, &slot.guest) {
        let _ = guest.close_code.set(ROUTE_CLOSE_NO_HOST);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{Barrier, Mutex},
    };

    use rdx_guest::GuestLink;

    use super::*;
    use crate::{
        relay_claim::hex,
        route::{HandoutKey, CLOCK_SKEW, USED_TICKETS},
        splice::Role,
    };

    const SEED: [u8; 32] = [0x30; 32];
    /// How many connections present one ticket at once.
    const CONTENDERS: usize = 16;

    fn direct_hub() -> Hub {
        let public = hex(&HandoutKey::from_seed(SEED).public());
        let accepted = AcceptedKeys::parse(&[&public]).unwrap();
        Hub {
            slots: Mutex::new(HashMap::new()),
            meter: None,
            carriers: None,
            stun_addr: None,
            web: None,
            role: Role::Unproxied(Direct::new(accepted)),
        }
    }

    fn direct(hub: &Hub) -> &Direct {
        hub.role.direct().expect("a direct machine")
    }

    /// A guest's ticket for `id` that the machine of `hub` takes: issued past the skew after its
    /// start, with the machine's clock advanced by one millisecond so it is not too far ahead.
    fn ticket_for(hub: &Hub, id: LinkId) -> RouteTicket {
        let started = direct(hub).clock.started_ms();
        direct(hub).clock.held(started + 1);
        let issued = started + CLOCK_SKEW.as_millis() as u64 + 1;
        HandoutKey::from_seed(SEED)
            .mint(id, [7; 16], [9; 32], issued)
            .guest
    }

    fn pair(number: u16, side: u8) -> Pair {
        let mut handout = [0u8; 16];
        handout[..2].copy_from_slice(&number.to_be_bytes());
        Pair { handout, side }
    }

    /// Each reading is the later of the wall clock's and the last: a wall clock that steps back
    /// holds `now` where it was until it passes it again, and `started` is the first reading.
    #[test]
    fn the_clock_never_goes_backward() {
        let clock = Clock::start(10_000);
        assert_eq!(clock.started_ms(), 10_000);
        let readings = [
            (9_000, 10_000),
            (12_000, 12_000),
            (11_000, 12_000),
            (12_000, 12_000),
            (12_001, 12_001),
        ];
        for (wall, now) in readings {
            assert_eq!(clock.held(wall), now, "the wall clock at {wall}");
        }
        assert_eq!(clock.started_ms(), 10_000);
    }

    /// A pair is kept until `now` reaches its expiry and goes only then; each side of a handout
    /// is its own pair.
    #[test]
    fn a_pair_leaves_the_used_set_only_once_now_reaches_its_expiry() {
        let mut used = Used::default();
        let host = pair(1, 1);
        assert_eq!(used.take(host, 100, 0), Taken::Fresh);
        assert_eq!(used.take(host, 100, 99), Taken::Used);
        assert_eq!(
            used.take(pair(1, 2), 100, 99),
            Taken::Fresh,
            "the other side"
        );
        assert_eq!(used.take(host, 100, 100), Taken::Fresh, "past its expiry");
    }

    /// A full set answers busy and evicts nothing early: every pair in it is still used, and a
    /// new one is taken only once they expire.
    #[test]
    fn a_full_used_set_is_busy_and_evicts_nothing() {
        let mut used = Used::default();
        let count = u16::try_from(USED_TICKETS).unwrap();
        for number in 0..count {
            assert_eq!(used.take(pair(number, 1), 1_000, 0), Taken::Fresh);
        }
        assert_eq!(used.take(pair(count, 1), 1_000, 999), Taken::Full);
        for number in 0..count {
            assert_eq!(
                used.take(pair(number, 1), 1_000, 999),
                Taken::Used,
                "{number}"
            );
        }
        assert_eq!(used.take(pair(count, 1), 1_000, 1_000), Taken::Fresh);
    }

    /// Of many connections that present one ticket at the same time, exactly one passes, and
    /// the rest are refused as a used ticket.
    #[test]
    fn of_many_presenting_one_ticket_at_once_exactly_one_passes() {
        let hub = direct_hub();
        let id = GuestLink::mint().unwrap().id();
        let ticket = ticket_for(&hub, id);
        let start = Barrier::new(CONTENDERS);
        let answers: Vec<_> = std::thread::scope(|scope| {
            let contenders: Vec<_> = (0..CONTENDERS)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        admit(&hub, id, RouteSide::Guest, &ticket, None, None)
                    })
                })
                .collect();
            contenders
                .into_iter()
                .map(|contender| contender.join().unwrap())
                .collect()
        });
        assert_eq!(answers.iter().filter(|answer| answer.is_ok()).count(), 1);
        let refused = answers.iter().filter_map(|answer| answer.as_ref().err());
        assert!(refused
            .into_iter()
            .all(|refusal| *refusal == Refusal::Ticket));
    }

    /// A ticket that passed checks 1 to 5 just before its expiry, and is spent only after another
    /// spend pruned its pair at that expiry, is refused: it must not be taken as new.
    #[test]
    fn a_ticket_spent_after_its_pair_was_pruned_is_refused() {
        let hub = direct_hub();
        let d = direct(&hub);
        let id = GuestLink::mint().unwrap().id();
        let ticket = ticket_for(&hub, id);
        let first = d.pass(&ticket, RouteSide::Guest, id, None).unwrap();
        assert_eq!(d.spend(&first), Taken::Fresh);
        let again = d.pass(&ticket, RouteSide::Guest, id, None).unwrap();
        let expires_ms = again.expires_ms();
        d.clock.held(expires_ms);
        let other = HandoutKey::from_seed(SEED)
            .mint(id, [8; 16], [9; 32], expires_ms)
            .guest;
        let other = d.pass(&other, RouteSide::Guest, id, None).unwrap();
        assert_eq!(d.spend(&other), Taken::Fresh);
        assert_eq!(d.spend(&again), Taken::Expired);
    }

    /// A full used set refuses a good ticket as busy, which a host is answered 503 and a guest
    /// closed 4029 for.
    #[test]
    fn a_full_used_set_refuses_a_good_ticket_as_busy() {
        let hub = direct_hub();
        let id = GuestLink::mint().unwrap().id();
        let ticket = ticket_for(&hub, id);
        {
            let mut used = direct(&hub).used.lock().unwrap();
            for number in 0..u16::try_from(USED_TICKETS).unwrap() {
                used.take(pair(number, 2), u64::MAX, 0);
            }
        }
        let admitted = admit(&hub, id, RouteSide::Guest, &ticket, None, None);
        assert_eq!(admitted, Err(Refusal::Busy));
    }
}
