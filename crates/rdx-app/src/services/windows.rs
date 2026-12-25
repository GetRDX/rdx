use super::interfaces::{grouped, Entry, HardwarePort};
use rdx_viewer_core::facade::{InterfaceAddress, InterfaceClass, LocalInterface, NetworkPath};
use std::mem::size_of;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::OnceLock;
use windows_sys::Win32::{
    Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR},
    NetworkManagement::{
        IpHelper::{
            GetAdaptersAddresses, GetBestRoute2, GetIfEntry2, GAA_FLAG_SKIP_ANYCAST,
            GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, IF_TYPE_ETHERNET_CSMACD,
            IF_TYPE_IEEE80211, IF_TYPE_PPP, IF_TYPE_PPPMULTILINKBUNDLE, IF_TYPE_TUNNEL,
            IF_TYPE_WWANPP, IF_TYPE_WWANPP2, IP_ADAPTER_ADDRESSES_LH, MIB_IF_ROW2,
            MIB_IPFORWARD_ROW2,
        },
        Ndis::{IfOperStatusUp, TUNNEL_TYPE, TUNNEL_TYPE_NONE},
    },
    Networking::WinSock::{
        NetworkConnectivityCostHintFixed, NetworkConnectivityCostHintVariable,
        NetworkConnectivityLevelHintLocalAccess, NetworkConnectivityLevelHintNone, AF_INET,
        AF_INET6, AF_UNSPEC, NL_NETWORK_CONNECTIVITY_HINT, SOCKADDR, SOCKADDR_IN, SOCKADDR_IN6,
        SOCKADDR_INET,
    },
    System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32},
};

/// The network path, read from the system when asked. The calls read the system's local
/// tables and wait for no network, so a session thread may ask.
#[derive(Default)]
pub(super) struct PathWatch;

impl PathWatch {
    pub(super) fn new() -> Self {
        Self
    }

    pub(super) fn read(&self) -> NetworkPath {
        path_of(default_route_class(), connectivity_hint().as_ref())
    }
}

type HintCall = unsafe extern "system" fn(*mut NL_NETWORK_CONNECTIVITY_HINT) -> u32;

