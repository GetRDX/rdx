//! A guest link's second dial, to the direct machine a handout names (§8 of
//! `docs/superpowers/specs/2026-11-23-guest-route-handout-design.md`): which handouts the
//! protected seat takes, the one direct seat a link holds while it waits for a guest, and the
//! handout a session or a dial that admitted nobody leaves for the next dial. A direct seat reports
//! nothing of its own and changes neither the link's backoff nor its recovery: whatever comes of
//! it shows only as the outcome of the dial it wins, as today.
//!
//! The direct seat is a future polled by whoever waits on the link, the dial or the link's pause,
//! never a task of its own: dropping it closes its socket at once, so it cannot outlive its link,
//! the seat that won, or the newer handout that replaced it.

use std::{
    future::{pending, Future},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    pin::Pin,
    time::{Duration, Instant},
};

use futures_util::StreamExt;
use rdx_guest::LinkId;
use tokio::time::{sleep, timeout};

use super::{recv_seat, SeatRoute, SeatTexts, Won, CONNECT_LIMIT};
use crate::{
    links::TICK,
    relay_claim::{RelayClaim, RelaySigner},
    route::{Authority, RelayRoute, RouteSide, RouteTicket, UNPAIRED_HOST_WAIT},
    wire, Clock, Ticket,
};

/// How long a handout read during a session (or a dial that admitted nobody) stays good for the
/// next dial (§8.6): less than a ticket's own life, so a ticket the host dials has time left.
const HELD_HANDOUT_LIFE: Duration = Duration::from_secs(25);

/// A handout the protected seat took: the direct machine and the host's route ticket, with when it
/// was read on the link's clock.
pub(crate) struct Handout {
    authority: Authority,
    ticket: RouteTicket,
    read_at: Instant,
}

impl Handout {
    pub(crate) fn authority(&self) -> &Authority {
        &self.authority
    }

    pub(crate) fn ticket(&self) -> &RouteTicket {
        &self.ticket
    }
}

/// What a handout must be for this link's protected seat to take it (§8.2), checked as it is
/// read (D6), so a handout that fails is ignored exactly like one out of form.
#[derive(Clone)]
pub(crate) struct HandoutCheck {
    id: LinkId,
    /// The link's relay-claim key: a ticket bound to another key was not minted for this link's
    /// seat, and the direct machine would pin a key this host cannot sign with.
    claim: [u8; 32],
    /// Whether the protected seat dials `wss`: the direct seat takes the same scheme.
    secure: bool,
    clock: Clock,
}

impl HandoutCheck {
    pub(crate) fn for_web(host_id: [u8; 16], claim: [u8; 32], secure: bool, clock: Clock) -> Self {
        Self {
            id: LinkId::from_bytes(host_id),
            claim,
            secure,
            clock,
        }
    }

    /// The handout, stamped now, if it is this link's host's: the host's side, this link, this
    /// link's claim key and, on a `wss` seat, an address that is not a private literal.
    pub(super) fn take(&self, authority: Authority, ticket: RouteTicket) -> Option<Handout> {
        let is_ours = ticket.side() == RouteSide::Host
            && ticket.link() == self.id
            && ticket.claim() == self.claim;
        if !is_ours || (self.secure && is_private_literal(&authority)) {
            return None;
        }
        Some(Handout {
            authority,
            ticket,
            read_at: (self.clock)().mono,
        })
    }
}

/// Whether `host` is `localhost` or a subdomain under `.localhost` (RFC 6761), ignoring any
/// trailing root dot.
fn is_localhost_name(host: &str) -> bool {
    let trimmed = host.trim_end_matches('.');
    trimmed.eq_ignore_ascii_case("localhost")
        || trimmed
            .len()
            .checked_sub(b".localhost".len())
            .is_some_and(|start| trimmed.as_bytes()[start..].eq_ignore_ascii_case(b".localhost"))
}

