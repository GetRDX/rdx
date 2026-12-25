//! The addresses a host offers a session, and the route the media of a session may take (the
//! standalone Direct session design, "Media path without ICE" and "Route rule").
//!
//! The loop that serves connections reads this computer's interfaces and the saved "keep media
//! inside Tailscale" setting, and puts both in a [`Routes`]. A session's own loop asks its
//! [`Offer`] for the list it may offer and says when its controller holds that list. Only then
//! is the setting in effect, and only then does the host's report say so ([`Routes::word`]).
//!
//! The list is media routing for a session that was already let in. It admits nobody, and the
//! setting can only take entries away from it.
//!
//! An address goes to no log, and nothing here that holds one implements `Debug`.

use rdx_direct_media::{v2::DM_PATHS_MAX_ENTRIES, PathClass, PathEntry};
use rdx_session::access::MediaState;
use std::{
    net::IpAddr,
    sync::{Arc, Mutex, MutexGuard},
};

// This computer's interfaces and the class of each address are the platform's (the Windows
// Direct host design, §3 and §4.6); the rules of a list below are the same on every host.
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
use windows as platform;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;
// The class rule of `rdx_interface_class.h` in Rust, for the hosts without its native copy;
// a Mac tests it against that copy.
#[cfg(any(target_os = "windows", target_os = "linux", test))]
mod class_rule;
// The Windows and Linux interface rules are plain values in, so a Mac tests them too.
#[cfg(any(target_os = "linux", test))]
mod linux_rule;
#[cfg(any(target_os = "windows", test))]
mod windows_rule;

pub(crate) use platform::assigned;
use platform::shared_class;

/// `RDX_HARDWARE_PORT_OTHER` of `native/webrtc/rdx_interface_class.h`: on macOS an interface
/// that SystemConfiguration lists as neither Ethernet nor IEEE 802.11, or does not list, as it
/// does not list a tunnel; on Windows one that is not a physical Ethernet or Wi-Fi card by
/// `windows_rule` (virtual switches, VPN adapters, tunnels and unknown values); on Linux one
/// that is neither by `linux_rule` (bridges, tunnels, Tailscale's interface, unknown types).
const PORT_OTHER: u8 = 0;

/// One address of an interface of this computer that is up, with its hardware port
/// (`RDX_HARDWARE_PORT_*`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Assigned {
    pub address: IpAddr,
    pub hardware_port: u8,
}

/// A private IPv4 or a unique-local IPv6 address: what a list may name on a wired or Wi-Fi
/// interface. A list names no global address.
fn is_local_network(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => v4.is_private(),
        IpAddr::V6(v6) => v6.segments()[0] & 0xfe00 == 0xfc00,
    }
}

/// The entry a session may be offered for one address, or None for an address no list names.
///
/// The shared rule knows a tailnet address by its range alone, and that range is also the
/// shared address space a carrier hands out. So an address in it is offered as a tailnet
/// address only when both hold: it is one of `tailnet`, the addresses the local Tailscale
/// gave this host as its own, and it sits on no Ethernet or Wi-Fi port. Any other address in
/// the range is offered as nothing: it is no tailnet address, and the rules of a list take
/// it under no other class. Offered as one, it would put a session's media outside the
/// tunnel while the host says that it stays inside.
fn entry(assigned: &Assigned, tailnet: &[IpAddr]) -> Option<PathEntry> {
    let class = shared_class(assigned.hardware_port, assigned.address)?;
    let is_offered = match class {
        PathClass::Tailscale => {
            assigned.hardware_port == PORT_OTHER && tailnet.contains(&assigned.address)
        }
        PathClass::Wired | PathClass::Wifi => is_local_network(assigned.address),
        PathClass::Other => false,
    };
    is_offered.then_some(PathEntry {
        class,
        address: assigned.address,
    })
}

/// Every address this host could offer a session: its private and unique-local addresses on
/// wired and Wi-Fi interfaces and its tailnet addresses, the cheapest class first and IPv4
/// before IPv6 within a class, each address once.
pub(crate) fn entries(assigned: &[Assigned], tailnet: &[IpAddr]) -> Vec<PathEntry> {
    let mut entries: Vec<PathEntry> = Vec::new();
    for entry in assigned.iter().filter_map(|one| entry(one, tailnet)) {
        if !entries.iter().any(|known| known.address == entry.address) {
            entries.push(entry);
        }
    }
    entries.sort_by_key(|entry| (entry.class.cost(), entry.address.is_ipv6(), entry.address));
    entries
}

