use super::interfaces::{grouped, route_wait_remaining, Entry, HardwarePort, ROUTE_BUDGET};
use rdx_viewer_core::facade::{InterfaceAddress, InterfaceClass, LocalInterface, NetworkPath};
use std::collections::BTreeMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::mem::{offset_of, size_of};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Instant;

const _: () = {
    assert!(size_of::<libc::rt_msghdr>() & 3 == 0);
    assert!(size_of::<libc::sockaddr_in>() & 3 == 0);
    assert!(size_of::<libc::sockaddr_in6>() & 3 == 0);
    assert!(size_of::<libc::sockaddr_dl>() & 3 == 0);
};

type CFRef = *const c_void;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFArrayGetCount(array: CFRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFRef, index: isize) -> CFRef;
    fn CFStringCreateWithCString(allocator: CFRef, text: *const c_char, encoding: u32) -> CFRef;
    fn CFEqual(first: CFRef, second: CFRef) -> u8;
    fn CFRelease(value: CFRef);
}

#[link(name = "SystemConfiguration", kind = "framework")]
unsafe extern "C" {
    fn SCNetworkInterfaceCopyAll() -> CFRef;
    fn SCNetworkInterfaceGetBSDName(interface: CFRef) -> CFRef;
    fn SCNetworkInterfaceGetInterfaceType(interface: CFRef) -> CFRef;
    static kSCNetworkInterfaceTypeEthernet: CFRef;
    static kSCNetworkInterfaceTypeIEEE80211: CFRef;
}

struct OwnedCF(CFRef);

impl Drop for OwnedCF {
    fn drop(&mut self) {
        // SAFETY: this is a non-null value returned by a CoreFoundation create/copy call.
        unsafe { CFRelease(self.0) };
    }
}

/// What the shim holds of the path Network.framework last reported: one byte per flag, in
/// the order of `rdx_path_reading` in `native/network_path.c`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Reading {
    updated: u8,
    satisfied: u8,
    wired: u8,
    wifi: u8,
    cellular: u8,
    other: u8,
    expensive: u8,
    constrained: u8,
}

const _: () = assert!(size_of::<Reading>() == 8);

#[repr(C)]
struct Monitor {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn rdx_path_monitor_start() -> *mut Monitor;
    fn rdx_path_monitor_read(monitor: *const Monitor, reading: *mut Reading);
    fn rdx_path_monitor_stop(monitor: *mut Monitor);
}

/// The network path, kept current by Network.framework on a queue of its own. A reading is
/// an atomic load: it never waits for the framework, so no session thread blocks on it.
pub(super) struct PathWatch {
    /// Null when the monitor could not be made; the path then stays unknown.
    monitor: *mut Monitor,
}

// SAFETY: the shim's monitor is written on its own queue and read through an atomic word, so
// any thread may read it, and ending it is done once, by `Drop`.
unsafe impl Send for PathWatch {}
// SAFETY: as above; a reading takes no lock and changes nothing.
unsafe impl Sync for PathWatch {}

impl PathWatch {
    pub(super) fn new() -> Self {
        // SAFETY: the call has no preconditions; it returns a monitor this value ends, or null.
        Self {
            monitor: unsafe { rdx_path_monitor_start() },
        }
    }

    pub(super) fn read(&self) -> NetworkPath {
        path_of(self.reading())
    }

    fn reading(&self) -> Reading {
        let mut reading = Reading::default();
        // SAFETY: the monitor is null or live until `drop`, and reading is a writable value.
        unsafe { rdx_path_monitor_read(self.monitor, &mut reading) };
        reading
    }
}

impl Drop for PathWatch {
    fn drop(&mut self) {
        // SAFETY: the monitor is null or live, and nothing reads it after this.
        unsafe { rdx_path_monitor_stop(self.monitor) };
    }
}

