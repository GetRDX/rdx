//! What a Linux computer says of its network, from what the kernel writes: the files under
//! `/sys/class/net` and `/proc/net`, and its answer to a route question over netlink. This
//! part reads nothing itself, so its rules are tested on any computer; `linux.rs` reads.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use rdx_viewer_core::facade::InterfaceClass;
use std::net::IpAddr;
use std::path::PathBuf;

/// What `/sys/class/net/<name>` says of one interface.
pub(super) struct Sysfs {
    /// `type`: the interface's `ARPHRD_*` hardware type. None where it could not be read.
    pub arp_type: Option<u16>,
    /// `uevent`, whose `DEVTYPE` line names a kind of interface (`wlan`, `wwan`, `bridge`).
    pub uevent: String,
    /// `phy80211` or `wireless` is there: a Wi-Fi card.
    pub is_wireless: bool,
    /// `device` is there: a card on a bus, and not an interface that software made.
    pub has_device: bool,
}

/// `ARPHRD_ETHER`: an Ethernet link layer, which a Wi-Fi card has too.
const ARPHRD_ETHER: u16 = 1;
/// The link layers of tunnels: IP-in-IP, its IPv6 kind, SIT, GRE, IPv6 GRE, PPP, and none
/// at all (`ARPHRD_NONE`), which a tun interface and WireGuard have.
const TUNNEL_TYPES: [u16; 7] = [768, 769, 776, 778, 823, 512, 65534];

/// What kind of network the interface is on. `Wired` and `Wifi` only for a card on a bus
/// that the kernel calls one, as on Windows only a hardware adapter is one: a bridge, a
/// veth, a VLAN or a tunnel says nothing of the link under it and is `Other`. `Unknown`
/// where its type could not be read.
pub(super) fn class_of(sysfs: &Sysfs) -> InterfaceClass {
    let Some(arp_type) = sysfs.arp_type else {
        return InterfaceClass::Unknown;
    };
    let devtype = devtype(&sysfs.uevent);
    if devtype == Some("wwan") {
        return InterfaceClass::Cellular;
    }
    if !sysfs.has_device {
        return InterfaceClass::Other;
    }
    if sysfs.is_wireless || devtype == Some("wlan") {
        InterfaceClass::Wifi
    } else if arp_type == ARPHRD_ETHER && devtype.is_none() {
        InterfaceClass::Wired
    } else {
        InterfaceClass::Other
    }
}

/// A tunnel by its link layer or its kind. A modem's raw-IP interface has no link layer
/// either, and is no tunnel.
pub(super) fn is_tunnel(sysfs: &Sysfs) -> bool {
    let devtype = devtype(&sysfs.uevent);
    let is_tunnel_type = sysfs
        .arp_type
        .is_some_and(|arp_type| TUNNEL_TYPES.contains(&arp_type));
    devtype == Some("wireguard") || (is_tunnel_type && devtype != Some("wwan"))
}

fn devtype(uevent: &str) -> Option<&str> {
    uevent
        .lines()
        .find_map(|line| line.strip_prefix("DEVTYPE="))
}

/// The interface's folder under `/sys/class/net`, for a name that is one component of a
/// path: a name the kernel gives is, and any other is not followed anywhere.
pub(super) fn sysfs_path(name: &str) -> Option<PathBuf> {
    let is_component = !name.is_empty() && name != "." && name != ".." && !name.contains('/');
    is_component.then(|| PathBuf::from("/sys/class/net").join(name))
}

/// The interface an address named `name` by `getifaddrs` belongs to: an IPv4 address with
/// a label is named by the label (`eth0:1`), and a label begins with its card's name and a
/// colon. A card's own name holds no colon.
pub(super) fn interface_name(name: &[u8]) -> &[u8] {
    name.split(|byte| *byte == b':').next().unwrap_or(name)
}

const RTF_UP: u32 = 0x0001;
const RTF_REJECT: u32 = 0x0200;

/// The interface of the default route the kernel's main table uses, from the text of
/// `/proc/net/route` and of `/proc/net/ipv6_route`: of the defaults that are up and no
/// reject route, the one of the lowest metric, IPv4's before IPv6's. Routing rules, as a
/// VPN may add, are not read: this is the path the computer's own network gives.
pub(super) fn default_route(ipv4: &str, ipv6: &str) -> Option<String> {
    lowest(ipv4.lines().filter_map(ipv4_default))
        .or_else(|| lowest(ipv6.lines().filter_map(ipv6_default)))
        .filter(|name| sysfs_path(name).is_some())
}

