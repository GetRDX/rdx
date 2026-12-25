//! The mobile invitation `RDX://PAIR/1/<core>`, optionally followed by `/T/<segment>` with the
//! host's Tailscale route, and the code-free `RDX://HOST/1/<key>/T/<segment>` of a host's key
//! and Tailscale route alone: the strict parsers a client that scans a code uses, and the
//! canonical text a host draws. Both halves live here so that a phone's core reads exactly what
//! a host writes; `rdx-control` draws them and builds a pairing code from a host's private
//! invitation.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};
use zeroize::{Zeroize, Zeroizing};

use crate::PUBLIC_PORT;

const PREFIX: &[u8] = b"RDX://PAIR/1/";
const SEGMENT: &[u8] = b"/T/";
const BASE32: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
const SPKI_PREFIX: [u8; 12] = [0x30, 0x2a, 0x30, 5, 6, 3, 0x2b, 0x65, 0x70, 3, 0x21, 0];
/// The core's record after its address: the port, the key's 32 bytes, the pairing instance and
/// the code.
const CORE_TAIL: usize = 2 + 32 + 16 + 8;
const CORE_RECORD: usize = 17 + CORE_TAIL;
/// The longest label a segment carries.
const MAX_LABEL: usize = 24;
/// A segment's record: the address, the port, the label's length and the label.
const ROUTE_RECORD: usize = 17 + 2 + 1 + MAX_LABEL;
/// The longest canonical text: an IPv6 core and an IPv6 segment with the longest label.
pub const MAX_URI: usize =
    PREFIX.len() + text_length(CORE_RECORD) + SEGMENT.len() + text_length(ROUTE_RECORD);
const HOST_PREFIX: &[u8] = b"RDX://HOST/1/";
/// The key's 32 bytes after the SubjectPublicKeyInfo prefix every Ed25519 key shares.
const KEY_BYTES: usize = 32;
/// The longest code-free text: the key and an IPv6 segment with the longest label.
pub const MAX_HOST_URI: usize =
    HOST_PREFIX.len() + text_length(KEY_BYTES) + SEGMENT.len() + text_length(ROUTE_RECORD);

/// Where the host says it listens on Tailscale, and its short name there. Untrusted, like the
/// LAN address: a hint to dial, and a name only to display, never to resolve.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TailscaleRoute {
    address: SocketAddr,
    label: [u8; MAX_LABEL],
    label_length: u8,
}

impl TailscaleRoute {
    /// Refuses what `parse` refuses: an address outside Tailscale's ranges, a port other than
    /// RDX's, and a label that is empty, longer than 24 bytes, or not lowercase letters, digits
    /// and inner hyphens.
    pub fn new(address: SocketAddr, label: Option<&str>) -> io::Result<Self> {
        let mut route = Self {
            address,
            label: [0; MAX_LABEL],
            label_length: 0,
        };
        if let Some(label) = label.map(str::as_bytes) {
            if label.is_empty() || label.len() > MAX_LABEL {
                return Err(rejected());
            }
            route.label[..label.len()].copy_from_slice(label);
            route.label_length = label.len() as u8;
        }
        route.checked()
    }

    fn checked(self) -> io::Result<Self> {
        let label = &self.label[..usize::from(self.label_length)];
        let is_label = label
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
            && label.first() != Some(&b'-')
            && label.last() != Some(&b'-');
        if is_tailscale(self.address) && is_label {
            Ok(self)
        } else {
            Err(rejected())
        }
    }

    fn parse(text: &[u8]) -> io::Result<Self> {
        let mut record = [0u8; ROUTE_RECORD];
        let length = decode(text, &mut record)?;
        let (ip, offset) = read_ip(&record).ok_or_else(rejected)?;
        let label_length = usize::from(record[offset + 2]);
        if label_length > MAX_LABEL || length != offset + 3 + label_length {
            return Err(rejected());
        }
        let mut route = Self {
            address: SocketAddr::new(ip, u16::from_be_bytes([record[offset], record[offset + 1]])),
            label: [0; MAX_LABEL],
            label_length: record[offset + 2],
        };
        route.label[..label_length].copy_from_slice(&record[offset + 3..length]);
        route.checked()
    }

