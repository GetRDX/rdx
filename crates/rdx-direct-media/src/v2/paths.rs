//! DM_PATHS (the standalone Direct session design, "Media path without ICE"): the one codec and the one set of
//! rules both ends hold a list to. The host builds its list through them and the viewer reads the host's through
//! them, so a list either end would not have made is a list neither end takes.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use super::{
    PathClass, PathEntry, PathsError, DM_PATHS_ENTRY_LEN, DM_PATHS_HEADER_LEN,
    DM_PATHS_MAX_ENTRIES, DM_VERSION_2, KIND_DM_PATHS,
};
use crate::addr::{datagram_size_for, is_local_network, is_tailnet, is_valid_target};

const PREFIX: [u8; 6] = *b"RDXI\x01\x87";
const _: () = assert!(PREFIX[5] == KIND_DM_PATHS);
/// A full list is exactly the longest DM message every dm_version keeps to (§3.2).
const _: () = assert!(
    DM_PATHS_HEADER_LEN + DM_PATHS_ENTRY_LEN * DM_PATHS_MAX_ENTRIES == crate::consts::DM_MAX_LEN
);

/// The class rules for one entry. A tailnet address is class Tailscale and nothing else is, which is how the
/// host's own classification reads its interfaces; every other class holds an address of a local network. So
/// a list never names a global address, and the most a host can make a viewer probe is private, unique-local
/// and tailnet addresses. Loopback passes, under any class, only for harnesses.
fn is_allowed(entry: &PathEntry, allow_loopback: bool) -> bool {
    if !is_valid_target(entry.address, allow_loopback) {
        return false;
    }
    if entry.address.is_loopback() {
        return true;
    }
    match entry.class {
        PathClass::Tailscale => is_tailnet(entry.address),
        PathClass::Wired | PathClass::Wifi | PathClass::Other => is_local_network(entry.address),
    }
}

/// What makes a list one both ends take: one to six entries, ascending by cost, no address twice, and every
/// entry within the class rules.
fn check(entries: &[PathEntry], allow_loopback: bool) -> Result<(), PathsError> {
    if entries.is_empty() || entries.len() > DM_PATHS_MAX_ENTRIES {
        return Err(PathsError::Count);
    }
    for (index, entry) in entries.iter().enumerate() {
        if !is_allowed(entry, allow_loopback) {
            return Err(PathsError::Address);
        }
        if entries[..index]
            .iter()
            .any(|earlier| earlier.address == entry.address)
        {
            return Err(PathsError::Repeated);
        }
        if index > 0 && entries[index - 1].class.cost() > entry.class.cost() {
            return Err(PathsError::Order);
        }
    }
    Ok(())
}

/// The DM_PATHS bytes for `entries`, or why they make no list.
pub(crate) fn encode(entries: &[PathEntry], allow_loopback: bool) -> Result<Vec<u8>, PathsError> {
    check(entries, allow_loopback)?;
    let mut out = Vec::with_capacity(DM_PATHS_HEADER_LEN + DM_PATHS_ENTRY_LEN * entries.len());
    out.extend_from_slice(&PREFIX);
    out.push(DM_VERSION_2);
    // Byte 7, the offer id (a list belongs to the session, not to an attempt), the count and the reserved byte.
    out.extend_from_slice(&[0, 0, 0, 0, 0, entries.len() as u8, 0]);
    for entry in entries {
        let mut address = [0u8; 16];
        let family = match entry.address {
            IpAddr::V4(v4) => {
                address[..4].copy_from_slice(&v4.octets());
                4
            }
            IpAddr::V6(v6) => {
                address = v6.octets();
                6
            }
        };
        out.extend_from_slice(&[family, entry.class.code(), entry.class.cost()]);
        out.extend_from_slice(&address);
    }
    Ok(out)
}