/// `GetNetworkConnectivityHint`, found once when first asked: Windows 10 before version 2004
/// does not export it, and a linked import would stop the whole app from starting there.
fn hint_call() -> Option<HintCall> {
    static CALL: OnceLock<Option<HintCall>> = OnceLock::new();
    *CALL.get_or_init(|| {
        // SAFETY: a literal library name; only the system folder is searched.
        let library = unsafe {
            LoadLibraryExW(
                windows_sys::w!("iphlpapi.dll"),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if library.is_null() {
            return None;
        }
        // SAFETY: the library is loaded, and the name is a literal.
        let address =
            unsafe { GetProcAddress(library, windows_sys::s!("GetNetworkConnectivityHint")) }?;
        // SAFETY: the export has this signature (netioapi.h) and the library stays loaded.
        Some(unsafe {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, HintCall>(address)
        })
    })
}

/// None where the system lacks the call or it fails: the path is then not called metered.
fn connectivity_hint() -> Option<NL_NETWORK_CONNECTIVITY_HINT> {
    let call = hint_call()?;
    let mut hint = NL_NETWORK_CONNECTIVITY_HINT::default();
    // SAFETY: hint is a complete writable value of the type the call fills.
    (unsafe { call(&mut hint) } == NO_ERROR).then_some(hint)
}

/// The kind of interface the system sends traffic for the whole internet out of: the
/// connectivity hint says what that connection costs but not what it is.
fn default_route_class() -> InterfaceClass {
    let Some(index) = route_interface(Ipv4Addr::UNSPECIFIED.into())
        .or_else(|| route_interface(Ipv6Addr::UNSPECIFIED.into()))
    else {
        return InterfaceClass::Unknown;
    };
    let mut row = MIB_IF_ROW2 {
        InterfaceIndex: index,
        ..Default::default()
    };
    // SAFETY: row is a complete output value, and the index names the interface to read.
    if unsafe { GetIfEntry2(&mut row) } != NO_ERROR {
        return InterfaceClass::Unknown;
    }
    class_of(row.Type, row.InterfaceAndOperStatusFlags._bitfield)
}

/// A virtual switch or a tunnel says nothing of the link under it, so only an adapter the
/// system itself calls a hardware card is a wired or Wi-Fi link.
fn class_of(interface_type: u32, flags: u8) -> InterfaceClass {
    match interface_type {
        IF_TYPE_ETHERNET_CSMACD if is_hardware(flags) => InterfaceClass::Wired,
        IF_TYPE_IEEE80211 if is_hardware(flags) => InterfaceClass::Wifi,
        IF_TYPE_WWANPP | IF_TYPE_WWANPP2 => InterfaceClass::Cellular,
        _ => InterfaceClass::Other,
    }
}

/// The system has no Low Data Mode, so a link is called constrained when its plan's data
/// limit is near or passed; it is expensive when metered or roaming.
fn path_of(class: InterfaceClass, hint: Option<&NL_NETWORK_CONNECTIVITY_HINT>) -> NetworkPath {
    let Some(hint) = hint else {
        return NetworkPath {
            class,
            is_expensive: false,
            is_constrained: false,
        };
    };
    // As on macOS, a path that cannot carry traffic says nothing.
    if hint.ConnectivityLevel == NetworkConnectivityLevelHintNone
        || hint.ConnectivityLevel == NetworkConnectivityLevelHintLocalAccess
    {
        return NetworkPath {
            class: InterfaceClass::Unknown,
            is_expensive: false,
            is_constrained: false,
        };
    }
    let cost = hint.ConnectivityCost;
    let is_metered =
        cost == NetworkConnectivityCostHintFixed || cost == NetworkConnectivityCostHintVariable;
    NetworkPath {
        class,
        is_expensive: is_metered || hint.Roaming,
        is_constrained: hint.ApproachingDataLimit || hint.OverDataLimit,
    }
}

pub(super) fn local_interfaces() -> Vec<LocalInterface> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 16 * 1024u32;
    for _ in 0..4 {
        if size > 1_048_576 {
            return Vec::new();
        }
        // u64 keeps the adapter buffer pointer-aligned, as the existing address reader does.
        let mut buffer = vec![0u64; (size as usize).div_ceil(size_of::<u64>())];
        let first = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: buffer holds at least size bytes and remains live over the returned list.
        let status = unsafe {
            GetAdaptersAddresses(AF_UNSPEC as u32, flags, std::ptr::null(), first, &mut size)
        };
        match status {
            NO_ERROR => return scan(first),
            ERROR_BUFFER_OVERFLOW => continue,
            _ => return Vec::new(),
        }
    }
    Vec::new()
}

fn scan(first: *const IP_ADAPTER_ADDRESSES_LH) -> Vec<LocalInterface> {
    let mut entries = Vec::new();
    let mut adapter = first;
    let mut remaining = 4096usize;
    while !adapter.is_null() {
        if remaining == 0 {
            return Vec::new();
        }
        remaining -= 1;
        // SAFETY: GetAdaptersAddresses returned this entry in the caller's live buffer.
        let current = unsafe { &*adapter };
        adapter = current.Next;
        // SAFETY: the anonymous views hold the same adapter index bytes.
        let index = unsafe { current.Anonymous1.Anonymous.IfIndex };
        let index = if index == 0 {
            current.Ipv6IfIndex
        } else {
            index
        };
        let mut row = MIB_IF_ROW2 {
            InterfaceLuid: current.Luid,
            ..Default::default()
        };
        // SAFETY: the live adapter supplies the LUID and row is a complete output value.
        if unsafe { GetIfEntry2(&mut row) } != NO_ERROR {
            // An adapter can disappear between `GetAdaptersAddresses` and `GetIfEntry2`; skip
            // it instead of discarding all other valid adapters.
            continue;
        }
        let (port, is_tunnel) = interface_properties(
            row.Type,
            row.InterfaceAndOperStatusFlags._bitfield,
            current.TunnelType,
            row.TunnelType,
        );
        let key = index.to_string();
        let mut push = |address| {
            entries.push(Entry {
                key: key.clone(),
                index,
                port,
                is_tunnel,
                is_up: current.OperStatus == IfOperStatusUp,
                address,
            })
        };
        push(None);
        let mut unicast = current.FirstUnicastAddress;
        while !unicast.is_null() {
            if remaining == 0 {
                return Vec::new();
            }
            remaining -= 1;
            // SAFETY: the unicast entries belong to the same live adapter buffer.
            let address = unsafe { &*unicast };
            if let Some(ip) =
                address_of(address.Address.lpSockaddr, address.Address.iSockaddrLength)
            {
                let prefix_len = address.OnLinkPrefixLength;
                let max_prefix = match ip {
                    IpAddr::V4(_) => 32,
                    IpAddr::V6(_) => 128,
                };
                if prefix_len <= max_prefix {
                    push(Some(InterfaceAddress {
                        address: ip,
                        prefix_len,
                    }));
                }
            }
            unicast = address.Next;
        }
    }
    grouped(entries)
}

/// HardwareInterface and ConnectorPresent exclude virtual Ethernet adapters.
fn is_hardware(flags: u8) -> bool {
    flags & 1 != 0 && flags & 4 != 0
}

fn interface_properties(
    interface_type: u32,
    flags: u8,
    adapter_tunnel_type: TUNNEL_TYPE,
    row_tunnel_type: TUNNEL_TYPE,
) -> (HardwarePort, bool) {
    let port = if is_hardware(flags) {
        match interface_type {
            IF_TYPE_ETHERNET_CSMACD => HardwarePort::Ethernet,
            IF_TYPE_IEEE80211 => HardwarePort::Ieee80211,
            _ => HardwarePort::Other,
        }
    } else {
        HardwarePort::Other
    };
    let is_tunnel = adapter_tunnel_type != TUNNEL_TYPE_NONE
        || row_tunnel_type != TUNNEL_TYPE_NONE
        || matches!(
            interface_type,
            IF_TYPE_TUNNEL | IF_TYPE_PPP | IF_TYPE_PPPMULTILINKBUNDLE
        );
    (port, is_tunnel)
}

fn address_of(socket: *const SOCKADDR, length: i32) -> Option<IpAddr> {
    if socket.is_null() || length < size_of::<SOCKADDR>() as i32 {
        return None;
    }
    // SAFETY: the non-null entry's reported length holds a socket address header.
    match unsafe { (*socket).sa_family } {
        AF_INET if length as usize >= size_of::<SOCKADDR_IN>() => {
            // SAFETY: the family and length name a complete IPv4 socket address.
            let v4 = unsafe { &*socket.cast::<SOCKADDR_IN>() };
            // SAFETY: the union's views all hold the same four address bytes.
            let raw = unsafe { v4.sin_addr.S_un.S_addr };
            Some(Ipv4Addr::from(raw.to_ne_bytes()).into())
        }
        AF_INET6 if length as usize >= size_of::<SOCKADDR_IN6>() => {
            // SAFETY: the family and length name a complete IPv6 socket address.
            let v6 = unsafe { &*socket.cast::<SOCKADDR_IN6>() };
            // SAFETY: Byte is the sixteen-byte address view of the union.
            Some(Ipv6Addr::from(unsafe { v6.sin6_addr.u.Byte }).into())
        }
        _ => None,
    }
}

pub(super) fn route_interface(destination: IpAddr) -> Option<u32> {
    let mut address = SOCKADDR_INET::default();
    match destination {
        IpAddr::V4(v4) => {
            address.Ipv4.sin_family = AF_INET;
            address.Ipv4.sin_addr.S_un.S_addr = u32::from_ne_bytes(v4.octets());
        }
        IpAddr::V6(v6) => {
            address.Ipv6.sin6_family = AF_INET6;
            address.Ipv6.sin6_addr.u.Byte = v6.octets();
        }
    }
    let mut route = MIB_IPFORWARD_ROW2::default();
    let mut source = SOCKADDR_INET::default();
    // SAFETY: inputs and outputs are complete live values. Null/zero selects the local
    // routing table's preferred interface; this API performs no network lookup.
    let status = unsafe {
        GetBestRoute2(
            std::ptr::null(),
            0,
            std::ptr::null(),
            &address,
            0,
            &mut route,
            &mut source,
        )
    };
    (status == NO_ERROR && route.InterfaceIndex != 0).then_some(route.InterfaceIndex)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::{
        NetworkManagement::Ndis::TUNNEL_TYPE_OTHER,
        Networking::WinSock::{
            NetworkConnectivityCostHintUnknown, NetworkConnectivityCostHintUnrestricted,
            NetworkConnectivityLevelHintConstrainedInternetAccess,
            NetworkConnectivityLevelHintInternetAccess,
        },
    };

    const HARDWARE: u8 = 5;

    #[test]
    fn the_class_follows_the_kind_of_interface_the_default_route_leaves_by() {
        for (interface_type, flags, expected) in [
            (IF_TYPE_ETHERNET_CSMACD, HARDWARE, InterfaceClass::Wired),
            (IF_TYPE_IEEE80211, HARDWARE, InterfaceClass::Wifi),
            (IF_TYPE_WWANPP, HARDWARE, InterfaceClass::Cellular),
            (IF_TYPE_WWANPP2, 0, InterfaceClass::Cellular),
            // A virtual switch or a tunnel says nothing of the link under it.
            (IF_TYPE_ETHERNET_CSMACD, 0, InterfaceClass::Other),
            (IF_TYPE_IEEE80211, 1, InterfaceClass::Other),
            (IF_TYPE_TUNNEL, HARDWARE, InterfaceClass::Other),
            (IF_TYPE_PPP, HARDWARE, InterfaceClass::Other),
        ] {
            assert_eq!(
                class_of(interface_type, flags),
                expected,
                "type {interface_type}"
            );
        }
    }

    #[test]
    fn a_metered_or_roaming_link_is_expensive_and_a_limit_reached_is_constrained() {
        let hint = |cost, approaching, over, roaming| NL_NETWORK_CONNECTIVITY_HINT {
            ConnectivityCost: cost,
            ApproachingDataLimit: approaching,
            OverDataLimit: over,
            Roaming: roaming,
            ..Default::default()
        };
        let of = |hint| path_of(InterfaceClass::Wifi, Some(&hint));
        let plain = |is_expensive, is_constrained| NetworkPath {
            class: InterfaceClass::Wifi,
            is_expensive,
            is_constrained,
        };
        for cost in [
            NetworkConnectivityCostHintUnknown,
            NetworkConnectivityCostHintUnrestricted,
        ] {
            assert_eq!(of(hint(cost, false, false, false)), plain(false, false));
        }
        for cost in [
            NetworkConnectivityCostHintFixed,
            NetworkConnectivityCostHintVariable,
        ] {
            assert_eq!(of(hint(cost, false, false, false)), plain(true, false));
        }
        let free = NetworkConnectivityCostHintUnrestricted;
        assert_eq!(of(hint(free, false, false, true)), plain(true, false));
        assert_eq!(of(hint(free, true, false, false)), plain(false, true));
        assert_eq!(of(hint(free, false, true, false)), plain(false, true));
    }

    #[test]
    fn a_link_without_internet_access_says_nothing_and_an_absent_hint_is_not_metered() {
        let hint = |level| NL_NETWORK_CONNECTIVITY_HINT {
            ConnectivityLevel: level,
            ConnectivityCost: NetworkConnectivityCostHintFixed,
            Roaming: true,
            OverDataLimit: true,
            ..Default::default()
        };
        let nothing = NetworkPath {
            class: InterfaceClass::Unknown,
            is_expensive: false,
            is_constrained: false,
        };
        for level in [
            NetworkConnectivityLevelHintNone,
            NetworkConnectivityLevelHintLocalAccess,
        ] {
            assert_eq!(path_of(InterfaceClass::Wired, Some(&hint(level))), nothing);
        }
        for level in [
            NetworkConnectivityLevelHintInternetAccess,
            NetworkConnectivityLevelHintConstrainedInternetAccess,
        ] {
            let path = path_of(InterfaceClass::Wired, Some(&hint(level)));
            assert_eq!(path.class, InterfaceClass::Wired);
            assert!(path.is_expensive && path.is_constrained);
        }
        let absent = path_of(InterfaceClass::Wired, None);
        assert_eq!(absent.class, InterfaceClass::Wired);
        assert!(!absent.is_expensive && !absent.is_constrained);
    }

    /// The default route is asked for by the unspecified address, with no host in mind: it
    /// must leave by the interface any outside address does (both None with no route).
    #[test]
    fn the_unspecified_address_leaves_by_the_interface_of_the_default_route() {
        let outside: IpAddr = Ipv4Addr::new(192, 0, 2, 1).into();
        assert_eq!(
            route_interface(Ipv4Addr::UNSPECIFIED.into()),
            route_interface(outside)
        );
    }

    /// The hint's layout is declared by the bindings, not by this crate: the system must
    /// accept what they declare.
    #[test]
    fn the_system_answers_the_connectivity_hint() {
        assert!(connectivity_hint().is_some());
    }

    #[test]
    fn a_virtual_ethernet_or_wifi_adapter_has_no_hardware_port() {
        for interface_type in [IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211] {
            for flags in [0, 1, 4] {
                let (port, tunnel) =
                    interface_properties(interface_type, flags, TUNNEL_TYPE_NONE, TUNNEL_TYPE_NONE);
                assert!(matches!(port, HardwarePort::Other));
                assert!(!tunnel);
            }
        }
    }

    #[test]
    fn a_hardware_connector_identifies_wired_and_wifi_ports() {
        for (interface_type, expected) in [
            (IF_TYPE_ETHERNET_CSMACD, HardwarePort::Ethernet),
            (IF_TYPE_IEEE80211, HardwarePort::Ieee80211),
            (IF_TYPE_PPP, HardwarePort::Other),
        ] {
            let (port, _) =
                interface_properties(interface_type, 5, TUNNEL_TYPE_NONE, TUNNEL_TYPE_NONE);
            assert!(matches!(
                (port, expected),
                (HardwarePort::Ethernet, HardwarePort::Ethernet)
                    | (HardwarePort::Ieee80211, HardwarePort::Ieee80211)
                    | (HardwarePort::Other, HardwarePort::Other)
            ));
        }
    }

    #[test]
    fn either_adapter_or_row_tunnel_type_marks_a_tunnel() {
        for (adapter_tunnel, row_tunnel, expected) in [
            (TUNNEL_TYPE_NONE, TUNNEL_TYPE_NONE, false),
            (TUNNEL_TYPE_OTHER, TUNNEL_TYPE_NONE, true),
            (TUNNEL_TYPE_NONE, TUNNEL_TYPE_OTHER, true),
        ] {
            let (_, tunnel) =
                interface_properties(IF_TYPE_ETHERNET_CSMACD, 5, adapter_tunnel, row_tunnel);
            assert_eq!(tunnel, expected);
        }
        for interface_type in [IF_TYPE_TUNNEL, IF_TYPE_PPP, IF_TYPE_PPPMULTILINKBUNDLE] {
            let (_, tunnel) =
                interface_properties(interface_type, 0, TUNNEL_TYPE_NONE, TUNNEL_TYPE_NONE);
            assert!(tunnel);
        }
    }
}
