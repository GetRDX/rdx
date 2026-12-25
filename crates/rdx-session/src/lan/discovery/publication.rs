//! Publication naming shared by the Avahi and Windows DNS-SD publishers. Only owned, scoped,
//! private IPv4 listener endpoints and a well-formed public key digest are ever announced.
use super::Publication;
use std::net::{IpAddr, Ipv4Addr};

pub(super) const MAX_ENDPOINTS: usize = 8;

type Result<T> = std::result::Result<T, ()>;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Endpoint {
    pub(super) interface: u32,
    pub(super) address: Ipv4Addr,
    pub(super) port: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Desired {
    pub(super) endpoints: Vec<Endpoint>,
    pub(super) hint: String,
}

impl Desired {
    pub(super) fn parse(command: &Publication, interfaces: &[(u32, Ipv4Addr)]) -> Result<Self> {
        if command.endpoints.is_empty() {
            return Ok(Self {
                endpoints: Vec::new(),
                hint: String::new(),
            });
        }
        if command.endpoints.len() > MAX_ENDPOINTS
            || command.key_hint.len() != 64
            || !command
                .key_hint
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(());
        }
        let mut endpoints = Vec::new();
        for route in &command.endpoints {
            let IpAddr::V4(address) = route.ip() else {
                return Err(());
            };
            if !address.is_private() || route.port() != crate::PUBLIC_PORT {
                return Err(());
            }
            let mut matches = interfaces
                .iter()
                .filter(|(_, local)| *local == address)
                .map(|(index, _)| *index);
            let Some(index) = matches.next() else {
                return Err(());
            };
            if matches.next().is_some() {
                return Err(());
            }
            endpoints.push(Endpoint {
                interface: index,
                address,
                port: route.port(),
            });
        }
        endpoints.sort();
        endpoints.dedup();
        Ok(Self {
            endpoints,
            hint: command.key_hint.clone(),
        })
    }
}

pub(super) fn service_name(endpoint: &Endpoint, hint: &str) -> String {
    let octets = endpoint.address.octets();
    format!(
        "RDX-{}-{:02x}{:02x}{:02x}{:02x}",
        &hint[..16],
        octets[0],
        octets[1],
        octets[2],
        octets[3]
    )
}

/// A single DNS host label (RFC 1123) that can be announced as `<label>.local`.
#[cfg(any(windows, test))]
pub(super) fn host_label(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::SocketAddr, sync::mpsc};

    fn command(routes: &[SocketAddr], key_hint: &str) -> Publication {
        let (done, _) = mpsc::sync_channel(1);
        Publication {
            endpoints: routes.to_vec(),
            key_hint: key_hint.into(),
            done,
        }
    }

    #[test]
    fn accepts_only_owned_scoped_ipv4_endpoints_and_public_hint() {
        let hint = "a".repeat(64);
        let interfaces = [(7, Ipv4Addr::new(10, 23, 4, 8))];
        let route = SocketAddr::new(interfaces[0].1.into(), crate::PUBLIC_PORT);
        let desired = Desired::parse(&command(&[route, route], &hint), &interfaces).unwrap();
        assert_eq!(desired.endpoints.len(), 1);
        assert_eq!(desired.endpoints[0].interface, 7);
        assert_eq!(
            service_name(&desired.endpoints[0], &hint),
            "RDX-aaaaaaaaaaaaaaaa-0a170408"
        );
        for route in [
            SocketAddr::new(Ipv4Addr::new(10, 23, 4, 9).into(), crate::PUBLIC_PORT),
            "192.0.2.1:49379".parse().unwrap(),
            SocketAddr::new(interfaces[0].1.into(), crate::PUBLIC_PORT + 1),
        ] {
            assert!(Desired::parse(&command(&[route], &hint), &interfaces).is_err());
        }
        assert!(Desired::parse(
            &command(&["[::1]:49379".parse().unwrap()], &hint),
            &interfaces
        )
        .is_err());
        assert!(Desired::parse(&command(&[route], "short"), &interfaces).is_err());
        assert!(Desired::parse(&command(&[route], &"Z".repeat(64)), &interfaces).is_err());
        assert!(
            Desired::parse(&command(&[route], &hint), &[interfaces[0], interfaces[0]]).is_err()
        );
        assert!(Desired::parse(&command(&[route; MAX_ENDPOINTS + 1], &hint), &interfaces).is_err());
    }

    #[test]
    fn withdrawal_requires_no_interface_or_hint() {
        let desired = Desired::parse(&command(&[], ""), &[]).unwrap();
        assert!(desired.endpoints.is_empty());
    }

    #[test]
    fn announced_host_names_are_single_dns_labels() {
        for name in ["desk", "DESK-01", "a", &"a".repeat(63)] {
            assert!(host_label(name), "{name}");
        }
        for name in [
            "",
            "-desk",
            "desk-",
            "desk.local",
            "desk 1",
            "déšk",
            &"a".repeat(64),
        ] {
            assert!(!host_label(name), "{name}");
        }
    }
}