/// The list one session is offered, of `entries` as [`entries`] orders them: the tailnet
/// entries alone for a session whose media stays inside Tailscale, and the six cheapest of
/// what is left. The setting is applied before the six are taken.
///
/// One entry of the path the session was let in over is always kept: a host with six
/// cheaper LAN addresses would otherwise offer a session that came over Tailscale no
/// address it can reach. It takes the place of the costliest of the six, so the list stays
/// six or fewer and ascending by cost: a tailnet entry costs more than any other a list
/// names, and the LAN entries are the cheapest, so they are never the ones cut.
pub(crate) fn offered(
    entries: &[PathEntry],
    keeps_inside: bool,
    is_admitted_over_lan: bool,
) -> Vec<PathEntry> {
    let is_kept = |entry: &&PathEntry| !keeps_inside || entry.class == PathClass::Tailscale;
    let is_own_path =
        |entry: &PathEntry| (entry.class == PathClass::Tailscale) != is_admitted_over_lan;
    let mut list: Vec<PathEntry> = entries.iter().filter(is_kept).copied().collect();
    let cut = list.split_off(list.len().min(DM_PATHS_MAX_ENTRIES));
    if !list.iter().any(is_own_path) {
        if let Some(own) = cut.into_iter().find(is_own_path) {
            list.pop();
            list.push(own);
        }
    }
    list
}

struct State {
    entries: Vec<PathEntry>,
    /// Whether the media of a session that was let in over Tailscale stays on tailnet addresses.
    keeps_inside: bool,
    /// Rises with every change of `keeps_inside`.
    turn: u64,
    /// The turn the open session's list went by. None while no session is offered a list.
    session: Option<u64>,
}

/// What a host's sessions are offered by: this computer's addresses and
/// the route setting, as the loop that serves connections last put them here.
pub(crate) struct Routes(Mutex<State>);

impl Routes {
    /// Before anything was read: no address to offer, and media kept inside Tailscale, the
    /// narrower route. A host that never reads the setting stays there.
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(State {
            entries: Vec::new(),
            keeps_inside: true,
            turn: 0,
            session: None,
        })))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(crate) fn set_entries(&self, entries: Vec<PathEntry>) {
        self.state().entries = entries;
    }

    /// Puts the setting in effect for every list from here on. An open session takes it at
    /// its next turn, and [`Self::word`] says when it has.
    pub(crate) fn set_keeps_inside(&self, keeps_inside: bool) {
        let mut state = self.state();
        if state.keeps_inside != keeps_inside {
            state.keeps_inside = keeps_inside;
            state.turn += 1;
        }
    }

    pub(crate) fn keeps_inside(&self) -> bool {
        self.state().keeps_inside
    }

    /// What is true of this host right now, as its report words it. `inside` only when both
    /// hold: media is set to stay inside Tailscale, and no session is offered a list made by
    /// an earlier setting (none is open, or the open one's controller holds a list made by
    /// the setting put in effect last). Otherwise `any`: the media of some session that came
    /// over Tailscale may use this host's LAN addresses. Every session a host runs is offered
    /// its lists here (issue 402 removed the sessions over a WebRTC peer, which were not).
    pub(crate) fn word(&self) -> MediaState {
        let state = self.state();
        let is_in_effect = state.session.is_none_or(|turn| turn == state.turn);
        if state.keeps_inside && is_in_effect {
            MediaState::Inside
        } else {
            MediaState::Any
        }
    }

    /// Whether a session is offered lists, which is when this computer's addresses are read.
    pub(crate) fn has_session(&self) -> bool {
        self.state().session.is_some()
    }

    /// The lists of one session, which was let in over LAN or over Tailscale. The setting
    /// routes only a session that was let in over Tailscale: one that joined over LAN has no
    /// tunnel to keep its media inside.
    pub(crate) fn open(self: &Arc<Self>, is_admitted_over_lan: bool) -> Offer {
        let mut state = self.state();
        // The session holds no list yet, so nothing of it goes by an earlier setting.
        state.session = Some(state.turn);
        Offer {
            routes: Arc::clone(self),
            is_admitted_over_lan,
        }
    }
}

