//! This computer's interfaces and their classes on macOS: SystemConfiguration's hardware ports
//! through `native/interface_addresses.m`, and the class rule the host shares with the media
//! library's network monitor (`native/webrtc/rdx_interface_class.h`).

use super::{Assigned, PORT_OTHER};
use rdx_direct_media::PathClass;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// The most addresses one read of the interfaces takes.
const MOST_ADDRESSES: usize = 64;

/// `rdx_host_interface_address` of `native/interface_addresses.h`.
#[repr(C)]
#[derive(Clone, Copy)]
struct NativeAddress {
    family: u8,
    hardware_port: u8,
    address: [u8; 16],
}

extern "C" {
    fn rdx_host_interface_addresses(out: *mut NativeAddress, capacity: usize) -> i32;
    fn rdx_host_interface_class(hardware_port: u8, family: u8, address: *const u8) -> u8;
}

impl NativeAddress {
    fn assigned(&self) -> Option<Assigned> {
        let address = match self.family {
            4 => {
                let [a, b, c, d, ..] = self.address;
                IpAddr::V4(Ipv4Addr::new(a, b, c, d))
            }
            6 => IpAddr::V6(Ipv6Addr::from(self.address)),
            _ => return None,
        };
        Some(Assigned {
            address,
            hardware_port: self.hardware_port,
        })
    }
}

/// The addresses of this computer's interfaces that are up, loopback left out. None when the
/// interfaces could not be read. This asks SystemConfiguration, so it is called away from a
/// loop that serves connections.
pub(crate) fn assigned() -> Option<Vec<Assigned>> {
    let empty = NativeAddress {
        family: 0,
        hardware_port: PORT_OTHER,
        address: [0; 16],
    };
    let mut native = [empty; MOST_ADDRESSES];
    // SAFETY: the buffer holds `native.len()` entries, and the call writes no more than that.
    let count = unsafe { rdx_host_interface_addresses(native.as_mut_ptr(), native.len()) };
    let count = usize::try_from(count).ok()?;
    let read = native.iter().take(count);
    Some(read.filter_map(NativeAddress::assigned).collect())
}

/// The class the rule this host shares with the media library's network monitor gives an
/// address on a hardware port (`rdx_interface_class.h`): the address decides first, so an
/// address in Tailscale's ranges is class Tailscale on any port.
pub(super) fn shared_class(hardware_port: u8, address: IpAddr) -> Option<PathClass> {
    let (family, bytes) = match address {
        IpAddr::V4(v4) => {
            let mut bytes = [0; 16];
            bytes[..4].copy_from_slice(&v4.octets());
            (4, bytes)
        }
        IpAddr::V6(v6) => (6, v6.octets()),
    };
    // SAFETY: `bytes` is sixteen readable bytes for the call.
    let class = unsafe { rdx_host_interface_class(hardware_port, family, bytes.as_ptr()) };
    PathClass::from_code(class)
}