/// Whether `authority` names, by an IP literal or `localhost` / `*.localhost`, an address no
/// direct machine on the internet has: loopback, unspecified, private, shared (RFC 6598's space,
/// which tailnets use), link-local, multicast, or broadcast, also as an IPv4-mapped IPv6 address.
/// Resolved DNS addresses are additionally filtered through [`wire::is_non_public_ip`] in
/// [`wire::connect_direct`] / [`wire::connect_handout_with`]. A bracketed host that is no IPv6
/// address, which [`Authority::parse`] never gives, counts as private.
fn is_private_literal(authority: &Authority) -> bool {
    let text = authority.as_str();
    if let Some(rest) = text.strip_prefix('[') {
        return rest
            .split_once(']')
            .and_then(|(inner, _)| inner.parse::<Ipv6Addr>().ok())
            .is_none_or(|ip| wire::is_non_public_ip(IpAddr::V6(ip)));
    }
    let host = text.split_once(':').map_or(text, |(host, _)| host);
    if is_localhost_name(host) {
        return true;
    }
    host.parse::<Ipv4Addr>()
        .is_ok_and(|ip| wire::is_non_public_ip(IpAddr::V4(ip)))
}

/// What a direct seat brings once its guest's message 1 came.
type Delivered = (super::Write, super::Read, Vec<u8>, SeatTexts);

/// A direct seat's dial and its wait for message 1.
type Sitting = Pin<Box<dyn Future<Output = Option<Delivered>> + Send>>;

/// The link's one direct seat (U1-11), from its dial until its guest's message 1.
struct DirectSeat {
    read_at: Instant,
    seat: SeatRoute,
    sitting: Sitting,
}

impl DirectSeat {
    fn new(
        check: &HandoutCheck,
        handout: Handout,
        claim: RelayClaim,
        ticket: Option<Ticket>,
    ) -> Self {
        let scheme = if check.secure { "wss" } else { "ws" };
        let base = format!(
            "{scheme}://{}/g/{}",
            handout.authority.as_str(),
            check.id.text()
        );
        let seat = SeatRoute {
            route: RelayRoute::Unproxied,
            generation: claim.generation(),
            lane_url: format!("{base}?side=lane"),
        };
        let url = format!("{base}?side=host");
        Self {
            read_at: handout.read_at,
            seat,
            sitting: Box::pin(sit(url, claim, handout.ticket, ticket)),
        }
    }

    /// Its guest's message 1, or `None` once the seat is gone: its dial failed, its machine closed
    /// it, or UNPAIRED_HOST_WAIT passed since its handout with no guest (§8.4). Cancel-safe: the
    /// dial goes on in the seat. Never polled again once it resolved: the seat is dropped then.
    async fn wait(&mut self, clock: &Clock) -> Option<Delivered> {
        tokio::select! {
            delivered = &mut self.sitting => delivered,
            () = unpaired(self.read_at, clock) => None,
        }
    }
}

/// Resolves once UNPAIRED_HOST_WAIT has passed since `read_at` on the link's clock, read at the
/// link watch's tick (D4).
async fn unpaired(read_at: Instant, clock: &Clock) {
    while clock().mono.saturating_duration_since(read_at) < UNPAIRED_HOST_WAIT {
        sleep(TICK).await;
    }
}

/// The direct seat's dial, within CONNECT_LIMIT whatever the link's recovery, then its wait for
/// message 1. It keeps the seat's `lane-offer`s and takes no handout (§8.2).
async fn sit(
    url: String,
    claim: RelayClaim,
    route_ticket: RouteTicket,
    ticket: Option<Ticket>,
) -> Option<Delivered> {
    let dialled = wire::connect_direct(&url, ticket.as_ref(), &claim, &route_ticket);
    let socket = timeout(CONNECT_LIMIT, dialled).await.ok()?.ok()?;
    let (write, mut read) = socket.split();
    let mut texts = SeatTexts::direct();
    let first = recv_seat(&mut read, &mut texts).await.ok()?;
    Some((write, read, first, texts))
}

