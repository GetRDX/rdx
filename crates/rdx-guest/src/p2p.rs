//! Pure, wasm32-safe codecs and key derivation for encrypted guest Direct UDP P2P:
//!
//! - [`PunchKeys`]: HKDF-SHA256 directional punch keys bound to the Noise stream's handshake hash
//!   (`Channel::binding`) and the P2P attempt number.
//! - Authenticated 32-byte UDP hole-punching packets (`[0x00, 'R', 'D', 'X', 'U', ...]`), whose
//!   leading `0x00` byte is disjoint from the datagram lane's `GUEST_VFLAGS` (`0xC0`).
//! - Authenticated reflexive UDP probe packets (`[0x00, 'R', 'D', 'X', 'P', ...]`) demuxed on the
//!   splice's UDP port, with a 64-byte request and 45-byte (IPv4) or 57-byte (IPv6) response so
//!   amplification is strictly `< 1.0x`.

use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

use hkdf::{
    hmac::{Hmac, Mac},
    Hkdf,
};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

type HmacSha256 = Hmac<Sha256>;

const PUNCH_SALT_LABEL: &[u8] = b"rdx-guest-p2p/1 punch";
const PUNCH_KEY_G2H: &[u8] = b"rdx-guest-p2p/1 key g2h";
const PUNCH_KEY_H2G: &[u8] = b"rdx-guest-p2p/1 key h2g";

/// Magic prefix of every authenticated UDP punch packet. Byte 0 is `0x00`, disjoint from
/// `GUEST_VFLAGS` (`0xC0`).
pub const PUNCH_MAGIC: [u8; 5] = [0x00, b'R', b'D', b'X', b'U'];
/// Wire length of a punch Ping or Pong packet.
pub const PUNCH_PACKET_LEN: usize = 32;

/// Magic prefix of every reflexive UDP probe packet. Byte 0 is `0x00`, disjoint from QUIC long
/// (`0x80..=0xFF`) and short (`0x40..=0x7F`) headers as well as `GUEST_VFLAGS` (`0xC0`).
pub const PROBE_MAGIC: [u8; 5] = [0x00, b'R', b'D', b'X', b'P'];
pub const PROBE_REQ_KIND: u8 = 0x01;
pub const PROBE_RESP_KIND: u8 = 0x02;
/// Wire length of a reflexive probe request (padded to 64 bytes so every response is strictly
/// smaller than its request).
pub const PROBE_REQ_LEN: usize = 64;
/// Wire length of an IPv4 reflexive probe response (`6 + 16 + 1 + 4 + 2 + 16 = 45`).
pub const PROBE_RESP_V4_LEN: usize = 45;
/// Wire length of an IPv6 reflexive probe response (`6 + 16 + 1 + 16 + 2 + 16 = 57`).
pub const PROBE_RESP_V6_LEN: usize = 57;

const FAMILY_IPV4: u8 = 4;
const FAMILY_IPV6: u8 = 6;
const MAC_LEN: usize = 16;

/// Directional HMAC-SHA256 keys for one P2P punch attempt, derived from the Noise handshake
/// binding and `attempt_id`.
#[derive(Clone)]
pub struct PunchKeys {
    g2h: Zeroizing<[u8; 32]>,
    h2g: Zeroizing<[u8; 32]>,
}

impl fmt::Debug for PunchKeys {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("PunchKeys(..)")
    }
}

impl PunchKeys {
    /// Derives distinct guest-to-host and host-to-guest punch keys for `attempt_id` bound to
    /// `binding` (`Channel::binding()`).
    pub fn derive(binding: &[u8; 32], attempt_id: u8) -> Self {
        let mut salt = Sha256::new();
        salt.update(PUNCH_SALT_LABEL);
        salt.update(binding);
        salt.update([attempt_id]);
        let salt = salt.finalize();
        let hkdf = Hkdf::<Sha256>::new(Some(&salt), binding);
        let mut g2h = Zeroizing::new([0u8; 32]);
        let mut h2g = Zeroizing::new([0u8; 32]);
        hkdf.expand(PUNCH_KEY_G2H, g2h.as_mut())
            .expect("32 bytes is within HKDF-SHA256 limit");
        hkdf.expand(PUNCH_KEY_H2G, h2g.as_mut())
            .expect("32 bytes is within HKDF-SHA256 limit");
        Self { g2h, h2g }
    }

    fn key_for(&self, dir: PunchDir) -> &[u8; 32] {
        match dir {
            PunchDir::GuestToHost => &self.g2h,
            PunchDir::HostToGuest => &self.h2g,
        }
    }

