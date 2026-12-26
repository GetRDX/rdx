//! This computer's interfaces and their classes on Windows (the Windows Direct host design,
//! §4.6): `GetAdaptersAddresses` for each interface's unicast addresses and their state,
//! `GetIfEntry2` for what the interface is, and the class rule of `windows_rule` over what
//! they say.
//!
//! A read that fails anywhere is no read: the interfaces count as unread, and nothing of that
//! read is offered. No name, address or identifier of an interface goes to a log.

use super::{
    windows_rule::{self, Interface, Unicast},
    Assigned,
};
use std::{
    mem::size_of,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};
use windows_sys::Win32::{
    Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA, NO_ERROR},
    NetworkManagement::{
        IpHelper::{
            GetAdaptersAddresses, GetIfEntry2, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
            GAA_FLAG_SKIP_FRIENDLY_NAME, GAA_FLAG_SKIP_MULTICAST, IF_TYPE_ETHERNET_CSMACD,
            IF_TYPE_IEEE80211, IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH, MIB_IF_ROW2,
        },
        Ndis::{
            IfOperStatusUp, NdisPhysicalMedium802_3, NdisPhysicalMediumUnspecified,
            NET_IF_ACCESS_BROADCAST, TUNNEL_TYPE_NONE,
        },
    },
    Networking::WinSock::{
        IpDadStatePreferred, AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR, SOCKADDR_IN, SOCKADDR_IN6,
        SOCKET_ADDRESS,
    },
};

pub(super) use super::class_rule::class as shared_class;

// The class rule states the SDK's values itself, so that it builds and is tested everywhere.
const _: () = {
    assert!(windows_rule::IF_TYPE_ETHERNET_CSMACD == IF_TYPE_ETHERNET_CSMACD);
    assert!(windows_rule::IF_TYPE_SOFTWARE_LOOPBACK == IF_TYPE_SOFTWARE_LOOPBACK);
    assert!(windows_rule::IF_TYPE_IEEE80211 == IF_TYPE_IEEE80211);
    assert!(windows_rule::NDIS_PHYSICAL_MEDIUM_UNSPECIFIED == NdisPhysicalMediumUnspecified);
    assert!(windows_rule::NDIS_PHYSICAL_MEDIUM_802_3 == NdisPhysicalMedium802_3);
    assert!(windows_rule::NET_IF_ACCESS_BROADCAST == NET_IF_ACCESS_BROADCAST);
    assert!(windows_rule::IF_OPER_STATUS_UP == IfOperStatusUp);
    assert!(windows_rule::IP_DAD_STATE_PREFERRED == IpDadStatePreferred);
};

/// The size the first read of the adapters asks for, and the most any read may.
const FIRST_BUFFER: u32 = 16 * 1024;
const MOST_BUFFER: u32 = 1024 * 1024;

/// The most interfaces and addresses, together, one read walks. A longer list is taken as
/// malformed, and the read as failed.
const MOST_NODES: usize = 4096;

/// The addresses of this computer's interfaces that are up and in the preferred state, each
/// with its interface's hardware port; loopback left out. None when the interfaces could not
/// be read. This asks the system, so it is called away from a loop that serves connections.
pub(crate) fn assigned() -> Option<Vec<Assigned>> {
    // An interface that goes between the two calls fails its `GetIfEntry2`: once more.
    let interfaces = read().or_else(read)?;
    Some(windows_rule::assigned(&interfaces))
}

/// Every interface with its unicast addresses, or None when any call fails.
fn read() -> Option<Vec<Interface>> {
    let flags = GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER
        | GAA_FLAG_SKIP_FRIENDLY_NAME;
    let mut size = FIRST_BUFFER;
    for _ in 0..4 {
        if size > MOST_BUFFER {
            return None;
        }
        // u64 keeps the buffer aligned for IP_ADAPTER_ADDRESSES_LH.
        let mut buffer = vec![0u64; (size as usize).div_ceil(size_of::<u64>())];
        let first = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: the buffer holds at least `size` bytes and outlives every pointer into it,
        // all of which `interfaces` reads before it returns.
        let status = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_UNSPEC),
                flags,
                std::ptr::null(),
                first,
                &mut size,
            )
        };
        match status {
            NO_ERROR => return interfaces(first),
            ERROR_NO_DATA => return Some(Vec::new()),
            ERROR_BUFFER_OVERFLOW => continue,
            _ => return None,
        }
    }
    None
}

