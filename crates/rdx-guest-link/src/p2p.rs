//! Host and shared async Direct UDP P2P helpers:
//!
//! - [`probe_reflexive`]: queries the splice's demuxed reflexive UDP probe endpoint using an
//!   authenticated 64-byte request (retrying at 0, 150, 400 ms within a 1.2 s budget).
//! - [`gather_lan_candidates`]: discovers local unicast LAN candidate addresses without opening
//!   any network traffic or using unsafe code.
//! - [`punch_simultaneous`]: executes authenticated bidirectional UDP hole punching over a shared
//!   `tokio::net::UdpSocket`, supporting peer-reflexive addresses and preferring lowest-RTT LAN
//!   over reflexive paths.

use std::{
    io::ErrorKind,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::{Duration, Instant},
};

use rdx_guest::{
    p2p::{
        encode_probe_request, random_bytes, verify_probe_response, PunchDir, PunchKeys, PunchKind,
        PunchPacket,
    },
    P2pCandidate, P2pCandidateKind, MAX_P2P_CANDIDATES,
};
use tokio::{
    net::{lookup_host, UdpSocket},
    time::{sleep_until, Instant as TimerInstant},
};

/// Best-effort OS UDP `SO_SNDBUF`/`SO_RCVBUF` target (2 MiB) for bursty WAN video delivery.
const P2P_UDP_SOCKET_BUFFER_BYTES: usize = 2 * 1024 * 1024;

/// Best-effort raise of UDP `SO_SNDBUF` and `SO_RCVBUF` to `>= 2 MiB`; OS caps never fail open.
pub(crate) fn tune_udp_socket_buffers(socket: &UdpSocket) {
    let sock = socket2::SockRef::from(socket);
    let _ = sock.set_send_buffer_size(P2P_UDP_SOCKET_BUFFER_BYTES);
    let _ = sock.set_recv_buffer_size(P2P_UDP_SOCKET_BUFFER_BYTES);
}

/// Total budget for reflexive UDP probing before giving up and falling back to LAN-only candidates.
pub const PROBE_TIMEOUT: Duration = Duration::from_millis(1200);
/// Retransmission offsets for reflexive UDP probe requests (0 ms, 150 ms, 400 ms).
const PROBE_RETRY_OFFSETS: [Duration; 3] = [
    Duration::from_millis(0),
    Duration::from_millis(150),
    Duration::from_millis(400),
];
/// RFC 5389 STUN header constants.
const STUN_HEADER_LEN: usize = 20;
const STUN_BINDING_REQUEST: [u8; 2] = [0x00, 0x01];
const STUN_BINDING_SUCCESS: [u8; 2] = [0x01, 0x01];
const STUN_MAGIC_COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];
const STUN_ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
/// Interval between authenticated UDP punch ping rounds.
pub const PUNCH_PING_EVERY: Duration = Duration::from_millis(100);
/// Total timeout for simultaneous UDP hole punching.
pub const PUNCH_TIMEOUT: Duration = Duration::from_millis(2500);
/// Short grace period after the first reflexive Pong when LAN targets are still unanswered, so
/// LAN wins over a slightly earlier reflexive reply.
const LAN_PREFER_GRACE: Duration = Duration::from_millis(120);
/// Maximum recent ping nonces retained for RTT measurement.
const MAX_TRACKED_PINGS: usize = 64;

/// Successful hole-punch outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PunchOutcome {
    pub peer: SocketAddr,
    pub rtt: Duration,
    pub is_lan: bool,
}

/// Returns whether a UDP `recv_from` error is transient (such as Windows `WSAECONNRESET` from an
/// ICMP Port Unreachable while punching) and should be ignored rather than ending the socket loop.
pub(crate) fn is_transient_udp_error(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::ConnectionReset
            | ErrorKind::ConnectionRefused
            | ErrorKind::WouldBlock
            | ErrorKind::Interrupted
    )
}

