#[cfg(target_os = "linux")]
use crate::Error;
#[cfg(target_os = "linux")]
use std::ptr;
use std::{collections::BTreeMap, net::Ipv4Addr};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LanInterface {
    #[allow(dead_code)]
    pub(crate) index: u32,
    pub(crate) address: Ipv4Addr,
}

#[derive(Clone, Copy)]
struct Observation {
    index: u32,
    address: Ipv4Addr,
    flags: u32,
}

fn eligible_interfaces(observations: impl IntoIterator<Item = Observation>) -> Vec<LanInterface> {
    let required = (libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_BROADCAST) as u32;
    let excluded = (libc::IFF_LOOPBACK | libc::IFF_POINTOPOINT) as u32;
    let mut addresses = BTreeMap::<Ipv4Addr, Option<u32>>::new();

    for observation in observations {
        let eligible = (observation.index != 0
            && observation.address.is_private()
            && observation.flags & required == required
            && observation.flags & excluded == 0)
            .then_some(observation.index);
        addresses
            .entry(observation.address)
            .and_modify(|index| *index = None)
            .or_insert(eligible);
    }

    addresses
        .into_iter()
        .filter_map(|(address, index)| index.map(|index| LanInterface { index, address }))
        .collect()
}

#[cfg(target_os = "linux")]
pub(crate) fn local_interfaces() -> Result<Vec<LanInterface>, Error> {
    let mut raw = ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut raw) } != 0 {
        return Err(Error::Io);
    }
    struct Interfaces(*mut libc::ifaddrs);
    impl Drop for Interfaces {
        fn drop(&mut self) {
            unsafe { libc::freeifaddrs(self.0) };
        }
    }
    let interfaces = Interfaces(raw);
    let mut observations = Vec::new();
    let mut current = interfaces.0;
    while !current.is_null() {
        let interface = unsafe { &*current };
        if !interface.ifa_addr.is_null()
            && unsafe { (*interface.ifa_addr).sa_family } as i32 == libc::AF_INET
        {
            let address = unsafe { &*interface.ifa_addr.cast::<libc::sockaddr_in>() };
            observations.push(Observation {
                index: if interface.ifa_name.is_null() {
                    0
                } else {
                    unsafe { libc::if_nametoindex(interface.ifa_name) }
                },
                address: Ipv4Addr::from(address.sin_addr.s_addr.to_ne_bytes()),
                flags: interface.ifa_flags,
            });
        }
        current = interface.ifa_next;
    }
    Ok(eligible_interfaces(observations))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(index: u32, address: [u8; 4], flags: u32) -> Observation {
        Observation {
            index,
            address: Ipv4Addr::from(address),
            flags,
        }
    }

    #[test]
    fn only_unique_running_broadcast_private_addresses_keep_their_interface_index() {
        let eligible = (libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_BROADCAST) as u32;
        let interfaces = eligible_interfaces([
            sample(7, [10, 4, 0, 8], eligible),
            sample(12, [192, 168, 5, 9], eligible),
            sample(8, [172, 16, 0, 2], eligible),
            sample(9, [172, 16, 0, 2], eligible),
            sample(4, [10, 4, 0, 9], eligible & !(libc::IFF_UP as u32)),
            sample(4, [10, 4, 0, 10], eligible & !(libc::IFF_RUNNING as u32)),
            sample(4, [10, 4, 0, 11], eligible & !(libc::IFF_BROADCAST as u32)),
            sample(4, [10, 4, 0, 12], eligible | libc::IFF_LOOPBACK as u32),
            sample(4, [10, 4, 0, 13], eligible | libc::IFF_POINTOPOINT as u32),
            sample(0, [10, 4, 0, 14], eligible),
            sample(4, [192, 0, 2, 1], eligible),
        ]);
        assert_eq!(
            interfaces,
            [
                LanInterface {
                    index: 7,
                    address: Ipv4Addr::new(10, 4, 0, 8),
                },
                LanInterface {
                    index: 12,
                    address: Ipv4Addr::new(192, 168, 5, 9),
                },
            ]
        );
    }

    #[test]
    fn duplicate_address_is_rejected_even_if_one_observation_is_ineligible() {
        let eligible = (libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_BROADCAST) as u32;
        assert!(eligible_interfaces([
            sample(7, [10, 4, 0, 8], eligible),
            sample(7, [10, 4, 0, 8], eligible & !(libc::IFF_UP as u32)),
        ])
        .is_empty());
    }
}