/// A link's direct route across its dials: its one direct seat, a seat whose guest came while no
/// dial ran (D3), and the handout its last session or dial held.
pub(crate) struct DirectRoute {
    check: HandoutCheck,
    ticket: Option<Ticket>,
    seat: Option<DirectSeat>,
    won: Option<Won>,
    held: Option<Handout>,
}

impl DirectRoute {
    /// `secure` says whether the protected seat dials `wss`; `claim` is the link's claim key.
    pub(crate) fn new(
        id: LinkId,
        secure: bool,
        claim: [u8; 32],
        ticket: Option<Ticket>,
        clock: Clock,
    ) -> Self {
        Self {
            check: HandoutCheck {
                id,
                claim,
                secure,
                clock,
            },
            ticket,
            seat: None,
            won: None,
            held: None,
        }
    }

    /// What the link's protected seat checks its handouts against.
    pub(crate) fn check(&self) -> HandoutCheck {
        self.check.clone()
    }

    /// Dials the direct seat `handout` names at once, with a fresh claim (§8.3). The seat that
    /// waits is closed first, so the link never holds two.
    pub(crate) fn dial(&mut self, handout: Handout, signer: &mut RelaySigner) {
        self.seat = None;
        let Some(claim) = signer.next(self.check.id) else {
            return;
        };
        self.seat = Some(DirectSeat::new(
            &self.check,
            handout,
            claim,
            self.ticket.clone(),
        ));
    }

    /// Keeps the handout a session or a dial that admitted nobody read last, for [`Self::dial_held`].
    pub(crate) fn hold(&mut self, handout: Option<Handout>) {
        if handout.is_some() {
            self.held = handout;
        }
    }

    /// Dials the held handout at once if it is younger than HELD_HANDOUT_LIFE on the link's clock,
    /// and drops it either way (§8.6). The caller has dropped the pipe that held it, so the screen
    /// is free before a direct guest's handshake.
    pub(crate) fn dial_held(&mut self, signer: &mut RelaySigner) {
        let Some(handout) = self.held.take() else {
            return;
        };
        let age = (self.check.clock)()
            .mono
            .saturating_duration_since(handout.read_at);
        if age < HELD_HANDOUT_LIFE {
            self.dial(handout, signer);
        }
    }

    /// The direct seat whose guest's message 1 came, taken; a seat that is gone is dropped
    /// meanwhile, and with none this never resolves. Cancel-safe.
    pub(crate) async fn delivered(&mut self) -> Won {
        if let Some(won) = self.won.take() {
            return won;
        }
        loop {
            let Some(seat) = self.seat.as_mut() else {
                return pending().await;
            };
            let delivered = seat.wait(&self.check.clock).await;
            let seat = self.seat.take();
            if let (Some((write, read, first, texts)), Some(seat)) = (delivered, seat) {
                return Won {
                    write,
                    read,
                    first,
                    texts,
                    seat: seat.seat,
                };
            }
        }
    }

    /// A direct seat whose guest came while no dial ran (D3): the next dial proceeds on it.
    pub(crate) fn keep(&mut self, won: Won) {
        self.won = Some(won);
    }

    /// Closes the direct seat: its dial ended before any guest's message 1 (D1).
    pub(crate) fn close(&mut self) {
        self.seat = None;
        self.won = None;
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::SystemTime};

    use super::*;
    use crate::route::HandoutKey;

