//! The class rule of a Linux host's interfaces (docs/direct.md §23.5), over the plain values
//! `getifaddrs` and sysfs give, so that it is the same code on every computer that tests it.
//! `linux.rs` reads the values.
//!
//! An interface gets the hardware port of `native/webrtc/rdx_interface_class.h`, so the rules
//! of a list read a Linux host's interfaces as they read a Mac's:
//!
//! - Wi-Fi (`RDX_HARDWARE_PORT_IEEE80211`): an interface the kernel's wireless stack drives
//!   (`wireless` or `phy80211` in its sysfs directory).
//! - Ethernet (`RDX_HARDWARE_PORT_ETHERNET`): any other Ethernet interface (`type` 1) that can
//!   broadcast and is no point-to-point link, bridge or TAP device. A virtual machine's or a
//!   container's own Ethernet interface counts, as the host's LAN listener (`rdx-session`) takes
//!   it, since it is how such a host reaches its network; a bridge of other machines' interfaces
//!   (Docker's, libvirt's) does not.
//! - Every other interface is `RDX_HARDWARE_PORT_OTHER`: tunnels, WireGuard, Tailscale's own
//!   interface, and any type this rule does not know. An address on it is offered only as one
//!   of the local Tailscale's own addresses.
//!
//! Only an interface that is up and running counts, loopback never. An address that more than
//! one interface holds counts for none of them, up or not, as on Windows.
//!
//! Nothing here implements `Debug`: an interface holds its addresses.

use super::class_rule::{PORT_ETHERNET, PORT_IEEE80211};
use super::{Assigned, PORT_OTHER};
use std::{collections::HashMap, net::IpAddr};

// `<net/if.h>`'s flags and `<net/if_arp.h>`'s Ethernet type, which this rule reads.
pub(super) const IFF_UP: u32 = 0x1;
pub(super) const IFF_BROADCAST: u32 = 0x2;
pub(super) const IFF_LOOPBACK: u32 = 0x8;
pub(super) const IFF_POINTOPOINT: u32 = 0x10;
pub(super) const IFF_RUNNING: u32 = 0x40;
pub(super) const ARPHRD_ETHER: u16 = 1;

/// What the system says of one interface, with its addresses.
pub(super) struct Interface {
    /// `ifa_flags`.
    pub flags: u32,
    /// `/sys/class/net/<name>/type`; None when it could not be read.
    pub arp_type: Option<u16>,
    /// Its sysfs directory has `wireless` or `phy80211`.
    pub is_wireless: bool,
    /// Its sysfs directory has `bridge`.
    pub is_bridge: bool,
    /// Its sysfs directory has `tun_flags`: a TUN or TAP device.
    pub is_tun: bool,
    pub addresses: Vec<IpAddr>,
}

/// The addresses of these interfaces that count, each with its interface's hardware port.
/// An address that more than one interface holds counts for none of them, up or not: a packet
/// to it may reach either interface, and which one a session would use is not known.
pub(super) fn assigned(interfaces: &[Interface]) -> Vec<Assigned> {
    let mut holders: HashMap<IpAddr, usize> = HashMap::new();
    for address in interfaces.iter().flat_map(|interface| &interface.addresses) {
        *holders.entry(*address).or_default() += 1;
    }
    let mut assigned = Vec::new();
    for interface in interfaces {
        let Some(hardware_port) = hardware_port(interface) else {
            continue;
        };
        let counted = interface
            .addresses
            .iter()
            .filter(|address| holders[*address] == 1);
        assigned.extend(counted.map(|address| Assigned {
            address: *address,
            hardware_port,
        }));
    }
    assigned
}