    /// Encodes and authenticates a 32-byte punch packet.
    pub fn encode_punch(&self, packet: PunchPacket) -> [u8; PUNCH_PACKET_LEN] {
        let mut out = [0u8; PUNCH_PACKET_LEN];
        out[..5].copy_from_slice(&PUNCH_MAGIC);
        out[5] = packet.kind as u8;
        out[6] = packet.attempt_id;
        out[7] = packet.dir as u8;
        out[8..16].copy_from_slice(&packet.nonce);
        let mut mac =
            HmacSha256::new_from_slice(self.key_for(packet.dir)).expect("32-byte HMAC key");
        mac.update(&out[..16]);
        let tag = mac.finalize().into_bytes();
        out[16..32].copy_from_slice(&tag[..MAC_LEN]);
        out
    }

    /// Verifies a 32-byte punch packet in constant time for `expected_attempt` and `expected_dir`.
    pub fn verify_punch(
        &self,
        bytes: &[u8],
        expected_attempt: u8,
        expected_dir: PunchDir,
    ) -> Option<PunchPacket> {
        if !is_punch_packet(bytes) {
            return None;
        }
        let kind = PunchKind::from_byte(bytes[5])?;
        let attempt_id = bytes[6];
        let dir = PunchDir::from_byte(bytes[7])?;
        if attempt_id != expected_attempt || dir != expected_dir {
            return None;
        }
        let mut mac =
            HmacSha256::new_from_slice(self.key_for(expected_dir)).expect("32-byte HMAC key");
        mac.update(&bytes[..16]);
        mac.verify_truncated_left(&bytes[16..32]).ok()?;
        let mut nonce = [0u8; 8];
        nonce.copy_from_slice(&bytes[8..16]);
        Some(PunchPacket {
            kind,
            attempt_id,
            dir,
            nonce,
        })
    }
}

/// Kind of authenticated UDP punch packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PunchKind {
    Ping = 1,
    Pong = 2,
}

impl PunchKind {
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Ping),
            2 => Some(Self::Pong),
            _ => None,
        }
    }
}

/// Direction of an authenticated UDP punch packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PunchDir {
    GuestToHost = 1,
    HostToGuest = 2,
}

impl PunchDir {
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::GuestToHost),
            2 => Some(Self::HostToGuest),
            _ => None,
        }
    }
}

/// Parsed fields of an authenticated 32-byte punch packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PunchPacket {
    pub kind: PunchKind,
    pub attempt_id: u8,
    pub dir: PunchDir,
    pub nonce: [u8; 8],
}

/// Fast framing check for an authenticated UDP punch packet.
pub fn is_punch_packet(bytes: &[u8]) -> bool {
    bytes.len() == PUNCH_PACKET_LEN && bytes[..5] == PUNCH_MAGIC
}

/// Fills an `N`-byte array from the platform's cryptographic random source.
pub fn random_bytes<const N: usize>() -> Option<[u8; N]> {
    let mut out = [0u8; N];
    getrandom::getrandom(&mut out).ok()?;
    Some(out)
}

/// Decoded reflexive UDP probe request.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ProbeRequest {
    pub token: [u8; 32],
    pub nonce: [u8; 16],
}

impl fmt::Debug for ProbeRequest {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("ProbeRequest")
            .field("token", &"..")
            .field("nonce", &self.nonce)
            .finish()
    }
}

/// Fast prefix/length check used by the splice's UDP demuxer before full request decoding.
pub fn is_probe_request(bytes: &[u8]) -> bool {
    bytes.len() == PROBE_REQ_LEN && bytes[..5] == PROBE_MAGIC && bytes[5] == PROBE_REQ_KIND
}

/// Encodes a 64-byte reflexive probe request carrying `token` and `nonce`.
pub fn encode_probe_request(token: &[u8; 32], nonce: &[u8; 16]) -> [u8; PROBE_REQ_LEN] {
    let mut out = [0u8; PROBE_REQ_LEN];
    out[..5].copy_from_slice(&PROBE_MAGIC);
    out[5] = PROBE_REQ_KIND;
    out[6..38].copy_from_slice(token);
    out[38..54].copy_from_slice(nonce);
    // out[54..64] remains zero padding.
    out
}

/// Decodes a 64-byte reflexive probe request, requiring exact magic, kind, length, and zero padding.
pub fn decode_probe_request(bytes: &[u8]) -> Option<ProbeRequest> {
    if !is_probe_request(bytes) || bytes[54..64] != [0u8; 10] {
        return None;
    }
    let mut token = [0u8; 32];
    token.copy_from_slice(&bytes[6..38]);
    let mut nonce = [0u8; 16];
    nonce.copy_from_slice(&bytes[38..54]);
    Some(ProbeRequest { token, nonce })
}