    /// Writes the segment's record and returns how many of its bytes are used.
    fn record(&self, record: &mut [u8; ROUTE_RECORD]) -> usize {
        let offset = write_ip(self.address.ip(), record);
        let label_length = usize::from(self.label_length);
        record[offset..offset + 2].copy_from_slice(&self.address.port().to_be_bytes());
        record[offset + 2] = self.label_length;
        record[offset + 3..offset + 3 + label_length].copy_from_slice(&self.label[..label_length]);
        offset + 3 + label_length
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// The host's short name on its tailnet, when it fits: for display only.
    pub fn label(&self) -> Option<&str> {
        std::str::from_utf8(&self.label[..usize::from(self.label_length)])
            .ok()
            .filter(|label| !label.is_empty())
    }
}

/// Untrusted connection hints and a secret code. Parsing does not authenticate a host.
pub struct QrInvitation {
    address: SocketAddr,
    host_key: [u8; 44],
    pairing_instance: [u8; 16],
    /// In a heap allocation of its own, cleared when dropped, so that moving an invitation moves
    /// a pointer and leaves no copy of the code behind.
    code: Box<Zeroizing<[u8; 8]>>,
    tailscale: Option<TailscaleRoute>,
}

impl QrInvitation {
    /// Refuses what `parse` refuses, so that every invitation's text parses back to it. The
    /// caller's `code` is copied into the invitation and this copy of it cleared.
    pub fn new(
        address: SocketAddr,
        host_key: [u8; 44],
        pairing_instance: [u8; 16],
        mut code: [u8; 8],
    ) -> io::Result<Self> {
        let mut held = Box::new(Zeroizing::new([0u8; 8]));
        held.copy_from_slice(&code);
        code.zeroize();
        Self::checked(address, host_key, pairing_instance, held)
    }

    fn checked(
        address: SocketAddr,
        host_key: [u8; 44],
        pairing_instance: [u8; 16],
        code: Box<Zeroizing<[u8; 8]>>,
    ) -> io::Result<Self> {
        let invitation = Self {
            address,
            host_key,
            pairing_instance,
            code,
            tailscale: None,
        };
        if !valid_address(invitation.address)
            || !validate_host_key(&invitation.host_key)
            || !invitation
                .code
                .iter()
                .all(|byte| b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ".contains(byte))
        {
            return Err(rejected());
        }
        Ok(invitation)
    }

    /// Reads a code with or without a Tailscale segment; one without reads as LAN-only.
    pub fn parse(input: &[u8]) -> io::Result<Self> {
        let body = input
            .strip_prefix(PREFIX)
            .filter(|_| input.len() <= MAX_URI)
            .ok_or_else(rejected)?;
        // Base32 has no `/`, so the core ends at the first one.
        let (core, segment) = match body.iter().position(|byte| *byte == b'/') {
            None => (body, None),
            Some(end) => (
                &body[..end],
                Some(body[end..].strip_prefix(SEGMENT).ok_or_else(rejected)?),
            ),
        };
        let mut invitation = Self::parse_core(core)?;
        invitation.tailscale = segment.map(TailscaleRoute::parse).transpose()?;
        Ok(invitation)
    }

    fn parse_core(text: &[u8]) -> io::Result<Self> {
        let mut record = Zeroizing::new([0u8; CORE_RECORD]);
        let length = decode(text, &mut record[..])?;
        let (ip, offset) = read_ip(&record[..]).ok_or_else(rejected)?;
        if length != offset + CORE_TAIL {
            return Err(rejected());
        }
        let address = SocketAddr::new(ip, u16::from_be_bytes([record[offset], record[offset + 1]]));
        let mut host_key = [0u8; 44];
        host_key[..12].copy_from_slice(&SPKI_PREFIX);
        host_key[12..].copy_from_slice(&record[offset + 2..offset + 34]);
        let mut pairing_instance = [0u8; 16];
        pairing_instance.copy_from_slice(&record[offset + 34..offset + 50]);
        let mut code = Box::new(Zeroizing::new([0u8; 8]));
        code.copy_from_slice(&record[offset + 50..offset + 58]);
        Self::checked(address, host_key, pairing_instance, code)
    }

    /// Adds the host's Tailscale route, which the canonical text then carries as its segment.
    pub fn with_tailscale(mut self, route: TailscaleRoute) -> Self {
        self.tailscale = Some(route);
        self
    }

    /// The host's Tailscale route, when the code has a segment: a hint to dial, not proof of who
    /// answers.
    pub fn tailscale(&self) -> Option<TailscaleRoute> {
        self.tailscale
    }

    /// Where the host says it listens: a hint to dial, not proof of who answers.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// The host's Ed25519 key in its 44-byte SubjectPublicKeyInfo form, which a client pins in
    /// TLS.
    pub fn host_key(&self) -> &[u8; 44] {
        &self.host_key
    }

    /// The pairing window the code belongs to, which a client compares before OPAQUE starts.
    pub fn pairing_instance(&self) -> &[u8; 16] {
        &self.pairing_instance
    }

    /// Lends the code to `use_code`, which reads it into a pairing's own zeroized code, as
    /// `rdx_session::lan::PairingCode::expose` lends a typed one. No copy is made here.
    pub fn expose_code<R>(&self, use_code: impl FnOnce(&[u8; 8]) -> R) -> R {
        use_code(&self.code)
    }

    /// The canonical text and how many of its bytes are used. It holds the code: the buffer is
    /// zeroized when dropped.
    pub fn uri(&self) -> (Zeroizing<[u8; MAX_URI]>, usize) {
        let mut record = Zeroizing::new([0u8; CORE_RECORD]);
        let offset = write_ip(self.address.ip(), &mut record[..]);
        record[offset..offset + 2].copy_from_slice(&self.address.port().to_be_bytes());
        record[offset + 2..offset + 34].copy_from_slice(&self.host_key[12..]);
        record[offset + 34..offset + 50].copy_from_slice(&self.pairing_instance);
        record[offset + 50..offset + 58].copy_from_slice(&self.code[..]);
        let mut uri = Zeroizing::new([0u8; MAX_URI]);
        uri[..PREFIX.len()].copy_from_slice(PREFIX);
        let mut length = PREFIX.len();
        length += encode(&record[..offset + CORE_TAIL], &mut uri[length..]);
        if let Some(route) = &self.tailscale {
            uri[length..length + SEGMENT.len()].copy_from_slice(SEGMENT);
            length += SEGMENT.len();
            let mut segment = [0u8; ROUTE_RECORD];
            let used = route.record(&mut segment);
            length += encode(&segment[..used], &mut uri[length..]);
        }
        (uri, length)
    }
}

/// The code-free invitation `RDX://HOST/1/<key>/T/<segment>`: a host's key and its Tailscale
/// route, and no code. It pairs nothing and admits nobody: a client joins over the route,
/// pinned to the key, and the host lets it in by its own rule alone, as any device over
/// Tailscale. `<key>` is canonical base32 of the key's 32 bytes; `<segment>` is the route's
/// record as a pairing code's `/T/` segment carries it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct HostInvitation {
    host_key: [u8; 44],
    tailscale: TailscaleRoute,
}

impl HostInvitation {
    /// Refuses what `parse` refuses: a key that is no Ed25519 SubjectPublicKeyInfo.
    pub fn new(host_key: [u8; 44], tailscale: TailscaleRoute) -> io::Result<Self> {
        if !validate_host_key(&host_key) {
            return Err(rejected());
        }
        Ok(Self {
            host_key,
            tailscale,
        })
    }