/// The hardware port of an interface, or None for one whose addresses count for nothing: one
/// that is not both up and running, and loopback. A value this rule does not know never makes
/// a port wired or Wi-Fi.
fn hardware_port(interface: &Interface) -> Option<u8> {
    let flags = interface.flags;
    let is_running = flags & IFF_UP != 0 && flags & IFF_RUNNING != 0;
    if !is_running || flags & IFF_LOOPBACK != 0 {
        return None;
    }
    let is_ethernet = interface.arp_type == Some(ARPHRD_ETHER);
    let is_plain = flags & IFF_BROADCAST != 0
        && flags & IFF_POINTOPOINT == 0
        && !interface.is_bridge
        && !interface.is_tun;
    Some(match (is_ethernet, interface.is_wireless) {
        (true, true) if !interface.is_tun => PORT_IEEE80211,
        (true, false) if is_plain => PORT_ETHERNET,
        _ => PORT_OTHER,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct_paths::entries;
    use rdx_direct_media::PathClass;

    const RUNNING: u32 = IFF_UP | IFF_RUNNING | IFF_BROADCAST;
    /// `ARPHRD_NONE`: what a TUN device, WireGuard and Tailscale's interface say.
    const ARPHRD_NONE: u16 = 65534;
    const ARPHRD_LOOPBACK: u16 = 772;

    // Private and shared-range addresses are built from parts, as in `direct_paths`' tests: the
    // privacy check rejects them as dotted literals, and only such addresses are offered.
    fn private(c: u8) -> IpAddr {
        IpAddr::from([10, 0, c, 10])
    }

    fn ethernet(address: IpAddr) -> Interface {
        Interface {
            flags: RUNNING,
            arp_type: Some(ARPHRD_ETHER),
            is_wireless: false,
            is_bridge: false,
            is_tun: false,
            addresses: vec![address],
        }
    }

    /// The class an address is offered under once the interfaces went through this rule and
    /// the rules of a list, or None when no list names it.
    fn offered_class(
        interfaces: &[Interface],
        tailnet: &[IpAddr],
        address: IpAddr,
    ) -> Option<PathClass> {
        let offered = entries(&assigned(interfaces), tailnet);
        let entry = offered.iter().find(|entry| entry.address == address);
        entry.map(|entry| entry.class)
    }

    /// An Ethernet interface that runs and broadcasts is wired, a wireless one Wi-Fi; a bridge,
    /// a TAP device, a point-to-point link, loopback, one that is not up or not running and a
    /// type the rule does not know are neither, so their private addresses are offered under
    /// no class. Tailscale's interface is offered only as the local Tailscale's own addresses.
    #[test]
    fn only_running_ethernet_and_wireless_interfaces_and_the_own_tailnet_are_offered() {
        let tailnet = IpAddr::from([100, 64, 0, 10]);
        let rows: Vec<(&str, Interface, Option<PathClass>)> = vec![
            ("Ethernet", ethernet(private(1)), Some(PathClass::Wired)),
            (
                "wireless",
                Interface {
                    is_wireless: true,
                    ..ethernet(private(1))
                },
                Some(PathClass::Wifi),
            ),
            (
                "bridge",
                Interface {
                    is_bridge: true,
                    ..ethernet(private(1))
                },
                None,
            ),
            (
                "TAP",
                Interface {
                    is_tun: true,
                    ..ethernet(private(1))
                },
                None,
            ),
            (
                "point-to-point",
                Interface {
                    flags: IFF_UP | IFF_RUNNING | IFF_POINTOPOINT,
                    ..ethernet(private(1))
                },
                None,
            ),
            (
                "down",
                Interface {
                    flags: IFF_BROADCAST,
                    ..ethernet(private(1))
                },
                None,
            ),
            (
                "up, not running",
                Interface {
                    flags: IFF_UP | IFF_BROADCAST,
                    ..ethernet(private(1))
                },
                None,
            ),
            (
                "loopback",
                Interface {
                    flags: RUNNING | IFF_LOOPBACK,
                    arp_type: Some(ARPHRD_LOOPBACK),
                    ..ethernet(private(1))
                },
                None,
            ),
            (
                "unread type",
                Interface {
                    arp_type: None,
                    ..ethernet(private(1))
                },
                None,
            ),
            (
                "Tailscale's interface",
                Interface {
                    flags: IFF_UP | IFF_RUNNING | IFF_POINTOPOINT,
                    arp_type: Some(ARPHRD_NONE),
                    is_tun: true,
                    ..ethernet(tailnet)
                },
                Some(PathClass::Tailscale),
            ),
        ];
        for (name, interface, class) in rows {
            let address = interface.addresses[0];
            let offered = offered_class(&[interface], &[tailnet], address);
            assert_eq!(offered, class, "{name}");
        }
        // A tailnet address the local Tailscale did not give this host is not offered.
        let foreign = Interface {
            flags: IFF_UP | IFF_RUNNING | IFF_POINTOPOINT,
            arp_type: Some(ARPHRD_NONE),
            ..ethernet(tailnet)
        };
        assert_eq!(offered_class(&[foreign], &[], tailnet), None);
    }

    /// An address that two interfaces hold is offered for neither, even when one of them is
    /// down; each interface's other addresses still are.
    #[test]
    fn an_address_that_more_than_one_interface_holds_is_offered_under_no_class() {
        let mut first = ethernet(private(1));
        first.addresses.push(private(2));
        let second = Interface {
            flags: IFF_BROADCAST,
            ..ethernet(private(2))
        };
        let offered = entries(&assigned(&[first, second]), &[]);
        let addresses: Vec<IpAddr> = offered.iter().map(|entry| entry.address).collect();
        assert_eq!(addresses, [private(1)]);
    }
}
