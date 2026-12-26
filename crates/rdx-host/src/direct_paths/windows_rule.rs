//! The class rule of a Windows host's interfaces (the Windows Direct host design, §4.6), over
//! the plain values `GetIfEntry2` and `GetAdaptersAddresses` give, so that it is the same code
//! on every computer that tests it. `windows.rs` reads the values and holds them to the SDK's.
//!
//! An interface gets the hardware port of `native/webrtc/rdx_interface_class.h`, so the rules
//! of a list read a Windows host's interfaces as they read a Mac's:
//!
//! - Ethernet (`RDX_HARDWARE_PORT_ETHERNET`): `IfType` 6 that the system calls a hardware
//!   interface with a connector present, names no tunnel type, and has an 802.3 physical
//!   medium.
//! - Wi-Fi (`RDX_HARDWARE_PORT_IEEE80211`): `IfType` 71 that the system calls a hardware
//!   interface with a connector present, and names no tunnel type.
//! - Every other interface is `RDX_HARDWARE_PORT_OTHER`: Hyper-V and WSL virtual switches,
//!   VPN adapters, Tailscale's own adapter, and any value this rule does not know. An address
//!   on it is offered only as one of the local Tailscale's own addresses.
//!
//! The connector and the tunnel type are what the host's LAN listener (`rdx-session`) and the
//! app judge a physical card by, so Direct never offers an address that listener refuses.
//!
//! Only an interface that both calls say is up counts, and of it only a unicast address in the
//! preferred state. A loopback interface counts for nothing, as on a Mac.
//!
//! An address that more than one interface holds counts for none of them, up or not, as the
//! LAN listener refuses it.
//!
//! Nothing here implements `Debug`: an interface holds its addresses.

use super::class_rule::{PORT_ETHERNET, PORT_IEEE80211};
use super::{Assigned, PORT_OTHER};
use std::{collections::HashMap, net::IpAddr};

// The Windows SDK's values this rule reads. `windows.rs` asserts each against `windows-sys`.
pub(super) const IF_TYPE_ETHERNET_CSMACD: u32 = 6;
pub(super) const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
pub(super) const IF_TYPE_IEEE80211: u32 = 71;
pub(super) const NDIS_PHYSICAL_MEDIUM_UNSPECIFIED: i32 = 0;
pub(super) const NDIS_PHYSICAL_MEDIUM_802_3: i32 = 14;
pub(super) const NET_IF_ACCESS_BROADCAST: i32 = 2;
pub(super) const IF_OPER_STATUS_UP: i32 = 1;
pub(super) const IP_DAD_STATE_PREFERRED: i32 = 4;
/// `HardwareInterface` and `ConnectorPresent`: bits 0 and 2 of
/// `MIB_IF_ROW2::InterfaceAndOperStatusFlags`.
pub(super) const FLAG_HARDWARE_INTERFACE: u8 = 1;
pub(super) const FLAG_CONNECTOR_PRESENT: u8 = 4;

/// One unicast address of an interface, with its duplicate address detection state
/// (`NL_DAD_STATE`).
pub(super) struct Unicast {
    pub address: IpAddr,
    pub dad_state: i32,
}

/// What the system says of one interface (`MIB_IF_ROW2`), with its unicast addresses.
pub(super) struct Interface {
    /// `Type`, an `IFTYPE`.
    pub if_type: u32,
    /// `InterfaceAndOperStatusFlags`, as its bits.
    pub flags: u8,
    /// `PhysicalMediumType`, an `NDIS_PHYSICAL_MEDIUM`.
    pub physical_medium: i32,
    pub access_type: i32,
    /// `OperStatus`, an `IF_OPER_STATUS`.
    pub oper_status: i32,
    /// `OperStatus` of the adapter `GetAdaptersAddresses` lists, which says it apart.
    pub adapter_oper_status: i32,
    /// Whether the adapter or the interface names a tunnel type other than none.
    pub is_tunnel: bool,
    pub unicasts: Vec<Unicast>,
}

