//! The class rule of `native/webrtc/rdx_interface_class.h` over a hardware port and an
//! address, as plain Rust for the hosts that have no native copy of it: a Windows host
//! (`windows_rule`) and a Linux host (`linux_rule`). Moved here from `windows_rule` unchanged
//! when the Linux host came (docs/direct.md §23.5); a Mac tests it against the native copy.

use rdx_direct_media::PathClass;
use std::net::IpAddr;

/// `RDX_HARDWARE_PORT_ETHERNET` and `RDX_HARDWARE_PORT_IEEE80211`.
pub(super) const PORT_ETHERNET: u8 = 1;
pub(super) const PORT_IEEE80211: u8 = 2;

/// Tailscale's ranges, as `rdx_interface_class.h` draws them: 100.64/10 and the unique local
/// /48 fd7a:115c:a1e0.
fn is_tailscale_range(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => {
            let [first, second, ..] = v4.octets();
            first == 100 && second & 0xc0 == 64
        }
        IpAddr::V6(v6) => v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// The class `rdx_interface_class.h` gives an address on a hardware port: the address decides
/// first, so an address in Tailscale's ranges is class Tailscale on any port.
pub(super) fn class(hardware_port: u8, address: IpAddr) -> Option<PathClass> {
    Some(if is_tailscale_range(address) {
        PathClass::Tailscale
    } else {
        match hardware_port {
            PORT_ETHERNET => PathClass::Wired,
            PORT_IEEE80211 => PathClass::Wifi,
            _ => PathClass::Other,
        }
    })
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// The rule a Windows host and a Linux host class an address by is the one a Mac's host
    /// shares with the media library (`rdx_interface_class.h`), on every port and across
    /// Tailscale's ranges. Where they differ, such a host would offer a list a Mac's host would
    /// not, and the tests of a list, which run on a Mac, would not show it.
    #[test]
    fn the_class_rule_is_the_shared_rule() {
        let v6 = |first: u16, second: u16, third: u16| {
            IpAddr::from([first, second, third, 0, 0, 0, 0, 0x10])
        };
        let addresses = [
            IpAddr::from([100, 63, 255, 10]),
            IpAddr::from([100, 64, 0, 10]),
            IpAddr::from([100, 127, 255, 10]),
            IpAddr::from([100, 128, 0, 10]),
            IpAddr::from([127, 0, 0, 1]),
            IpAddr::from([198, 51, 100, 20]),
            IpAddr::from([10, 0, 2, 10]),
            v6(0xfd7a, 0x115c, 0xa1e0),
            v6(0xfd7a, 0x115c, 0xa1e1),
            v6(0xfd7b, 0x115c, 0xa1e0),
            v6(0x7afd, 0x5c11, 0xe0a1),
            v6(0xfd00, 0x1234, 0),
            v6(0xfe80, 0, 0),
            "2001:db8::10".parse().unwrap(),
        ];
        for port in 0..=u8::MAX {
            for address in addresses {
                let shared = crate::direct_paths::shared_class(port, address);
                assert_eq!(class(port, address), shared, "port {port}");
            }
        }
    }
}