/// A path the system has not yet reported, or reports as unusable, says nothing. Of a usable
/// one the class is the best kind of interface it uses: the framework lists every kind a
/// path may use, and a wired link carries the traffic when there is one.
fn path_of(reading: Reading) -> NetworkPath {
    if reading.updated == 0 || reading.satisfied == 0 {
        return NetworkPath {
            class: InterfaceClass::Unknown,
            is_expensive: false,
            is_constrained: false,
        };
    }
    let class = if reading.wired != 0 {
        InterfaceClass::Wired
    } else if reading.wifi != 0 {
        InterfaceClass::Wifi
    } else if reading.cellular != 0 {
        InterfaceClass::Cellular
    } else if reading.other != 0 {
        InterfaceClass::Other
    } else {
        InterfaceClass::Unknown
    };
    NetworkPath {
        class,
        is_expensive: reading.expensive != 0,
        is_constrained: reading.constrained != 0,
    }
}

pub(super) fn local_interfaces() -> Vec<LocalInterface> {
    let mut entries = read();
    // SAFETY: the copy call has no preconditions and transfers ownership when non-null.
    let interfaces = unsafe { SCNetworkInterfaceCopyAll() };
    if !interfaces.is_null() {
        let interfaces = OwnedCF(interfaces);
        let mut ports = BTreeMap::new();
        for entry in &mut entries {
            entry.port = *ports
                .entry(entry.key.clone())
                .or_insert_with(|| hardware_port(interfaces.0, &entry.key));
        }
    }
    grouped(entries)
}

fn hardware_port(interfaces: CFRef, name: &str) -> HardwarePort {
    let Ok(name) = CString::new(name) else {
        return HardwarePort::Other;
    };
    // SAFETY: the CString lives over the call; null selects the default allocator.
    let wanted = unsafe { CFStringCreateWithCString(std::ptr::null(), name.as_ptr(), 0x08000100) };
    if wanted.is_null() {
        return HardwarePort::Other;
    }
    let wanted = OwnedCF(wanted);
    // SAFETY: interfaces is the array returned by SCNetworkInterfaceCopyAll.
    let count = unsafe { CFArrayGetCount(interfaces) };
    for index in 0..count {
        // SAFETY: index is inside the live array; its entries are network interfaces.
        let interface = unsafe { CFArrayGetValueAtIndex(interfaces, index) };
        // SAFETY: interface is held by the live array; both returned strings are borrowed.
        let bsd = unsafe { SCNetworkInterfaceGetBSDName(interface) };
        if bsd.is_null() || unsafe { CFEqual(bsd, wanted.0) } == 0 {
            continue;
        }
        // SAFETY: interface is live, and type is borrowed from it.
        let kind = unsafe { SCNetworkInterfaceGetInterfaceType(interface) };
        if kind.is_null() {
            return HardwarePort::Other;
        }
        // SAFETY: these exported constants and the borrowed string are live CF strings.
        return unsafe {
            if CFEqual(kind, kSCNetworkInterfaceTypeEthernet) != 0 {
                HardwarePort::Ethernet
            } else if CFEqual(kind, kSCNetworkInterfaceTypeIEEE80211) != 0 {
                HardwarePort::Ieee80211
            } else {
                HardwarePort::Other
            }
        };
    }
    HardwarePort::Other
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
        let name = unsafe { CStr::from_ptr(element.ifa_name) };
        let key = name.to_string_lossy().into_owned();
        // SAFETY: name is a live NUL-terminated string.
        let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
        entries.push(Entry {
            is_tunnel: key.starts_with("utun")
                || element.ifa_flags & libc::IFF_POINTOPOINT as u32 != 0,
            key,
            index,
            port: HardwarePort::Other,
            is_up: element.ifa_flags & libc::IFF_UP as u32 != 0,
            // SAFETY: the list holds both socket addresses until freeifaddrs below.
            address: unsafe { address_of(element.ifa_addr, element.ifa_netmask) },
        });
    }
    // SAFETY: list came from getifaddrs and no borrowed data survives this call.
    unsafe { libc::freeifaddrs(list) };
    entries
}

