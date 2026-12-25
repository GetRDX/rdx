use std::net::{Ipv4Addr, SocketAddr};

pub(super) fn parse_txt(mut bytes: &[u8]) -> Option<Option<String>> {
    let mut version = false;
    let mut hint = None;
    while !bytes.is_empty() {
        let length = bytes[0] as usize;
        bytes = &bytes[1..];
        if length > bytes.len() {
            return None;
        }
        let field = &bytes[..length];
        bytes = &bytes[length..];
        if field == b"v=1" {
            if version {
                return None;
            }
            version = true;
        } else if let Some(value) = field.strip_prefix(b"key=") {
            if hint.is_some()
                || value.len() != 64
                || !value
                    .iter()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
            {
                return None;
            }
            hint = Some(std::str::from_utf8(value).ok()?.to_owned());
        }
    }
    version.then_some(hint)
}
/// The DNS-SD TXT budget every backend enforces before interpreting any field.
#[cfg(any(target_os = "linux", windows, test))]
const MAX_TXT: usize = 512;
/// Rebuilds wire-format TXT from separately delivered strings so every backend applies the
/// same per-string and total bounds before the shared parser sees them.
#[cfg(any(target_os = "linux", windows, test))]
pub(super) fn parse_txt_fields(fields: &[Vec<u8>]) -> Option<Option<String>> {
    let mut bytes = Vec::new();
    for field in fields {
        if field.len() > 255 || bytes.len() + 1 + field.len() > MAX_TXT {
            return None;
        }
        bytes.push(field.len() as u8);
        bytes.extend_from_slice(field);
    }
    parse_txt(&bytes)
}
pub(super) struct Interface {
    pub(super) index: u32,
    pub(super) ip: Ipv4Addr,
    mask: Ipv4Addr,
}
#[cfg(unix)]
pub(super) fn interfaces() -> Vec<Interface> {
    let mut raw = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut raw) } != 0 {
        return Vec::new();
    }
    let mut result = Vec::new();
    let mut item = raw;
    while !item.is_null() {
        let interface = unsafe { &*item };
        let needed = (libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_BROADCAST) as u32;
        let excluded = (libc::IFF_LOOPBACK | libc::IFF_POINTOPOINT) as u32;
        if !interface.ifa_addr.is_null()
            && !interface.ifa_netmask.is_null()
            && !interface.ifa_name.is_null()
            && interface.ifa_flags & needed == needed
            && interface.ifa_flags & excluded == 0
            && unsafe { (*interface.ifa_addr).sa_family } as i32 == libc::AF_INET
        {
            if let (Some(ip), Some(mask)) = (
                ipv4_address(interface.ifa_addr),
                ipv4_netmask(interface.ifa_netmask),
            ) {
                let index = unsafe { libc::if_nametoindex(interface.ifa_name) };
                if ip.is_private() && index != 0 {
                    result.push(Interface { index, ip, mask });
                }
            }
        }
        item = interface.ifa_next;
    }
    unsafe { libc::freeifaddrs(raw) };
    result
}

#[cfg(unix)]
fn ipv4_address(raw: *const libc::sockaddr) -> Option<Ipv4Addr> {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))]
    {
        let sa_len = usize::from(unsafe { *raw.cast::<u8>() });
        let addr_offset = std::mem::offset_of!(libc::sockaddr_in, sin_addr);
        if sa_len < addr_offset + 4 {
            return None;
        }
        let mut octets = [0u8; 4];
        unsafe {
            std::ptr::copy_nonoverlapping(
                raw.cast::<u8>().add(addr_offset),
                octets.as_mut_ptr(),
                4,
            );
        }
        Some(Ipv4Addr::from(octets))
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    )))]
    {
        let addr = unsafe { &*raw.cast::<libc::sockaddr_in>() };
        Some(Ipv4Addr::from(addr.sin_addr.s_addr.to_ne_bytes()))
    }
}

