//! This computer's network as a Linux kernel says it: the interfaces from `getifaddrs` and
//! what `/sys/class/net` says of each, the default route from `/proc/net`, and the route to
//! one destination from the kernel's answer over netlink. Every read is of local tables:
//! nothing waits for the network, and no packet is sent.

use super::interfaces::{grouped, route_wait_remaining, Entry, HardwarePort, ROUTE_BUDGET};
use super::linux_net::{
    class_of, default_route, interface_name, is_tunnel, prefix_len, route_reply, route_request,
    sysfs_path, Reply, Sysfs, AF_INET6,
};
use rdx_viewer_core::facade::{InterfaceAddress, InterfaceClass, LocalInterface, NetworkPath};
use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::io::Read;
use std::mem::size_of;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

// The question is written with the kernel's own numbers, which the C library must share.
const _: () = assert!(libc::AF_INET6 == AF_INET6 as i32);

/// A route table is read whole or not at all; one larger than this is not a computer's.
const ROUTE_TABLE_LIMIT: u64 = 1 << 20;
/// More than `type` or `uevent` holds.
const SYSFS_LIMIT: u64 = 4096;

/// The network path, read from the kernel's tables when asked: they are local, so a
/// session thread may ask.
pub(super) struct PathWatch;

impl PathWatch {
    pub(super) fn new() -> Self {
        Self
    }

    /// The class of the default route's interface. Linux keeps no word of what a network
    /// costs or of a wish to save data on it, so a path is never called either.
    pub(super) fn read(&self) -> NetworkPath {
        NetworkPath {
            class: default_class(),
            is_expensive: false,
            is_constrained: false,
        }
    }
}

fn default_class() -> InterfaceClass {
    let ipv4 = read_limited(Path::new("/proc/net/route"), ROUTE_TABLE_LIMIT);
    let ipv6 = read_limited(Path::new("/proc/net/ipv6_route"), ROUTE_TABLE_LIMIT);
    let name = default_route(
        ipv4.as_deref().unwrap_or_default(),
        ipv6.as_deref().unwrap_or_default(),
    );
    name.and_then(|name| sysfs(&name))
        .map_or(InterfaceClass::Unknown, |sysfs| class_of(&sysfs))
}

/// A file's text, where it is no longer than `limit`.
fn read_limited(path: &Path, limit: u64) -> Option<String> {
    let mut text = String::new();
    let file = std::fs::File::open(path).ok()?;
    file.take(limit + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= limit).then_some(text)
}

/// What `/sys/class/net/<name>` says of the interface `name`; None for a name that is no
/// single component of a path.
fn sysfs(name: &str) -> Option<Sysfs> {
    let folder = sysfs_path(name)?;
    let arp_type =
        read_limited(&folder.join("type"), SYSFS_LIMIT).and_then(|text| text.trim().parse().ok());
    Some(Sysfs {
        arp_type,
        uevent: read_limited(&folder.join("uevent"), SYSFS_LIMIT).unwrap_or_default(),
        is_wireless: folder.join("phy80211").exists() || folder.join("wireless").exists(),
        has_device: folder.join("device").exists(),
    })
}

pub(super) fn local_interfaces() -> Vec<LocalInterface> {
    let mut entries = read();
    let mut kinds = BTreeMap::new();
    for entry in &mut entries {
        let (port, is_tunnel) = *kinds
            .entry(entry.key.clone())
            .or_insert_with(|| kind_of(&entry.key));
        entry.port = port;
        entry.is_tunnel |= is_tunnel;
    }
    grouped(entries)
}

fn kind_of(name: &str) -> (HardwarePort, bool) {
    let Some(sysfs) = sysfs(name) else {
        return (HardwarePort::Other, false);
    };
    let port = match class_of(&sysfs) {
        InterfaceClass::Wired => HardwarePort::Ethernet,
        InterfaceClass::Wifi => HardwarePort::Ieee80211,
        InterfaceClass::Unknown | InterfaceClass::Cellular | InterfaceClass::Other => {
            HardwarePort::Other
        }
    };
    (port, is_tunnel(&sysfs))
}