pub(super) fn route_interface(destination: IpAddr) -> Option<u32> {
    static SEQUENCES: AtomicI32 = AtomicI32::new(0);
    let started = Instant::now();
    let sequence = SEQUENCES.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    let question = route_question(destination, sequence);
    // SAFETY: socket has no pointer arguments and returns a newly owned descriptor.
    let fd = unsafe { libc::socket(libc::PF_ROUTE, libc::SOCK_RAW, libc::AF_UNSPEC) };
    if fd < 0 {
        return None;
    }
    // SAFETY: fd is a new descriptor and has no other owner.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let raw = fd.as_raw_fd();
    // Never leak the raw routing socket across exec into spawned bridge or clipboard workers.
    // SAFETY: raw is live and F_SETFD takes the integer flag supplied here.
    if unsafe { libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return None;
    }
    // A nonblocking write and read cannot outlast the lookup's one deadline.
    // SAFETY: raw is live and F_SETFL takes the integer flag supplied here.
    if unsafe { libc::fcntl(raw, libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
        return None;
    }
    route_wait_remaining(started.elapsed())?;
    let sent = loop {
        // SAFETY: question holds question.len() bytes for the duration of this write.
        let sent = unsafe { libc::write(raw, question.as_ptr().cast(), question.len()) };
        if sent < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            route_wait_remaining(started.elapsed())?;
            continue;
        }
        break sent;
    };
    if sent != question.len() as isize {
        return None;
    }
    route_answer(raw, sequence, started)
}

fn route_question(destination: IpAddr, sequence: i32) -> Vec<u8> {
    let mut bytes = vec![0; size_of::<libc::rt_msghdr>()];
    bytes[offset_of!(libc::rt_msghdr, rtm_version)] = libc::RTM_VERSION as u8;
    bytes[offset_of!(libc::rt_msghdr, rtm_type)] = libc::RTM_GET as u8;
    for (at, value) in [
        (
            offset_of!(libc::rt_msghdr, rtm_flags),
            libc::RTF_UP | libc::RTF_HOST,
        ),
        (
            offset_of!(libc::rt_msghdr, rtm_addrs),
            libc::RTA_DST | libc::RTA_IFP,
        ),
        (offset_of!(libc::rt_msghdr, rtm_seq), sequence),
    ] {
        bytes[at..at + size_of::<i32>()].copy_from_slice(&value.to_ne_bytes());
    }
    let destination = match destination {
        IpAddr::V4(address) => {
            let mut socket = vec![0; size_of::<libc::sockaddr_in>()];
            socket[offset_of!(libc::sockaddr_in, sin_len)] = socket.len() as u8;
            socket[offset_of!(libc::sockaddr_in, sin_family)] = libc::AF_INET as u8;
            let at = offset_of!(libc::sockaddr_in, sin_addr);
            socket[at..at + 4].copy_from_slice(&address.octets());
            socket
        }
        IpAddr::V6(address) => {
            let mut socket = vec![0; size_of::<libc::sockaddr_in6>()];
            socket[offset_of!(libc::sockaddr_in6, sin6_len)] = socket.len() as u8;
            socket[offset_of!(libc::sockaddr_in6, sin6_family)] = libc::AF_INET6 as u8;
            let at = offset_of!(libc::sockaddr_in6, sin6_addr);
            socket[at..at + 16].copy_from_slice(&address.octets());
            socket
        }
    };
    bytes.extend_from_slice(&destination);
    let mut link = vec![0; size_of::<libc::sockaddr_dl>()];
    link[offset_of!(libc::sockaddr_dl, sdl_len)] = link.len() as u8;
    link[offset_of!(libc::sockaddr_dl, sdl_family)] = libc::AF_LINK as u8;
    bytes.extend_from_slice(&link);
    let length = (bytes.len() as u16).to_ne_bytes();
    let at = offset_of!(libc::rt_msghdr, rtm_msglen);
    bytes[at..at + length.len()].copy_from_slice(&length);
    bytes
}