/// Reads an IPv4 netmask from `ifa_netmask`. On macOS/BSD, `getifaddrs` returns compressed
/// routing-socket `sockaddr` values with `sa_len < 16` (commonly 0 or 5..=8), so dereferencing
/// `&libc::sockaddr_in` reads out of bounds; copy only `4..sa_len.min(8)` into a zeroed mask.
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
fn ipv4_netmask(raw: *const libc::sockaddr) -> Option<Ipv4Addr> {
    let sa_len = usize::from(unsafe { *raw.cast::<u8>() });
    if sa_len > 1 {
        let family = i32::from(unsafe { *raw.cast::<u8>().add(1) });
        if family != 0 && family != libc::AF_INET {
            return None;
        }
    }
    let mut octets = [0u8; 4];
    let addr_offset = std::mem::offset_of!(libc::sockaddr_in, sin_addr);
    let end = sa_len.min(addr_offset + 4);
    if end > addr_offset {
        let count = end - addr_offset;
        unsafe {
            std::ptr::copy_nonoverlapping(
                raw.cast::<u8>().add(addr_offset),
                octets.as_mut_ptr(),
                count,
            );
        }
    }
    Some(Ipv4Addr::from(octets))
}

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))
))]
fn ipv4_netmask(raw: *const libc::sockaddr) -> Option<Ipv4Addr> {
    if i32::from(unsafe { (*raw).sa_family }) != libc::AF_INET {
        return None;
    }
    let mask = unsafe { &*raw.cast::<libc::sockaddr_in>() };
    Some(Ipv4Addr::from(mask.sin_addr.s_addr.to_ne_bytes()))
}
/// Windows admits exactly the addresses the LAN listener binds, so publication and browsing
/// never disagree with the listener about which interfaces are local.
#[cfg(windows)]
pub(super) fn interfaces() -> Vec<Interface> {
    crate::lan::listener::windows_addresses::interfaces()
        .unwrap_or_default()
        .into_iter()
        .map(|interface| Interface {
            index: interface.index,
            ip: interface.address,
            mask: prefix_mask(interface.prefix_len),
        })
        .collect()
}
#[cfg(any(test, windows))]
fn prefix_mask(prefix_len: u8) -> Ipv4Addr {
    match prefix_len {
        0 => Ipv4Addr::UNSPECIFIED,
        1..=32 => Ipv4Addr::from(u32::MAX << (32 - u32::from(prefix_len))),
        _ => Ipv4Addr::UNSPECIFIED,
    }
}
pub(super) fn eligible_route(route: SocketAddr) -> bool {
    let std::net::IpAddr::V4(ip) = route.ip() else {
        return false;
    };
    route.port() == crate::PUBLIC_PORT
        && interfaces()
            .iter()
            .any(|interface| interface.admits(interface.index, ip))
}
#[cfg(unix)]
pub(super) fn eligible(index: u32, ip: Ipv4Addr) -> bool {
    eligible_on(&interfaces(), index, ip)
}
pub(super) fn eligible_on(interfaces: &[Interface], index: u32, ip: Ipv4Addr) -> bool {
    interfaces
        .iter()
        .any(|interface| interface.admits(index, ip))
}
impl Interface {
    fn admits(&self, index: u32, ip: Ipv4Addr) -> bool {
        let mask = u32::from(self.mask);
        ip.is_private()
            && self.index == index
            && mask != 0
            && u32::from(ip) & mask == u32::from(self.ip) & mask
            && u32::from(ip) & !mask != 0
            && u32::from(ip) & !mask != !mask
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn routes_require_the_observed_interface_and_a_private_host_address() {
        let interface = Interface {
            index: 7,
            ip: Ipv4Addr::new(10, 23, 4, 8),
            mask: Ipv4Addr::new(255, 255, 255, 0),
        };
        assert!(interface.admits(7, Ipv4Addr::new(10, 23, 4, 9)));
        for ip in [
            Ipv4Addr::new(10, 23, 4, 0),
            Ipv4Addr::new(10, 23, 4, 255),
            Ipv4Addr::new(10, 23, 5, 9),
            Ipv4Addr::new(192, 0, 2, 1),
        ] {
            assert!(!interface.admits(7, ip));
        }
        assert!(!interface.admits(8, Ipv4Addr::new(10, 23, 4, 9)));
        let no_mask = Interface {
            mask: Ipv4Addr::UNSPECIFIED,
            ..interface
        };
        assert!(!no_mask.admits(7, Ipv4Addr::new(10, 23, 4, 9)));
    }
    #[test]
    fn prefix_lengths_become_masks_and_invalid_lengths_admit_nothing() {
        assert_eq!(prefix_mask(24), Ipv4Addr::new(255, 255, 255, 0));
        assert_eq!(prefix_mask(1), Ipv4Addr::new(128, 0, 0, 0));
        assert_eq!(prefix_mask(32), Ipv4Addr::BROADCAST);
        assert_eq!(prefix_mask(0), Ipv4Addr::UNSPECIFIED);
        assert_eq!(prefix_mask(33), Ipv4Addr::UNSPECIFIED);
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))]
    #[test]
    fn bsd_compressed_netmasks_read_without_oob() {
        let zero = [0u8; 1];
        assert_eq!(
            ipv4_netmask(zero.as_ptr().cast::<libc::sockaddr>()),
            Some(Ipv4Addr::UNSPECIFIED)
        );
        let slash8 = [5u8, libc::AF_INET as u8, 0, 0, 255];
        assert_eq!(
            ipv4_netmask(slash8.as_ptr().cast::<libc::sockaddr>()),
            Some(Ipv4Addr::new(255, 0, 0, 0))
        );
        let slash24 = [7u8, 0, 0, 0, 255, 255, 255];
        assert_eq!(
            ipv4_netmask(slash24.as_ptr().cast::<libc::sockaddr>()),
            Some(Ipv4Addr::new(255, 255, 255, 0))
        );
        let full = [8u8, libc::AF_INET as u8, 0, 0, 255, 255, 255, 240];
        assert_eq!(
            ipv4_netmask(full.as_ptr().cast::<libc::sockaddr>()),
            Some(Ipv4Addr::new(255, 255, 255, 240))
        );
        let wrong_family = [8u8, libc::AF_INET6 as u8, 0, 0, 255, 255, 255, 0];
        assert_eq!(
            ipv4_netmask(wrong_family.as_ptr().cast::<libc::sockaddr>()),
            None
        );
    }
}