/// Resolves `addr` to match `socket`'s address family and sends `request` on the shared
/// [`PROBE_RETRY_OFFSETS`] schedule within [`PROBE_TIMEOUT`], returning the first address accepted
/// by `accept(packet, from, target)`.
async fn probe_udp(
    socket: &UdpSocket,
    addr: &str,
    request: &[u8],
    mut accept: impl FnMut(&[u8], SocketAddr, SocketAddr) -> Option<SocketAddr>,
) -> Option<SocketAddr> {
    let local_is_v6 = socket.local_addr().ok()?.is_ipv6();
    let target = lookup_host(addr)
        .await
        .ok()?
        .find(|candidate| candidate.is_ipv6() == local_is_v6)?;

    let start = TimerInstant::now();
    let deadline = start + PROBE_TIMEOUT;
    let mut next_send_idx = 0usize;
    let mut buf = [0u8; 512];

    loop {
        let now = TimerInstant::now();
        if now >= deadline {
            return None;
        }
        while next_send_idx < PROBE_RETRY_OFFSETS.len()
            && now >= start + PROBE_RETRY_OFFSETS[next_send_idx]
        {
            let _ = socket.send_to(request, target).await;
            next_send_idx += 1;
        }
        let next_wake = PROBE_RETRY_OFFSETS
            .get(next_send_idx)
            .map_or(deadline, |offset| (start + *offset).min(deadline));
        tokio::select! {
            biased;
            () = sleep_until(next_wake) => {}
            recv = socket.recv_from(&mut buf) => match recv {
                Ok((len, from)) => {
                    if let Some(observed) = accept(&buf[..len], from, target) {
                        return Some(observed);
                    }
                }
                Err(err) if is_transient_udp_error(err.kind()) => {}
                Err(_) => return None,
            }
        }
    }
}

/// Sends authenticated 64-byte reflexive probe requests to `probe_addr` from `socket` (retrying
/// at 0, 150, and 400 ms within a 1.2 s budget) and returns the verified observed `SocketAddr`.
pub async fn probe_reflexive(
    socket: &UdpSocket,
    probe_addr: &str,
    token: &crate::lane::AttachToken,
) -> Option<SocketAddr> {
    let nonce = random_bytes::<16>()?;
    let request = encode_probe_request(token.as_bytes(), &nonce);
    probe_udp(socket, probe_addr, &request, |packet, _from, _target| {
        verify_probe_response(packet, token.as_bytes(), &nonce)
    })
    .await
}

/// Encodes a 20-byte RFC 5389 STUN Binding Request with transaction ID `txid`.
fn encode_stun_binding_request(txid: &[u8; 12]) -> [u8; STUN_HEADER_LEN] {
    let mut req = [0u8; STUN_HEADER_LEN];
    req[0..2].copy_from_slice(&STUN_BINDING_REQUEST);
    req[4..8].copy_from_slice(&STUN_MAGIC_COOKIE);
    req[8..20].copy_from_slice(txid);
    req
}