/// One session's lists. Dropping it says that the session offers and listens on nothing.
pub(crate) struct Offer {
    routes: Arc<Routes>,
    is_admitted_over_lan: bool,
}

/// What one session may offer now.
pub(crate) struct Listed {
    pub entries: Vec<PathEntry>,
    /// The turn of the setting the list was made by.
    pub turn: u64,
    /// Whether the list is empty by the setting alone: the host has an address that the
    /// session would be offered were its media not kept inside Tailscale.
    pub is_narrowed_to_none: bool,
}

impl Offer {
    /// Whether the route setting has any bearing on this session's lists: it routes one
    /// that was let in over Tailscale, and no other.
    pub(crate) fn is_routed(&self) -> bool {
        !self.is_admitted_over_lan
    }

    pub(crate) fn list(&self) -> Listed {
        let state = self.routes.state();
        let lan = self.is_admitted_over_lan;
        let keeps_inside = state.keeps_inside && !lan;
        let entries = offered(&state.entries, keeps_inside, lan);
        let is_narrowed_to_none =
            entries.is_empty() && !offered(&state.entries, false, lan).is_empty();
        Listed {
            entries,
            turn: state.turn,
            is_narrowed_to_none,
        }
    }

    /// The session's controller holds the list of `turn`, or one that offers no more than it:
    /// every address that list leaves out was withdrawn.
    pub(crate) fn went_by(&self, turn: u64) {
        self.routes.state().session = Some(turn);
    }
}