/// The interfaces of the list `GetAdaptersAddresses` wrote from `first`, or None when one of
/// them cannot be read.
fn interfaces(first: *const IP_ADAPTER_ADDRESSES_LH) -> Option<Vec<Interface>> {
    let mut interfaces = Vec::new();
    let mut nodes = MOST_NODES;
    let mut adapter = first;
    while !adapter.is_null() {
        nodes = nodes.checked_sub(1)?;
        // SAFETY: GetAdaptersAddresses returned this entry in the caller's live buffer.
        let current = unsafe { &*adapter };
        let mut row = MIB_IF_ROW2 {
            InterfaceLuid: current.Luid,
            ..Default::default()
        };
        // SAFETY: row is a complete output value, and the adapter's LUID names the interface.
        if unsafe { GetIfEntry2(&mut row) } != NO_ERROR {
            return None;
        }
        let mut unicasts = Vec::new();
        let mut unicast = current.FirstUnicastAddress;
        while !unicast.is_null() {
            nodes = nodes.checked_sub(1)?;
            // SAFETY: the unicast entries belong to the same live buffer.
            let entry = unsafe { &*unicast };
            if let Some(address) = address_of(&entry.Address) {
                unicasts.push(Unicast {
                    address,
                    dad_state: entry.DadState,
                });
            }
            unicast = entry.Next;
        }
        interfaces.push(Interface {
            if_type: row.Type,
            flags: row.InterfaceAndOperStatusFlags._bitfield,
            physical_medium: row.PhysicalMediumType,
            access_type: row.AccessType,
            oper_status: row.OperStatus,
            adapter_oper_status: current.OperStatus,
            is_tunnel: current.TunnelType != TUNNEL_TYPE_NONE || row.TunnelType != TUNNEL_TYPE_NONE,
            unicasts,
        });
        adapter = current.Next;
    }
    Some(interfaces)
}

/// The IPv4 or IPv6 address of a socket address, or None for another family or one shorter
/// than its family's.
fn address_of(socket: &SOCKET_ADDRESS) -> Option<IpAddr> {
    let sockaddr = socket.lpSockaddr.cast_const();
    let length = usize::try_from(socket.iSockaddrLength).ok()?;
    if sockaddr.is_null() || length < size_of::<SOCKADDR>() {
        return None;
    }
    // SAFETY: a non-null socket address at least a SOCKADDR long, in the live buffer.
    let family = unsafe { sockaddr.read_unaligned() }.sa_family;
    if family == AF_INET && length >= size_of::<SOCKADDR_IN>() {
        // SAFETY: an AF_INET address as long as a SOCKADDR_IN is one.
        let v4 = unsafe { sockaddr.cast::<SOCKADDR_IN>().read_unaligned() };
        // SAFETY: every view of the union is the same four bytes, in network order.
        let raw = unsafe { v4.sin_addr.S_un.S_addr };
        Some(IpAddr::V4(Ipv4Addr::from(raw.to_ne_bytes())))
    } else if family == AF_INET6 && length >= size_of::<SOCKADDR_IN6>() {
        // SAFETY: an AF_INET6 address as long as a SOCKADDR_IN6 is one.
        let v6 = unsafe { sockaddr.cast::<SOCKADDR_IN6>().read_unaligned() };
        // SAFETY: every view of the union is the same sixteen bytes.
        let bytes = unsafe { v6.sin6_addr.u.Byte };
        Some(IpAddr::V6(Ipv6Addr::from(bytes)))
    } else {
        None
    }
}