/// Parses an RFC 5389 STUN Binding Success Response (`0x0101`), verifying the magic cookie,
/// 12-byte transaction ID, TLV bounds, IPv4/IPv6 `XOR-MAPPED-ADDRESS` (`0x0020`), and wire-valid
/// P2P socket address rules (`is_valid_p2p_socket_addr`).
fn parse_stun_binding_response(packet: &[u8], expected_txid: &[u8; 12]) -> Option<SocketAddr> {
    if packet.len() < STUN_HEADER_LEN {
        return None;
    }
    if packet[0..2] != STUN_BINDING_SUCCESS
        || packet[4..8] != STUN_MAGIC_COOKIE
        || &packet[8..20] != expected_txid
    {
        return None;
    }
    let body_len = u16::from_be_bytes([packet[2], packet[3]]) as usize;
    if !body_len.is_multiple_of(4) || STUN_HEADER_LEN.checked_add(body_len) != Some(packet.len()) {
        return None;
    }
    let mut offset = STUN_HEADER_LEN;
    while offset < packet.len() {
        if offset.checked_add(4)? > packet.len() {
            return None;
        }
        let attr_type = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let attr_len = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]) as usize;
        let val_start = offset + 4;
        let val_end = val_start.checked_add(attr_len)?;
        if val_end > packet.len() {
            return None;
        }
        if attr_type == STUN_ATTR_XOR_MAPPED_ADDRESS {
            let val = &packet[val_start..val_end];
            if val.len() < 4 {
                return None;
            }
            let port = u16::from_be_bytes([val[2], val[3]]) ^ 0x2112;
            let addr = match (val[1], val.len()) {
                (0x01, 8) => {
                    let ip = Ipv4Addr::new(
                        val[4] ^ STUN_MAGIC_COOKIE[0],
                        val[5] ^ STUN_MAGIC_COOKIE[1],
                        val[6] ^ STUN_MAGIC_COOKIE[2],
                        val[7] ^ STUN_MAGIC_COOKIE[3],
                    );
                    SocketAddr::new(IpAddr::V4(ip), port)
                }
                (0x02, 20) => {
                    let mut octets = [0u8; 16];
                    for i in 0..4 {
                        octets[i] = val[4 + i] ^ STUN_MAGIC_COOKIE[i];
                    }
                    for i in 0..12 {
                        octets[4 + i] = val[8 + i] ^ expected_txid[i];
                    }
                    SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port)
                }
                _ => return None,
            };
            let candidate = P2pCandidate {
                kind: P2pCandidateKind::Reflexive,
                addr,
            };
            return candidate.is_wire_valid().then_some(addr);
        }
        let padded = attr_len.checked_add(3)? & !3;
        offset = val_start.checked_add(padded)?;
        if offset > packet.len() {
            return None;
        }
    }
    None
}

/// Sends RFC 5389 STUN Binding Requests to `stun_addr` from `socket` (retrying at 0, 150, and
/// 400 ms within a 1.2 s budget), strictly checking reply source address, `0x0101`, magic cookie,
/// 12-byte transaction ID, and `XOR-MAPPED-ADDRESS`, and returns the observed `SocketAddr`.
pub async fn probe_stun(socket: &UdpSocket, stun_addr: &str) -> Option<SocketAddr> {
    let txid = random_bytes::<12>()?;
    let request = encode_stun_binding_request(&txid);
    probe_udp(socket, stun_addr, &request, |packet, from, target| {
        let from_matches =
            from.port() == target.port() && from.ip().to_canonical() == target.ip().to_canonical();
        from_matches
            .then(|| parse_stun_binding_response(packet, &txid))
            .flatten()
    })
    .await
}

/// Queries the OS routing table (without emitting packets) for the local unicast egress IP used
/// to reach `target`, so WebRTC's `primary_base` matches the NIC and IP family that sent STUN.
pub(crate) fn local_egress_ip(target: SocketAddr, include_loopback: bool) -> Option<IpAddr> {
    let bind_addr = match target {
        SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    };
    let sock = std::net::UdpSocket::bind(bind_addr).ok()?;
    sock.connect(target).ok()?;
    let ip = sock.local_addr().ok()?.ip().to_canonical();
    is_usable_lan_ip(ip, include_loopback).then_some(ip)
}

/// Discovers local unicast LAN candidate addresses for `local_port` without sending network
/// packets. Loopback (`127.0.0.1` / `::1`) is excluded in production and included only when
/// `include_loopback` is true (e.g., against a loopback local rig).
pub fn gather_lan_candidates(local_port: u16, include_loopback: bool) -> Vec<P2pCandidate> {
    if local_port == 0 {
        return Vec::new();
    }
    let mut addrs: Vec<IpAddr> = Vec::new();
    for probe in [
        SocketAddr::from((Ipv4Addr::new(192, 0, 2, 1), 9)),
        SocketAddr::from((Ipv4Addr::new(10, 255, 255, 254), 9)),
        SocketAddr::from((Ipv4Addr::new(192, 168, 0, 1), 9)),
    ] {
        if let Some(ip) = local_egress_ip(probe, include_loopback) {
            if !addrs.contains(&ip) {
                addrs.push(ip);
            }
        }
    }
    if include_loopback {
        let lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
        if !addrs.contains(&lo) {
            addrs.push(lo);
        }
    }
    addrs
        .into_iter()
        .take(MAX_P2P_CANDIDATES)
        .map(|ip| P2pCandidate {
            kind: P2pCandidateKind::HostLan,
            addr: SocketAddr::new(ip, local_port),
        })
        .filter(P2pCandidate::is_wire_valid)
        .collect()
}