fn route_answer(fd: i32, sequence: i32, started: Instant) -> Option<u32> {
    let mut answer = [0u8; 1024];
    // SAFETY: getpid has no preconditions.
    let own_pid = unsafe { libc::getpid() };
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
        let got = loop {
            // SAFETY: answer holds its entire writable byte range; the descriptor is nonblocking.
            let got = unsafe { libc::read(fd, answer.as_mut_ptr().cast(), answer.len()) };
            if got < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {
                route_wait_remaining(started.elapsed())?;
                continue;
            }
            break got;
        };
        // Unlike the C reader, discard even a matching answer read at or after the deadline.
        if got <= 0 || started.elapsed() >= ROUTE_BUDGET {
            return None;
        }
        if (got as usize) < size_of::<libc::rt_msghdr>() {
            continue;
        }
        // SAFETY: the read filled at least the complete header; its buffer may be unaligned.
        let header = unsafe { std::ptr::read_unaligned(answer.as_ptr().cast::<libc::rt_msghdr>()) };
        if header.rtm_type != libc::RTM_GET as u8
            || header.rtm_seq != sequence
            || header.rtm_pid != own_pid
        {
            continue;
        }
        return (header.rtm_errno == 0
            && header.rtm_flags & libc::RTF_UP != 0
            && header.rtm_index != 0)
            .then_some(u32::from(header.rtm_index));
    }
    None
}

/// # Safety
///
/// `address` is null or points to a socket address that is as long as its family says, and
/// `netmask` is null or points to a socket address that is as long as its own `sa_len` says.
unsafe fn address_of(
    address: *const libc::sockaddr,
    netmask: *const libc::sockaddr,
) -> Option<InterfaceAddress> {
    // SAFETY: by this function's contract.
    let family = i32::from(unsafe { address.as_ref() }?.sa_family);
    // The mask is read as a mask of the address's family: the system does not always give a
    // mask's socket address a family of its own.
    let (address, mask_at, mask_len): (IpAddr, usize, usize) = match family {
        libc::AF_INET => {
            // SAFETY: the family says the address is a `sockaddr_in`.
            let v4 = unsafe { &*address.cast::<libc::sockaddr_in>() };
            let address = Ipv4Addr::from(u32::from_be(v4.sin_addr.s_addr));
            (address.into(), offset_of!(libc::sockaddr_in, sin_addr), 4)
        }
        libc::AF_INET6 => {
            // SAFETY: the family says the address is a `sockaddr_in6`.
            let v6 = unsafe { &*address.cast::<libc::sockaddr_in6>() };
            let address = Ipv6Addr::from(v6.sin6_addr.s6_addr);
            (
                address.into(),
                offset_of!(libc::sockaddr_in6, sin6_addr),
                16,
            )
        }
        _ => return None,
    };
    // SAFETY: by this function's contract.
    let prefix_len = unsafe { leading_ones(netmask, mask_at, mask_len) }
        // An address with no mask is taken for a host route: on-link with nothing.
        .unwrap_or(mask_len * 8);
    Some(InterfaceAddress {
        address,
        prefix_len: u8::try_from(prefix_len).ok()?,
    })
}