/// The name of the route with the lowest metric; the first of equal ones.
fn lowest<'a>(routes: impl Iterator<Item = (&'a str, u32)>) -> Option<String> {
    let mut best: Option<(&str, u32)> = None;
    for (name, metric) in routes {
        if best.is_none_or(|(_, held)| metric < held) {
            best = Some((name, metric));
        }
    }
    best.map(|(name, _)| name.to_owned())
}

fn is_usable(flags: u32) -> bool {
    flags & RTF_UP != 0 && flags & RTF_REJECT == 0
}

/// `Iface Destination Gateway Flags RefCnt Use Metric Mask ...`, numbers in hex but the
/// metric; the header line has no number where one is read and is passed over.
fn ipv4_default(line: &str) -> Option<(&str, u32)> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    let [name, destination, _, flags, _, _, metric, mask, ..] = fields[..] else {
        return None;
    };
    let hex = |field: &str| u32::from_str_radix(field, 16).ok();
    let is_default = hex(destination)? == 0 && hex(mask)? == 0;
    (is_default && is_usable(hex(flags)?)).then_some((name, metric.parse().ok()?))
}

/// `destination prefix source prefix next-hop metric refcnt use flags name`, all in hex.
fn ipv6_default(line: &str) -> Option<(&str, u32)> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    let [destination, prefix, _, _, _, metric, _, _, flags, name] = fields[..] else {
        return None;
    };
    let hex = |field: &str| u32::from_str_radix(field, 16).ok();
    let is_any = destination.len() == 32 && destination.bytes().all(|digit| digit == b'0');
    let is_default = is_any && hex(prefix)? == 0;
    (is_default && is_usable(hex(flags)?)).then_some((name, hex(metric)?))
}

/// The leading one bits of a netmask's address bytes. A mask that is not contiguous ends at
/// its first byte that is not all ones.
pub(super) fn prefix_len(mask: &[u8]) -> u8 {
    let mut ones = 0u32;
    for byte in mask {
        ones += byte.leading_ones();
        if *byte != 0xff {
            break;
        }
    }
    u8::try_from(ones).unwrap_or(u8::MAX)
}

/// The kernel's numbers for what the question and its answer hold (`linux/netlink.h`,
/// `linux/rtnetlink.h`, `linux/socket.h`), written here so that this part builds anywhere.
const NLMSG_HEADER: usize = 16;
const RTMSG: usize = 12;
const RTA_HEADER: usize = 4;
const NLMSG_ERROR: u16 = 2;
const RTM_NEWROUTE: u16 = 24;
const RTM_GETROUTE: u16 = 26;
const NLM_F_REQUEST: u16 = 1;
const AF_INET: u8 = 2;
pub(super) const AF_INET6: u8 = 10;
const RTA_DST: u16 = 1;
const RTA_OIF: u16 = 4;
const RTN_UNICAST: u8 = 1;
const RTN_LOCAL: u8 = 2;

/// `RTM_GETROUTE` for `destination`, as `ip route get` asks it: the kernel answers with the
/// route it would send a packet there by, and sends nothing.
pub(super) fn route_request(destination: IpAddr, sequence: u32) -> Vec<u8> {
    let (family, address): (u8, Vec<u8>) = match destination {
        IpAddr::V4(address) => (AF_INET, address.octets().to_vec()),
        IpAddr::V6(address) => (AF_INET6, address.octets().to_vec()),
    };
    let attribute = RTA_HEADER + address.len();
    let length = NLMSG_HEADER + RTMSG + attribute;
    let mut bytes = Vec::with_capacity(length);
    bytes.extend_from_slice(&(length as u32).to_ne_bytes());
    bytes.extend_from_slice(&RTM_GETROUTE.to_ne_bytes());
    bytes.extend_from_slice(&NLM_F_REQUEST.to_ne_bytes());
    bytes.extend_from_slice(&sequence.to_ne_bytes());
    // The kernel fills in this socket's port.
    bytes.extend_from_slice(&0u32.to_ne_bytes());
    let full_length = (address.len() * 8) as u8;
    // `rtmsg`: the family, the destination's length, and nothing else chosen.
    bytes.extend_from_slice(&[family, full_length, 0, 0, 0, 0, 0, 0]);
    bytes.extend_from_slice(&0u32.to_ne_bytes());
    bytes.extend_from_slice(&(attribute as u16).to_ne_bytes());
    bytes.extend_from_slice(&RTA_DST.to_ne_bytes());
    bytes.extend_from_slice(&address);
    bytes
}