    /// Reads a code-free code: its key, then exactly one Tailscale segment.
    pub fn parse(input: &[u8]) -> io::Result<Self> {
        let body = input
            .strip_prefix(HOST_PREFIX)
            .filter(|_| input.len() <= MAX_HOST_URI)
            .ok_or_else(rejected)?;
        // Base32 has no `/`, so the key ends at the first one.
        let end = body
            .iter()
            .position(|byte| *byte == b'/')
            .ok_or_else(rejected)?;
        let segment = body[end..].strip_prefix(SEGMENT).ok_or_else(rejected)?;
        let mut key = [0u8; KEY_BYTES];
        if decode(&body[..end], &mut key)? != KEY_BYTES {
            return Err(rejected());
        }
        let mut host_key = [0u8; 44];
        host_key[..12].copy_from_slice(&SPKI_PREFIX);
        host_key[12..].copy_from_slice(&key);
        Self::new(host_key, TailscaleRoute::parse(segment)?)
    }

    /// The host's Ed25519 key in its 44-byte SubjectPublicKeyInfo form, which a client pins.
    pub fn host_key(&self) -> &[u8; 44] {
        &self.host_key
    }

    /// Where the host says it listens on Tailscale: a hint to dial, not proof of who answers.
    pub fn tailscale(&self) -> TailscaleRoute {
        self.tailscale
    }

