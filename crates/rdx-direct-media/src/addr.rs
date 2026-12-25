//! Target address rules (§3.8), ICE host candidates and interface checks (§3.9).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::consts::{DATAGRAM_DEFAULT, DATAGRAM_LAN};

/// §3.8 class rules. Loopback passes only for harnesses.
pub(crate) fn is_valid_target(address: IpAddr, allow_loopback: bool) -> bool {
    match address {
        IpAddr::V4(v4) => is_valid_v4(v4, allow_loopback),
        IpAddr::V6(v6) => is_valid_v6(v6, allow_loopback),
    }
}

fn is_valid_v4(address: Ipv4Addr, allow_loopback: bool) -> bool {
    if address.is_loopback() {
        return allow_loopback;
    }
    !(address.is_unspecified()
        || address.is_link_local()
        || address.is_multicast()
        || address.is_broadcast())
}

fn is_valid_v6(address: Ipv6Addr, allow_loopback: bool) -> bool {
    if address.is_loopback() {
        return allow_loopback;
    }
    let segments = address.segments();
    let is_link_local = segments[0] & 0xffc0 == 0xfe80;
    let is_mapped = segments[..5] == [0; 5] && segments[5] == 0xffff;
    let is_compatible = segments[..6] == [0; 6];
    !(address.is_unspecified()
        || is_link_local
        || address.is_multicast()
        || is_mapped
        || is_compatible)
}