/// The entries of a DM_PATHS exactly as received, or why it is refused. Everything is checked: the prefix, the
/// length against the count, the reserved bytes, each family, class and cost, and then the rules of [`check`].
pub(crate) fn decode(bytes: &[u8], allow_loopback: bool) -> Result<Vec<PathEntry>, PathsError> {
    if bytes.len() < DM_PATHS_HEADER_LEN || bytes[..6] != PREFIX || bytes[6] != DM_VERSION_2 {
        return Err(PathsError::Malformed);
    }
    if bytes[7..12].iter().any(|byte| *byte != 0) || bytes[13] != 0 {
        return Err(PathsError::Malformed);
    }
    let count = bytes[12] as usize;
    if count == 0 || count > DM_PATHS_MAX_ENTRIES {
        return Err(PathsError::Count);
    }
    if bytes.len() != DM_PATHS_HEADER_LEN + DM_PATHS_ENTRY_LEN * count {
        return Err(PathsError::Malformed);
    }
    let mut entries = Vec::with_capacity(count);
    let (raw_entries, _) = bytes[DM_PATHS_HEADER_LEN..].as_chunks::<DM_PATHS_ENTRY_LEN>();
    for raw in raw_entries {
        let class = PathClass::from_code(raw[1]).ok_or(PathsError::Malformed)?;
        if raw[2] != class.cost() {
            return Err(PathsError::Cost);
        }
        let address = match raw[0] {
            4 if raw[7..].iter().all(|byte| *byte == 0) => {
                IpAddr::V4(Ipv4Addr::new(raw[3], raw[4], raw[5], raw[6]))
            }
            6 => IpAddr::V6(Ipv6Addr::from(
                <[u8; 16]>::try_from(&raw[3..]).expect("sixteen bytes"),
            )),
            _ => return Err(PathsError::Malformed),
        };
        entries.push(PathEntry { class, address });
    }
    check(&entries, allow_loopback)?;
    Ok(entries)
}