    /// The canonical text and how many of its bytes are used.
    pub fn uri(&self) -> ([u8; MAX_HOST_URI], usize) {
        let mut uri = [0u8; MAX_HOST_URI];
        uri[..HOST_PREFIX.len()].copy_from_slice(HOST_PREFIX);
        let mut length = HOST_PREFIX.len();
        length += encode(&self.host_key[12..], &mut uri[length..]);
        uri[length..length + SEGMENT.len()].copy_from_slice(SEGMENT);
        length += SEGMENT.len();
        let mut segment = [0u8; ROUTE_RECORD];
        let used = self.tailscale.record(&mut segment);
        length += encode(&segment[..used], &mut uri[length..]);
        (uri, length)
    }
}

/// How many base32 characters `bytes` bytes take, without padding.
const fn text_length(bytes: usize) -> usize {
    (bytes * 8).div_ceil(5)
}

/// Writes the family and the address at the start of `record` and returns where they end.
fn write_ip(ip: IpAddr, record: &mut [u8]) -> usize {
    match ip {
        IpAddr::V4(ip) => {
            record[0] = 4;
            record[1..5].copy_from_slice(&ip.octets());
            5
        }
        IpAddr::V6(ip) => {
            record[0] = 6;
            record[1..17].copy_from_slice(&ip.octets());
            17
        }
    }
}

/// Reads the family and the address at the start of `record`, at least 17 bytes long, and
/// where they end.
fn read_ip(record: &[u8]) -> Option<(IpAddr, usize)> {
    match record[0] {
        4 => Some((
            Ipv4Addr::new(record[1], record[2], record[3], record[4]).into(),
            5,
        )),
        6 => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&record[1..17]);
            Some((Ipv6Addr::from(octets).into(), 17))
        }
        _ => None,
    }
}

/// Reads canonical base32 into the start of `record` and returns how many bytes it held: the
/// alphabet's characters only, no padding, and no character or bit beyond the last byte.
fn decode(text: &[u8], record: &mut [u8]) -> io::Result<usize> {
    let mut accumulator = 0u16;
    let mut bits = 0;
    let mut length = 0;
    for byte in text {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'2'..=b'7' => byte - b'2' + 26,
            _ => return Err(rejected()),
        };
        accumulator = (accumulator << 5) | u16::from(value);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            *record.get_mut(length).ok_or_else(rejected)? = (accumulator >> bits) as u8;
            length += 1;
            accumulator &= (1 << bits) - 1;
        }
    }
    if bits >= 5 || accumulator != 0 {
        return Err(rejected());
    }
    Ok(length)
}

/// Writes `bytes` as canonical base32 into the start of `text` and returns how many characters
/// it took.
fn encode(bytes: &[u8], text: &mut [u8]) -> usize {
    let mut length = 0;
    let mut accumulator = 0u16;
    let mut bits = 0;
    for byte in bytes {
        accumulator = (accumulator << 8) | u16::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            text[length] = BASE32[usize::from((accumulator >> bits) & 31)];
            length += 1;
        }
        accumulator &= (1 << bits) - 1;
    }
    if bits > 0 {
        text[length] = BASE32[usize::from(accumulator << (5 - bits))];
        length += 1;
    }
    length
}

/// Whether `key` is an Ed25519 public key in its 44-byte SubjectPublicKeyInfo form.
pub fn validate_host_key(key: &[u8]) -> bool {
    key.len() == 44
        && key[..12]
            == [
                0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
            ]
}

/// The one error every refusal gives, which never repeats the input.
fn rejected() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid QR invitation")
}

/// Whether `address` is in Tailscale's ranges, the shared address space of RFC 6598 (100.64/10)
/// and the unique local /48 fd7a:115c:a1e0, on RDX's port and with no scope or flow label.
fn is_tailscale(address: SocketAddr) -> bool {
    address.port() == PUBLIC_PORT
        && match address {
            SocketAddr::V4(address) => {
                let [first, second, ..] = address.ip().octets();
                first == 100 && second & 0xc0 == 64
            }
            SocketAddr::V6(address) => {
                address.scope_id() == 0
                    && address.flowinfo() == 0
                    && address.ip().segments()[..3] == [0xfd7a, 0x115c, 0xa1e0]
            }
        }
}