/// The addresses of these interfaces that count, each with its interface's hardware port.
/// An address that more than one interface holds counts for none of them, as the host's LAN
/// listener refuses it: a packet to it may reach either interface, and which one a session
/// would use is not known. Every interface counts toward that, up or not, like the listener.
pub(super) fn assigned(interfaces: &[Interface]) -> Vec<Assigned> {
    let mut holders: HashMap<IpAddr, usize> = HashMap::new();
    for unicast in interfaces.iter().flat_map(|interface| &interface.unicasts) {
        *holders.entry(unicast.address).or_default() += 1;
    }
    let mut assigned = Vec::new();
    for interface in interfaces {
        let Some(hardware_port) = hardware_port(interface) else {
            continue;
        };
        let unicasts = interface.unicasts.iter();
        let counted = unicasts.filter(|unicast| {
            unicast.dad_state == IP_DAD_STATE_PREFERRED && holders[&unicast.address] == 1
        });
        assigned.extend(counted.map(|unicast| Assigned {
            address: unicast.address,
            hardware_port,
        }));
    }
    assigned
}

fn hardware_port(interface: &Interface) -> Option<u8> {
    let is_up = interface.oper_status == IF_OPER_STATUS_UP
        && interface.adapter_oper_status == IF_OPER_STATUS_UP;
    if !is_up || interface.if_type == IF_TYPE_SOFTWARE_LOOPBACK {
        return None;
    }
    let is_hardware = interface.flags & FLAG_HARDWARE_INTERFACE != 0
        && interface.flags & FLAG_CONNECTOR_PRESENT != 0
        && !interface.is_tunnel
        && interface.access_type == NET_IF_ACCESS_BROADCAST;
    let is_ethernet_medium = matches!(
        interface.physical_medium,
        NDIS_PHYSICAL_MEDIUM_802_3 | NDIS_PHYSICAL_MEDIUM_UNSPECIFIED
    );
    Some(match interface.if_type {
        IF_TYPE_ETHERNET_CSMACD if is_hardware && is_ethernet_medium => PORT_ETHERNET,
        IF_TYPE_IEEE80211 if is_hardware => PORT_IEEE80211,
        _ => PORT_OTHER,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct_paths::entries;
    use rdx_direct_media::PathClass;

    // `MIB_IF_ROW2` values the rows below use besides the rule's own.
    const IF_TYPE_PPP: u32 = 23;
    const IF_TYPE_PROP_VIRTUAL: u32 = 53;
    const IF_TYPE_UNKNOWN: u32 = 9999;
    const PHYSICAL: u8 = FLAG_HARDWARE_INTERFACE | FLAG_CONNECTOR_PRESENT;
    const MEDIUM_UNSPECIFIED: i32 = NDIS_PHYSICAL_MEDIUM_UNSPECIFIED;
    const MEDIUM_WIRELESS_WAN: i32 = 8;
    const MEDIUM_NATIVE_802_11: i32 = 9;
    const MEDIUM_BLUETOOTH: i32 = 10;
    const ACCESS_POINT_TO_POINT: i32 = 4;
    const OPER_DOWN: i32 = 2;
    const OPER_NOT_PRESENT: i32 = 5;
    const OPER_LOWER_LAYER_DOWN: i32 = 7;
    const OPER_UNKNOWN_VALUE: i32 = 42;
    const DAD_INVALID: i32 = 0;
    const DAD_TENTATIVE: i32 = 1;
    const DAD_DUPLICATE: i32 = 2;
    const DAD_DEPRECATED: i32 = 3;
    const DAD_UNKNOWN_VALUE: i32 = 9;

    // Private and shared-range addresses are built from parts, as in `direct_paths`' tests: the
    // privacy check rejects them as dotted literals, and only such addresses are offered.
    fn private(c: u8) -> IpAddr {
        IpAddr::from([10, 0, c, 10])
    }

    fn preferred(address: IpAddr) -> Unicast {
        Unicast {
            address,
            dad_state: IP_DAD_STATE_PREFERRED,
        }
    }

    fn row(if_type: u32, flags: u8, physical_medium: i32, oper_status: i32) -> Interface {
        Interface {
            if_type,
            flags,
            physical_medium,
            access_type: NET_IF_ACCESS_BROADCAST,
            oper_status,
            adapter_oper_status: oper_status,
            is_tunnel: false,
            unicasts: Vec::new(),
        }
    }

    fn up(if_type: u32, flags: u8, physical_medium: i32) -> Interface {
        row(if_type, flags, physical_medium, IF_OPER_STATUS_UP)
    }

    fn wired() -> Interface {
        up(
            IF_TYPE_ETHERNET_CSMACD,
            PHYSICAL,
            NDIS_PHYSICAL_MEDIUM_802_3,
        )
    }

    /// The class an address is offered under once the interfaces went through this rule and the
    /// rules of a list, or None when no list names it.
    fn offered_class(
        interfaces: &[Interface],
        tailnet: &[IpAddr],
        address: IpAddr,
    ) -> Option<PathClass> {
        let offered = entries(&assigned(interfaces), tailnet);
        let entry = offered.iter().find(|entry| entry.address == address);
        entry.map(|entry| entry.class)
    }

    /// "Interface classes": a hardware Ethernet interface with a connector on an 802.3 medium
    /// is wired and a hardware IEEE 802.11 one with a connector is Wi-Fi, neither of them a
    /// tunnel. A virtual switch, a VPN adapter, loopback, an interface or adapter that is not
    /// up and any value the rule does not know are none of these, so their private addresses
    /// are offered under no class. Tailscale's adapter is offered only
    /// as the local Tailscale's own addresses.
    #[test]
    fn only_hardware_wired_and_wifi_interfaces_and_the_own_tailnet_are_offered() {
        let tailnet = IpAddr::from([100, 64, 0, 10]);
        let rows = [
            ("wired", wired(), Some(PathClass::Wired)),
            (
                "Ethernet dock whose medium is unspecified",
                up(IF_TYPE_ETHERNET_CSMACD, PHYSICAL, MEDIUM_UNSPECIFIED),
                Some(PathClass::Wired),
            ),
            (
                "Wi-Fi",
                up(IF_TYPE_IEEE80211, PHYSICAL, MEDIUM_NATIVE_802_11),
                Some(PathClass::Wifi),
            ),
            (
                "Wi-Fi whose medium is not said",
                up(IF_TYPE_IEEE80211, PHYSICAL, MEDIUM_UNSPECIFIED),
                Some(PathClass::Wifi),
            ),
            (
                "hardware on 802.3 without a connector",
                up(
                    IF_TYPE_ETHERNET_CSMACD,
                    FLAG_HARDWARE_INTERFACE,
                    NDIS_PHYSICAL_MEDIUM_802_3,
                ),
                None,
            ),
            (
                "hardware Wi-Fi without a connector",
                up(
                    IF_TYPE_IEEE80211,
                    FLAG_HARDWARE_INTERFACE,
                    MEDIUM_NATIVE_802_11,
                ),
                None,
            ),
            (
                "hardware on 802.3 with a connector that names a tunnel type",
                Interface {
                    is_tunnel: true,
                    ..wired()
                },
                None,
            ),
            (
                "Wi-Fi with a connector that names a tunnel type",
                Interface {
                    is_tunnel: true,
                    ..up(IF_TYPE_IEEE80211, PHYSICAL, MEDIUM_NATIVE_802_11)
                },
                None,
            ),
            (
                "wired whose adapter is down while its interface row is up",
                Interface {
                    adapter_oper_status: OPER_DOWN,
                    ..wired()
                },
                None,
            ),
            (
                "Hyper-V or WSL vEthernet",
                up(IF_TYPE_ETHERNET_CSMACD, 0, NDIS_PHYSICAL_MEDIUM_802_3),
                None,
            ),
            (
                "an Ethernet point-to-point VPN adapter",
                Interface {
                    access_type: ACCESS_POINT_TO_POINT,
                    ..up(IF_TYPE_ETHERNET_CSMACD, PHYSICAL, MEDIUM_UNSPECIFIED)
                },
                None,
            ),
            (
                "an Ethernet Bluetooth PAN adapter",
                up(IF_TYPE_ETHERNET_CSMACD, PHYSICAL, MEDIUM_BLUETOOTH),
                None,
            ),
            (
                "an Ethernet WWAN adapter",
                up(IF_TYPE_ETHERNET_CSMACD, PHYSICAL, MEDIUM_WIRELESS_WAN),
                None,
            ),
            (
                "a connector without the hardware flag",
                up(
                    IF_TYPE_ETHERNET_CSMACD,
                    FLAG_CONNECTOR_PRESENT,
                    NDIS_PHYSICAL_MEDIUM_802_3,
                ),
                None,
            ),
            ("a PPP VPN", up(IF_TYPE_PPP, 0, MEDIUM_UNSPECIFIED), None),
            (
                "a tunnel",
                up(IF_TYPE_PROP_VIRTUAL, 0, MEDIUM_UNSPECIFIED),
                None,
            ),
            (
                "Wi-Fi Direct's virtual adapter",
                up(IF_TYPE_IEEE80211, 0, MEDIUM_NATIVE_802_11),
                None,
            ),
            (
                "loopback, here with a private address",
                up(
                    IF_TYPE_SOFTWARE_LOOPBACK,
                    PHYSICAL,
                    NDIS_PHYSICAL_MEDIUM_802_3,
                ),
                None,
            ),
            (
                "a type the rule does not know",
                up(IF_TYPE_UNKNOWN, PHYSICAL, NDIS_PHYSICAL_MEDIUM_802_3),
                None,
            ),
            (
                "wired and down",
                row(
                    IF_TYPE_ETHERNET_CSMACD,
                    PHYSICAL,
                    NDIS_PHYSICAL_MEDIUM_802_3,
                    OPER_DOWN,
                ),
                None,
            ),
            (
                "wired and not present",
                row(
                    IF_TYPE_ETHERNET_CSMACD,
                    PHYSICAL,
                    NDIS_PHYSICAL_MEDIUM_802_3,
                    OPER_NOT_PRESENT,
                ),
                None,
            ),
            (
                "Wi-Fi with its lower layer down",
                row(
                    IF_TYPE_IEEE80211,
                    PHYSICAL,
                    MEDIUM_NATIVE_802_11,
                    OPER_LOWER_LAYER_DOWN,
                ),
                None,
            ),
            (
                "wired in a state the rule does not know",
                row(
                    IF_TYPE_ETHERNET_CSMACD,
                    PHYSICAL,
                    NDIS_PHYSICAL_MEDIUM_802_3,
                    OPER_UNKNOWN_VALUE,
                ),
                None,
            ),
        ];
        for (index, (name, mut interface, expected)) in rows.into_iter().enumerate() {
            let address = private(u8::try_from(index).unwrap());
            interface.unicasts.push(preferred(address));
            let class = offered_class(&[interface], &[tailnet], address);
            assert_eq!(class, expected, "{name}");
        }

        // Tailscale's adapter is a tunnel, and the local Tailscale's addresses on it are offered
        // as Tailscale's.
        let mut adapter = up(IF_TYPE_PROP_VIRTUAL, 0, MEDIUM_UNSPECIFIED);
        adapter.unicasts.push(preferred(tailnet));
        let class = offered_class(&[adapter], &[tailnet], tailnet);
        assert_eq!(class, Some(PathClass::Tailscale));
        // A Tailscale adapter that is not up offers nothing.
        let mut down = row(IF_TYPE_PROP_VIRTUAL, 0, MEDIUM_UNSPECIFIED, OPER_DOWN);
        down.unicasts.push(preferred(tailnet));
        assert_eq!(offered_class(&[down], &[tailnet], tailnet), None);
    }

    /// Only an address in the preferred state counts: one still being checked, a duplicate, a
    /// deprecated one, an invalid one and a state the rule does not know are left out.
    #[test]
    fn only_preferred_addresses_count() {
        let states = [
            DAD_INVALID,
            DAD_TENTATIVE,
            DAD_DUPLICATE,
            DAD_DEPRECATED,
            IP_DAD_STATE_PREFERRED,
            DAD_UNKNOWN_VALUE,
        ];
        let mut interface = wired();
        for (index, dad_state) in states.into_iter().enumerate() {
            let address = private(u8::try_from(index).unwrap());
            interface.unicasts.push(Unicast { address, dad_state });
        }
        let counted = assigned(&[interface]);
        let addresses: Vec<IpAddr> = counted.iter().map(|one| one.address).collect();
        assert_eq!(addresses, [private(4)]);
    }

    /// The host's LAN listener refuses an address that more than one interface holds, even when
    /// only one of them would qualify, since a packet to it may reach either. The list does the
    /// same instead of keeping the first holder: another interface of any kind, up or not, makes
    /// the address ambiguous, and the addresses that are held once stay.
    #[test]
    fn an_address_that_more_than_one_interface_holds_is_offered_under_no_class() {
        let others = [
            ("another wired card", wired()),
            (
                "a virtual switch",
                up(IF_TYPE_ETHERNET_CSMACD, 0, NDIS_PHYSICAL_MEDIUM_802_3),
            ),
            (
                "a card that is down",
                row(
                    IF_TYPE_ETHERNET_CSMACD,
                    PHYSICAL,
                    NDIS_PHYSICAL_MEDIUM_802_3,
                    OPER_DOWN,
                ),
            ),
        ];
        for (name, mut other) in others {
            let mut first = wired();
            first.unicasts = vec![preferred(private(1)), preferred(private(2))];
            other.unicasts = vec![preferred(private(1))];
            let interfaces = [first, other];
            assert_eq!(offered_class(&interfaces, &[], private(1)), None, "{name}");
            assert_eq!(
                offered_class(&interfaces, &[], private(2)),
                Some(PathClass::Wired),
                "{name}"
            );
        }
    }
}