/// The leading one bits of the `len` mask bytes at `at` in a mask's socket address. The
/// system cuts a mask's trailing zero bytes off, so its `sa_len` can end inside those
/// bytes: what lies past it is zero, and is not read.
///
/// # Safety
///
/// `netmask` is null or points to a socket address that is as long as its `sa_len` says.
unsafe fn leading_ones(netmask: *const libc::sockaddr, at: usize, len: usize) -> Option<usize> {
    // SAFETY: by this function's contract.
    let length = usize::from(unsafe { netmask.as_ref() }?.sa_len);
    // SAFETY: by this function's contract the address is `length` bytes long.
    let bytes = unsafe { std::slice::from_raw_parts(netmask.cast::<u8>(), length) };
    let mut ones = 0;
    for byte in bytes.iter().skip(at).take(len) {
        ones += byte.leading_ones() as usize;
        if *byte != 0xff {
            break;
        }
    }
    Some(ones)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(class: InterfaceClass, is_expensive: bool, is_constrained: bool) -> NetworkPath {
        NetworkPath {
            class,
            is_expensive,
            is_constrained,
        }
    }

    fn satisfied() -> Reading {
        Reading {
            updated: 1,
            satisfied: 1,
            ..Reading::default()
        }
    }

    #[test]
    fn a_path_is_known_only_once_the_system_has_said_it_is_usable() {
        let said_nothing = Reading {
            wired: 1,
            expensive: 1,
            ..Reading::default()
        };
        let unusable = Reading {
            updated: 1,
            wifi: 1,
            expensive: 1,
            constrained: 1,
            ..Reading::default()
        };
        for reading in [said_nothing, unusable] {
            assert_eq!(
                path_of(reading),
                path(InterfaceClass::Unknown, false, false)
            );
        }
    }

    #[test]
    fn the_class_is_the_best_kind_of_interface_the_path_uses() {
        let uses = |wired, wifi, cellular, other| Reading {
            wired,
            wifi,
            cellular,
            other,
            ..satisfied()
        };
        for (reading, class) in [
            (uses(1, 1, 1, 1), InterfaceClass::Wired),
            (uses(0, 1, 1, 1), InterfaceClass::Wifi),
            (uses(0, 0, 1, 1), InterfaceClass::Cellular),
            (uses(0, 0, 0, 1), InterfaceClass::Other),
            (uses(0, 0, 0, 0), InterfaceClass::Unknown),
        ] {
            assert_eq!(path_of(reading), path(class, false, false));
        }
    }

    #[test]
    fn cost_and_low_data_flags_are_independent_of_the_class() {
        let reading = |expensive, constrained| Reading {
            wifi: 1,
            expensive,
            constrained,
            ..satisfied()
        };
        assert_eq!(
            path_of(reading(1, 0)),
            path(InterfaceClass::Wifi, true, false)
        );
        assert_eq!(
            path_of(reading(0, 1)),
            path(InterfaceClass::Wifi, false, true)
        );
        assert_eq!(
            path_of(reading(1, 1)),
            path(InterfaceClass::Wifi, true, true)
        );
    }

    /// Network.framework answers on its own dispatch queue, with no run loop or window
    /// session behind this process: the first update must still arrive, whatever the link
    /// is. The wait ends the test only when it fails.
    #[test]
    fn the_monitor_reports_a_path_without_a_run_loop() {
        let watch = PathWatch::new();
        for _ in 0..1000 {
            if watch.reading().updated != 0 {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("Network.framework reported no path within ten seconds");
    }

    #[test]
    fn the_system_names_no_card_for_loopback_and_routes_loopback_through_it() {
        use rdx_viewer_core::facade::InterfaceClass;

        let loopback: IpAddr = Ipv4Addr::LOCALHOST.into();
        let interfaces = local_interfaces();
        let own = interfaces
            .iter()
            .find(|interface| {
                interface
                    .addresses
                    .iter()
                    .any(|held| held.address == loopback)
            })
            .expect("a loopback interface");
        assert!(own.is_up);
        assert_eq!(own.class, InterfaceClass::Unknown);
        assert_ne!(own.index, 0);
        assert_eq!(route_interface(loopback), Some(own.index));
        assert_eq!(route_interface(Ipv6Addr::LOCALHOST.into()), Some(own.index));
    }

    /// The prefix length comes from the netmask's socket address, which the system cuts
    /// short after its last byte that is not zero.
    #[test]
    fn an_address_is_read_with_its_prefix_length_from_socket_addresses() {
        let v4 = |octets: [u8; 4], length: u8| libc::sockaddr_in {
            sin_len: length,
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: 0,
            sin_addr: libc::in_addr {
                s_addr: u32::from_ne_bytes(octets),
            },
            sin_zero: [0; 8],
        };
        let whole = size_of::<libc::sockaddr_in>() as u8;
        let address = v4([192, 0, 2, 10], whole);
        let read = |mask: &libc::sockaddr_in| {
            // SAFETY: both point to whole `sockaddr_in` values that outlive the call, and
            // no `sin_len` here is longer than one.
            unsafe {
                address_of(
                    std::ptr::from_ref(&address).cast(),
                    std::ptr::from_ref(mask).cast(),
                )
            }
            .expect("an IPv4 address")
        };
        let read_whole = read(&v4([255, 255, 254, 0], whole));
        assert_eq!(read_whole.address, "192.0.2.10".parse::<IpAddr>().unwrap());
        assert_eq!(read_whole.prefix_len, 23);
        // Cut after the third mask byte, with what follows it not zero: it is not read.
        assert_eq!(read(&v4([255, 255, 255, 255], 7)).prefix_len, 24);
        assert_eq!(read(&v4([255, 255, 255, 255], whole)).prefix_len, 32);
        // SAFETY: null is allowed.
        assert!(unsafe { address_of(std::ptr::null(), std::ptr::null()) }.is_none());
    }
}
