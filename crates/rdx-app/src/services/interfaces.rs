use rdx_viewer_core::facade::{InterfaceAddress, InterfaceClass, LocalInterface};
use std::collections::BTreeMap;
use std::net::IpAddr;
#[cfg(any(target_os = "macos", target_os = "linux", test))]
use std::time::Duration;

#[derive(Clone, Copy)]
pub(super) enum HardwarePort {
    Other,
    Ethernet,
    Ieee80211,
}

pub(super) struct Entry {
    pub key: String,
    pub index: u32,
    pub port: HardwarePort,
    pub is_tunnel: bool,
    pub is_up: bool,
    pub address: Option<InterfaceAddress>,
}

pub(super) fn grouped(entries: Vec<Entry>) -> Vec<LocalInterface> {
    let mut interfaces = BTreeMap::new();
    for entry in entries {
        let interface = interfaces
            .entry(entry.key)
            .or_insert_with(|| LocalInterface {
                index: entry.index,
                class: match entry.port {
                    HardwarePort::Other => InterfaceClass::Unknown,
                    HardwarePort::Ethernet => InterfaceClass::Wired,
                    HardwarePort::Ieee80211 => InterfaceClass::Wifi,
                },
                is_tunnel: entry.is_tunnel,
                is_up: entry.is_up,
                addresses: Vec::new(),
            });
        if let Some(address) = entry.address {
            interface.is_tunnel |= is_tailnet(address.address);
            interface.addresses.push(address);
        }
    }
    interfaces.into_values().collect()
}

fn is_tailnet(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            let [first, second, ..] = address.octets();
            first == 100 && (64..128).contains(&second)
        }
        IpAddr::V6(address) => address.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
pub(super) const ROUTE_BUDGET: Duration = Duration::from_millis(200);

#[cfg(any(target_os = "macos", target_os = "linux", test))]
pub(super) fn route_wait_remaining(elapsed: Duration) -> Option<Duration> {
    let left = ROUTE_BUDGET.checked_sub(elapsed)?;
    (left >= Duration::from_millis(10)).then_some(left)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    fn entry(key: &str, address: Option<(&str, u8)>) -> Entry {
        Entry {
            key: key.to_owned(),
            index: 11,
            port: HardwarePort::Other,
            is_tunnel: false,
            is_up: true,
            address: address.map(|(address, prefix_len)| InterfaceAddress {
                address: address.parse().unwrap(),
                prefix_len,
            }),
        }
    }

    #[test]
    fn an_interface_is_wired_or_wifi_only_when_the_system_names_its_port_so() {
        for (port, class) in [
            (HardwarePort::Ethernet, InterfaceClass::Wired),
            (HardwarePort::Ieee80211, InterfaceClass::Wifi),
            (HardwarePort::Other, InterfaceClass::Unknown),
        ] {
            let mut observed = entry("card", Some(("192.0.2.10", 24)));
            observed.port = port;
            let interfaces = grouped(vec![observed]);
            assert_eq!(interfaces[0].class, class);
            assert_eq!(interfaces[0].index, 11);
            assert!(!interfaces[0].is_tunnel);
        }
    }

    #[test]
    fn a_tunnel_is_known_by_its_kind_or_a_tailnet_address() {
        let mut tunnel = entry("tunnel", None);
        tunnel.is_tunnel = true;
        assert!(grouped(vec![tunnel])[0].is_tunnel);
        let rows: [(IpAddr, bool); 6] = [
            (Ipv4Addr::new(100, 64, 0, 9).into(), true),
            (Ipv4Addr::new(100, 127, 255, 1).into(), true),
            (
                Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 9).into(),
                true,
            ),
            (Ipv4Addr::new(100, 128, 0, 1).into(), false),
            (Ipv4Addr::new(100, 63, 255, 1).into(), false),
            ("2001:db8::1".parse().unwrap(), false),
        ];
        for (address, is_tunnel) in rows {
            let mut observed = entry("card", None);
            observed.address = Some(InterfaceAddress {
                address,
                prefix_len: 32,
            });
            assert_eq!(grouped(vec![observed])[0].is_tunnel, is_tunnel);
        }
    }

    #[test]
    fn an_interfaces_entries_become_one_interface_with_every_address() {
        let interfaces = grouped(vec![
            entry("card", None),
            entry("card", Some(("192.0.2.10", 24))),
            entry("card", Some(("2001:db8::10", 64))),
        ]);
        assert_eq!(interfaces.len(), 1);
        let addresses: Vec<_> = interfaces[0]
            .addresses
            .iter()
            .map(|address| (address.address, address.prefix_len))
            .collect();
        assert_eq!(
            addresses,
            [
                ("192.0.2.10".parse::<IpAddr>().unwrap(), 24),
                ("2001:db8::10".parse::<IpAddr>().unwrap(), 64),
            ]
        );
        let mut down = entry("card", None);
        down.is_up = false;
        assert!(!grouped(vec![down])[0].is_up);
    }

    #[test]
    fn a_route_lookup_keeps_one_deadline_and_at_least_ten_ms_for_a_read() {
        for (elapsed_us, remaining_us) in [
            (0, Some(200_000)),
            (125_000, Some(75_000)),
            (190_000, Some(10_000)),
            (190_001, None),
            (200_000, None),
            (250_000, None),
        ] {
            assert_eq!(
                route_wait_remaining(Duration::from_micros(elapsed_us)),
                remaining_us.map(Duration::from_micros)
            );
        }
    }
}