    /// Only a seat that dials `wss` holds a handout to the address check: a `ws` seat (a rig on
    /// one machine) takes a loopback literal that a `wss` seat refuses, and a `wss` seat takes a
    /// public one. The integration tests can stand up only `ws` seats.
    #[test]
    fn only_a_wss_seat_refuses_a_handout_to_a_private_literal() {
        let id = LinkId::from_bytes([0x70; 16]);
        let claim = RelaySigner::new().expect("random").public_key();
        let clock: Clock = Arc::new(|| rdx_guest::Now {
            mono: Instant::now(),
            wall: SystemTime::now(),
        });
        let check = |secure| HandoutCheck {
            id,
            claim,
            secure,
            clock: Arc::clone(&clock),
        };
        let ticket = HandoutKey::from_seed([0x30; 32])
            .mint(id, [0x50; 16], claim, 1)
            .host;
        let at = |text| Authority::parse(text).expect("an authority");
        assert!(check(false)
            .take(at("127.0.0.1:8443"), ticket.clone())
            .is_some());
        assert!(check(true)
            .take(at("127.0.0.1:8443"), ticket.clone())
            .is_none());
        assert!(check(true).take(at("192.0.2.1:8443"), ticket).is_some());
    }

    /// On a `wss` seat a handout naming a loopback, unspecified, private, shared or link-local
    /// literal is refused, also IPv4-mapped; public literals and DNS names, which are not
    /// resolved, are taken (§8.2's address check). Private addresses are built, not written, so
    /// the privacy check reads no network address in the source.
    #[test]
    fn a_wss_handout_is_refused_for_a_private_literal_only() {
        let v4 = |octets: [u8; 4]| Ipv4Addr::from(octets).to_string();
        let v6 = |segments: [u16; 8]| format!("[{}]", Ipv6Addr::from(segments));
        // Rust writes an IPv4-mapped address with a dotted tail, which a browser never does.
        let mapped = |[a, b, c, d]: [u8; 4]| {
            let (high, low) = (u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d]));
            format!("[::ffff:{high:x}:{low:x}]")
        };
        let private = [
            "127.0.0.1".to_owned(),
            "127.255.0.9:8443".to_owned(),
            "0.0.0.0".to_owned(),
            "0.1.2.3".to_owned(),
            v4([10, 0, 0, 1]),
            v4([172, 16, 0, 1]),
            format!("{}:8443", v4([172, 31, 255, 254])),
            v4([192, 168, 1, 1]),
            v4([100, 64, 0, 1]),
            v4([100, 127, 255, 255]),
            v4([169, 254, 10, 10]),
            "[::1]".to_owned(),
            "[::]:8443".to_owned(),
            v6([0xfc00, 0, 0, 0, 0, 0, 0, 1]),
            v6([0xfdff, 0, 0, 0, 0, 0, 0, 1]),
            v6([0xfe80, 0, 0, 0, 0, 0, 0, 1]),
            v6([0xfebf, 0, 0, 0, 0, 0, 0, 1]),
            // IPv4-mapped, as a browser spells them: loopback, private, shared and link-local.
            mapped([127, 0, 0, 1]),
            mapped([10, 0, 0, 1]),
            mapped([100, 64, 0, 1]),
            mapped([169, 254, 0, 1]),
            "localhost".to_owned(),
            "localhost:8443".to_owned(),
            "sub.localhost".to_owned(),
            "a.b.localhost:8443".to_owned(),
        ];
        let public = [
            "192.0.2.1",
            "198.51.100.7:8443",
            "172.32.0.1",
            "100.128.0.1",
            "100.63.255.255",
            "192.169.0.1",
            "169.255.0.1",
            "[2001:db8::1]",
            "[fec0::1]",
            // 192.0.2.1, IPv4-mapped.
            "[::ffff:c000:201]",
            "direct.example",
            "notlocalhost.example",
        ];
        let cases = private
            .iter()
            .map(|text| (text.as_str(), true))
            .chain(public.iter().map(|text| (*text, false)));
        for (text, is_private) in cases {
            let authority = Authority::parse(text).unwrap_or_else(|| panic!("{text}"));
            assert_eq!(is_private_literal(&authority), is_private, "{text}");
        }
    }
}