/// What one read from the routing socket says to the question numbered `sequence`.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Reply {
    /// This question's answer: the output interface, or None where the kernel gave no
    /// route that delivers, an error, or a reply that does not hold together.
    Answer(Option<u32>),
    /// Nothing for this question.
    Other,
}

/// The answer in `bytes` to the question numbered `sequence`.
pub(super) fn route_reply(bytes: &[u8], sequence: u32) -> Reply {
    let mut rest = bytes;
    while rest.len() >= NLMSG_HEADER {
        let length = read_u32(rest, 0) as usize;
        if length < NLMSG_HEADER || length > rest.len() {
            return Reply::Answer(None);
        }
        let (message, after) = rest.split_at(length);
        if read_u32(message, 8) == sequence {
            return Reply::Answer(answer_of(message));
        }
        rest = after.get(padding(length) - length..).unwrap_or_default();
    }
    if rest.is_empty() {
        Reply::Other
    } else {
        Reply::Answer(None)
    }
}

/// The output interface of a route message that delivers, where it names one.
fn answer_of(message: &[u8]) -> Option<u32> {
    match u16::from_ne_bytes([message[4], message[5]]) {
        RTM_NEWROUTE => {}
        // The kernel's refusal of the question, as for a destination it has no route to
        // (`ENETUNREACH`): the platform cannot say.
        NLMSG_ERROR => return None,
        // Nothing else answers a route question.
        _ => return None,
    }
    if message.len() < NLMSG_HEADER + RTMSG {
        return None;
    }
    let route_type = message[NLMSG_HEADER + 7];
    if route_type != RTN_UNICAST && route_type != RTN_LOCAL {
        return None;
    }
    let mut attributes = &message[NLMSG_HEADER + RTMSG..];
    let mut interface = None;
    while !attributes.is_empty() {
        let header = attributes.get(..RTA_HEADER)?;
        let length = usize::from(u16::from_ne_bytes([header[0], header[1]]));
        let kind = u16::from_ne_bytes([header[2], header[3]]);
        let value = attributes.get(RTA_HEADER..length)?;
        if kind == RTA_OIF {
            interface = Some(u32::from_ne_bytes(value.try_into().ok()?));
        }
        attributes = attributes.get(padding(length)..).unwrap_or_default();
    }
    interface.filter(|index| *index != 0)
}