/// The datagram size of an attempt on `address` (§3.8), under the cap its offer and answer agreed. Both ends
/// compute it from the host's address, so a HELLO has exactly the size its listener expects.
pub(crate) fn datagram_size_on(address: IpAddr, cap: u16) -> u16 {
    datagram_size_for(address).min(cap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::addr::tests::{v4, v6};

    fn entry(class: PathClass, address: IpAddr) -> PathEntry {
        PathEntry { class, address }
    }

    fn wired() -> PathEntry {
        entry(PathClass::Wired, v4(10, 0, 2, 10))
    }

    fn wifi() -> PathEntry {
        entry(PathClass::Wifi, v6([0xfd12, 0x3456, 0, 0, 0, 0, 0, 7]))
    }

    fn tailnet() -> PathEntry {
        entry(PathClass::Tailscale, v4(100, 64, 0, 9))
    }

    /// The layout of the design's table, byte for byte: nothing else pins it, and the host of one build must be
    /// read by the viewer of another.
    #[test]
    fn the_layout_is_the_designs() {
        let bytes = encode(&[wired(), wifi(), tailnet()], false).expect("a list");
        assert_eq!(bytes.len(), 14 + 19 * 3);
        assert_eq!(
            &bytes[..14],
            b"RDXI\x01\x87\x02\x00\x00\x00\x00\x00\x03\x00"
        );
        assert_eq!(&bytes[14..21], &[4, 1, 0, 10, 0, 2, 10]);
        assert!(bytes[21..33].iter().all(|byte| *byte == 0));
        assert_eq!(&bytes[33..36], &[6, 2, 10]);
        assert_eq!(&bytes[36..42], &[0xfd, 0x12, 0x34, 0x56, 0, 0]);
        assert_eq!(bytes[51], 7);
        assert_eq!(&bytes[52..59], &[4, 3, 50, 100, 64, 0, 9]);
        assert_eq!(
            decode(&bytes, false).expect("the list back"),
            vec![wired(), wifi(), tailnet()]
        );
    }

    /// Every way a list can be wrong is refused by the one decoder the viewer uses, and by the one encoder the
    /// host uses where the entries themselves are wrong. Each case alters one thing of a list that is taken.
    #[test]
    fn a_list_outside_the_rules_is_refused_both_ways() {
        let good = [wired(), wifi(), tailnet()];
        assert!(encode(&good, false).is_ok());
        let seven: Vec<PathEntry> = (1..=7)
            .map(|last| entry(PathClass::Wired, v4(10, 0, 2, last)))
            .collect();
        let entries: [(&str, Vec<PathEntry>, PathsError); 9] = [
            ("no entry", Vec::new(), PathsError::Count),
            ("seven entries", seven, PathsError::Count),
            (
                "an address twice",
                vec![wired(), entry(PathClass::Wifi, wired().address)],
                PathsError::Repeated,
            ),
            (
                "a costlier entry first",
                vec![tailnet(), wired()],
                PathsError::Order,
            ),
            (
                "a global address",
                vec![entry(PathClass::Wired, v4(192, 0, 2, 10))],
                PathsError::Address,
            ),
            (
                "a global IPv6 address",
                vec![entry(
                    PathClass::Other,
                    v6([0x2001, 0xdb8, 0, 0, 0, 0, 0, 1]),
                )],
                PathsError::Address,
            ),
            (
                "a tailnet address under a LAN class",
                vec![entry(PathClass::Wifi, tailnet().address)],
                PathsError::Address,
            ),
            (
                "a LAN address under the Tailscale class",
                vec![entry(PathClass::Tailscale, wired().address)],
                PathsError::Address,
            ),
            (
                "loopback outside a harness",
                vec![entry(PathClass::Other, v4(127, 0, 0, 1))],
                PathsError::Address,
            ),
        ];
        for (what, list, error) in entries {
            assert_eq!(encode(&list, false), Err(error), "{what}");
        }
        assert!(
            encode(&[entry(PathClass::Wired, v4(127, 0, 0, 1))], true).is_ok(),
            "a harness lists loopback"
        );

        let bytes = encode(&good, false).expect("a list");
        let altered = |change: &dyn Fn(&mut Vec<u8>)| {
            let mut copy = bytes.clone();
            change(&mut copy);
            decode(&copy, false)
        };
        let malformed = Err(PathsError::Malformed);
        assert_eq!(altered(&|b| b[6] = 1), malformed, "dm_version 1");
        assert_eq!(altered(&|b| b[5] = 0x85), malformed, "another kind");
        assert_eq!(altered(&|b| b[7] = 1), malformed, "byte 7");
        assert_eq!(altered(&|b| b[11] = 1), malformed, "an offer id");
        assert_eq!(altered(&|b| b[13] = 1), malformed, "the reserved byte");
        assert_eq!(altered(&|b| b.truncate(70)), malformed, "a short list");
        assert_eq!(altered(&|b| b.push(0)), malformed, "a trailing byte");
        assert_eq!(altered(&|b| b[12] = 2), malformed, "a count below");
        assert_eq!(altered(&|b| b[12] = 4), malformed, "a count above");
        assert_eq!(altered(&|b| b[12] = 0), Err(PathsError::Count));
        assert_eq!(altered(&|b| b[12] = 7), Err(PathsError::Count));
        assert_eq!(altered(&|b| b[14] = 5), malformed, "a family");
        assert_eq!(altered(&|b| b[15] = 9), malformed, "a class");
        assert_eq!(altered(&|b| b[25] = 1), malformed, "an IPv4 tail");
        assert_eq!(
            altered(&|b| b[16] = 10),
            Err(PathsError::Cost),
            "a wired entry at the Wi-Fi cost"
        );
        assert_eq!(
            altered(&|b| b[52 + 3..52 + 7].copy_from_slice(&[10, 0, 2, 10])),
            Err(PathsError::Address),
            "a LAN address as the tailnet entry"
        );
        assert_eq!(
            altered(&|b| {
                b[52..55].copy_from_slice(&[4, 1, 0]);
                b[55..59].copy_from_slice(&[10, 0, 2, 11]);
            }),
            Err(PathsError::Order)
        );
        assert_eq!(
            altered(&|b| {
                b[52..55].copy_from_slice(&[4, 2, 10]);
                b[55..59].copy_from_slice(&[10, 0, 2, 10]);
            }),
            Err(PathsError::Repeated)
        );
    }

    #[test]
    fn the_datagram_size_follows_the_address_under_the_cap() {
        assert_eq!(datagram_size_on(wired().address, 1400), 1400);
        assert_eq!(datagram_size_on(wifi().address, 1400), 1400);
        assert_eq!(datagram_size_on(tailnet().address, 1400), 1200);
        assert_eq!(datagram_size_on(wired().address, 1200), 1200);
        let tailnet_six = v6([0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 9]);
        assert!(is_tailnet(tailnet_six));
        assert_eq!(datagram_size_on(tailnet_six, 1400), 1200);
        assert!(!is_tailnet(v4(100, 128, 0, 1)), "past the shared range");
        assert!(is_tailnet(v4(100, 127, 255, 254)));
    }
}
