//! Which of the addresses a host offers this viewer may send to, and from which of its own
//! (the standalone Direct session design, "Media path without ICE": the on-link rule, the
//! signaling address and the viewer's route setting).
//!
//! The answer is one `Option<Via>` per offered entry, in the list's order, as
//! `ViewerEndpoint::paths_via` takes it: the local address to send from and, for an entry a
//! router stands before, the interface its socket is bound to; or None to skip the entry. A
//! skipped entry is no error. Without the rule, a viewer away from the host's network that
//! accepts a subnet route to it would reach the host's LAN address through the tunnel and a
//! router, and prefer that worse path for its lower cost.
//!
//! Being named here admits nothing and trusts nothing: an entry is only probed, with the
//! attempt's sealed HELLO, and used only when the host answers on it with the attempt's keys.
//!
//! Addresses are read here and nowhere reported: nothing of this module is logged.

use crate::facade::{InterfaceClass, LocalInterface};
use rdx_direct_media::{is_local_network, PathClass, PathEntry, Via};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};

/// What of the session decides beside the entries themselves.
#[derive(Clone, Copy)]
pub(crate) struct Route {
    /// The session was let in over Tailscale, not by a LAN pairing.
    pub is_tailscale_session: bool,
    /// The viewer's setting: keep the media of a Tailscale-admitted session on tailnet
    /// addresses. It only ever removes entries.
    pub keeps_media_inside_tailscale: bool,
    /// The address the signaling connection is connected to.
    pub signaling_peer: Option<IpAddr>,
    /// Whether the session still tries addresses a router stands before. Not once an
    /// attempt on one ended without a picture (`Retry::ended_on_routed`).
    pub tries_routed: bool,
}

/// What this computer says of its network, at one moment: the shell's interfaces, and the
/// two questions about a destination. A test hands in what a system would say.
pub(crate) struct System<'a> {
    pub interfaces: &'a [LocalInterface],
    /// [`sending_address`].
    pub sending_from: &'a dyn Fn(IpAddr) -> Option<IpAddr>,
    /// `PlatformServices::route_interface`.
    pub route_interface: &'a dyn Fn(IpAddr) -> Option<u32>,
}

