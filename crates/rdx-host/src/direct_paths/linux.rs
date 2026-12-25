//! This computer's interfaces and their classes on Linux (docs/direct.md §23.5): `getifaddrs`
//! for each interface's addresses and flags, its sysfs directory for what it is, and the class
//! rule of `linux_rule` over what they say.
//!
//! A read that fails is no read: the interfaces count as unread, and nothing of that read is
//! offered. No name, address or identifier of an interface goes to a log.

use super::{
    linux_rule::{self, Interface},
    Assigned,
};
use std::collections::BTreeMap;
use std::ffi::CStr;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;

pub(super) use super::class_rule::class as shared_class;

/// The most addresses one read walks. A longer list is taken as malformed, and the read as
/// failed.
const MOST_ADDRESSES: usize = 4096;

/// The addresses of this computer's interfaces that count, each with its interface's hardware
/// port; loopback left out. None when the interfaces could not be read. This asks the system,
/// so it is called away from a loop that serves connections.
pub(crate) fn assigned() -> Option<Vec<Assigned>> {
    let interfaces = read()?;
    Some(linux_rule::assigned(&interfaces))
}

/// Every interface with an IPv4 or IPv6 address, or None when the list cannot be read.
fn read() -> Option<Vec<Interface>> {
    let mut first: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs writes a list it allocated, freed below.
    if unsafe { libc::getifaddrs(&mut first) } != 0 {
        return None;
    }
    let walked = walk(first);
    // SAFETY: the list getifaddrs gave, freed once; nothing of it is kept.
    unsafe { libc::freeifaddrs(first) };
    let by_name = walked?;
    Some(
        by_name
            .into_iter()
            .map(|(name, (flags, addresses))| describe(&name, flags, addresses))
            .collect(),
    )
}

/// The list's addresses by interface name, with the interface's flags.
fn walk(first: *mut libc::ifaddrs) -> Option<BTreeMap<String, (u32, Vec<IpAddr>)>> {
    let mut by_name: BTreeMap<String, (u32, Vec<IpAddr>)> = BTreeMap::new();
    let mut entry = first;
    let mut left = MOST_ADDRESSES;
    while !entry.is_null() {
        left = left.checked_sub(1)?;
        // SAFETY: an entry of the live list.
        let current = unsafe { &*entry };
        entry = current.ifa_next;
        if current.ifa_name.is_null() {
            continue;
        }
        let Some(address) = address_of(current.ifa_addr) else {
            continue;
        };
        // SAFETY: a NUL-terminated name in the live list, copied here.
        let name = unsafe { CStr::from_ptr(current.ifa_name) }
            .to_string_lossy()
            .into_owned();
        let held = by_name
            .entry(name)
            .or_insert((current.ifa_flags, Vec::new()));
        held.1.push(address);
    }
    Some(by_name)
}

/// The IPv4 or IPv6 address of a socket address, or None for another family or none.
fn address_of(socket: *const libc::sockaddr) -> Option<IpAddr> {
    if socket.is_null() {
        return None;
    }
    // SAFETY: getifaddrs gives a socket address of the family it names.
    unsafe {
        match i32::from((*socket).sa_family) {
            libc::AF_INET => {
                let v4 = &*socket.cast::<libc::sockaddr_in>();
                Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(v4.sin_addr.s_addr))))
            }
            libc::AF_INET6 => {
                let v6 = &*socket.cast::<libc::sockaddr_in6>();
                Some(IpAddr::V6(Ipv6Addr::from(v6.sin6_addr.s6_addr)))
            }
            _ => None,
        }
    }
}

/// What sysfs says of the interface `name`. A name that is no plain file name is read as an
/// interface of an unread type, which the rule offers under no class.
fn describe(name: &str, flags: u32, addresses: Vec<IpAddr>) -> Interface {
    let is_plain = !name.is_empty() && !name.contains('/') && name != "." && name != "..";
    let directory = Path::new("/sys/class/net").join(name);
    let has = |entry: &str| is_plain && directory.join(entry).exists();
    let arp_type = is_plain
        .then(|| std::fs::read_to_string(directory.join("type")).ok())
        .flatten()
        .and_then(|text| text.trim().parse().ok());
    Interface {
        flags,
        arp_type,
        is_wireless: has("wireless") || has("phy80211"),
        is_bridge: has("bridge"),
        is_tun: has("tun_flags"),
        addresses,
    }
}