fn valid_address(address: SocketAddr) -> bool {
    address.port() != 0
        && match address {
            SocketAddr::V4(address) => {
                let ip = address.ip();
                !ip.is_unspecified()
                    && !ip.is_loopback()
                    && !ip.is_multicast()
                    && !ip.is_broadcast()
            }
            SocketAddr::V6(address) => {
                let ip = address.ip();
                address.scope_id() == 0
                    && address.flowinfo() == 0
                    && !ip.is_unspecified()
                    && !ip.is_loopback()
                    && !ip.is_multicast()
                    && !ip.is_unicast_link_local()
                    && ip.to_ipv4_mapped().is_none()
            }
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(address: &str) -> QrInvitation {
        let mut host_key = [0x66; 44];
        host_key[..12].copy_from_slice(&SPKI_PREFIX);
        host_key[12] = 0x58;
        QrInvitation {
            address: address.parse().unwrap(),
            host_key,
            pairing_instance: [0x42; 16],
            code: Box::new(Zeroizing::new(*b"ABCD2345")),
            tailscale: None,
        }
    }

    const LONGEST_LABEL: &str = "a-very-long-host-name-24";

    fn tailnet_v4() -> SocketAddr {
        SocketAddr::new(Ipv4Addr::new(100, 64, 0, 10).into(), 49379)
    }

    fn tailnet_v6() -> SocketAddr {
        SocketAddr::new(
            Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 0x10).into(),
            49379,
        )
    }

    /// A code without a segment still reads, as LAN-only; one with a segment reads back its
    /// route, up to the longest text, an IPv6 core and segment with the longest label. The last
    /// address of Tailscale's IPv4 range and a label with inner hyphens side by side are routes.
    #[test]
    fn canonical_roundtrip() {
        let last_tailnet_v4 = SocketAddr::new(Ipv4Addr::new(100, 127, 255, 254).into(), 49379);
        for (address, route, length) in [
            ("192.0.2.10:24800", None, 114),
            ("[2001:db8::10]:24800", None, 133),
            ("192.0.2.10:24800", Some((tailnet_v4(), None)), 130),
            ("192.0.2.10:24800", Some((last_tailnet_v4, None)), 130),
            ("192.0.2.10:24800", Some((tailnet_v4(), Some("a--b"))), 137),
            (
                "192.0.2.10:24800",
                Some((tailnet_v4(), Some(LONGEST_LABEL))),
                169,
            ),
            (
                "[2001:db8::10]:24800",
                Some((tailnet_v6(), Some(LONGEST_LABEL))),
                207,
            ),
        ] {
            let mut invitation = fixture(address);
            if let Some((route, label)) = route {
                invitation = invitation.with_tailscale(TailscaleRoute::new(route, label).unwrap());
            }
            let (uri, used) = invitation.uri();
            assert_eq!(used, length);
            let parsed = QrInvitation::parse(&uri[..used]).unwrap();
            assert_eq!(parsed.address, invitation.address);
            assert_eq!(parsed.host_key, invitation.host_key);
            assert_eq!(parsed.pairing_instance, invitation.pairing_instance);
            assert!(parsed.code == invitation.code);
            assert!(parsed.tailscale == invitation.tailscale);
            let (canonical, canonical_length) = parsed.uri();
            assert_eq!(canonical_length, used);
            assert!(canonical[..used] == uri[..used]);
        }
    }

    /// The segment is the spec's (§1): `/T/`, then canonical base32 of the family, the address,
    /// the big-endian port, the label's length and the label. The expected text is written out
    /// by hand, so the writer and the parser cannot drift together.
    #[test]
    fn a_tailscale_segment_follows_the_core_as_the_spec_lays_it_out() {
        let (core, core_length) = fixture("192.0.2.10:24800").uri();
        let route = TailscaleRoute::new(tailnet_v4(), Some("studio")).unwrap();
        let (uri, length) = fixture("192.0.2.10:24800").with_tailscale(route).uri();

        assert!(uri[..core_length] == core[..core_length]);
        assert_eq!(&uri[core_length..length], b"/T/ARSEAAAKYDRQM43UOVSGS3Y");
        let parsed = QrInvitation::parse(&uri[..length])
            .unwrap()
            .tailscale()
            .unwrap();
        assert_eq!(parsed.address(), tailnet_v4());
        assert_eq!(parsed.label(), Some("studio"));
    }

    /// A segment is read as strictly as the core: anything but `/T/` and one canonical record of
    /// a Tailscale address, RDX's port and a label of lowercase letters, digits and inner
    /// hyphens, with nothing after it, refuses the whole code without repeating it.
    #[test]
    fn rejects_a_segment_that_is_not_canonical_or_not_a_tailscale_route() {
        let (core, core_length) = fixture("192.0.2.10:24800").uri();
        let core = &core[..core_length];
        let encoded = |record: &[u8]| {
            let mut text = [0u8; 96];
            let used = encode(record, &mut text);
            [&b"/T/"[..], &text[..used]].concat()
        };
        let v4 = |octets: [u8; 4], port: u16, label: &[u8]| {
            [
                &[4][..],
                &octets,
                &port.to_be_bytes(),
                &[label.len() as u8],
                label,
            ]
            .concat()
        };
        let v6 = |segments: [u16; 8], label: &[u8]| {
            let octets = Ipv6Addr::from(segments).octets();
            [
                &[6][..],
                &octets,
                &49379u16.to_be_bytes(),
                &[label.len() as u8],
                label,
            ]
            .concat()
        };
        let tailnet = [100, 64, 0, 10];
        let valid = encoded(&v4(tailnet, 49379, b"studio"));
        assert!(QrInvitation::parse(&[core, &valid].concat()).is_ok());

        let mut trailing_bits = valid.clone();
        let last = trailing_bits.last_mut().unwrap();
        let value = BASE32.iter().position(|byte| *byte == *last).unwrap();
        *last = BASE32[value | 1];
        let mut lowercase = valid.clone();
        lowercase[5] = lowercase[5].to_ascii_lowercase();
        let mut claims_more = v4(tailnet, 49379, b"studio");
        claims_more[7] = 7;
        let mut claims_less = v4(tailnet, 49379, b"studio");
        claims_less[7] = 5;
        let mut unknown_family = v4(tailnet, 49379, b"studio");
        unknown_family[0] = 5;
        let mut four_as_six = v4(tailnet, 49379, b"studio");
        four_as_six[0] = 6;
        let mut segments = vec![
            b"/T/".to_vec(),
            b"/T".to_vec(),
            [&b"/t/"[..], &valid[3..]].concat(),
            [&b"/X/"[..], &valid[3..]].concat(),
            [&b"/"[..], &valid[3..]].concat(),
            [&valid[..], &valid[..]].concat(),
            [&valid[..], b" "].concat(),
            [&valid[..], b"="].concat(),
            // A character that holds no further byte.
            [&encoded(&v4(tailnet, 49379, b""))[..], b"A"].concat(),
            trailing_bits,
            lowercase,
            valid[..valid.len() - 1].to_vec(),
            encoded(&v4(tailnet, 49379, &[b'a'; 25])),
            encoded(&claims_more),
            encoded(&claims_less),
            encoded(&unknown_family),
            encoded(&four_as_six),
            encoded(&v4(tailnet, 0, b"studio")),
            encoded(&v4(tailnet, 24800, b"studio")),
            encoded(&v4(tailnet, 49380, b"studio")),
            encoded(&v4([100, 128, 0, 10], 49379, b"studio")),
            encoded(&v4([100, 63, 255, 255], 49379, b"studio")),
            encoded(&v4([192, 0, 2, 10], 49379, b"studio")),
            encoded(&v6([0xfd7a, 0x115c, 0xa1e1, 0, 0, 0, 0, 0x10], b"studio")),
            encoded(&v6([0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x10], b"studio")),
        ];
        for label in [
            &b"Studio"[..],
            b"-studio",
            b"studio-",
            b"-",
            b"stu.dio",
            b"stu_dio",
            b"stu dio",
            "st\u{fc}dio".as_bytes(),
        ] {
            segments.push(encoded(&v4(tailnet, 49379, label)));
        }
        for segment in segments {
            let error = QrInvitation::parse(&[core, &segment].concat())
                .err()
                .unwrap();
            assert_eq!(error.to_string(), "invalid QR invitation", "{segment:?}");
        }
        // The core keeps its own lengths with a segment after it.
        assert!(QrInvitation::parse(&[&core[..core_length - 1], &valid].concat()).is_err());
    }

    /// `TailscaleRoute::new` is the only check on the route a host draws: what `parse` can
    /// never produce (a scoped or labelled IPv6 address, an empty label, one longer than a
    /// segment holds), an address outside Tailscale's ranges and a port other than RDX's are
    /// refused here.
    #[test]
    fn a_route_refuses_what_parse_refuses() {
        let tailnet = |flowinfo, scope_id| {
            SocketAddr::V6(std::net::SocketAddrV6::new(
                Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 0x10),
                49379,
                flowinfo,
                scope_id,
            ))
        };
        let too_long = "a".repeat(MAX_LABEL + 1);
        for (address, label) in [
            (tailnet(0, 1), None),
            (tailnet(1, 0), None),
            (tailnet_v4(), Some("")),
            (tailnet_v4(), Some(too_long.as_str())),
            ("192.0.2.10:49379".parse().unwrap(), None),
            (SocketAddr::new(tailnet_v4().ip(), 24800), None),
        ] {
            let error = TailscaleRoute::new(address, label).err().unwrap();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "invalid QR invitation");
        }
        let route = TailscaleRoute::new(tailnet(0, 0), None).unwrap();
        assert_eq!(route.address(), tailnet(0, 0));
        assert_eq!(route.label(), None);
    }

    /// `new` is the only check on what a host draws: fields `parse` can never produce (a
    /// foreign key prefix, a scoped or labelled IPv6 address) must be refused here too.
    #[test]
    fn new_refuses_what_parse_refuses() {
        let valid = fixture("[2001:db8::10]:24800");
        let ipv6 = |flowinfo, scope_id| {
            SocketAddr::V6(std::net::SocketAddrV6::new(
                Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x10),
                24800,
                flowinfo,
                scope_id,
            ))
        };
        let mut foreign_key = valid.host_key;
        foreign_key[3] ^= 1;
        let valid_code = **valid.code;
        let mut bad_code = valid_code;
        bad_code[0] = b'I';
        for (address, host_key, code) in [
            (valid.address, foreign_key, valid_code),
            (ipv6(0, 1), valid.host_key, valid_code),
            (ipv6(1, 0), valid.host_key, valid_code),
            (valid.address, valid.host_key, bad_code),
        ] {
            let error = QrInvitation::new(address, host_key, valid.pairing_instance, code)
                .err()
                .unwrap();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "invalid QR invitation");
        }
        let built = QrInvitation::new(
            valid.address,
            valid.host_key,
            valid.pairing_instance,
            valid_code,
        )
        .unwrap();
        let (uri, used) = built.uri();
        let parsed = QrInvitation::parse(&uri[..used]).unwrap();
        assert_eq!(parsed.address, built.address);
        assert_eq!(parsed.host_key, built.host_key);
        assert_eq!(parsed.pairing_instance, built.pairing_instance);
        assert!(parsed.code == built.code);
    }

    /// The code lives in one heap allocation of its own, so moving an invitation (into an `Arc`,
    /// out of a call) moves a pointer and leaves no copy of the code where it was.
    #[test]
    fn moving_an_invitation_leaves_its_code_in_place() {
        let (uri, used) = fixture("192.0.2.10:24800").uri();
        let parsed = QrInvitation::parse(&uri[..used]).unwrap();
        let code = parsed.code.as_ptr();

        let moved = std::sync::Arc::new(parsed);

        assert_eq!(moved.code.as_ptr(), code);
    }

    #[test]
    fn rejects_noncanonical_or_malformed_uri_without_echo() {
        let (uri, length) = fixture("192.0.2.10:24800").uri();
        for input in [&uri[..length - 1], &uri[..length + 1], &[b'A'; 4096][..]] {
            assert!(QrInvitation::parse(input).is_err());
        }
        for (offset, byte) in [
            (0, b'r'),
            (11, b'2'),
            (13, b'='),
            (13, b'%'),
            (13, b'a'),
            (13, b' '),
            (13, 0xff),
        ] {
            let mut bad = uri.clone();
            bad[offset] = byte;
            assert!(QrInvitation::parse(&bad[..length]).is_err());
        }
        let mut trailing_bits = uri.clone();
        let last = BASE32
            .iter()
            .position(|b| *b == trailing_bits[length - 1])
            .unwrap();
        trailing_bits[length - 1] = BASE32[last | 1];
        let error = QrInvitation::parse(&trailing_bits[..length]).err().unwrap();
        assert_eq!(error.to_string(), "invalid QR invitation");
        let link_local =
            SocketAddr::new(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1).into(), 24800).to_string();
        for address in [
            "0.0.0.0:24800",
            "127.0.0.1:24800",
            "224.0.0.1:24800",
            "255.255.255.255:24800",
            "192.0.2.10:0",
            "[::]:24800",
            "[::1]:24800",
            "[ff02::1]:24800",
            link_local.as_str(),
            "[::ffff:192.0.2.10]:24800",
        ] {
            let (bad, used) = fixture(address).uri();
            assert!(QrInvitation::parse(&bad[..used]).is_err());
        }
        let mut invalid_code = fixture("192.0.2.10:24800");
        invalid_code.code[0] = b'I';
        let (bad, used) = invalid_code.uri();
        assert!(QrInvitation::parse(&bad[..used]).is_err());
    }

    fn host_code(route: SocketAddr, label: Option<&str>) -> HostInvitation {
        let route = TailscaleRoute::new(route, label).unwrap();
        HostInvitation::new(fixture("192.0.2.10:24800").host_key, route).unwrap()
    }

    /// A code-free code reads back its key and route, up to the longest text, an IPv6 route
    /// with the longest label, and its canonical text is the one it was read from.
    #[test]
    fn a_host_code_roundtrips_its_key_and_route() {
        for (route, label, length) in [
            (tailnet_v4(), None, 81),
            (tailnet_v4(), Some(LONGEST_LABEL), 120),
            (tailnet_v6(), Some(LONGEST_LABEL), MAX_HOST_URI),
        ] {
            let code = host_code(route, label);
            let (uri, used) = code.uri();
            assert_eq!(used, length);
            let parsed = HostInvitation::parse(&uri[..used]).unwrap();
            assert!(parsed == code);
            assert_eq!(parsed.tailscale().address(), route);
            assert_eq!(parsed.tailscale().label(), label);
            let (canonical, canonical_length) = parsed.uri();
            assert!(canonical[..canonical_length] == uri[..used]);
        }
        assert_eq!(MAX_HOST_URI, 139);
    }

    /// The text is `RDX://HOST/1/`, canonical base32 of the key's 32 bytes, then the route as a
    /// pairing code's segment carries it. The expected text is written out by hand.
    #[test]
    fn a_host_code_is_its_key_then_the_segment_a_pairing_code_carries() {
        let (uri, used) = host_code(tailnet_v4(), Some("studio")).uri();
        assert_eq!(
            &uri[..used],
            b"RDX://HOST/1/LBTGMZTGMZTGMZTGMZTGMZTGMZTGMZTGMZTGMZTGMZTGMZTGMZTA/T/ARSEAAAKYDRQM43UOVSGS3Y"
        );
        let parsed = HostInvitation::parse(&uri[..used]).unwrap();
        assert_eq!(parsed.host_key(), &fixture("192.0.2.10:24800").host_key);
    }

    /// A code-free code is read as strictly as a pairing code: its own prefix, exactly the
    /// key's 32 bytes in canonical base32, then exactly one segment of a Tailscale route on
    /// RDX's port. Neither kind of code reads as the other, and no refusal repeats the input.
    #[test]
    fn rejects_a_host_code_that_is_not_canonical() {
        let (uri, used) = host_code(tailnet_v4(), Some("studio")).uri();
        let text = &uri[..used];
        let end = text[HOST_PREFIX.len()..]
            .iter()
            .position(|byte| *byte == b'/')
            .unwrap()
            + HOST_PREFIX.len();
        let (prefix_and_key, segment) = text.split_at(end);
        let key = &prefix_and_key[HOST_PREFIX.len()..];
        let with_key = |key: &[u8]| [HOST_PREFIX, key, segment].concat();
        let with_segment = |segment: &[u8]| [prefix_and_key, segment].concat();
        let mut trailing_bits = key.to_vec();
        let last = trailing_bits.last_mut().unwrap();
        let value = BASE32.iter().position(|byte| *byte == *last).unwrap();
        *last = BASE32[value | 1];
        let other_port = {
            let mut record = [0u8; ROUTE_RECORD];
            let route = TailscaleRoute::new(tailnet_v4(), None).unwrap();
            let used = route.record(&mut record);
            record[5..7].copy_from_slice(&24800u16.to_be_bytes());
            let mut text = [0u8; 96];
            let length = encode(&record[..used], &mut text);
            [&b"/T/"[..], &text[..length]].concat()
        };
        let (pair, pair_used) = fixture("192.0.2.10:24800")
            .with_tailscale(TailscaleRoute::new(tailnet_v4(), Some("studio")).unwrap())
            .uri();
        let mut lowercase = text.to_vec();
        lowercase[HOST_PREFIX.len() + 3] = lowercase[HOST_PREFIX.len() + 3].to_ascii_lowercase();
        for input in [
            Vec::new(),
            prefix_and_key.to_vec(),
            [prefix_and_key, b"/T/"].concat(),
            [text, segment].concat(),
            [text, b" "].concat(),
            [text, b"="].concat(),
            text[..used - 1].to_vec(),
            lowercase,
            [&b"RDX://HOST/2/"[..], &text[HOST_PREFIX.len()..]].concat(),
            [&b"rdx://host/1/"[..], &text[HOST_PREFIX.len()..]].concat(),
            [&b"RDX://PAIR/1/"[..], &text[HOST_PREFIX.len()..]].concat(),
            pair[..pair_used].to_vec(),
            with_key(b""),
            with_key(&key[..key.len() - 1]),
            with_key(&[key, b"A"].concat()),
            with_key(&[key, b"AA"].concat()),
            with_key(&trailing_bits),
            with_segment(b"/X/ARSEAAAKYDRQM43UOVSGS3Y"),
            with_segment(&other_port),
            vec![b'A'; 4096],
        ] {
            let error = HostInvitation::parse(&input).err().unwrap();
            assert_eq!(error.to_string(), "invalid QR invitation", "{input:?}");
        }
        // A pairing code never reads a code-free one.
        assert!(QrInvitation::parse(text).is_err());
    }

    /// `new` is the only check on the key a host draws: one that is no Ed25519
    /// SubjectPublicKeyInfo is refused, as `parse` could never produce it.
    #[test]
    fn a_host_code_refuses_a_key_that_is_no_ed25519_key() {
        let mut foreign = fixture("192.0.2.10:24800").host_key;
        foreign[3] ^= 1;
        let route = TailscaleRoute::new(tailnet_v4(), None).unwrap();
        let error = HostInvitation::new(foreign, route).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "invalid QR invitation");
    }
}