/// Encodes an authenticated reflexive probe response (45 bytes for IPv4, 57 bytes for IPv6)
/// authenticated with HMAC-SHA256 keyed by `token`. IPv4-mapped IPv6 addresses are normalized to
/// IPv4 so both endpoints agree on the canonical address family.
pub fn encode_probe_response(token: &[u8; 32], nonce: &[u8; 16], observed: SocketAddr) -> Vec<u8> {
    let canonical_ip = observed.ip().to_canonical();
    let cap = match canonical_ip {
        IpAddr::V4(_) => PROBE_RESP_V4_LEN,
        IpAddr::V6(_) => PROBE_RESP_V6_LEN,
    };
    let mut out = Vec::with_capacity(cap);
    out.extend_from_slice(&PROBE_MAGIC);
    out.push(PROBE_RESP_KIND);
    out.extend_from_slice(nonce);
    match canonical_ip {
        IpAddr::V4(ip) => {
            out.push(FAMILY_IPV4);
            out.extend_from_slice(&ip.octets());
        }
        IpAddr::V6(ip) => {
            out.push(FAMILY_IPV6);
            out.extend_from_slice(&ip.octets());
        }
    }
    out.extend_from_slice(&observed.port().to_be_bytes());
    let mut mac = HmacSha256::new_from_slice(token).expect("32-byte HMAC key");
    mac.update(&out);
    let tag = mac.finalize().into_bytes();
    out.extend_from_slice(&tag[..MAC_LEN]);
    debug_assert_eq!(out.len(), cap);
    debug_assert!(out.len() <= PROBE_REQ_LEN);
    out
}

/// Verifies an authenticated reflexive probe response in constant time against `token` and
/// `expected_nonce`, returning the observed `SocketAddr` when valid.
pub fn verify_probe_response(
    bytes: &[u8],
    token: &[u8; 32],
    expected_nonce: &[u8; 16],
) -> Option<SocketAddr> {
    if bytes.len() != PROBE_RESP_V4_LEN && bytes.len() != PROBE_RESP_V6_LEN {
        return None;
    }
    if bytes[..5] != PROBE_MAGIC || bytes[5] != PROBE_RESP_KIND {
        return None;
    }
    if &bytes[6..22] != expected_nonce {
        return None;
    }
    let (ip, port_at, mac_at) = match (bytes[22], bytes.len()) {
        (FAMILY_IPV4, PROBE_RESP_V4_LEN) => {
            let octets: [u8; 4] = bytes[23..27].try_into().ok()?;
            (IpAddr::V4(Ipv4Addr::from(octets)), 27, 29)
        }
        (FAMILY_IPV6, PROBE_RESP_V6_LEN) => {
            let octets: [u8; 16] = bytes[23..39].try_into().ok()?;
            let v6 = Ipv6Addr::from(octets);
            if v6.to_ipv4_mapped().is_some() {
                return None;
            }
            (IpAddr::V6(v6), 39, 41)
        }
        _ => return None,
    };
    let mut mac = HmacSha256::new_from_slice(token).expect("32-byte HMAC key");
    mac.update(&bytes[..mac_at]);
    mac.verify_truncated_left(&bytes[mac_at..]).ok()?;
    let port = u16::from_be_bytes([bytes[port_at], bytes[port_at + 1]]);
    let addr = SocketAddr::new(ip, port);
    if !is_valid_p2p_socket_addr(addr) {
        return None;
    }
    Some(addr)
}

/// Whether `addr` is a wire-valid unicast UDP endpoint (non-zero port, non-unspecified,
/// non-multicast, non-broadcast, non-link-local, non-IPv4-mapped IPv6). Loopback addresses are
/// allowed on the wire so local rigs and integration tests work without wire seams; production
/// candidate gatherers filter loopback separately.
pub(crate) const fn is_valid_p2p_socket_addr(addr: SocketAddr) -> bool {
    if addr.port() == 0 {
        return false;
    }
    match addr.ip() {
        IpAddr::V4(ip) => {
            !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast() && !ip.is_link_local()
        }
        IpAddr::V6(ip) => {
            let segs = ip.segments();
            let is_link_local = segs[0] & 0xffc0 == 0xfe80;
            let is_v4_mapped = segs[0] == 0
                && segs[1] == 0
                && segs[2] == 0
                && segs[3] == 0
                && segs[4] == 0
                && segs[5] == 0xffff;
            !ip.is_unspecified() && !ip.is_multicast() && !is_link_local && !is_v4_mapped
        }
    }
}