fn read_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// Netlink pads every message and attribute to four bytes.
fn padding(length: usize) -> usize {
    length.next_multiple_of(4)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sysfs(arp_type: u16, devtype: Option<&str>, is_wireless: bool, has_device: bool) -> Sysfs {
        let devtype = devtype
            .map(|kind| format!("DEVTYPE={kind}\n"))
            .unwrap_or_default();
        Sysfs {
            arp_type: Some(arp_type),
            uevent: format!("{devtype}INTERFACE=card\nIFINDEX=4\n"),
            is_wireless,
            has_device,
        }
    }

    /// A path is said to be wired or Wi-Fi only on a card on a bus that the kernel calls
    /// one, as on Windows only a hardware adapter is: a bridge, a veth, a VLAN or a tunnel
    /// says nothing of the link under it, and a modem is cellular. Only the tunnels are
    /// tunnels, a modem whose kernel gives it no link layer included.
    #[test]
    fn an_interface_is_classed_by_what_the_kernel_says_of_its_card() {
        use InterfaceClass::{Cellular, Other, Unknown, Wifi, Wired};
        for (name, observed, class, tunnel) in [
            (
                "PCI or USB Ethernet",
                sysfs(1, None, false, true),
                Wired,
                false,
            ),
            ("Wi-Fi", sysfs(1, Some("wlan"), true, true), Wifi, false),
            (
                "Wi-Fi without wext",
                sysfs(1, Some("wlan"), false, true),
                Wifi,
                false,
            ),
            (
                "Wi-Fi by phy80211 only",
                sysfs(1, None, true, true),
                Wifi,
                false,
            ),
            (
                "bridge",
                sysfs(1, Some("bridge"), false, false),
                Other,
                false,
            ),
            ("veth", sysfs(1, None, false, false), Other, false),
            (
                "VLAN on a card",
                sysfs(1, Some("vlan"), false, false),
                Other,
                false,
            ),
            (
                "USB gadget",
                sysfs(1, Some("gadget"), false, true),
                Other,
                false,
            ),
            (
                "modem",
                sysfs(1, Some("wwan"), false, true),
                Cellular,
                false,
            ),
            (
                "raw-IP modem",
                sysfs(65534, Some("wwan"), false, true),
                Cellular,
                false,
            ),
            ("tun", sysfs(65534, None, false, false), Other, true),
            (
                "WireGuard",
                sysfs(65534, Some("wireguard"), false, false),
                Other,
                true,
            ),
            ("PPP", sysfs(512, None, false, false), Other, true),
            ("SIT", sysfs(776, None, false, false), Other, true),
            ("GRE", sysfs(778, None, false, false), Other, true),
            ("IPv6 GRE", sysfs(823, None, false, false), Other, true),
            ("IP-in-IP", sysfs(768, None, false, false), Other, true),
            ("IPv6 tunnel", sysfs(769, None, false, false), Other, true),
            ("loopback", sysfs(772, None, false, false), Other, false),
        ] {
            assert_eq!(class_of(&observed), class, "{name}");
            assert_eq!(is_tunnel(&observed), tunnel, "{name}");
        }
        let unread = Sysfs {
            arp_type: None,
            ..sysfs(1, None, false, true)
        };
        assert_eq!(class_of(&unread), Unknown);
        assert!(!is_tunnel(&unread));
    }

    /// A name read from the kernel is joined to a path only where it is one component:
    /// nothing outside `/sys/class/net` is read for one that is not.
    #[test]
    fn only_a_name_of_one_component_reaches_sysfs() {
        assert_eq!(
            sysfs_path("enp3s0"),
            Some(PathBuf::from("/sys/class/net/enp3s0"))
        );
        for name in ["", ".", "..", "a/b", "../etc", "/"] {
            assert_eq!(sysfs_path(name), None, "{name:?}");
        }
    }

    /// `getifaddrs` names an IPv4 address that has a label by that label (`eth0:1`, as `ip
    /// addr add ... label eth0:1` makes); the address is the card's, and joins its other
    /// addresses under the card's own name. A name with no label is itself.
    #[test]
    fn a_labelled_address_belongs_to_the_card_before_its_colon() {
        for (name, card) in [
            (&b"eth0:1"[..], &b"eth0"[..]),
            (b"wlp2s0:backup", b"wlp2s0"),
            (b"eth0:1:2", b"eth0"),
            (b"enp3s0", b"enp3s0"),
            (b"tailscale0", b"tailscale0"),
        ] {
            assert_eq!(interface_name(name), card, "{name:?}");
        }
    }

    const ROUTE_HEADER: &str =
        "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n";

    fn route_line(name: &str, destination: &str, flags: &str, metric: u32, mask: &str) -> String {
        format!("{name}\t{destination}\t010200C0\t{flags}\t0\t0\t{metric}\t{mask}\t0\t0\t0\n")
    }

    fn ipv6_line(destination: &str, length: &str, metric: &str, flags: &str, name: &str) -> String {
        let zero = "00000000000000000000000000000000";
        format!("{destination} {length} {zero} 00 {zero} {metric} 00000001 00000000 {flags} {name:>8}\n")
    }

    /// The path's interface is the one of the default route the kernel would use: an IPv4
    /// default that is up and no reject route, the lowest metric first, else IPv6's. A
    /// route to one network is no default, and neither is the reject route IPv6 keeps on lo.
    #[test]
    fn the_default_route_is_the_lowest_metric_usable_default() {
        let ipv4 = [
            ROUTE_HEADER.to_owned(),
            route_line("wlp2s0", "00000000", "0003", 600, "00000000"),
            route_line("enp3s0", "00000000", "0003", 100, "00000000"),
            route_line("down0", "00000000", "0002", 1, "00000000"),
            route_line("reject0", "00000000", "0201", 1, "00000000"),
            route_line("subnet0", "000200C0", "0001", 0, "00FFFFFF"),
        ]
        .concat();
        let any = "00000000000000000000000000000000";
        let ipv6 = [
            ipv6_line(any, "00", "00000400", "00450003", "wlp2s0"),
            ipv6_line(any, "00", "ffffffff", "00200200", "lo"),
        ]
        .concat();
        assert_eq!(default_route(&ipv4, &ipv6).as_deref(), Some("enp3s0"));
        // Without an IPv4 default, IPv6's that is up; the reject route never.
        assert_eq!(
            default_route(ROUTE_HEADER, &ipv6).as_deref(),
            Some("wlp2s0")
        );
        let rejected = ipv6_line(any, "00", "ffffffff", "00200200", "lo");
        assert_eq!(default_route(ROUTE_HEADER, &rejected), None);
        // A route to one network, in either family, is no default.
        let network = ipv6_line(
            "20010db8000000000000000000000000",
            "20",
            "00000100",
            "00000001",
            "enp3s0",
        );
        assert_eq!(default_route("", &network), None);
        // What cannot be read, and a line of the wrong shape, give nothing.
        assert_eq!(default_route("", ""), None);
        assert_eq!(default_route("enp3s0\t00000000\n", "garbage\n"), None);
    }

    #[test]
    fn a_prefix_length_is_the_masks_leading_ones() {
        let mut ipv6 = [0u8; 16];
        ipv6[..8].fill(0xff);
        for (mask, length) in [
            (&[255, 255, 255, 0][..], 24),
            (&[255, 255, 254, 0][..], 23),
            (&[0, 0, 0, 0][..], 0),
            (&[255, 255, 255, 255][..], 32),
            (&ipv6[..], 64),
            (&[0xff; 16][..], 128),
            // A mask that is not contiguous ends at its first byte that is not whole.
            (&[255, 0, 255, 0][..], 8),
        ] {
            assert_eq!(prefix_len(mask), length, "{mask:?}");
        }
    }

    /// The question is the kernel's `RTM_GETROUTE` as `ip route get` asks it: a request,
    /// with the destination as `RTA_DST` at its full length and nothing else chosen.
    #[test]
    fn a_route_question_is_rtm_getroute_for_the_destination() {
        let mut expected = Vec::new();
        expected.extend_from_slice(&36u32.to_ne_bytes()); // nlmsg_len
        expected.extend_from_slice(&26u16.to_ne_bytes()); // RTM_GETROUTE
        expected.extend_from_slice(&1u16.to_ne_bytes()); // NLM_F_REQUEST
        expected.extend_from_slice(&7u32.to_ne_bytes()); // nlmsg_seq
        expected.extend_from_slice(&0u32.to_ne_bytes()); // nlmsg_pid
        expected.extend_from_slice(&[2, 32, 0, 0, 0, 0, 0, 0]); // AF_INET, /32, the rest unspecified
        expected.extend_from_slice(&0u32.to_ne_bytes()); // rtm_flags
        expected.extend_from_slice(&8u16.to_ne_bytes()); // rta_len
        expected.extend_from_slice(&1u16.to_ne_bytes()); // RTA_DST
        expected.extend_from_slice(&[192, 0, 2, 1]);
        let v4: IpAddr = "192.0.2.1".parse().unwrap();
        assert_eq!(route_request(v4, 7), expected);

        let v6: IpAddr = "2001:db8::1".parse().unwrap();
        let asked = route_request(v6, 9);
        assert_eq!(asked.len(), 48);
        assert_eq!(asked[..4], 48u32.to_ne_bytes());
        assert_eq!(asked[8..12], 9u32.to_ne_bytes());
        assert_eq!(asked[16..18], [10, 128]); // AF_INET6, /128
        assert_eq!(asked[28..30], 20u16.to_ne_bytes());
        assert_eq!(asked[32..], v6_octets(v6));
    }

    fn v6_octets(address: IpAddr) -> [u8; 16] {
        match address {
            IpAddr::V6(address) => address.octets(),
            IpAddr::V4(_) => unreachable!(),
        }
    }

    const RTM_NEWROUTE: u16 = 24;
    const NLMSG_ERROR: u16 = 2;
    const RTN_UNICAST: u8 = 1;
    const RTA_OIF: u16 = 4;

    /// One netlink message as the kernel sends it: a header, an `rtmsg` of route type
    /// `route_type`, and the attributes, each padded to four bytes.
    fn message(kind: u16, sequence: u32, route_type: u8, attributes: &[(u16, &[u8])]) -> Vec<u8> {
        let mut body = vec![2, 32, 0, 0, 254, 0, 0, route_type, 0, 0, 0, 0];
        for (kind, value) in attributes {
            let length = 4 + value.len();
            body.extend_from_slice(&(length as u16).to_ne_bytes());
            body.extend_from_slice(&kind.to_ne_bytes());
            body.extend_from_slice(value);
            body.resize(body.len().next_multiple_of(4), 0);
        }
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&(16 + body.len() as u32).to_ne_bytes());
        bytes.extend_from_slice(&kind.to_ne_bytes());
        bytes.extend_from_slice(&0u16.to_ne_bytes());
        bytes.extend_from_slice(&sequence.to_ne_bytes());
        bytes.extend_from_slice(&4321u32.to_ne_bytes());
        bytes.extend_from_slice(&body);
        bytes
    }

    fn route(sequence: u32, route_type: u8, interface: Option<u32>) -> Vec<u8> {
        let index = interface.map(u32::to_ne_bytes);
        let table = 254u32.to_ne_bytes();
        let mut attributes: Vec<(u16, &[u8])> = vec![
            (15, &table[..]),           // RTA_TABLE
            (1, &[192, 0, 2, 1][..]),   // RTA_DST
            (99, &[1, 2, 3, 4, 5][..]), // one the kernel may add, of a length not of four
        ];
        if let Some(index) = index.as_ref() {
            attributes.push((RTA_OIF, &index[..]));
        }
        attributes.push((7, &[192, 0, 2, 10][..])); // RTA_PREFSRC
        attributes.push((12, &[0; 32][..])); // RTA_CACHEINFO
        message(RTM_NEWROUTE, sequence, route_type, &attributes)
    }

    /// The answer is the route's output interface, from the kernel's reply to this question
    /// only. A route that delivers nothing, an error and a reply that does not hold together
    /// all say the platform cannot tell; another question's reply is no answer at all.
    #[test]
    fn the_answer_is_the_output_interface_of_this_questions_route() {
        assert_eq!(
            route_reply(&route(7, RTN_UNICAST, Some(3)), 7),
            Reply::Answer(Some(3))
        );
        // A local destination, this computer's own address, leaves by lo.
        assert_eq!(
            route_reply(&route(7, 2, Some(1)), 7),
            Reply::Answer(Some(1))
        );
        // Blackhole, unreachable and prohibit routes deliver nothing.
        for route_type in [6, 7, 8] {
            assert_eq!(
                route_reply(&route(7, route_type, Some(3)), 7),
                Reply::Answer(None)
            );
        }
        assert_eq!(
            route_reply(&route(7, RTN_UNICAST, None), 7),
            Reply::Answer(None)
        );
        assert_eq!(
            route_reply(&route(7, RTN_UNICAST, Some(0)), 7),
            Reply::Answer(None)
        );
        let error = message(NLMSG_ERROR, 7, 0, &[]);
        assert_eq!(route_reply(&error, 7), Reply::Answer(None));

        // Another question's reply is passed over, also ahead of this one's in one read.
        let other = route(6, RTN_UNICAST, Some(5));
        assert_eq!(route_reply(&other, 7), Reply::Other);
        let both = [other, route(7, RTN_UNICAST, Some(3))].concat();
        assert_eq!(route_reply(&both, 7), Reply::Answer(Some(3)));
    }

    #[test]
    fn a_reply_that_does_not_hold_together_says_nothing() {
        let whole = route(7, RTN_UNICAST, Some(3));
        // Cut short anywhere: the header's length runs past what was read.
        for length in [0, 3, 15, 16, 27, whole.len() - 1] {
            let cut = &whole[..length];
            assert_ne!(
                route_reply(cut, 7),
                Reply::Answer(Some(3)),
                "cut at {length}"
            );
        }
        // An attribute shorter than its own header, or longer than its message.
        for length in [2u16, 200] {
            let mut bad = whole.clone();
            bad[28..30].copy_from_slice(&length.to_ne_bytes());
            assert_eq!(
                route_reply(&bad, 7),
                Reply::Answer(None),
                "rta_len {length}"
            );
        }
        // A message length shorter than a header.
        let mut short = whole.clone();
        short[..4].copy_from_slice(&8u32.to_ne_bytes());
        assert_eq!(route_reply(&short, 7), Reply::Answer(None));
        // The interface attribute must be four bytes long.
        let wide = message(
            RTM_NEWROUTE,
            7,
            RTN_UNICAST,
            &[(RTA_OIF, &[3, 0, 0, 0, 0, 0, 0, 0])],
        );
        assert_eq!(route_reply(&wide, 7), Reply::Answer(None));
    }
}
