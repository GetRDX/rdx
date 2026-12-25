//! What kind of address a device's address is, for the Addresses sheet: the core hands a row's
//! addresses as bare IP text, and the sheet names each by the network it belongs to.

use rdx_words::app_shell as words;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// The kind of an address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressKind {
    TailscaleV4,
    TailscaleV6,
    LocalV4,
    LocalV6,
    OtherV4,
    OtherV6,
    /// Text that is no IP address.
    Text,
}

impl AddressKind {
    /// The kind's name, as the sheet shows it.
    pub fn label(self) -> &'static str {
        match self {
            Self::TailscaleV4 => words::ADDRESS_TAILSCALE_V4,
            Self::TailscaleV6 => words::ADDRESS_TAILSCALE_V6,
            Self::LocalV4 => words::ADDRESS_LOCAL_V4,
            Self::LocalV6 => words::ADDRESS_LOCAL_V6,
            Self::OtherV4 => words::ADDRESS_OTHER_V4,
            Self::OtherV6 => words::ADDRESS_OTHER_V6,
            Self::Text => words::ADDRESS_TEXT,
        }
    }
}

/// The kind of `address`.
pub fn kind_of(address: &str) -> AddressKind {
    match address.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => kind_of_v4(ip),
        Ok(IpAddr::V6(ip)) => kind_of_v6(ip),
        Err(_) => AddressKind::Text,
    }
}

/// Tailscale's range is the 100.64/10 block, the same rule `rdx_session::PublicAddress` admits by
/// (`crates/rdx-session/src/target.rs`); this crate takes no dependency on that one for it.
fn kind_of_v4(ip: Ipv4Addr) -> AddressKind {
    let [first, second, ..] = ip.octets();
    if first == 100 && (64..=127).contains(&second) {
        AddressKind::TailscaleV4
    } else if ip.is_private() || ip.is_link_local() {
        AddressKind::LocalV4
    } else {
        AddressKind::OtherV4
    }
}

/// Tailscale's range is the 48 bits that start fd7a:115c:a1e0 (as `rdx_session::PublicAddress`
/// has it), which lie inside the unique-local block (the 7 bits that start fc), so it is told
/// apart first.
fn kind_of_v6(ip: Ipv6Addr) -> AddressKind {
    let segments = ip.segments();
    if segments[..3] == [0xfd7a, 0x115c, 0xa1e0] {
        AddressKind::TailscaleV6
    } else if ip.is_unique_local() || ip.is_unicast_link_local() {
        AddressKind::LocalV6
    } else {
        AddressKind::OtherV6
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(octets: [u8; 4]) -> String {
        Ipv4Addr::from(octets).to_string()
    }

    fn v6(segments: [u16; 8]) -> String {
        Ipv6Addr::from(segments).to_string()
    }

    /// Tailscale's IPv4 range is the 100.64/10 block: its first and last addresses are in it, and
    /// the addresses either side of it are not.
    #[test]
    fn tailscale_ipv4_is_the_shared_address_space_block_and_nothing_beside_it() {
        assert_eq!(kind_of(&v4([100, 64, 0, 1])), AddressKind::TailscaleV4);
        assert_eq!(kind_of(&v4([100, 127, 255, 254])), AddressKind::TailscaleV4);
        assert_eq!(kind_of(&v4([100, 63, 255, 255])), AddressKind::OtherV4);
        assert_eq!(kind_of(&v4([100, 128, 0, 1])), AddressKind::OtherV4);
    }

    /// The private blocks and the link-local one are the local network's, to their edges.
    #[test]
    fn the_local_network_ipv4_blocks_end_where_their_masks_do() {
        for octets in [
            [10, 0, 0, 1],
            [10, 255, 255, 254],
            [172, 16, 0, 1],
            [172, 31, 255, 254],
            [192, 168, 0, 1],
            [169, 254, 1, 1],
        ] {
            assert_eq!(kind_of(&v4(octets)), AddressKind::LocalV4, "{octets:?}");
        }
        for octets in [
            [172, 15, 255, 255],
            [172, 32, 0, 1],
            [192, 169, 0, 1],
            [169, 255, 0, 1],
            [192, 0, 2, 1],
        ] {
            assert_eq!(kind_of(&v4(octets)), AddressKind::OtherV4, "{octets:?}");
        }
    }

    /// Tailscale's IPv6 range is the 48 bits that start fd7a:115c:a1e0, which lie inside the unique-local block
    /// the local network uses: only the rest of that block, and the link-local block, are the
    /// local network's.
    #[test]
    fn tailscale_ipv6_is_carved_out_of_the_unique_local_block() {
        assert_eq!(
            kind_of(&v6([0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 1])),
            AddressKind::TailscaleV6
        );
        assert_eq!(
            kind_of(&v6([0xfd7a, 0x115c, 0xa1e1, 0, 0, 0, 0, 1])),
            AddressKind::LocalV6
        );
        assert_eq!(
            kind_of(&v6([0xfd00, 0, 0, 0, 0, 0, 0, 1])),
            AddressKind::LocalV6
        );
        assert_eq!(
            kind_of(&v6([0xfe80, 0, 0, 0, 0, 0, 0, 1])),
            AddressKind::LocalV6
        );
        assert_eq!(
            kind_of(&v6([0xfec0, 0, 0, 0, 0, 0, 0, 1])),
            AddressKind::OtherV6
        );
        assert_eq!(
            kind_of(&v6([0x2001, 0xdb8, 0, 0, 0, 0, 0, 1])),
            AddressKind::OtherV6
        );
    }

    /// A port, a bracket, a name or nothing is no address to classify.
    #[test]
    fn text_that_is_no_ip_address_is_an_address_and_no_more() {
        let with_port = format!("{}:49379", v4([192, 0, 2, 1]));
        for text in [&with_port, "studio", ""] {
            assert_eq!(kind_of(text), AddressKind::Text, "{text:?}");
        }
    }
}