fn is_usable_lan_ip(ip: IpAddr, include_loopback: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            !v4.is_unspecified()
                && !v4.is_multicast()
                && !v4.is_broadcast()
                && !v4.is_link_local()
                && (include_loopback || !v4.is_loopback())
        }
        IpAddr::V6(v6) => {
            let is_link_local = v6.segments()[0] & 0xffc0 == 0xfe80;
            !v6.is_unspecified()
                && !v6.is_multicast()
                && !is_link_local
                && v6.to_ipv4_mapped().is_none()
                && (include_loopback || !v6.is_loopback())
        }
    }
}

/// Whether `ip` is in private/local LAN space (RFC 1918, loopback, or IPv6 ULA).
fn is_lan_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_private() || v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback() || (v6.segments()[0] & 0xfe00 == 0xfc00),
    }
}

/// Whether a relay URL targets loopback (`127.0.0.1`, `::1`, or `localhost`), enabling loopback
/// LAN candidates on local dev rigs without any test-only protocol seam.
pub(crate) fn is_loopback_relay(url: &str) -> bool {
    let rest = url
        .strip_prefix("ws://")
        .or_else(|| url.strip_prefix("wss://"))
        .unwrap_or(url);
    let authority = rest.split('/').next().unwrap_or("");
    if let Some(bracketed) = authority.strip_prefix('[') {
        return bracketed
            .split_once(']')
            .and_then(|(ip, _)| ip.parse::<Ipv6Addr>().ok())
            .is_some_and(|ip| ip.is_loopback());
    }
    let host = authority.split(':').next().unwrap_or("");
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
}