fn read() -> Vec<Entry> {
    let mut list = std::ptr::null_mut();
    // SAFETY: list is a writable pointer for getifaddrs to initialize.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return Vec::new();
    }
    let mut entries = Vec::new();
    let mut next = list;
    // SAFETY: next is null or an element of the owned getifaddrs list.
    while let Some(element) = unsafe { next.as_ref() } {
        next = element.ifa_next;
        if element.ifa_name.is_null() {
            continue;
        }
        // SAFETY: a non-null ifa_name is a NUL-terminated string held by the list.
        let label = unsafe { CStr::from_ptr(element.ifa_name) };
        // An address with a label is the card's: it is grouped and classed under the card.
        let Ok(name) = CString::new(interface_name(label.to_bytes())) else {
            continue;
        };
        // SAFETY: name is a live NUL-terminated string.
        let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
        entries.push(Entry {
            key: name.to_string_lossy().into_owned(),
            index,
            port: HardwarePort::Other,
            is_tunnel: element.ifa_flags & libc::IFF_POINTOPOINT as u32 != 0,
            is_up: element.ifa_flags & libc::IFF_UP as u32 != 0,
            // SAFETY: the list holds both socket addresses until freeifaddrs below.
            address: unsafe { address_of(element.ifa_addr, element.ifa_netmask) },
        });
    }
    // SAFETY: list came from getifaddrs and no borrowed data survives this call.
    unsafe { libc::freeifaddrs(list) };
    entries
}

/// # Safety
///
/// `address` is null or points to a socket address as long as its family says, and
/// `netmask` is null or points to one of the same family's length, as `getifaddrs` gives.
unsafe fn address_of(
    address: *const libc::sockaddr,
    netmask: *const libc::sockaddr,
) -> Option<InterfaceAddress> {
    // SAFETY: by this function's contract.
    let family = i32::from(unsafe { address.as_ref() }?.sa_family);
    // A missing mask is taken for a host route: on-link with nothing.
    let (address, prefix_len) = match family {
        libc::AF_INET => {
            // SAFETY: the family says the address is a `sockaddr_in`.
            let v4 = unsafe { &*address.cast::<libc::sockaddr_in>() };
            // SAFETY: by this function's contract, a mask of this family is a `sockaddr_in`.
            let mask = unsafe { netmask.cast::<libc::sockaddr_in>().as_ref() };
            let mask = mask.map(|mask| mask.sin_addr.s_addr.to_ne_bytes());
            let address = Ipv4Addr::from(u32::from_be(v4.sin_addr.s_addr));
            (address.into(), mask.map_or(32, |mask| prefix_len(&mask)))
        }
        libc::AF_INET6 => {
            // SAFETY: the family says the address is a `sockaddr_in6`.
            let v6 = unsafe { &*address.cast::<libc::sockaddr_in6>() };
            // SAFETY: by this function's contract, a mask of this family is a `sockaddr_in6`.
            let mask = unsafe { netmask.cast::<libc::sockaddr_in6>().as_ref() };
            let address = Ipv6Addr::from(v6.sin6_addr.s6_addr);
            let prefix = mask.map_or(128, |mask| prefix_len(&mask.sin6_addr.s6_addr));
            (IpAddr::from(address), prefix)
        }
        _ => return None,
    };
    Some(InterfaceAddress {
        address,
        prefix_len,
    })
}