/// Tailscale's ranges: the RFC 6598 shared address space and its IPv6 /48. An address there is a tailnet
/// address whatever interface holds it.
pub(crate) fn is_tailnet(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => v4.octets()[0] == 100 && v4.octets()[1] & 0xc0 == 64,
        IpAddr::V6(v6) => v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// An address of a local network: private IPv4 (RFC 1918), or unique local IPv6 outside Tailscale's /48. One
/// rule for the datagram size of an address (§3.8), for what a version 2 address list may name, and for which
/// of a host's addresses a viewer may try through a router: the viewer core asks this same function, so the
/// two cannot drift.
pub fn is_local_network(address: IpAddr) -> bool {
    !is_tailnet(address)
        && match address {
            IpAddr::V4(v4) => v4.is_private(),
            IpAddr::V6(v6) => v6.segments()[0] & 0xfe00 == 0xfc00,
        }
}

/// §3.8 datagram size: 1400 for private IPv4 and unique local IPv6 outside Tailscale's /48, else 1200.
pub(crate) fn datagram_size_for(address: IpAddr) -> u16 {
    if is_local_network(address) {
        DATAGRAM_LAN
    } else {
        DATAGRAM_DEFAULT
    }
}

/// The connection address of an ICE candidate line of type `host` when it is an IP literal (§3.9).
pub fn host_candidate_address(candidate: &str) -> Option<IpAddr> {
    let line = candidate.trim();
    let line = line.strip_prefix("a=").unwrap_or(line);
    let rest = line.strip_prefix("candidate:")?;
    let fields: Vec<&str> = rest.split_ascii_whitespace().collect();
    // foundation component transport priority address port "typ" type ...
    if fields.len() < 8 || fields[6] != "typ" || fields[7] != "host" {
        return None;
    }
    fields[5].parse::<u16>().ok()?;
    fields[4].parse::<IpAddr>().ok()
}

/// Whether an address is assigned to an interface that is up (§3.9 step 4).
pub(crate) trait Interfaces: Send + Sync {
    fn is_assigned(&self, address: IpAddr) -> bool;
}

pub(crate) struct SystemInterfaces;

impl Interfaces for SystemInterfaces {
    fn is_assigned(&self, address: IpAddr) -> bool {
        platform::is_assigned(address)
    }
}

#[cfg(unix)]
mod platform {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    pub(super) fn is_assigned(address: IpAddr) -> bool {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        // SAFETY: getifaddrs fills `head` with a list that freeifaddrs releases below.
        if unsafe { libc::getifaddrs(&mut head) } != 0 {
            return false;
        }
        let mut found = false;
        let mut cursor = head;
        while !cursor.is_null() && !found {
            // SAFETY: cursor walks the list returned by getifaddrs until its null terminator.
            let entry = unsafe { &*cursor };
            let is_up = entry.ifa_flags & libc::IFF_UP as libc::c_uint != 0;
            found = is_up && address_of(entry.ifa_addr) == Some(address);
            cursor = entry.ifa_next;
        }
        // SAFETY: head came from a successful getifaddrs call and is released once.
        unsafe { libc::freeifaddrs(head) };
        found
    }

    fn address_of(sockaddr: *const libc::sockaddr) -> Option<IpAddr> {
        if sockaddr.is_null() {
            return None;
        }
        // SAFETY: the family field is valid for every sockaddr getifaddrs returns.
        let family = libc::c_int::from(unsafe { (*sockaddr).sa_family });
        match family {
            libc::AF_INET => {
                // SAFETY: AF_INET entries are sockaddr_in.
                let v4 = unsafe { &*(sockaddr as *const libc::sockaddr_in) };
                Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(v4.sin_addr.s_addr))))
            }
            libc::AF_INET6 => {
                // SAFETY: AF_INET6 entries are sockaddr_in6.
                let v6 = unsafe { &*(sockaddr as *const libc::sockaddr_in6) };
                Some(IpAddr::V6(Ipv6Addr::from(v6.sin6_addr.s6_addr)))
            }
            _ => None,
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR, SOCKADDR_IN, SOCKADDR_IN6,
    };

    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    const NO_ERROR: u32 = 0;

    pub(super) fn is_assigned(address: IpAddr) -> bool {
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut size: u32 = 16 * 1024;
        for _ in 0..4 {
            // u64 elements keep the buffer aligned for IP_ADAPTER_ADDRESSES_LH.
            let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
            let first = buffer.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
            // SAFETY: the buffer holds `size` bytes and outlives every pointer read below.
            let status = unsafe {
                GetAdaptersAddresses(AF_UNSPEC as u32, flags, std::ptr::null(), first, &mut size)
            };
            match status {
                NO_ERROR => return scan(first, address),
                ERROR_BUFFER_OVERFLOW => continue,
                _ => return false,
            }
        }
        false
    }

    fn scan(first: *const IP_ADAPTER_ADDRESSES_LH, address: IpAddr) -> bool {
        let mut adapter = first;
        while !adapter.is_null() {
            // SAFETY: GetAdaptersAddresses returned a linked list inside the caller's buffer.
            let entry = unsafe { &*adapter };
            if entry.OperStatus == IfOperStatusUp {
                let mut unicast = entry.FirstUnicastAddress;
                while !unicast.is_null() {
                    // SAFETY: as above; unicast entries live in the same buffer.
                    let item = unsafe { &*unicast };
                    if address_of(item.Address.lpSockaddr) == Some(address) {
                        return true;
                    }
                    unicast = item.Next;
                }
            }
            adapter = entry.Next;
        }
        false
    }

    fn address_of(sockaddr: *const SOCKADDR) -> Option<IpAddr> {
        if sockaddr.is_null() {
            return None;
        }
        // SAFETY: sa_family is valid for every socket address the list holds.
        let family = unsafe { (*sockaddr).sa_family };
        if family == AF_INET {
            // SAFETY: AF_INET entries are SOCKADDR_IN.
            let v4 = unsafe { &*(sockaddr as *const SOCKADDR_IN) };
            // SAFETY: S_un is a union of views of the same four bytes.
            let raw = unsafe { v4.sin_addr.S_un.S_addr };
            Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(raw))))
        } else if family == AF_INET6 {
            // SAFETY: AF_INET6 entries are SOCKADDR_IN6.
            let v6 = unsafe { &*(sockaddr as *const SOCKADDR_IN6) };
            // SAFETY: the union holds the same sixteen bytes in every view.
            let bytes = unsafe { v6.sin6_addr.u.Byte };
            Some(IpAddr::V6(Ipv6Addr::from(bytes)))
        } else {
            None
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn v4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(a, b, c, d))
    }

    pub(crate) fn v6(segments: [u16; 8]) -> IpAddr {
        IpAddr::V6(Ipv6Addr::from(segments))
    }

    #[test]
    fn target_class_rules_follow_section_3_8() {
        assert!(is_valid_target(v4(192, 0, 2, 7), false));
        assert!(is_valid_target(v4(10, 1, 2, 3), false));
        assert!(is_valid_target(
            v6([0x2001, 0xdb8, 0, 0, 0, 0, 0, 1]),
            false
        ));
        assert!(!is_valid_target(v4(0, 0, 0, 0), false));
        assert!(!is_valid_target(v4(127, 0, 0, 1), false));
        assert!(is_valid_target(v4(127, 0, 0, 1), true));
        assert!(!is_valid_target(v4(169, 254, 1, 1), false));
        assert!(!is_valid_target(v4(224, 0, 0, 251), false));
        assert!(!is_valid_target(v4(255, 255, 255, 255), false));
        assert!(!is_valid_target(v6([0; 8]), false));
        assert!(!is_valid_target(v6([0, 0, 0, 0, 0, 0, 0, 1]), false));
        assert!(is_valid_target(v6([0, 0, 0, 0, 0, 0, 0, 1]), true));
        assert!(!is_valid_target(v6([0xfe80, 0, 0, 0, 0, 0, 0, 1]), false));
        assert!(!is_valid_target(v6([0xfebf, 0, 0, 0, 0, 0, 0, 1]), false));
        assert!(!is_valid_target(v6([0xff02, 0, 0, 0, 0, 0, 0, 1]), false));
        assert!(!is_valid_target(
            v6([0, 0, 0, 0, 0, 0xffff, 0xc000, 0x0207]),
            false
        ));
        assert!(!is_valid_target(
            v6([0, 0, 0, 0, 0, 0, 0xc000, 0x0207]),
            false
        ));
    }

    /// What a list may name on a wired or Wi-Fi interface, and what a viewer may try through a router: private
    /// IPv4 and unique-local IPv6, and nothing beside them.
    #[test]
    fn only_private_ipv4_and_unique_local_ipv6_are_of_a_local_network() {
        let local = [
            v4(10, 0, 0, 1),
            v4(10, 255, 255, 254),
            v4(172, 16, 0, 1),
            v4(172, 31, 255, 254),
            v4(192, 168, 0, 1),
            v4(192, 168, 255, 254),
            v6([0xfc00, 0, 0, 0, 0, 0, 0, 1]),
            v6([0xfd12, 0x3456, 0x789a, 1, 0, 0, 0, 1]),
            v6([0xfdff, 0xffff, 0xffff, 0xffff, 0, 0, 0, 1]),
            // Beside Tailscale's /48, not in it.
            v6([0xfd7a, 0x115c, 0xa1e1, 0, 0, 0, 0, 1]),
        ];
        for (row, address) in local.into_iter().enumerate() {
            assert!(is_local_network(address), "row {row}");
        }
        let other = [
            ("below 172.16/12", v4(172, 15, 255, 254)),
            ("above 172.16/12", v4(172, 32, 0, 1)),
            ("beside 192.168/16", v4(192, 169, 0, 1)),
            ("beside 10/8", v4(11, 0, 0, 1)),
            ("carrier-grade, Tailscale's", v4(100, 64, 0, 1)),
            ("carrier-grade, its end", v4(100, 127, 255, 254)),
            ("link-local", v4(169, 254, 1, 1)),
            ("loopback", v4(127, 0, 0, 1)),
            ("unspecified", v4(0, 0, 0, 0)),
            ("multicast", v4(224, 0, 0, 251)),
            ("broadcast", v4(255, 255, 255, 255)),
            ("public", v4(198, 51, 100, 1)),
            ("public IPv6", v6([0x2001, 0xdb8, 0, 0, 0, 0, 0, 1])),
            ("link-local IPv6", v6([0xfe80, 0, 0, 0, 0, 0, 0, 1])),
            (
                "site-local IPv6, long retired",
                v6([0xfec0, 0, 0, 0, 0, 0, 0, 1]),
            ),
            ("loopback IPv6", v6([0, 0, 0, 0, 0, 0, 0, 1])),
            ("unspecified IPv6", v6([0; 8])),
            ("multicast IPv6", v6([0xff02, 0, 0, 0, 0, 0, 0, 1])),
            (
                "Tailscale's IPv6",
                v6([0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 1]),
            ),
            (
                "a private IPv4 address mapped into IPv6",
                v6([0, 0, 0, 0, 0, 0xffff, 0x0a00, 1]),
            ),
        ];
        for (what, address) in other {
            assert!(!is_local_network(address), "{what}");
        }
    }

    #[test]
    fn datagram_size_is_1400_only_for_private_lan_addresses() {
        assert_eq!(datagram_size_for(v4(10, 0, 0, 1)), 1400);
        assert_eq!(datagram_size_for(v4(172, 16, 5, 4)), 1400);
        assert_eq!(datagram_size_for(v4(172, 31, 255, 1)), 1400);
        assert_eq!(datagram_size_for(v4(192, 168, 1, 20)), 1400);
        assert_eq!(datagram_size_for(v4(172, 32, 0, 1)), 1200);
        assert_eq!(
            datagram_size_for(v4(100, 64, 0, 1)),
            1200,
            "shared address range"
        );
        assert_eq!(datagram_size_for(v4(100, 127, 255, 254)), 1200);
        assert_eq!(datagram_size_for(v4(192, 0, 2, 1)), 1200);
        assert_eq!(
            datagram_size_for(v6([0xfd12, 0x3456, 0, 0, 0, 0, 0, 1])),
            1400
        );
        assert_eq!(datagram_size_for(v6([0xfc00, 1, 0, 0, 0, 0, 0, 1])), 1400);
        assert_eq!(
            datagram_size_for(v6([0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 1])),
            1200
        );
        assert_eq!(
            datagram_size_for(v6([0x2001, 0xdb8, 0, 0, 0, 0, 0, 1])),
            1200
        );
    }

    #[test]
    fn host_candidates_yield_only_host_type_ip_literals() {
        let line = "candidate:1 1 udp 2122260223 192.0.2.10 49152 typ host generation 0";
        assert_eq!(host_candidate_address(line), Some(v4(192, 0, 2, 10)));
        let prefixed = "a=candidate:1 1 udp 2122260223 2001:db8::5 49152 typ host";
        assert_eq!(
            host_candidate_address(prefixed),
            Some(v6([0x2001, 0xdb8, 0, 0, 0, 0, 0, 5]))
        );
        let tcp = "candidate:3 1 tcp 1518280447 192.0.2.10 9 typ host tcptype passive";
        assert_eq!(host_candidate_address(tcp), Some(v4(192, 0, 2, 10)));
        let mdns = "candidate:1 1 udp 2122260223 4f1c7a1e-0000-4000-8000-000000000000.local 49152 typ host";
        assert_eq!(host_candidate_address(mdns), None);
        let srflx = "candidate:2 1 udp 1686052607 198.51.100.4 49152 typ srflx raddr 192.0.2.10 rport 49152";
        assert_eq!(host_candidate_address(srflx), None);
        let relay = "candidate:4 1 udp 41885439 203.0.113.9 3478 typ relay raddr 0.0.0.0 rport 0";
        assert_eq!(host_candidate_address(relay), None);
        let zoned = format!(
            "candidate:1 1 udp 2122260223 {}::1%en0 49152 typ host",
            "fe80"
        );
        assert_eq!(host_candidate_address(&zoned), None);
        assert_eq!(
            host_candidate_address("candidate:1 1 udp 1 192.0.2.10 x typ host"),
            None
        );
        assert_eq!(
            host_candidate_address("candidate:1 1 udp 1 192.0.2.10 1 typ"),
            None
        );
        assert_eq!(host_candidate_address(""), None);
        assert_eq!(
            host_candidate_address("m=audio 9 UDP/TLS/RTP/SAVPF 111"),
            None
        );
    }

    #[test]
    fn loopback_is_assigned_to_an_up_interface() {
        let interfaces = SystemInterfaces;
        assert!(interfaces.is_assigned(v4(127, 0, 0, 1)));
        assert!(
            !interfaces.is_assigned(v4(192, 0, 2, 254)),
            "documentation address is never assigned"
        );
    }
}