impl Drop for Offer {
    fn drop(&mut self) {
        self.routes.state().session = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ETHERNET: u8 = 1;
    const WIFI: u8 = 2;

    fn on(hardware_port: u8, address: IpAddr) -> Assigned {
        Assigned {
            address,
            hardware_port,
        }
    }

    // Private and shared-range addresses are built from parts: the privacy check rejects them
    // as dotted literals, and the class rules of a list want exactly such addresses.
    fn private(c: u8, d: u8) -> IpAddr {
        IpAddr::from([10, 0, c, d])
    }

    fn shared_range(d: u8) -> IpAddr {
        IpAddr::from([100, 64, 0, d])
    }

    fn unique_local(last: u16) -> IpAddr {
        IpAddr::from([0xfd00, 0x1234, 0, 0, 0, 0, 0, last])
    }

    fn tailnet_six() -> IpAddr {
        IpAddr::from([0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 0x10])
    }

    fn global() -> IpAddr {
        "2001:db8::10".parse().unwrap()
    }

    fn classes(entries: &[PathEntry]) -> Vec<(PathClass, IpAddr)> {
        let pairs = entries.iter().map(|entry| (entry.class, entry.address));
        pairs.collect()
    }

    /// One DM_PATHS with one entry, as `rdx-direct-media` writes a list.
    fn list_of(class: PathClass, address: IpAddr) -> Vec<u8> {
        let mut bytes = b"RDXI\x01\x87\x02".to_vec();
        bytes.extend_from_slice(&[0, 0, 0, 0, 0, 1, 0]);
        let (family, mut raw) = match address {
            IpAddr::V4(v4) => (4, v4.octets().to_vec()),
            IpAddr::V6(v6) => (6, v6.octets().to_vec()),
        };
        raw.resize(16, 0);
        bytes.extend_from_slice(&[family, class.code(), class.cost()]);
        bytes.extend_from_slice(&raw);
        bytes
    }

    /// Tailscale's ranges are written twice: in C, in the rule this host shares with the media
    /// library's network monitor, and in Rust, in the rules `rdx-direct-media` holds every
    /// address list to. The host classifies by the first and its list is judged by the
    /// second, on both ends. Where they differ, a host would offer a tailnet address its
    /// viewers refuse, or would class one as wired that is in the tunnel.
    #[test]
    fn the_shared_rule_and_the_list_rules_draw_tailscales_ranges_alike() {
        let v6 = |first: u16, second: u16, third: u16| {
            IpAddr::from([first, second, third, 0, 0, 0, 0, 0x10])
        };
        let edges = [
            IpAddr::from([100, 63, 255, 10]),
            IpAddr::from([100, 64, 0, 10]),
            IpAddr::from([100, 127, 255, 10]),
            IpAddr::from([100, 128, 0, 10]),
            IpAddr::from([101, 64, 0, 10]),
            IpAddr::from([99, 64, 0, 10]),
            private(2, 10),
            v6(0xfd7a, 0x115c, 0xa1e0),
            v6(0xfd7a, 0x115c, 0xa1e1),
            v6(0xfd7a, 0x115d, 0xa1e0),
            v6(0xfd7b, 0x115c, 0xa1e0),
            // The groups in network order would read this one as inside the range.
            v6(0x7afd, 0x5c11, 0xe0a1),
            unique_local(0x10),
        ];
        let mut inside = 0;
        for (edge, address) in edges.into_iter().enumerate() {
            let by_shared_rule = shared_class(PORT_OTHER, address) == Some(PathClass::Tailscale);
            let by_list_rules =
                rdx_direct_media::decode_paths(&list_of(PathClass::Tailscale, address), false)
                    .is_ok();
            assert_eq!(by_shared_rule, by_list_rules, "edge {edge}");
            inside += usize::from(by_shared_rule);
        }
        assert_eq!(
            inside, 3,
            "both rules take exactly the addresses in the ranges"
        );
    }

    /// "Offered addresses": private and unique-local addresses on wired and Wi-Fi ports and
    /// the host's tailnet addresses, cheapest first, IPv4 before IPv6 within a class, and
    /// nothing else: no global address, nothing on another port, no address twice.
    #[test]
    fn a_host_offers_its_local_and_tailnet_addresses_cheapest_first_and_nothing_else() {
        let tailnet = [shared_range(10), tailnet_six()];
        let assigned = [
            on(PORT_OTHER, tailnet_six()),
            on(WIFI, unique_local(0x20)),
            on(PORT_OTHER, shared_range(10)),
            on(WIFI, private(3, 10)),
            on(ETHERNET, unique_local(0x10)),
            on(ETHERNET, global()),
            on(ETHERNET, private(2, 10)),
            on(ETHERNET, private(2, 10)),
            on(PORT_OTHER, private(9, 10)),
            on(ETHERNET, IpAddr::from([198, 51, 100, 20])),
        ];
        let offered = entries(&assigned, &tailnet);
        assert_eq!(
            classes(&offered),
            [
                (PathClass::Wired, private(2, 10)),
                (PathClass::Wired, unique_local(0x10)),
                (PathClass::Wifi, private(3, 10)),
                (PathClass::Wifi, unique_local(0x20)),
                (PathClass::Tailscale, shared_range(10)),
                (PathClass::Tailscale, tailnet_six()),
            ]
        );
    }

    /// The shared address space is a carrier's as well as Tailscale's. An address in it that
    /// the local Tailscale did not give this host, or that sits on an Ethernet or Wi-Fi port,
    /// is offered under no class: as a tailnet entry it would stay in the list of a session
    /// whose media is kept inside Tailscale.
    #[test]
    fn an_address_in_the_shared_range_is_a_tailnet_entry_only_as_the_local_tailscales_own() {
        let own = shared_range(10);
        let carrier = shared_range(20);
        for (assigned, tailnet, expected) in [
            (on(PORT_OTHER, own), vec![own], Some(PathClass::Tailscale)),
            (on(ETHERNET, carrier), vec![own], None),
            (on(WIFI, carrier), vec![own], None),
            // On a wired port it is no tailnet address, whatever was known of it.
            (on(ETHERNET, own), vec![own], None),
            // Another tunnel that numbers itself from the same range.
            (on(PORT_OTHER, carrier), vec![own], None),
            // Nothing is known of the local Tailscale's addresses.
            (on(PORT_OTHER, own), vec![], None),
        ] {
            let offered = entries(&[assigned, on(ETHERNET, private(2, 10))], &tailnet);
            let class = offered
                .iter()
                .find(|entry| entry.address == assigned.address)
                .map(|entry| entry.class);
            assert_eq!(class, expected);
            // Whatever is offered is a list both ends take.
            for entry in &offered {
                let list = list_of(entry.class, entry.address);
                assert!(rdx_direct_media::decode_paths(&list, false).is_ok());
            }
            let inside = super::offered(&offered, true, false);
            let is_tailnet = |entry: &PathEntry| tailnet.contains(&entry.address);
            assert!(inside.iter().all(is_tailnet));
        }
    }

    fn many() -> Vec<PathEntry> {
        let tailnet = [shared_range(10), tailnet_six()];
        let mut assigned: Vec<Assigned> = (1..=4).map(|c| on(ETHERNET, private(c, 10))).collect();
        assigned.extend((5..=7).map(|c| on(WIFI, private(c, 10))));
        assigned.extend(tailnet.map(|address| on(PORT_OTHER, address)));
        entries(&assigned, &tailnet)
    }

    /// "Route setting", on the list: a session whose media stays inside Tailscale is offered
    /// tailnet entries only, and the setting is applied before the six cheapest are taken.
    /// The six cheapest always keep one entry of the path the session came over: a session
    /// that was let in over Tailscale keeps the cheaper tailnet entry in the place of the
    /// costliest LAN one, and the list stays ascending by cost.
    #[test]
    fn a_list_holds_the_six_cheapest_with_one_of_the_sessions_own_path() {
        let all = many();
        assert_eq!(all.len(), 9);
        let over_lan = offered(&all, false, true);
        assert_eq!(classes(&over_lan), classes(&all[..6]));
        let over_tailscale = offered(&all, false, false);
        let mut kept = all[..5].to_vec();
        kept.push(all[7]);
        assert_eq!(classes(&over_tailscale), classes(&kept));
        let costs: Vec<u8> = over_tailscale.iter().map(|one| one.class.cost()).collect();
        assert!(costs.windows(2).all(|pair| pair[0] <= pair[1]));
        // Six or fewer with a tailnet entry among them are left as they are.
        let few = [&all[..3], &all[7..]].concat();
        assert_eq!(classes(&offered(&few, false, false)), classes(&few));
        let inside = offered(&all, true, false);
        assert_eq!(classes(&inside), classes(&all[7..]));
        let none = offered(&all[..7], true, false);
        assert!(none.is_empty(), "no LAN entry instead");
    }

    /// The setting routes a session that was let in over Tailscale and leaves one that joined
    /// over LAN its LAN entries. Until anything was read, the route is the narrower one.
    #[test]
    fn the_setting_routes_a_tailscale_session_and_not_one_that_joined_over_lan() {
        let routes = Routes::new();
        routes.set_entries(many());
        let (over_tailscale, over_lan) = (routes.open(false), routes.open(true));
        assert!(routes.keeps_inside(), "nothing was read yet");
        assert_eq!(over_tailscale.list().entries.len(), 2);
        assert_eq!(over_lan.list().entries.len(), 6);
        routes.set_keeps_inside(false);
        assert_eq!(over_tailscale.list().entries.len(), 6);
        assert_eq!(over_lan.list().entries.len(), 6);
    }

    /// A host's word is `inside` only once nothing it offers goes by an earlier setting: with
    /// no session, at once, and with a session, when that session's controller holds the
    /// list of the setting put in effect last.
    #[test]
    fn the_word_is_inside_only_once_the_open_session_went_by_the_setting() {
        use MediaState::{Any, Inside};
        let routes = Routes::new();
        assert_eq!(routes.word(), Inside, "nothing wider was put in effect");
        routes.set_keeps_inside(false);
        assert_eq!(routes.word(), Any);
        let offer = routes.open(false);
        let wide = offer.list().turn;
        offer.went_by(wide);
        routes.set_keeps_inside(true);
        assert_eq!(routes.word(), Any, "the session holds the wide list");
        offer.went_by(wide);
        assert_eq!(routes.word(), Any, "an earlier turn says nothing");
        offer.went_by(offer.list().turn);
        assert_eq!(routes.word(), Inside);
        routes.set_keeps_inside(false);
        routes.set_keeps_inside(true);
        assert_eq!(routes.word(), Any, "its list is an earlier turn's");
        drop(offer);
        assert_eq!(routes.word(), Inside, "the session is gone");
    }

    /// A list that is empty because the setting leaves the session none of the host's
    /// addresses is told from one that is empty because the host has none to offer.
    #[test]
    fn a_list_says_whether_the_setting_alone_left_it_empty() {
        let routes = Routes::new();
        let offer = routes.open(false);
        assert!(!offer.list().is_narrowed_to_none, "the host has no address");
        routes.set_entries(many()[..3].to_vec());
        let listed = offer.list();
        assert!(listed.entries.is_empty() && listed.is_narrowed_to_none);
        routes.set_keeps_inside(false);
        let listed = offer.list();
        assert!(!listed.entries.is_empty() && !listed.is_narrowed_to_none);
    }
}