/// The interface the kernel routes `destination` through, from its answer to the route
/// question `ip route get` asks (`RTM_GETROUTE`), with routing rules applied as for a
/// packet this process sends. The local address of a connected socket would not show it:
/// a tunnel can carry a family of addresses without holding one of them.
pub(super) fn route_interface(destination: IpAddr) -> Option<u32> {
    static SEQUENCES: AtomicU32 = AtomicU32::new(0);
    let started = Instant::now();
    let sequence = SEQUENCES.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    let question = route_request(destination, sequence);
    let kind = libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    // SAFETY: socket has no pointer arguments and returns a newly owned descriptor.
    let fd = unsafe { libc::socket(libc::AF_NETLINK, kind, libc::NETLINK_ROUTE) };
    if fd < 0 {
        return None;
    }
    // SAFETY: fd is a new descriptor and has no other owner.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let kernel = netlink_address();
    route_wait_remaining(started.elapsed())?;
    let sent = loop {
        // SAFETY: question holds its length in bytes over the call, and kernel is a whole
        // `sockaddr_nl` of the length given.
        let sent = unsafe {
            libc::sendto(
                fd.as_raw_fd(),
                question.as_ptr().cast(),
                question.len(),
                0,
                std::ptr::from_ref(&kernel).cast(),
                size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        };
        if sent < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            route_wait_remaining(started.elapsed())?;
            continue;
        }
        break sent;
    };
    if sent != question.len() as isize {
        return None;
    }
    route_answer(fd.as_raw_fd(), sequence, started)
}

/// The kernel's address on a netlink socket: port 0, no groups.
fn netlink_address() -> libc::sockaddr_nl {
    // SAFETY: sockaddr_nl is plain data, for which all zeros is a valid value.
    let mut address: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    address.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    address
}

/// Reads until the kernel answers question `sequence` or the lookup's one deadline passes.
/// What another process sends this socket is not the kernel's answer, and is passed over.
fn route_answer(fd: i32, sequence: u32, started: Instant) -> Option<u32> {
    let mut answer = [0u8; 8192];
    for _ in 0..64 {
        let ready = loop {
            let left = route_wait_remaining(started.elapsed())?;
            let mut poll = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: poll points to one live descriptor entry, and the bounded wait fits i32.
            let ready = unsafe { libc::poll(&mut poll, 1, left.as_millis() as i32) };
            if ready < 0
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {
                continue;
            }
            break ready;
        };
        if ready <= 0 || started.elapsed() >= ROUTE_BUDGET {
            return None;
        }
        let mut from = netlink_address();
        let got = loop {
            let mut from_length = size_of::<libc::sockaddr_nl>() as libc::socklen_t;
            // SAFETY: answer is writable over its whole length, and from is a whole
            // `sockaddr_nl` whose length is given; the descriptor is nonblocking.
            let got = unsafe {
                libc::recvfrom(
                    fd,
                    answer.as_mut_ptr().cast(),
                    answer.len(),
                    0,
                    std::ptr::from_mut(&mut from).cast(),
                    &mut from_length,
                )
            };
            if got < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {
                route_wait_remaining(started.elapsed())?;
                continue;
            }
            break got;
        };
        if got <= 0 || started.elapsed() >= ROUTE_BUDGET {
            return None;
        }
        if from.nl_pid != 0 {
            continue;
        }
        match route_reply(&answer[..got as usize], sequence) {
            Reply::Answer(index) => return index,
            Reply::Other => continue,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The kernel's own answers for loopback: lo is up, no card and no tunnel, holds
    /// 127.0.0.1 with the /8 of its mask, and the loopback addresses route through it.
    #[test]
    fn the_kernel_names_no_card_for_loopback_and_routes_loopback_through_it() {
        let interfaces = local_interfaces();
        let held = |address: IpAddr| {
            interfaces.iter().find(|interface| {
                interface
                    .addresses
                    .iter()
                    .any(|held| held.address == address)
            })
        };
        let v4: IpAddr = Ipv4Addr::LOCALHOST.into();
        let own = held(v4).expect("a loopback interface");
        assert!(own.is_up);
        assert!(!own.is_tunnel);
        assert_eq!(own.class, InterfaceClass::Unknown);
        assert_ne!(own.index, 0);
        let prefix = own.addresses.iter().find(|held| held.address == v4);
        assert_eq!(prefix.map(|held| held.prefix_len), Some(8));
        assert_eq!(route_interface(v4), Some(own.index));
        // A computer without IPv6 has no ::1 and no route to it.
        if let Some(v6_own) = held(Ipv6Addr::LOCALHOST.into()) {
            assert_eq!(v6_own.index, own.index);
            assert_eq!(route_interface(Ipv6Addr::LOCALHOST.into()), Some(own.index));
        }
    }
}