/// Runs simultaneous authenticated UDP hole punching on `socket` against `remote_candidates`.
///
/// Sends authenticated punch pings every 100 ms (up to 2.5 s), replies immediately with pongs to
/// valid pings (including peer-reflexive source addresses, which are added as punch targets), and
/// selects the winning address preferring lowest-RTT LAN over reflexive.
pub async fn punch_simultaneous(
    socket: &UdpSocket,
    remote_candidates: &[P2pCandidate],
    punch_keys: &PunchKeys,
    attempt_id: u8,
    is_host: bool,
) -> Option<PunchOutcome> {
    let local_is_v6 = socket.local_addr().ok()?.is_ipv6();
    let (send_dir, recv_dir) = if is_host {
        (PunchDir::HostToGuest, PunchDir::GuestToHost)
    } else {
        (PunchDir::GuestToHost, PunchDir::HostToGuest)
    };

    let mut targets: Vec<(SocketAddr, bool)> = Vec::new();
    for candidate in remote_candidates {
        if !candidate.is_wire_valid() || candidate.addr.is_ipv6() != local_is_v6 {
            continue;
        }
        let is_lan = candidate.kind == P2pCandidateKind::HostLan;
        if let Some(existing) = targets.iter_mut().find(|(addr, _)| *addr == candidate.addr) {
            existing.1 |= is_lan;
        } else {
            targets.push((candidate.addr, is_lan));
        }
    }

    let deadline = TimerInstant::now() + PUNCH_TIMEOUT;
    let mut next_ping_at = TimerInstant::now();
    let mut sent_pings: Vec<([u8; 8], SocketAddr, Instant, bool)> = Vec::new();
    let mut best: Option<PunchOutcome> = None;
    let mut grace_deadline: Option<TimerInstant> = None;
    let mut buf = [0u8; 256];

    loop {
        let now_timer = TimerInstant::now();
        if let Some(grace) = grace_deadline {
            if now_timer >= grace {
                return best;
            }
        }
        if now_timer >= deadline {
            return best;
        }
        if now_timer >= next_ping_at {
            let now_std = Instant::now();
            for &(target, is_lan) in &targets {
                let Some(nonce) = random_bytes::<8>() else {
                    continue;
                };
                let ping = punch_keys.encode_punch(PunchPacket {
                    kind: PunchKind::Ping,
                    attempt_id,
                    dir: send_dir,
                    nonce,
                });
                let _ = socket.send_to(&ping, target).await;
                if sent_pings.len() >= MAX_TRACKED_PINGS {
                    sent_pings.remove(0);
                }
                sent_pings.push((nonce, target, now_std, is_lan));
            }
            next_ping_at = now_timer + PUNCH_PING_EVERY;
        }

        let wake = [deadline, next_ping_at]
            .into_iter()
            .chain(grace_deadline)
            .min()
            .unwrap_or(deadline);

        tokio::select! {
            biased;
            () = sleep_until(wake) => {}
            recv = socket.recv_from(&mut buf) => match recv {
                Ok((len, from)) => {
                    let Some(packet) = punch_keys.verify_punch(&buf[..len], attempt_id, recv_dir) else {
                        continue;
                    };
                    match packet.kind {
                        PunchKind::Ping => {
                            let pong = punch_keys.encode_punch(PunchPacket {
                                kind: PunchKind::Pong,
                                attempt_id,
                                dir: send_dir,
                                nonce: packet.nonce,
                            });
                            let _ = socket.send_to(&pong, from).await;
                            // Peer-reflexive learning: if `from` is new, probe it back right away.
                            if targets.len() < MAX_P2P_CANDIDATES * 2
                                && !targets.iter().any(|(addr, _)| *addr == from)
                            {
                                let is_lan = is_lan_ip(from.ip());
                                targets.push((from, is_lan));
                                if let Some(nonce) = random_bytes::<8>() {
                                    let ping = punch_keys.encode_punch(PunchPacket {
                                        kind: PunchKind::Ping,
                                        attempt_id,
                                        dir: send_dir,
                                        nonce,
                                    });
                                    let _ = socket.send_to(&ping, from).await;
                                    if sent_pings.len() >= MAX_TRACKED_PINGS {
                                        sent_pings.remove(0);
                                    }
                                    sent_pings.push((nonce, from, Instant::now(), is_lan));
                                }
                            }
                        }
                        PunchKind::Pong => {
                            let Some((_, _, sent_at, is_lan)) = sent_pings
                                .iter()
                                .rfind(|(nonce, _, _, _)| *nonce == packet.nonce)
                                .copied()
                            else {
                                continue;
                            };
                            let rtt = Instant::now().saturating_duration_since(sent_at);
                            let outcome = PunchOutcome {
                                peer: from,
                                rtt,
                                is_lan,
                            };
                            let is_better = match best {
                                None => true,
                                Some(prev) => {
                                    (outcome.is_lan && !prev.is_lan)
                                        || (outcome.is_lan == prev.is_lan && outcome.rtt < prev.rtt)
                                }
                            };
                            if is_better {
                                best = Some(outcome);
                            }
                            let has_lan_target = targets.iter().any(|(_, lan)| *lan);
                            if outcome.is_lan || !has_lan_target {
                                return best;
                            }
                            // Reflexive won first while LAN targets exist: give LAN a short grace
                            // window so LAN wins if reachable.
                            grace_deadline.get_or_insert_with(|| {
                                (TimerInstant::now() + LAN_PREFER_GRACE).min(deadline)
                            });
                        }
                    }
                }
                Err(err) if is_transient_udp_error(err.kind()) => {}
                Err(_) => return best,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_stun_response(
        msg_type: [u8; 2],
        cookie: [u8; 4],
        txid: &[u8; 12],
        attrs: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::with_capacity(STUN_HEADER_LEN + attrs.len());
        out.extend_from_slice(&msg_type);
        out.extend_from_slice(&(attrs.len() as u16).to_be_bytes());
        out.extend_from_slice(&cookie);
        out.extend_from_slice(txid);
        out.extend_from_slice(attrs);
        out
    }

    fn xor_mapped_attr(addr: SocketAddr, txid: &[u8; 12]) -> Vec<u8> {
        let mut attr = Vec::new();
        attr.extend_from_slice(&STUN_ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
        let xport = (addr.port() ^ 0x2112).to_be_bytes();
        match addr.ip() {
            IpAddr::V4(v4) => {
                attr.extend_from_slice(&8u16.to_be_bytes());
                attr.extend_from_slice(&[0x00, 0x01, xport[0], xport[1]]);
                for (i, b) in v4.octets().iter().enumerate() {
                    attr.push(b ^ STUN_MAGIC_COOKIE[i]);
                }
            }
            IpAddr::V6(v6) => {
                attr.extend_from_slice(&20u16.to_be_bytes());
                attr.extend_from_slice(&[0x00, 0x02, xport[0], xport[1]]);
                let octets = v6.octets();
                for i in 0..4 {
                    attr.push(octets[i] ^ STUN_MAGIC_COOKIE[i]);
                }
                for i in 0..12 {
                    attr.push(octets[4 + i] ^ txid[i]);
                }
            }
        }
        attr
    }

    /// RFC 5389 STUN parser decodes IPv4 and IPv6 `XOR-MAPPED-ADDRESS` (skipping unknown padded
    /// attributes) and rejects wrong txid, magic cookie, error responses, and invalid P2P addrs.
    #[test]
    fn parse_stun_binding_response_validates_v4_v6_txid_and_rejects_invalid() {
        let txid = [
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc,
        ];
        // Include a padded 5-byte unknown attribute (8 bytes with padding) before XOR-MAPPED-ADDRESS.
        let mut attrs_v4 = vec![
            0x80, 0x22, 0x00, 0x05, b'R', b'D', b'X', b'1', b'!', 0, 0, 0,
        ];
        let v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 42)), 54321);
        attrs_v4.extend_from_slice(&xor_mapped_attr(v4, &txid));
        let pkt_v4 = build_stun_response(STUN_BINDING_SUCCESS, STUN_MAGIC_COOKIE, &txid, &attrs_v4);
        assert_eq!(parse_stun_binding_response(&pkt_v4, &txid), Some(v4));

        let v6 = SocketAddr::new(
            IpAddr::V6("2001:db8::42".parse::<Ipv6Addr>().unwrap()),
            54322,
        );
        let pkt_v6 = build_stun_response(
            STUN_BINDING_SUCCESS,
            STUN_MAGIC_COOKIE,
            &txid,
            &xor_mapped_attr(v6, &txid),
        );
        assert_eq!(parse_stun_binding_response(&pkt_v6, &txid), Some(v6));

        // Reject wrong txid, wrong cookie, error response, and port 0 / unspecified IP.
        let mut other_txid = txid;
        other_txid[0] ^= 0xff;
        assert_eq!(parse_stun_binding_response(&pkt_v4, &other_txid), None);
        let bad_cookie = build_stun_response(STUN_BINDING_SUCCESS, [0; 4], &txid, &attrs_v4);
        assert_eq!(parse_stun_binding_response(&bad_cookie, &txid), None);
        let err_resp = build_stun_response([0x01, 0x11], STUN_MAGIC_COOKIE, &txid, &attrs_v4);
        assert_eq!(parse_stun_binding_response(&err_resp, &txid), None);
        let port_zero = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 42)), 0);
        let pkt_port0 = build_stun_response(
            STUN_BINDING_SUCCESS,
            STUN_MAGIC_COOKIE,
            &txid,
            &xor_mapped_attr(port_zero, &txid),
        );
        assert_eq!(parse_stun_binding_response(&pkt_port0, &txid), None);
    }
}