/// The local address the system sends from toward `target`: a UDP socket connected to it
/// says so, and sends nothing for it. None where the system has no route.
pub(crate) fn sending_address(target: IpAddr) -> Option<IpAddr> {
    let unspecified: IpAddr = match target {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let socket = UdpSocket::bind((unspecified, 0)).ok()?;
    socket.connect((target, rdx_protocol::PUBLIC_PORT)).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

/// For each of `entries`, how this viewer sends to it, or None to skip it.
///
/// - With the viewer's setting on, a Tailscale-admitted session uses tailnet entries only.
/// - The entry that is the signaling connection's own address is used without the on-link
///   check: the session was admitted over exactly that route.
/// - A tailnet entry is always used.
/// - Every other entry is used when its address lies in the prefix of one of this
///   computer's interfaces that is up and no tunnel, and the system would send to it from
///   an address of that same interface: it is on-link.
/// - And an entry that is not on-link is used as a routed one, bound to the card it leaves
///   through, when all of [`routed_through`] holds. `quiet` are the routes that stayed
///   silent ([`Quiet`]): an address is not tried again through the card it was silent by.
pub(crate) fn eligible(
    entries: &[PathEntry],
    system: &System<'_>,
    route: Route,
    quiet: &[(IpAddr, u32)],
) -> Vec<Option<Via>> {
    let word = |entry: &PathEntry| {
        let is_tailnet = entry.class == PathClass::Tailscale;
        if route.is_tailscale_session && route.keeps_media_inside_tailscale && !is_tailnet {
            return None;
        }
        let local = (system.sending_from)(entry.address)?;
        if is_tailnet || route.signaling_peer == Some(entry.address) {
            return Some(Via::direct(local));
        }
        let is_on_link = system.interfaces.iter().any(|interface| {
            interface.is_up
                && !interface.is_tunnel
                && holds_prefix_of(interface, entry.address)
                && holds(interface, local)
        });
        if is_on_link {
            return Some(Via::direct(local));
        }
        let card = routed_through(entry, system, route, local)?;
        let is_quiet = quiet.contains(&(entry.address, card));
        (!is_quiet).then_some(Via::routed(local, card))
    };
    entries.iter().map(word).collect()
}

/// Takes back the routed words of a reading that the session has since stopped trying: all
/// of them once it left routed addresses (`tries_routed` false), and each whose route went
/// quiet. A reading is made on another thread and can come back after the attempt it would
/// feed has ended on a routed address; its words are held to what is known when they are
/// used, not when they were asked for. Such an entry is skipped: it was not on-link.
pub(crate) fn withdraw(
    entries: &[PathEntry],
    eligible: &mut [Option<Via>],
    tries_routed: bool,
    quiet: &[(IpAddr, u32)],
) {
    for (entry, word) in entries.iter().zip(eligible) {
        let Some(card) = word.and_then(|via| via.routed_through) else {
            continue;
        };
        if !tries_routed || quiet.contains(&(entry.address, card)) {
            *word = None;
        }
    }
}

/// A network card as [`Quiet`] remembers it: its index and the networks it stands in.
type Card = (u32, Vec<(IpAddr, u8)>);

/// This computer's network cards: the interfaces a routed address may be tried through
/// ([`routed_through`]), each with its networks. Not its addresses, since a card takes new
/// ones in a network it is already in (IPv6 temporary addresses), and no other interface,
/// since bridges, tunnels and peer-to-peer interfaces come and go on a computer that has
/// not moved.
fn cards(interfaces: &[LocalInterface]) -> Vec<Card> {
    let is_card = |interface: &&LocalInterface| {
        let is_hardware = matches!(
            interface.class,
            InterfaceClass::Wired | InterfaceClass::Wifi
        );
        interface.is_up && !interface.is_tunnel && is_hardware
    };
    let card = |interface: &LocalInterface| {
        let held = interface.addresses.iter();
        let mut networks: Vec<(IpAddr, u8)> = held
            .map(|held| (network_of(held.address, held.prefix_len), held.prefix_len))
            .collect();
        networks.sort();
        networks.dedup();
        (interface.index, networks)
    };
    let mut cards: Vec<Card> = interfaces.iter().filter(is_card).map(card).collect();
    cards.sort();
    cards
}

/// `address` with everything after its first `prefix_len` bits cleared.
fn network_of(address: IpAddr, prefix_len: u8) -> IpAddr {
    let kept = u32::from(prefix_len);
    match address {
        IpAddr::V4(address) => {
            let mask = u32::MAX
                .checked_shl(32u32.saturating_sub(kept))
                .unwrap_or(0);
            Ipv4Addr::from(u32::from(address) & mask).into()
        }
        IpAddr::V6(address) => {
            let mask = u128::MAX
                .checked_shl(128u32.saturating_sub(kept))
                .unwrap_or(0);
            Ipv6Addr::from(u128::from(address) & mask).into()
        }
    }
}

/// How many silent routes, and how many addresses said to the log, a session remembers.
const QUIET_ROUTES: usize = 64;

/// Adds `newest` to what [`Quiet`] remembers, in place of the oldest once it is full.
fn push_newest<T>(remembered: &mut Vec<T>, newest: T) {
    if remembered.len() >= QUIET_ROUTES {
        remembered.remove(0);
    }
    remembered.push(newest);
}

/// The routes that stayed silent in this session: a routed address of the host, by the card
/// it was tried through. An endpoint names them (`ViewerEndpoint::silent_routed`), and no
/// later list and no later attempt of the session tries one again, until this computer's
/// network cards change: then it may stand in another network, where the same address can
/// be the host's.
///
/// It remembers the newest [`QUIET_ROUTES`] of them, as many addresses the log was told of
/// and as many routes taken from one attempt: a host that names new private addresses for
/// as long as a session lasts does not make the session's memory grow. A route that fell
/// out may be tried once more, within the same bounds as any routed address, and an
/// attempt that names more than that many has its oldest taken again.
#[derive(Default)]
pub(crate) struct Quiet {
    routes: Vec<(IpAddr, u32)>,
    /// The network cards as they were last seen.
    cards: Option<Vec<Card>>,
    /// The addresses the log was told of.
    said: Vec<IpAddr>,
    /// The attempt whose endpoint last named a route, and what was taken from it.
    taken_from: u32,
    taken: Vec<(IpAddr, u32)>,
}

impl Quiet {
    pub(crate) fn routes(&self) -> &[(IpAddr, u32)] {
        &self.routes
    }

    /// One more silent route, as the endpoint of attempt `attempt` names it. An endpoint
    /// names a route for as long as it lives, so each is taken from it once: what
    /// [`Self::observe`] gave up is not brought back by the attempt that found it silent
    /// in the network of before. True when the session has not said so of this address
    /// yet, for the log.
    pub(crate) fn note(&mut self, attempt: u32, address: IpAddr, interface: u32) -> bool {
        if self.taken_from != attempt {
            self.taken_from = attempt;
            self.taken.clear();
        }
        let route = (address, interface);
        if self.taken.contains(&route) {
            return false;
        }
        push_newest(&mut self.taken, route);
        if !self.routes.contains(&route) {
            push_newest(&mut self.routes, route);
        }
        let is_first = !self.said.contains(&address);
        if is_first {
            push_newest(&mut self.said, address);
        }
        is_first
    }

    /// What this computer's interfaces are now. True when its network cards changed (one
    /// came or went, or one stands in another network), which makes the silent routes worth
    /// asking again, and there were some.
    pub(crate) fn observe(&mut self, interfaces: &[LocalInterface]) -> bool {
        let now = cards(interfaces);
        let is_changed = self.cards.as_ref().is_some_and(|earlier| *earlier != now);
        self.cards = Some(now);
        if is_changed && !self.routes.is_empty() {
            self.routes.clear();
            return true;
        }
        false
    }
}

/// The card an entry that is not on-link may be tried through, by its system index: a
/// private address of the host behind a router of the site (owner decision, 2026-10-08).
/// None, and the entry is skipped, unless all of this holds:
///
/// - The session was admitted over Tailscale and still tries routed addresses. A session
///   admitted over LAN keeps the on-link rule alone.
/// - The entry is of class wired or Wi-Fi, and its address is of a local network
///   (`rdx_direct_media::is_local_network`, the rule a list is held to): private IPv4 or
///   unique-local IPv6 outside Tailscale's range. Not the carrier-grade range tailnet
///   addresses come from, not a link-local address, which is on-link or nothing, and not a
///   public address, which the decision leaves out.
/// - The system says which interface it routes the address through, and that interface is
///   the one and only interface that holds `local`, the address a socket connected to the
///   entry would send from. The route's interface is asked for because the local address
///   alone does not show it: a tunnel that carries the address's family and holds no
///   address of it leaves the socket a card's address. A route that cannot be read, a
///   local address that no interface or more than one holds, and a route through another
///   interface than the local address's are all no.
/// - That interface is up, is no tunnel by the shell's mark, and is one the platform
///   itself calls Ethernet or Wi-Fi. A tunnel cannot be known by what it lacks (an overlay
///   network or a virtual switch can look like any interface), and a card the platform
///   names is surely none.
fn routed_through(
    entry: &PathEntry,
    system: &System<'_>,
    route: Route,
    local: IpAddr,
) -> Option<u32> {
    let is_tried = route.is_tailscale_session && route.tries_routed;
    let is_lan_entry = matches!(entry.class, PathClass::Wired | PathClass::Wifi);
    if !is_tried || !is_lan_entry || !is_local_network(entry.address) {
        return None;
    }
    let mut holders = system
        .interfaces
        .iter()
        .filter(|interface| holds(interface, local));
    let (holder, None) = (holders.next()?, holders.next()) else {
        return None;
    };
    let is_hardware = matches!(holder.class, InterfaceClass::Wired | InterfaceClass::Wifi);
    if !holder.is_up || holder.is_tunnel || !is_hardware || holder.index == 0 {
        return None;
    }
    let through = (system.route_interface)(entry.address)?;
    (through == holder.index).then_some(through)
}

fn holds(interface: &LocalInterface, address: IpAddr) -> bool {
    let is_held = |held: &crate::facade::InterfaceAddress| held.address == address;
    interface.addresses.iter().any(is_held)
}

/// Whether `address` lies in the prefix of one of the interface's own addresses.
fn holds_prefix_of(interface: &LocalInterface, address: IpAddr) -> bool {
    interface
        .addresses
        .iter()
        .any(|held| in_prefix(held.address, held.prefix_len, address))
}

/// A prefix of no length is no network to be on, and one longer than the address is not a
/// prefix: neither matches anything.
fn in_prefix(network: IpAddr, prefix_len: u8, address: IpAddr) -> bool {
    let (network, address, bits) = match (network, address) {
        (IpAddr::V4(network), IpAddr::V4(address)) => (
            u128::from(u32::from(network)),
            u128::from(u32::from(address)),
            32,
        ),
        (IpAddr::V6(network), IpAddr::V6(address)) => {
            (u128::from(network), u128::from(address), 128)
        }
        _ => return false,
    };
    let prefix_len = u32::from(prefix_len);
    if prefix_len == 0 || prefix_len > bits {
        return false;
    }
    (network ^ address) >> (bits - prefix_len) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facade::InterfaceAddress;

    fn v4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
        IpAddr::from([a, b, c, d])
    }

    fn unique_local(group: u16, host: u16) -> IpAddr {
        IpAddr::from([0xfd00, 0x1234, group, 0, 0, 0, 0, host])
    }

    /// The system's indexes of the interfaces below.
    const WIRED: u32 = 4;
    const DOWN: u32 = 5;
    const WIFI: u32 = 6;
    const UNNAMED: u32 = 7;
    const OTHERWISE_NAMED: u32 = 8;
    const TUNNEL: u32 = 9;

    fn interface(
        index: u32,
        is_tunnel: bool,
        is_up: bool,
        addresses: &[(IpAddr, u8)],
    ) -> LocalInterface {
        LocalInterface {
            index,
            class: InterfaceClass::Wired,
            is_tunnel,
            is_up,
            addresses: addresses
                .iter()
                .map(|(address, prefix_len)| InterfaceAddress {
                    address: *address,
                    prefix_len: *prefix_len,
                })
                .collect(),
        }
    }

    fn entry(class: PathClass, address: IpAddr) -> PathEntry {
        PathEntry { class, address }
    }

    const LAN_SESSION: Route = Route {
        is_tailscale_session: false,
        keeps_media_inside_tailscale: false,
        signaling_peer: None,
        tries_routed: true,
    };

    const TAILSCALE_SESSION: Route = Route {
        is_tailscale_session: true,
        ..LAN_SESSION
    };

    fn direct(local: IpAddr) -> Option<Via> {
        Some(Via::direct(local))
    }

    fn routed(local: IpAddr, card: u32) -> Option<Via> {
        Some(Via::routed(local, card))
    }

    /// The viewer's wired address, its tunnel's, and a second network card that is down.
    fn wired() -> IpAddr {
        v4(10, 0, 2, 20)
    }
    fn tunnel() -> IpAddr {
        v4(100, 64, 0, 20)
    }
    fn interfaces() -> Vec<LocalInterface> {
        vec![
            interface(
                WIRED,
                false,
                true,
                &[(wired(), 24), (unique_local(1, 0x20), 64)],
            ),
            // The tunnel holds a subnet route's worth of the host's network too.
            interface(TUNNEL, true, true, &[(tunnel(), 32), (v4(10, 0, 9, 1), 24)]),
            interface(DOWN, false, false, &[(v4(10, 0, 7, 20), 24)]),
        ]
    }

    /// What the system says it sends from: the wired card for its own two networks, the
    /// tunnel for everything else, as with a subnet route accepted.
    fn sends_from(target: IpAddr) -> Option<IpAddr> {
        let on_wire = in_prefix(wired(), 24, target) || in_prefix(unique_local(1, 0), 64, target);
        Some(match (on_wire, target) {
            (true, IpAddr::V4(_)) => wired(),
            (true, IpAddr::V6(_)) => unique_local(1, 0x20),
            (false, _) => tunnel(),
        })
    }

    /// The words on `entries` of a system that sends as `sending_from` says and whose routes
    /// are all through `through`.
    fn words(
        entries: &[PathEntry],
        interfaces: &[LocalInterface],
        route: Route,
        sending_from: &dyn Fn(IpAddr) -> Option<IpAddr>,
        through: Option<u32>,
    ) -> Vec<Option<Via>> {
        let system = System {
            interfaces,
            sending_from,
            route_interface: &|_| through,
        };
        eligible(entries, &system, route, &[])
    }

    /// The test row "On-link rule": a LAN entry is used only on-link through an interface
    /// that is no tunnel, and skipping one is no error, since the tailnet entry remains.
    #[test]
    fn a_lan_entry_is_used_only_on_link_through_an_interface_that_is_no_tunnel() {
        let entries = [
            entry(PathClass::Wired, v4(10, 0, 2, 10)),
            entry(PathClass::Wired, unique_local(1, 0x10)),
            // Reached through a router: in nobody's prefix.
            entry(PathClass::Wired, v4(10, 0, 3, 10)),
            // In the prefix of the tunnel only.
            entry(PathClass::Wifi, v4(10, 0, 9, 10)),
            // In the prefix of a card that is down.
            entry(PathClass::Wifi, v4(10, 0, 7, 10)),
            entry(PathClass::Other, v4(10, 0, 2, 11)),
            entry(PathClass::Tailscale, v4(100, 64, 0, 10)),
        ];
        let words = words(
            &entries,
            &interfaces(),
            LAN_SESSION,
            &sends_from,
            Some(TUNNEL),
        );
        assert_eq!(
            words,
            [
                direct(wired()),
                direct(unique_local(1, 0x20)),
                None,
                None,
                None,
                direct(wired()),
                direct(tunnel()),
            ]
        );
    }

    /// The address lies in the wired card's prefix, yet the system would send to it through
    /// the tunnel (a more specific route): the socket's word decides, and the entry is
    /// skipped. So is one the system has no route to at all.
    #[test]
    fn an_entry_in_a_cards_prefix_that_the_system_routes_through_a_tunnel_is_skipped() {
        let entries = [
            entry(PathClass::Wired, v4(10, 0, 2, 10)),
            entry(PathClass::Tailscale, v4(100, 64, 0, 10)),
        ];
        let through_tunnel = |_: IpAddr| Some(tunnel());
        let session = TAILSCALE_SESSION;
        let said = words(
            &entries,
            &interfaces(),
            session,
            &through_tunnel,
            Some(TUNNEL),
        );
        assert_eq!(said, [None, direct(tunnel())]);

        let no_route = |_: IpAddr| None;
        let said = words(&entries, &interfaces(), session, &no_route, None);
        assert_eq!(said, [None, None]);
    }

    /// The signaling address needs no on-link check, and no other entry borrows that.
    #[test]
    fn the_address_signaling_is_connected_to_is_used_without_the_on_link_check() {
        let admitted_over = v4(10, 0, 3, 10);
        let entries = [
            entry(PathClass::Wired, admitted_over),
            entry(PathClass::Wired, v4(10, 0, 4, 10)),
        ];
        let route = Route {
            signaling_peer: Some(admitted_over),
            ..LAN_SESSION
        };
        let said = words(&entries, &interfaces(), route, &sends_from, Some(TUNNEL));
        assert_eq!(said, [direct(tunnel()), None]);
    }

    /// A second network card, on Wi-Fi, and two interfaces that are up and no tunnel by any
    /// mark, which the platform calls neither Ethernet nor Wi-Fi: an overlay network's, say.
    fn wifi_card() -> IpAddr {
        v4(10, 0, 6, 20)
    }
    fn unnamed() -> IpAddr {
        v4(10, 0, 14, 20)
    }
    fn otherwise_named() -> IpAddr {
        v4(10, 0, 14, 21)
    }
    fn site_interfaces() -> Vec<LocalInterface> {
        let of_class = |index, class, address| LocalInterface {
            class,
            ..interface(index, false, true, &[(address, 24)])
        };
        let mut interfaces = interfaces();
        interfaces.push(of_class(WIFI, InterfaceClass::Wifi, wifi_card()));
        interfaces.push(of_class(UNNAMED, InterfaceClass::Unknown, unnamed()));
        let other = InterfaceClass::Other;
        interfaces.push(of_class(OTHERWISE_NAMED, other, otherwise_named()));
        interfaces
    }

    /// One entry, of class wired unless the row says otherwise, with what the system says
    /// of it: the local address it would send from, and the interface it routes through.
    struct Row {
        what: &'static str,
        address: IpAddr,
        local: Option<IpAddr>,
        through: Option<u32>,
        word: Option<Via>,
    }

    /// The owner's decision of 2026-10-08: a session admitted over Tailscale also tries a
    /// private address of the host that a router of the site stands before, when the system
    /// routes it through a card the platform calls Ethernet or Wi-Fi, and through that very
    /// card: the one that holds the local address a socket to it would have.
    #[test]
    fn a_tailscale_session_tries_a_routed_private_address_that_leaves_through_a_card() {
        let public = IpAddr::from([0x2001, 0xdb8, 7, 0, 0, 0, 0, 0x10]);
        let row = |what, address, local, through, word| Row {
            what,
            address,
            local,
            through,
            word,
        };
        let card = Some(wired());
        let card_six = Some(unique_local(1, 0x20));
        let by_wired = Some(WIRED);
        let rows = [
            row(
                "on-link, as before",
                v4(10, 0, 2, 10),
                card,
                None,
                direct(wired()),
            ),
            row(
                "on-link by an interface of no known class, as before",
                v4(10, 0, 14, 10),
                Some(unnamed()),
                None,
                direct(unnamed()),
            ),
            row(
                "another subnet, by the wired card",
                v4(10, 0, 3, 10),
                card,
                by_wired,
                routed(wired(), WIRED),
            ),
            row(
                "another subnet, by the Wi-Fi card",
                v4(192, 168, 3, 10),
                Some(wifi_card()),
                Some(WIFI),
                routed(wifi_card(), WIFI),
            ),
            row(
                "a unique-local address of another prefix",
                unique_local(2, 0x10),
                card_six,
                by_wired,
                routed(unique_local(1, 0x20), WIRED),
            ),
            // A tunnel that carries this family and holds no address of it: the socket
            // would have the card's address, and the datagram would leave by the tunnel.
            row(
                "the card's address, a route through the tunnel",
                unique_local(2, 0x10),
                card_six,
                Some(TUNNEL),
                None,
            ),
            row(
                "the card's address, a route through the tunnel, IPv4",
                v4(10, 0, 3, 10),
                card,
                Some(TUNNEL),
                None,
            ),
            row(
                "the card's address, a route that cannot be read",
                v4(10, 0, 3, 10),
                card,
                None,
                None,
            ),
            row(
                "the card's address, a route through the other card",
                v4(10, 0, 3, 10),
                card,
                Some(WIFI),
                None,
            ),
            row(
                "its route and its address are the tunnel's",
                v4(10, 0, 8, 10),
                Some(tunnel()),
                Some(TUNNEL),
                None,
            ),
            row(
                "the tunnel holds its prefix",
                v4(10, 0, 9, 10),
                Some(v4(10, 0, 9, 1)),
                Some(TUNNEL),
                None,
            ),
            row("no local address", v4(10, 0, 11, 10), None, by_wired, None),
            row(
                "a local address no interface holds",
                v4(10, 0, 12, 10),
                Some(v4(10, 0, 12, 20)),
                by_wired,
                None,
            ),
            row(
                "by a card that is down",
                v4(10, 0, 13, 10),
                Some(v4(10, 0, 7, 20)),
                Some(DOWN),
                None,
            ),
            row(
                "by an interface of no known class",
                v4(10, 0, 15, 10),
                Some(unnamed()),
                Some(UNNAMED),
                None,
            ),
            row(
                "by an interface the platform calls something else",
                v4(10, 0, 15, 10),
                Some(otherwise_named()),
                Some(OTHERWISE_NAMED),
                None,
            ),
            row(
                "the carrier-grade range, not on-link",
                v4(100, 64, 5, 10),
                card,
                by_wired,
                None,
            ),
            row(
                "link-local, not on-link",
                v4(169, 254, 3, 10),
                card,
                by_wired,
                None,
            ),
            row(
                "a public IPv6 address, not on-link",
                public,
                card_six,
                by_wired,
                None,
            ),
        ];
        for row in rows {
            let (what, address, local) = (row.what, row.address, row.local);
            let sending_from = move |target: IpAddr| local.filter(|_| target == address);
            let entries = [entry(PathClass::Wired, address)];
            let interfaces = site_interfaces();
            let said = |route| words(&entries, &interfaces, route, &sending_from, row.through);
            assert_eq!(said(TAILSCALE_SESSION), [row.word], "{what}");
            // Everything else leaves the on-link rule alone: a session admitted over LAN,
            // which the decision is not about, and one that left routed addresses.
            let on_link_only = row.word.filter(|via| !via.is_routed());
            assert_eq!(said(LAN_SESSION), [on_link_only], "{what}, over LAN");
            let retreated = Route {
                tries_routed: false,
                ..TAILSCALE_SESSION
            };
            assert_eq!(said(retreated), [on_link_only], "{what}, retreated");
        }
    }

    /// What else keeps an entry from being tried through a router, though the card and its
    /// route are right: a class that is neither wired nor Wi-Fi, an address that stayed
    /// silent as a routed one, and a local address that a second interface holds too, which
    /// is then not surely the card's.
    #[test]
    fn an_entry_of_another_class_a_quiet_one_and_a_shared_local_address_are_not_routed() {
        let address = v4(10, 0, 3, 10);
        let sending_from = |_: IpAddr| Some(wired());
        let interfaces = site_interfaces();
        let system = System {
            interfaces: &interfaces,
            sending_from: &sending_from,
            route_interface: &|_| Some(WIRED),
        };
        let said = |class, system: &System<'_>, quiet: &[(IpAddr, u32)]| {
            eligible(&[entry(class, address)], system, TAILSCALE_SESSION, quiet)
        };
        assert_eq!(
            said(PathClass::Wired, &system, &[]),
            [routed(wired(), WIRED)]
        );
        assert_eq!(
            said(PathClass::Wifi, &system, &[]),
            [routed(wired(), WIRED)]
        );
        assert_eq!(said(PathClass::Other, &system, &[]), [None]);
        assert_eq!(said(PathClass::Wired, &system, &[(address, WIRED)]), [None]);
        // Silent through another card, or another address: this route was never tried.
        for elsewhere in [(address, WIFI), (v4(10, 0, 3, 11), WIRED)] {
            assert_eq!(
                said(PathClass::Wired, &system, &[elsewhere]),
                [routed(wired(), WIRED)]
            );
        }

        let mut shared = site_interfaces();
        shared.push(interface(TUNNEL + 1, true, true, &[(wired(), 32)]));
        let system = System {
            interfaces: &shared,
            ..system
        };
        assert_eq!(said(PathClass::Wired, &system, &[]), [None]);
    }

    /// A reading is made on another thread, so its words can be older than what the session
    /// knows when it uses them: a retreat from routed addresses, or a route that went quiet
    /// meanwhile, takes the routed word back, and no other word.
    #[test]
    fn words_read_before_a_retreat_or_a_silence_lose_their_routed_entries() {
        let (one, other) = (v4(10, 0, 3, 10), v4(10, 0, 4, 10));
        let entries = [
            entry(PathClass::Wired, v4(10, 0, 2, 10)),
            entry(PathClass::Wired, one),
            entry(PathClass::Wifi, other),
            entry(PathClass::Tailscale, v4(100, 64, 0, 10)),
        ];
        let read = [
            direct(wired()),
            routed(wired(), WIRED),
            routed(wired(), WIRED),
            direct(tunnel()),
        ];
        let after = |tries_routed, quiet: &[(IpAddr, u32)]| {
            let mut words = read;
            withdraw(&entries, &mut words, tries_routed, quiet);
            words
        };
        assert_eq!(after(true, &[]), read);
        assert_eq!(after(true, &[(one, WIFI)]), read, "quiet by another card");
        let without_one = [read[0], None, read[2], read[3]];
        assert_eq!(after(true, &[(one, WIRED)]), without_one);
        let retreated = [read[0], None, None, read[3]];
        assert_eq!(after(false, &[]), retreated);
    }

    /// What was silent is asked again only when this computer's network cards changed: one
    /// came or went, or one stands in another network. Not for a bridge or a tunnel that
    /// comes and goes, a card that is down, or one more address of a network a card already
    /// has (a temporary IPv6 address). And the session says once of an address that it is
    /// left alone, however often it is noted.
    #[test]
    fn silent_routes_are_asked_again_only_when_a_network_card_changed() {
        let address = v4(10, 0, 3, 10);
        let silent = [(address, WIRED)];
        let mut quiet = Quiet::default();
        assert!(!quiet.observe(&site_interfaces()));
        assert!(quiet.note(1, address, WIRED), "said the first time");
        assert!(!quiet.note(1, address, WIRED));
        assert_eq!(quiet.routes(), silent);

        let mut with_bridge = site_interfaces();
        let bridge = interface(TUNNEL + 2, false, true, &[(v4(10, 0, 30, 1), 24)]);
        with_bridge.push(LocalInterface {
            class: InterfaceClass::Other,
            ..bridge
        });
        let mut other_tunnel = site_interfaces();
        other_tunnel[1] = interface(TUNNEL, true, true, &[(v4(100, 64, 0, 21), 32)]);
        let mut down_moved = site_interfaces();
        down_moved[2] = interface(DOWN, false, false, &[(v4(10, 0, 8, 20), 24)]);
        let mut temporary = site_interfaces();
        temporary[0] = interface(
            WIRED,
            false,
            true,
            &[
                (wired(), 24),
                (unique_local(1, 0x20), 64),
                (unique_local(1, 0x9999), 64),
            ],
        );
        let same = [
            ("a bridge came", with_bridge),
            ("the bridge went", site_interfaces()),
            ("the tunnel has another address", other_tunnel),
            ("a card that is down moved", down_moved),
            ("one more address of a card's network", temporary),
        ];
        for (what, interfaces) in same {
            assert!(!quiet.observe(&interfaces), "{what}");
            assert_eq!(quiet.routes(), silent, "{what}");
        }

        let mut without_wifi = site_interfaces();
        without_wifi.retain(|interface| interface.index != WIFI);
        assert!(quiet.observe(&without_wifi), "a card went");
        assert!(quiet.routes().is_empty());
        assert!(!quiet.observe(&site_interfaces()), "nothing to ask again");
        // The attempt that found it silent before the change goes on naming it.
        assert!(!quiet.note(1, address, WIRED));
        assert!(quiet.routes().is_empty(), "and does not bring it back");
        assert!(!quiet.note(2, address, WIRED), "said once in a session");
        assert_eq!(quiet.routes(), silent, "silent again, to a later attempt");

        let mut other_network = site_interfaces();
        other_network[0] = interface(WIRED, false, true, &[(v4(10, 0, 40, 20), 24)]);
        assert!(quiet.observe(&other_network), "a card in another network");
        assert!(quiet.routes().is_empty());
    }

    /// A host that is let in may name new private addresses for as long as its session
    /// lasts. What the session remembers of them does not grow with that: the newest 64
    /// silent routes, and as many addresses the log was told of.
    #[test]
    fn a_session_remembers_the_newest_64_silent_routes_and_no_more() {
        let address = |number: u8| v4(10, 0, 3, number);
        let mut quiet = Quiet::default();
        for number in 0..=64 {
            assert!(quiet.note(1, address(number), WIRED), "{number}");
        }
        let routes = quiet.routes();
        assert_eq!(routes.len(), 64);
        assert_eq!(routes[0], (address(1), WIRED), "the oldest is out");
        assert_eq!(routes[63], (address(64), WIRED));
        // What was taken from one attempt has the same bound: its endpoint goes on naming
        // the oldest, which is then taken as if it were new.
        assert!(quiet.note(1, address(0), WIRED));
        // And so has what the log was told of: a later attempt that finds a forgotten one
        // silent again says so again, and one it still remembers is not said twice.
        assert!(quiet.note(2, address(1), WIRED));
        assert!(!quiet.note(2, address(64), WIRED));
        assert_eq!(quiet.routes().len(), 64);
    }

    /// The viewer's route setting: a Tailscale-admitted session then uses tailnet entries
    /// only, on-link and routed alike, and a LAN-admitted session loses nothing by it.
    #[test]
    fn inside_tailscale_removes_the_lan_entries_of_a_tailscale_session_only() {
        let entries = [
            entry(PathClass::Wired, v4(10, 0, 2, 10)),
            entry(PathClass::Wired, v4(10, 0, 3, 10)),
            entry(PathClass::Tailscale, v4(100, 64, 0, 10)),
        ];
        // The site's router is the way to the second entry.
        let sending_from = |target: IpAddr| match target {
            IpAddr::V4(v4) if v4.octets()[0] == 10 => Some(wired()),
            _ => Some(tunnel()),
        };
        let by_card = routed(wired(), WIRED);
        let rows = [
            (true, true, [None, None, direct(tunnel())]),
            (true, false, [direct(wired()), by_card, direct(tunnel())]),
            (false, true, [direct(wired()), None, direct(tunnel())]),
        ];
        for (is_tailscale_session, keeps_media_inside_tailscale, expected) in rows {
            let route = Route {
                is_tailscale_session,
                keeps_media_inside_tailscale,
                ..LAN_SESSION
            };
            let said = words(&entries, &interfaces(), route, &sending_from, Some(WIRED));
            assert_eq!(
                said, expected,
                "{is_tailscale_session} {keeps_media_inside_tailscale}"
            );
        }
    }
}
