//! The splice's WebTransport endpoint (feature `webtransport`; §10.4, §10.5, §11.1 and §11.4 of
//! `docs/superpowers/specs/2026-11-18-guest-datagram-lane-design.md`): a page's carrier, which
//! the splice maps datagram for datagram to its pipe's lane.
//!
//! A CONNECT is accepted only for `/l/<token>` with no query, for a token handed in a `carrier`
//! answer that is unused, younger than `TOKEN_LIFE` and whose pipe is still paired and allowed.
//! The token is spent and the session bound to that pipe; a newer carrier of the pipe closes the
//! older. Anything else is refused with 404 and its connection closed.
//!
//! QUIC runs at a 1200-byte MTU from the first packet and never below, under a congestion
//! controller that never cuts: the host's pace is the one controller of the path, and RELAY_CEILING
//! (`lanes`) bounds what one pipe may send. Datagrams are handed to quinn with `send_datagram`,
//! which drops the oldest unsent one for a new one past the 1 MiB buffer and never waits.
//!
//! The endpoint allows the client one bidirectional stream, the CONNECT's: the session's id is
//! then 0, so its quarter stream id, which prefixes every datagram, takes one byte.
//!
//! What a connection that holds no token can cost is bounded: every connection answers a Retry
//! before it takes a place, one address holds at most PER_ADDRESS places, a connection has
//! CONNECT_TIME after its handshake to send its CONNECT, and the three unidirectional streams it
//! may open and its one bidirectional stream hold at most STREAM_WINDOW unread bytes each and
//! CONNECTION_WINDOW together. A token is found by its key in the endpoint's index, never by a
//! scan of the pipes.

use std::{
    collections::{HashMap, VecDeque},
    fmt,
    io::{self, IoSliceMut, Read},
    net::SocketAddr,
    path::Path,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock, Weak,
    },
    task::{Context, Poll},
};

use bytes::Bytes;
use quinn::{
    crypto::rustls::QuicServerConfig,
    udp::{RecvMeta, Transmit},
    AsyncUdpSocket, Runtime, UdpPoller,
};
use rustls::pki_types::{
    pem::PemObject, CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName,
};
use tokio::{
    sync::{watch, Semaphore},
    task::JoinHandle,
    time::{timeout, Duration, Instant},
};
use web_transport_quinn::{
    http::StatusCode, Request, Session, SessionError, WebTransportError as WireError,
};
use zeroize::Zeroizing;

use super::{
    lanes::{
        closed as lane_closed, host_lane_ok, to_carrier, Bucket, DatagramRoute, LaneSeat,
        LaneTransport, CEILING_BUCKET, HOST_LANE_PPS, RELAY_CEILING,
    },
    pipe_name, Hub, IpPrefix, Key, SeatId,
};
use crate::{
    lane::{AttachToken, CARRIER_PATH, HOST_CARRIER_PATH, MAX_DATAGRAM, TOKEN_LIFE},
    wire::FixedWindow,
};

/// The MTU quinn starts at and never goes below.
const MTU: u16 = 1200;
/// quinn's buffer of datagrams not yet sent (128 KiB); past it the oldest is dropped for a new one
/// so congested links cannot accumulate multi-frame stale bursts.
pub(crate) const SEND_BUFFER: usize = 128 * 1024;
/// Cumulative count of datagram send drops across splice QUIC/WS forwarding paths.
static DATAGRAM_SEND_DROPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Cumulative datagram send drops recorded by the splice carrier forwarding paths.
#[allow(dead_code)]
pub(crate) fn send_drops() -> u64 {
    DATAGRAM_SEND_DROPS.load(std::sync::atomic::Ordering::Relaxed)
}
/// PAGE_DATAGRAMS: the most datagrams a second from one carrier; the rest are dropped.
const PAGE_DATAGRAMS: u64 = 750;
/// The most carriers' connections at once, handshakes included: two for each pipe a splice seats
/// (one host QUIC lane and one page carrier).
const MOST_CARRIERS: usize = 1024;
/// How long a connection whose address answered the Retry has for its QUIC handshake.
const HANDSHAKE_TIME: Duration = Duration::from_secs(5);
/// How long a connection has after its handshake for its HTTP/3 settings and its CONNECT, and the
/// most the splice spends on its answer to an accepted CONNECT.
const CONNECT_TIME: Duration = Duration::from_secs(3);
/// Maximum time spent sending a 404 rejection and waiting for an unauthenticated CONNECT to close,
/// preventing rejected connections from pinning per-address permits for seconds.
const REJECT_DRAIN_TIME: Duration = Duration::from_millis(200);
/// Maximum size read from `--webtransport-key` (64 KiB).
const KEY_FILE_LIMIT: usize = 64 * 1024;
/// Maximum consecutive demux-only batches (`kept == 0`) drained in one `poll_recv` call before
/// yielding back to quinn's `EndpointDriver` so STUN/probe floods cannot starve QUIC.
const MAX_DEMUX_BATCHES: usize = 8;
/// The most connections one address holds at once, handshakes included. A page needs one; this
/// leaves room for several guests behind one NAT and for a page's reconnect while its old
/// connection drains, and keeps one address from taking more than a thirty-second part of
/// MOST_CARRIERS.
const PER_ADDRESS: usize = 16;
/// The unidirectional streams a browser's HTTP/3 opens: its control stream and its two QPACK
/// streams. The page opens no WebTransport stream of its own.
const UNI_STREAMS: u8 = 3;
/// What a connection may have sent on one stream and not yet been read. The splice reads only the
/// client's SETTINGS and its CONNECT, each a few hundred bytes; quinn holds whatever else arrives,
/// so these windows bound what one connection can make the splice keep.
const STREAM_WINDOW: u32 = 16 * 1024;
/// The same over all of a connection's streams.
const CONNECTION_WINDOW: u32 = 128 * 1024;
/// The page's datagrams quinn keeps until the carrier reads them: about a hundred, at a page's
/// rate of at most PAGE_DATAGRAMS a second, read as they come. Past it quinn drops the oldest.
const DATAGRAM_RECEIVE_BUFFER: usize = 128 * 1024;
/// Keeps an idle carrier open while the host's stream carries the session.
const KEEP_ALIVE: Duration = Duration::from_secs(5);
/// The rig's self-signed certificate lasts 13 days from an hour before it was made, inside the
/// 14 days WebTransport's `serverCertificateHashes` allows.
const SELF_SIGNED_DAYS: i64 = 13;
/// Maximum reflexive UDP probe echoes answered per minted probe token before it is spent.
const MAX_PROBE_ECHOES: u8 = 8;
/// RFC 5389 STUN header length, magic cookie, Binding Request/Success types, and XOR-MAPPED-ADDRESS.
const STUN_HEADER_LEN: usize = 20;
const STUN_MAGIC_COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];
const STUN_BINDING_REQUEST: [u8; 2] = [0x00, 0x01];
const STUN_BINDING_SUCCESS: [u8; 2] = [0x01, 0x01];
const STUN_ATTR_XOR_MAPPED_ADDRESS: [u8; 2] = [0x00, 0x20];
/// Maximum unauthenticated STUN Binding responses per second across the endpoint.
const STUN_RESPONSES_PER_SECOND: u64 = 256;
/// Maximum STUN Binding responses per second (and burst) per source IP prefix (IPv4 `/32`, IPv6 `/64`).
const STUN_PER_IP_PER_SECOND: u64 = 8;
/// Maximum reflexive UDP probe packets evaluated per second across the endpoint.
const PROBE_RESPONSES_PER_SECOND: u64 = 256;
/// Maximum reflexive UDP probe packets evaluated per second (and burst) per source IP prefix.
const PROBE_PER_IP_PER_SECOND: u64 = 16;
/// Bounded per-IP table size for UDP demux rate limiters.
const MAX_RATE_LIMIT_ENTRIES: usize = 4096;

/// The datagram lane's endpoint, as `rdx-guest-splice` is started with it: the UDP address it
/// listens on, the origin the page dials and the certificate it presents.
pub struct WebTransport {
    bind: SocketAddr,
    origin: String,
    tls: Arc<QuicServerConfig>,
    cert_sha256: Option<[u8; 32]>,
    is_rig: bool,
}

/// Why the endpoint was not set up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebTransportError {
    /// `--webtransport-url` is not `https://<authority>` in its one spelling.
    Url,
    /// The certificate chain could not be read, or is not one rustls takes.
    Certificate,
    /// The key could not be read, or is not the certificate's.
    Key,
    /// The certificate does not cover the host the URL names.
    Name,
    /// The self-signed certificate could not be made.
    SelfSigned,
}

impl std::fmt::Display for WebTransportError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use rdx_words::guest as words;
        out.write_str(match self {
            Self::Url => words::SPLICE_TOOL_WEBTRANSPORT_URL,
            Self::Certificate => words::SPLICE_TOOL_WEBTRANSPORT_CERTIFICATE,
            Self::Key => words::SPLICE_TOOL_WEBTRANSPORT_KEY,
            Self::Name => words::SPLICE_TOOL_WEBTRANSPORT_NAME,
            Self::SelfSigned => words::SPLICE_TOOL_WEBTRANSPORT_SELF_SIGNED,
        })
    }
}

impl std::error::Error for WebTransportError {}

impl WebTransport {
    /// `--webtransport-cert` and `--webtransport-key`: a PEM chain whose first certificate covers
    /// the host of `url`, and its key. `is_rig` is `--rig`.
    pub fn with_certificate(
        bind: SocketAddr,
        url: &str,
        cert: &Path,
        key: &Path,
        is_rig: bool,
    ) -> Result<Self, WebTransportError> {
        let (origin, name) = origin(url)?;
        let pem = std::fs::read(cert).map_err(|_| WebTransportError::Certificate)?;
        let chain = CertificateDer::pem_slice_iter(&pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| WebTransportError::Certificate)?;
        let leaf = chain.first().ok_or(WebTransportError::Certificate)?;
        let leaf =
            webpki::EndEntityCert::try_from(leaf).map_err(|_| WebTransportError::Certificate)?;
        leaf.verify_is_valid_for_subject_name(&name)
            .map_err(|_| WebTransportError::Name)?;
        let pem = read_key_file(key)?;
        let key = PrivateKeyDer::from_pem_slice(&pem).map_err(|_| WebTransportError::Key)?;
        Ok(Self {
            bind,
            origin,
            tls: tls(chain, key)?,
            cert_sha256: None,
            is_rig,
        })
    }

    /// `--webtransport-self-signed`, which only a rig's splice (`--rig`) takes: an ECDSA P-256
    /// certificate for the host of `url`, made now and valid for 13 days, whose SHA-256 goes to
    /// the page as `cert_sha256`.
    pub fn self_signed_rig(bind: SocketAddr, url: &str) -> Result<Self, WebTransportError> {
        let (origin, name) = origin(url)?;
        let made = |_| WebTransportError::SelfSigned;
        let pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(made)?;
        let host = match &name {
            ServerName::DnsName(dns) => dns.as_ref().to_owned(),
            ServerName::IpAddress(ip) => std::net::IpAddr::from(*ip).to_string(),
            _ => return Err(WebTransportError::Url),
        };
        let mut params = rcgen::CertificateParams::new(vec![host]).map_err(made)?;
        params.not_before = time::OffsetDateTime::now_utc() - time::Duration::hours(1);
        params.not_after = params.not_before + time::Duration::days(SELF_SIGNED_DAYS);
        let cert = params.self_signed(&pair).map_err(made)?;
        let digest = ring::digest::digest(&ring::digest::SHA256, cert.der());
        let cert_sha256 = digest
            .as_ref()
            .try_into()
            .map_err(|_| WebTransportError::SelfSigned)?;
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pair.serialize_der()));
        Ok(Self {
            bind,
            origin,
            tls: tls(vec![cert.der().clone()], key)?,
            cert_sha256: Some(cert_sha256),
            is_rig: true,
        })
    }
}

/// Reads a private key PEM from a regular, non-world-accessible file bounded to [`KEY_FILE_LIMIT`]
/// bytes, wiping the PEM buffer on drop. Group-readable keys (`0640 root:rdx-direct`) remain
/// accepted on Unix while world-accessible keys (`mode & 0o007 != 0`) are refused.
fn read_key_file(path: &Path) -> Result<Zeroizing<Vec<u8>>, WebTransportError> {
    let file = std::fs::File::open(path).map_err(|_| WebTransportError::Key)?;
    let meta = file.metadata().map_err(|_| WebTransportError::Key)?;
    if !meta.is_file() {
        return Err(WebTransportError::Key);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o007 != 0 {
            return Err(WebTransportError::Key);
        }
    }
    let mut pem = Zeroizing::new(Vec::new());
    file.take((KEY_FILE_LIMIT + 1) as u64)
        .read_to_end(&mut pem)
        .map_err(|_| WebTransportError::Key)?;
    if pem.len() > KEY_FILE_LIMIT {
        return Err(WebTransportError::Key);
    }
    Ok(pem)
}

/// `url` as the origin the page dials, `https://<host>[:<port>]` spelled as browsers spell it
/// (lower-case host, no default port, nothing after the authority), and its host as a name.
fn origin(url: &str) -> Result<(String, ServerName<'static>), WebTransportError> {
    let parsed = url::Url::parse(url).map_err(|_| WebTransportError::Url)?;
    let serialized = parsed.origin().ascii_serialization();
    if parsed.scheme() != "https" || serialized != url {
        return Err(WebTransportError::Url);
    }
    let name = match parsed.host().ok_or(WebTransportError::Url)? {
        url::Host::Domain(domain) => {
            ServerName::try_from(domain.to_owned()).map_err(|_| WebTransportError::Url)?
        }
        url::Host::Ipv4(ip) => ServerName::from(std::net::IpAddr::V4(ip)),
        url::Host::Ipv6(ip) => ServerName::from(std::net::IpAddr::V6(ip)),
    };
    Ok((serialized, name))
}

/// TLS 1.3 with the HTTP/3 ALPN and the `ring` provider, never a provider chosen elsewhere.
fn tls(
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<Arc<QuicServerConfig>, WebTransportError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| WebTransportError::Certificate)?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|_| WebTransportError::Key)?;
    config.alpn_protocols = vec![web_transport_quinn::ALPN.as_bytes().to_vec()];
    QuicServerConfig::try_from(config)
        .map(Arc::new)
        .map_err(|_| WebTransportError::Certificate)
}

/// What the splice's pipes need of the endpoint.
pub(super) struct Carriers {
    origin: String,
    probe_addr: String,
    cert_sha256: Option<[u8; 32]>,
    is_rig: bool,
    /// Every token handed to a page and not yet used, too old or forgotten with its pipe. Taken
    /// only with the splice's slots held, after them.
    tokens: std::sync::Mutex<Tokens>,
}

/// A token's key in the index: SHA-256 of its raw 32 bytes, avoiding any heap allocation on UDP
/// probe lookups while keeping lookup timing independent of the token.
pub(super) type TokenKey = [u8; 32];

fn key_bytes(raw: &[u8; 32]) -> TokenKey {
    let digest = ring::digest::digest(&ring::digest::SHA256, raw);
    let mut key = [0; 32];
    key.copy_from_slice(digest.as_ref());
    key
}

fn key(token: &AttachToken) -> TokenKey {
    key_bytes(token.as_bytes())
}

/// The index of the tokens handed out: each by its key, and every key in the order handed, so
/// that the old ones go from the front.
#[derive(Default)]
struct Tokens {
    by_key: HashMap<TokenKey, Handed>,
    order: VecDeque<(TokenKey, Instant)>,
}

/// Which side of the splice an attach or probe token belongs to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum TokenRole {
    /// Guest page carrier on `/l/<token>`.
    Guest,
    /// Host QUIC datagram lane on `/h/<token>`.
    Host,
    /// Reflexive UDP probe token demuxed on the splice's UDP port.
    Probe,
}

/// The pipe a token was handed for, its role, remaining echo budget, pipe liveness flag (for
/// lock-free probe checks), and when it was minted.
struct Handed {
    key: Key,
    pipe: [u8; 16],
    role: TokenRole,
    remaining_echoes: u8,
    alive: Option<Arc<AtomicBool>>,
    at: Instant,
}

impl Tokens {
    /// Lets go of every token handed TOKEN_LIFE or more before `now`.
    fn prune(&mut self, now: Instant) {
        while let Some(&(key, at)) = self.order.front() {
            if now.saturating_duration_since(at) < TOKEN_LIFE {
                break;
            }
            if self.by_key.get(&key).is_some_and(|handed| handed.at == at) {
                self.by_key.remove(&key);
            }
            self.order.pop_front();
        }
    }
}

impl Carriers {
    /// `https://<authority>`, which the page's Content-Security-Policy lets it connect to.
    pub(super) fn origin(&self) -> &str {
        &self.origin
    }

    pub(super) fn is_rig(&self) -> bool {
        self.is_rig
    }

    /// The `url` of a guest `carrier` answer (`/l`).
    pub(super) fn carrier_url(&self) -> String {
        format!("{}{CARRIER_PATH}", self.origin)
    }

    /// The `url` of a host `lane-offer` QUIC carrier (`/h`).
    pub(super) fn host_carrier_url(&self) -> String {
        format!("{}{HOST_CARRIER_PATH}", self.origin)
    }

    /// The UDP `host:port` that hosts and guests send reflexive UDP probe requests to.
    pub(super) fn probe_addr(&self) -> &str {
        &self.probe_addr
    }

    pub(super) fn cert_sha256(&self) -> Option<[u8; 32]> {
        self.cert_sha256
    }

    /// A fresh guest token for `pipe` of `slot_key`, kept in the index, and its key.
    pub(super) fn mint(
        &self,
        slot_key: Key,
        pipe: [u8; 16],
        now: Instant,
    ) -> Option<(AttachToken, TokenKey)> {
        self.mint_for(slot_key, pipe, TokenRole::Guest, 1, None, now)
    }

    /// A fresh host token for `pipe` of `slot_key`, kept in the index, and its key.
    pub(super) fn mint_host(
        &self,
        slot_key: Key,
        pipe: [u8; 16],
        now: Instant,
    ) -> Option<(AttachToken, TokenKey)> {
        self.mint_for(slot_key, pipe, TokenRole::Host, 1, None, now)
    }

    /// A fresh reflexive UDP probe token for `pipe` of `slot_key`, kept in the index for up to
    /// [`MAX_PROBE_ECHOES`] echoes until [`TOKEN_LIFE`] passes or `alive` becomes false.
    pub(super) fn mint_probe(
        &self,
        slot_key: Key,
        pipe: [u8; 16],
        alive: Arc<AtomicBool>,
        now: Instant,
    ) -> Option<(AttachToken, TokenKey)> {
        self.mint_for(
            slot_key,
            pipe,
            TokenRole::Probe,
            MAX_PROBE_ECHOES,
            Some(alive),
            now,
        )
    }

    fn mint_for(
        &self,
        slot_key: Key,
        pipe: [u8; 16],
        role: TokenRole,
        remaining_echoes: u8,
        alive: Option<Arc<AtomicBool>>,
        now: Instant,
    ) -> Option<(AttachToken, TokenKey)> {
        let token = AttachToken::random()?;
        let token_key = key(&token);
        let mut tokens = self.tokens.lock().expect("carrier tokens");
        tokens.prune(now);
        tokens.by_key.insert(
            token_key,
            Handed {
                key: slot_key,
                pipe,
                role,
                remaining_echoes,
                alive,
                at: now,
            },
        );
        tokens.order.push_back((token_key, now));
        Some((token, token_key))
    }

    /// Lets go of `keys`, whose pipe's lanes stopped.
    pub(super) fn forget(&self, keys: &[TokenKey]) {
        if keys.is_empty() {
            return;
        }
        let mut tokens = self.tokens.lock().expect("carrier tokens");
        for key in keys {
            tokens.by_key.remove(key);
        }
    }
}

/// Recognizes minimal RFC 5389 STUN Binding Requests (`0x0001` with magic cookie `0x2112A442`
/// and a valid 4-byte-aligned body length). Strictly disjoint from QUIC (`buf[0] >= 0x40`) and
/// RDXP reflexive probe packets (`buf[1..5] == b"RDXP"`).
fn is_stun_binding_request(packet: &[u8]) -> bool {
    if packet.len() < STUN_HEADER_LEN {
        return false;
    }
    if packet[0..2] != STUN_BINDING_REQUEST || packet[4..8] != STUN_MAGIC_COOKIE {
        return false;
    }
    let body_len = u16::from_be_bytes([packet[2], packet[3]]) as usize;
    body_len.is_multiple_of(4) && STUN_HEADER_LEN.checked_add(body_len) == Some(packet.len())
}

/// Encodes a 32-byte (IPv4) or 44-byte (IPv6) RFC 5389 STUN Binding Success Response containing
/// `XOR-MAPPED-ADDRESS` for `from` and echoing `request[8..20]` as the transaction ID.
fn encode_stun_binding_response(request: &[u8], from: SocketAddr) -> ([u8; 44], usize) {
    let mut out = [0u8; 44];
    let txid = &request[8..20];
    out[0..2].copy_from_slice(&STUN_BINDING_SUCCESS);
    out[4..8].copy_from_slice(&STUN_MAGIC_COOKIE);
    out[8..20].copy_from_slice(txid);
    out[20..22].copy_from_slice(&STUN_ATTR_XOR_MAPPED_ADDRESS);
    let xport = (from.port() ^ 0x2112).to_be_bytes();
    out[26..28].copy_from_slice(&xport);
    match from.ip().to_canonical() {
        std::net::IpAddr::V4(v4) => {
            out[2..4].copy_from_slice(&12u16.to_be_bytes());
            out[22..24].copy_from_slice(&8u16.to_be_bytes());
            out[25] = 0x01;
            let octets = v4.octets();
            for i in 0..4 {
                out[28 + i] = octets[i] ^ STUN_MAGIC_COOKIE[i];
            }
            (out, 32)
        }
        std::net::IpAddr::V6(v6) => {
            out[2..4].copy_from_slice(&24u16.to_be_bytes());
            out[22..24].copy_from_slice(&20u16.to_be_bytes());
            out[25] = 0x02;
            let octets = v6.octets();
            for i in 0..4 {
                out[28 + i] = octets[i] ^ STUN_MAGIC_COOKIE[i];
            }
            for i in 0..12 {
                out[32 + i] = octets[4 + i] ^ txid[i];
            }
            (out, 44)
        }
    }
}

/// Bounded per-IP-prefix token bucket ahead of an overarching global bucket. Checking the per-IP
/// bucket first prevents a single source from draining the global budget for other senders.
struct RateLimiter {
    global: Bucket,
    per_ip: HashMap<IpPrefix, Bucket>,
    order: VecDeque<IpPrefix>,
    ip_capacity: u64,
    ip_per_second: u64,
    max_entries: usize,
}

impl RateLimiter {
    fn new(global_pps: u64, ip_pps: u64, max_entries: usize, now: Instant) -> Self {
        Self {
            global: Bucket::new(global_pps, global_pps, now),
            per_ip: HashMap::new(),
            order: VecDeque::new(),
            ip_capacity: ip_pps,
            ip_per_second: ip_pps,
            max_entries,
        }
    }

    fn allow(&mut self, ip: std::net::IpAddr, now: Instant) -> bool {
        let prefix = IpPrefix::of(ip);
        if let Some(bucket) = self.per_ip.get_mut(&prefix) {
            if !bucket.take(1, now) {
                return false;
            }
            return self.global.take(1, now);
        }
        if !self.global.take(1, now) {
            return false;
        }
        if self.per_ip.len() >= self.max_entries {
            while let Some(oldest) = self.order.pop_front() {
                if self.per_ip.remove(&oldest).is_some() {
                    break;
                }
            }
        }
        let mut bucket = Bucket::new(self.ip_capacity, self.ip_per_second, now);
        let _ = bucket.take(1, now);
        self.per_ip.insert(prefix, bucket);
        self.order.push_back(prefix);
        true
    }
}

/// Wraps `quinn`'s Tokio UDP socket so authenticated 64-byte reflexive probe requests
/// (`[0x00, 'R', 'D', 'X', 'P', 0x01, ...]`) and minimal RFC 5389 STUN Binding Requests
/// (`[0x00, 0x01, ..., 0x21, 0x12, 0xA4, 0x42, ...]`) are answered on the same UDP port without
/// disturbing QUIC/WebTransport traffic or disabling `quinn-udp`'s GSO/GRO/ECN path.
struct DemuxUdpSocket {
    inner: Arc<dyn AsyncUdpSocket>,
    hub: Arc<OnceLock<Weak<Hub>>>,
    stun_rate: std::sync::Mutex<RateLimiter>,
    probe_rate: std::sync::Mutex<RateLimiter>,
}

impl fmt::Debug for DemuxUdpSocket {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("DemuxUdpSocket")
            .field("inner", &self.inner)
            .finish()
    }
}

impl DemuxUdpSocket {
    fn handle_probe(&self, packet: &[u8], from: SocketAddr, src_ip: Option<std::net::IpAddr>) {
        if from.port() == 0 {
            return;
        }
        let now = Instant::now();
        let allowed = self
            .probe_rate
            .lock()
            .expect("probe rate")
            .allow(from.ip(), now);
        if !allowed {
            return;
        }
        let Some(req) = rdx_guest::p2p::decode_probe_request(packet) else {
            return;
        };
        let Some(hub) = self.hub.get().and_then(Weak::upgrade) else {
            return;
        };
        if !claim_probe(&hub, &req.token, now) {
            return;
        }
        let response = rdx_guest::p2p::encode_probe_response(&req.token, &req.nonce, from);
        let transmit = Transmit {
            destination: from,
            ecn: None,
            contents: &response,
            segment_size: None,
            src_ip,
        };
        let _ = self.inner.try_send(&transmit);
    }

    fn handle_stun(&self, packet: &[u8], from: SocketAddr, src_ip: Option<std::net::IpAddr>) {
        if from.port() == 0 {
            return;
        }
        let allowed = self
            .stun_rate
            .lock()
            .expect("stun rate")
            .allow(from.ip(), Instant::now());
        if !allowed {
            return;
        }
        let (response, len) = encode_stun_binding_response(packet, from);
        let transmit = Transmit {
            destination: from,
            ecn: None,
            contents: &response[..len],
            segment_size: None,
            src_ip,
        };
        let _ = self.inner.try_send(&transmit);
    }

    fn demux_datagram(
        &self,
        packet: &[u8],
        from: SocketAddr,
        src_ip: Option<std::net::IpAddr>,
    ) -> bool {
        if packet.len() == rdx_guest::p2p::PROBE_REQ_LEN && rdx_guest::p2p::is_probe_request(packet)
        {
            self.handle_probe(packet, from, src_ip);
            return true;
        }
        if is_stun_binding_request(packet) {
            self.handle_stun(packet, from, src_ip);
            return true;
        }
        false
    }
}

impl AsyncUdpSocket for DemuxUdpSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Arc::clone(&self.inner).create_io_poller()
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        self.inner.try_send(transmit)
    }

    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let mut demux_only = 0usize;
        loop {
            let count = match self.inner.poll_recv(cx, bufs, meta) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Ready(Ok(0)) => return Poll::Ready(Ok(0)),
                Poll::Ready(Ok(count)) => count,
            };
            let mut kept = 0usize;
            for i in 0..count {
                let mut m = meta[i];
                let stride = if m.stride == 0 || m.stride >= m.len {
                    m.len
                } else {
                    m.stride
                };
                if stride == m.len {
                    if self.demux_datagram(&bufs[i][..m.len], m.addr, m.dst_ip) {
                        continue;
                    }
                    if kept != i {
                        let (left, right) = bufs.split_at_mut(i);
                        left[kept][..m.len].copy_from_slice(&right[0][..m.len]);
                        meta[kept] = m;
                    }
                    kept += 1;
                    continue;
                }
                // Linux UDP GRO coalesced multiple segments of size `stride` (final segment
                // `<= stride`) into `bufs[i][..m.len]`. Demux each segment individually so
                // coalesced STUN/RDXP packets are answered instead of passed to quinn, and
                // compact any remaining QUIC segments preserving `m.stride`.
                let mut out_len = 0usize;
                let mut offset = 0usize;
                while offset < m.len {
                    let end = (offset + stride).min(m.len);
                    let seg_len = end - offset;
                    let consumed = self.demux_datagram(&bufs[i][offset..end], m.addr, m.dst_ip);
                    if !consumed {
                        if kept == i {
                            if out_len != offset {
                                bufs[i].copy_within(offset..end, out_len);
                            }
                        } else {
                            let (left, right) = bufs.split_at_mut(i);
                            left[kept][out_len..out_len + seg_len]
                                .copy_from_slice(&right[0][offset..end]);
                        }
                        out_len += seg_len;
                    }
                    offset = end;
                }
                if out_len > 0 {
                    m.len = out_len;
                    m.stride = stride.min(out_len);
                    meta[kept] = m;
                    kept += 1;
                }
            }
            if kept > 0 {
                return Poll::Ready(Ok(kept));
            }
            demux_only += 1;
            if demux_only >= MAX_DEMUX_BATCHES {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        self.inner.max_transmit_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

/// Derives `<host>:<port>` from a validated `https://<authority>` origin string.
fn probe_addr_of(origin: &str) -> String {
    let parsed = url::Url::parse(origin).expect("validated origin");
    let host = parsed.host_str().expect("validated host");
    let port = parsed.port_or_known_default().unwrap_or(443);
    format!("{host}:{port}")
}

/// The endpoint's socket and the task that accepts its connections.
pub(super) struct Endpoint {
    endpoint: quinn::Endpoint,
    hub: Arc<OnceLock<Weak<Hub>>>,
    task: Option<JoinHandle<()>>,
}

/// Binds the endpoint's UDP socket; it accepts nothing until [`Endpoint::serve`].
pub(super) fn open(config: WebTransport) -> std::io::Result<(Carriers, Endpoint)> {
    let mut server = quinn::ServerConfig::with_crypto(config.tls);
    server.transport_config(Arc::new(transport()));
    let socket = std::net::UdpSocket::bind(config.bind)?;
    let runtime: Arc<dyn Runtime> = Arc::new(quinn::TokioRuntime);
    let inner = runtime.wrap_udp_socket(socket)?;
    let hub = Arc::new(OnceLock::new());
    let now = Instant::now();
    let demux = Arc::new(DemuxUdpSocket {
        inner,
        hub: Arc::clone(&hub),
        stun_rate: std::sync::Mutex::new(RateLimiter::new(
            STUN_RESPONSES_PER_SECOND,
            STUN_PER_IP_PER_SECOND,
            MAX_RATE_LIMIT_ENTRIES,
            now,
        )),
        probe_rate: std::sync::Mutex::new(RateLimiter::new(
            PROBE_RESPONSES_PER_SECOND,
            PROBE_PER_IP_PER_SECOND,
            MAX_RATE_LIMIT_ENTRIES,
            now,
        )),
    });
    let endpoint = quinn::Endpoint::new_with_abstract_socket(
        quinn::EndpointConfig::default(),
        Some(server),
        demux,
        runtime,
    )?;
    let probe_addr = probe_addr_of(&config.origin);
    let carriers = Carriers {
        origin: config.origin,
        probe_addr,
        cert_sha256: config.cert_sha256,
        is_rig: config.is_rig,
        tokens: std::sync::Mutex::default(),
    };
    Ok((
        carriers,
        Endpoint {
            endpoint,
            hub,
            task: None,
        },
    ))
}

fn transport() -> quinn::TransportConfig {
    let mut transport = quinn::TransportConfig::default();
    transport
        .initial_mtu(MTU)
        .min_mtu(MTU)
        .datagram_send_buffer_size(SEND_BUFFER)
        .congestion_controller_factory(Arc::new(FixedWindow))
        .keep_alive_interval(Some(KEEP_ALIVE))
        .max_concurrent_bidi_streams(1u8.into())
        .max_concurrent_uni_streams(UNI_STREAMS.into())
        .stream_receive_window(STREAM_WINDOW.into())
        .receive_window(CONNECTION_WINDOW.into())
        .datagram_receive_buffer_size(Some(DATAGRAM_RECEIVE_BUFFER))
        // §10.5's `max` is reckoned at the 1200-byte MTU, and no datagram the splice hands on is
        // longer, so probing for a larger path buys nothing.
        .mtu_discovery_config(None);
    transport
}

impl Endpoint {
    /// Accepts carriers. Every connection is first sent a Retry, so that only an address that
    /// answers it, never a spoofed one, takes a place: one of MOST_CARRIERS, and one of its
    /// address's PER_ADDRESS. It costs a page one round trip, once a session, while its stream
    /// carries the session meanwhile.
    pub(super) fn serve(&mut self, hub: Arc<Hub>) {
        let _ = self.hub.set(Arc::downgrade(&hub));
        let endpoint = self.endpoint.clone();
        let carriers = Arc::new(Semaphore::new(MOST_CARRIERS));
        let addresses = Arc::new(Addresses::default());
        self.task = Some(tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                if !incoming.remote_address_validated() {
                    if let Err(refused) = incoming.retry() {
                        refused.into_incoming().refuse();
                    }
                    continue;
                }
                let address = IpPrefix::of(incoming.remote_address().ip());
                let Some(place) = Addresses::take(&addresses, address) else {
                    incoming.refuse();
                    continue;
                };
                let Ok(permit) = Arc::clone(&carriers).try_acquire_owned() else {
                    incoming.refuse();
                    continue;
                };
                let hub = Arc::clone(&hub);
                tokio::spawn(async move {
                    carrier(hub, incoming).await;
                    drop(permit);
                    drop(place);
                });
            }
        }));
    }

    /// Accepts no more carriers and closes those open.
    pub(super) fn stop(&self) {
        if let Some(task) = &self.task {
            task.abort();
        }
        self.endpoint.close(0u32.into(), b"");
    }

    pub(super) fn local_addr(&self) -> Option<SocketAddr> {
        self.endpoint.local_addr().ok()
    }
}

/// How many connections each normalized IP prefix (IPv4 `/32`, IPv6 `/64`) holds now.
#[derive(Default)]
struct Addresses(std::sync::Mutex<HashMap<IpPrefix, usize>>);

/// One connection's place among its address prefix's.
struct Place {
    addresses: Arc<Addresses>,
    address: IpPrefix,
}

impl Addresses {
    /// A place for one more connection from `address`, unless it holds PER_ADDRESS already.
    fn take(addresses: &Arc<Self>, address: IpPrefix) -> Option<Place> {
        let mut held = addresses.0.lock().expect("carrier addresses");
        let count = held.entry(address).or_insert(0);
        if *count >= PER_ADDRESS {
            return None;
        }
        *count += 1;
        Some(Place {
            addresses: Arc::clone(addresses),
            address,
        })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut held = self.addresses.0.lock().expect("carrier addresses");
        if let Some(count) = held.get_mut(&self.address) {
            *count -= 1;
            if *count == 0 {
                held.remove(&self.address);
            }
        }
    }
}

/// One connection to the endpoint, from its handshake to its close.
async fn carrier(hub: Arc<Hub>, incoming: quinn::Incoming) {
    let Ok(Ok(connection)) = timeout(HANDSHAKE_TIME, incoming).await else {
        return;
    };
    let Ok(Ok(request)) = timeout(CONNECT_TIME, Request::accept(connection.clone())).await else {
        connection.close(0u32.into(), b"");
        return;
    };
    let claimed = token(&request.url).and_then(|(role, tok)| {
        claim(&hub, role, &tok, Instant::now()).map(|(slot_key, pipe)| (role, slot_key, pipe))
    });
    let Some((role, slot_key, pipe)) = claimed else {
        let _ = timeout(REJECT_DRAIN_TIME, async {
            let _ = request.reject(StatusCode::NOT_FOUND).await;
            let _ = connection.closed().await;
        })
        .await;
        connection.close(0u32.into(), b"");
        return;
    };
    let Ok(Ok(session)) = timeout(CONNECT_TIME, request.ok()).await else {
        connection.close(0u32.into(), b"");
        return;
    };
    let session = Arc::new(session);
    match role {
        TokenRole::Guest => {
            let Some((carrier, stop, route)) = bind(&hub, slot_key, pipe, Arc::clone(&session))
            else {
                session.close(0, b"");
                return;
            };
            run(&hub, &route, carrier, &session, stop).await;
            session.close(0, b"");
            closed(&hub, slot_key, pipe, carrier);
        }
        TokenRole::Host => {
            let Some((lane, stop, route)) = bind_host(&hub, slot_key, pipe, Arc::clone(&session))
            else {
                session.close(0, b"");
                return;
            };
            run_host(&hub, &route, lane, &session, stop).await;
            session.close(0, b"");
            if let Some(offer) = lane_closed(&hub, slot_key, pipe, lane) {
                offer.deliver();
            }
        }
        TokenRole::Probe => unreachable!("CONNECT never claims Probe tokens"),
    }
}

/// The role and token of a CONNECT to `/l/<token>` (guest) or `/h/<token>` (host), with no query
/// and no fragment.
fn token(url: &url::Url) -> Option<(TokenRole, AttachToken)> {
    if url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    let path = url.path();
    let (role, raw) = if let Some(rest) = path.strip_prefix(CARRIER_PATH) {
        (TokenRole::Guest, rest.strip_prefix('/')?)
    } else {
        let rest = path.strip_prefix(HOST_CARRIER_PATH)?;
        (TokenRole::Host, rest.strip_prefix('/')?)
    };
    Some((role, AttachToken::parse(raw)?))
}

/// Spends `token` if a pipe holds it with matching `role`, unused and younger than [`TOKEN_LIFE`],
/// and names that pipe if it is still paired and allowed. A role mismatch refuses without spending
/// the token.
fn claim(hub: &Hub, role: TokenRole, token: &AttachToken, now: Instant) -> Option<(Key, [u8; 16])> {
    let carriers = hub.carriers.as_ref()?;
    let token_key = key(token);
    let slots = hub.slots.lock().expect("splice slots");
    let handed = {
        let mut tokens = carriers.tokens.lock().expect("carrier tokens");
        tokens.prune(now);
        if tokens.by_key.get(&token_key)?.role != role {
            return None;
        }
        tokens.by_key.remove(&token_key)?
    };
    let slot = slots.get(&handed.key)?;
    let has_seats = slot.host.is_some() && slot.guest.is_some();
    let host_ok = role == TokenRole::Guest
        || slot
            .host
            .as_ref()
            .is_some_and(|host| host_lane_ok(handed.key, host));
    let pairing = slot
        .pairing
        .as_ref()
        .filter(|pairing| pairing.pipe == handed.pipe)?;
    let is_young = now.saturating_duration_since(handed.at) < TOKEN_LIFE;
    let is_open = has_seats && host_ok && pairing.allowed && !pairing.lanes.is_stopped;
    (is_young && is_open).then_some((handed.key, handed.pipe))
}

/// Checks a reflexive UDP probe token without ever locking `hub.slots`: requires
/// `TokenRole::Probe`, age `< TOKEN_LIFE`, live pipe (`alive == true`), and remaining echo budget
/// (`<= MAX_PROBE_ECHOES`). Guest/host tokens are rejected without spending them; expired,
/// exhausted, or closed-pipe probe tokens are evicted.
fn claim_probe(hub: &Hub, raw_token: &[u8; 32], now: Instant) -> bool {
    let Some(carriers) = hub.carriers.as_ref() else {
        return false;
    };
    let token_key = key_bytes(raw_token);
    let mut tokens = carriers.tokens.lock().expect("carrier tokens");
    tokens.prune(now);
    let Some(handed) = tokens.by_key.get_mut(&token_key) else {
        return false;
    };
    if handed.role != TokenRole::Probe {
        return false;
    }
    let is_young = now.saturating_duration_since(handed.at) < TOKEN_LIFE;
    let is_alive = handed
        .alive
        .as_ref()
        .is_some_and(|alive| alive.load(Ordering::Acquire));
    if !is_young || !is_alive || handed.remaining_echoes == 0 {
        tokens.by_key.remove(&token_key);
        return false;
    }
    handed.remaining_echoes -= 1;
    if handed.remaining_echoes == 0 {
        tokens.by_key.remove(&token_key);
    }
    true
}

/// Binds `session` to `pipe`, closing the carrier bound before it, if the pipe is still paired
/// and allowed.
fn bind(
    hub: &Hub,
    slot_key: Key,
    pipe: [u8; 16],
    session: Arc<Session>,
) -> Option<(SeatId, watch::Receiver<bool>, Arc<DatagramRoute>)> {
    let mut slots = hub.slots.lock().expect("splice slots");
    let pairing = slots
        .get_mut(&slot_key)?
        .pairing
        .as_mut()
        .filter(|pairing| pairing.pipe == pipe && pairing.allowed && !pairing.lanes.is_stopped)?;
    let carrier = SeatId(pipe_name()?);
    let (stop, stopped) = watch::channel(false);
    let seat = CarrierSeat {
        id: carrier,
        stop,
        session,
    };
    pairing.lanes.route.set_carrier(carrier, seat.link());
    let route = Arc::clone(&pairing.lanes.route);
    if let Some(older) = pairing.lanes.carrier.replace(seat) {
        older.stop();
    }
    Some((carrier, stopped, route))
}

/// Binds a host QUIC `session` as `pipe`'s host lane, replacing any older host lane, clearing any
/// outstanding lane nonce, and waking waiting guest `carrier?` asks.
fn bind_host(
    hub: &Hub,
    slot_key: Key,
    pipe: [u8; 16],
    session: Arc<Session>,
) -> Option<(SeatId, watch::Receiver<bool>, Arc<DatagramRoute>)> {
    let mut slots = hub.slots.lock().expect("splice slots");
    let slot = slots.get_mut(&slot_key)?;
    let host_ok = slot
        .host
        .as_ref()
        .is_some_and(|host| host_lane_ok(slot_key, host));
    if !host_ok {
        return None;
    }
    let pairing = slot
        .pairing
        .as_mut()
        .filter(|pairing| pairing.pipe == pipe && pairing.allowed && !pairing.lanes.is_stopped)?;
    let lane = SeatId(pipe_name()?);
    let (stop, stopped) = watch::channel(false);
    pairing.lanes.nonce = None;
    pairing.lanes.host_token = None;
    pairing
        .lanes
        .route
        .set_lane(lane, LaneTransport::Quic(Arc::clone(&session)));
    let route = Arc::clone(&pairing.lanes.route);
    if let Some(older) = pairing
        .lanes
        .lane
        .replace(LaneSeat::quic(lane, stop, session))
    {
        older.stop();
    }
    pairing.lanes.attached.send_replace(());
    Some((lane, stopped, route))
}

/// Hands the host QUIC lane's datagrams to the pipe's guest carrier until the lane closes or is
/// stopped: each non-empty and at most `MAX_DATAGRAM` bytes, metered through [`HOST_LANE_PPS`],
/// `RELAY_CEILING` and `Handing`, without locking `hub.slots` or copying payloads.
async fn run_host(
    hub: &Hub,
    route: &DatagramRoute,
    lane: SeatId,
    session: &Session,
    mut stop: watch::Receiver<bool>,
) {
    let now = Instant::now();
    let mut ceiling = Bucket::new(CEILING_BUCKET, RELAY_CEILING, now);
    let mut pps = Bucket::new(HOST_LANE_PPS, HOST_LANE_PPS, now);
    loop {
        tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => return,
            read = session.read_datagram() => match read {
                Ok(datagram) => {
                    if !datagram.is_empty()
                        && datagram.len() <= MAX_DATAGRAM
                        && pps.take(1, Instant::now())
                    {
                        to_carrier(hub, route, lane, datagram, &mut ceiling);
                    }
                }
                Err(SessionError::WebTransportError(WireError::UnknownSession)) => {}
                Err(_) => return,
            },
        }
    }
}

/// Hands the page's datagrams to the pipe's lane until the carrier closes or is stopped: each
/// non-empty and at most `MAX_DATAGRAM` bytes, at most [`PAGE_DATAGRAMS`] a second.
async fn run(
    hub: &Hub,
    route: &DatagramRoute,
    carrier: SeatId,
    session: &Session,
    mut stop: watch::Receiver<bool>,
) {
    let mut rate = Bucket::new(PAGE_DATAGRAMS, PAGE_DATAGRAMS, Instant::now());
    loop {
        tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => return,
            read = session.read_datagram() => match read {
                Ok(datagram) => {
                    if !datagram.is_empty()
                        && datagram.len() <= MAX_DATAGRAM
                        && rate.take(1, Instant::now())
                    {
                        to_lane(hub, route, carrier, datagram);
                    }
                }
                // A datagram of another session id is dropped, as any other the splice cannot use.
                Err(SessionError::WebTransportError(WireError::UnknownSession)) => {}
                Err(_) => return,
            },
        }
    }
}

/// Forwards a datagram from the page to the pipe's host lane via its per-pipe [`DatagramRoute`]
/// (zero `hub.slots` lock, zero payload copies): directly via QUIC `send_datagram` when the host
/// lane is QUIC, or queued to the WS writer otherwise; with no lane attached it is dropped.
fn to_lane(hub: &Hub, route: &DatagramRoute, carrier: SeatId, datagram: Bytes) {
    if datagram.is_empty() {
        return;
    }
    let Some((transport, handing)) = route.active_lane(carrier, hub.meter.as_deref()) else {
        return;
    };
    match transport {
        LaneTransport::Ws(queue) => {
            let dropped = {
                let mut items = queue.items.lock().expect("lane queue");
                let dropped = (items.len() >= TO_LANE_QUEUE)
                    .then(|| items.pop_front().map(|(_, handing)| handing))
                    .flatten();
                items.push_back((datagram, handing));
                dropped
            };
            queue.ready.notify_one();
            if let Some(dropped) = dropped {
                DATAGRAM_SEND_DROPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                dropped.finish(None, hub.meter.as_deref());
            }
        }
        LaneTransport::Quic(session) => {
            let length = datagram.len() as u64;
            let is_sent = session.send_datagram(datagram).is_ok();
            if !is_sent {
                DATAGRAM_SEND_DROPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            handing.finish(is_sent.then_some(length), hub.meter.as_deref());
        }
    }
}

/// The most datagrams from the page waiting for the lane's writer; past it the oldest is dropped,
/// uncounted.
const TO_LANE_QUEUE: usize = 64;

/// The carrier `carrier` of `pipe` closed: it is let go.
fn closed(hub: &Hub, slot_key: Key, pipe: [u8; 16], carrier: SeatId) {
    let mut slots = hub.slots.lock().expect("splice slots");
    if let Some(lanes) = slots
        .get_mut(&slot_key)
        .and_then(|slot| slot.pairing.as_mut())
        .filter(|pairing| pairing.pipe == pipe)
        .map(|pairing| &mut pairing.lanes)
    {
        if lanes.carrier.as_ref().is_some_and(|own| own.id == carrier) {
            lanes.route.clear_carrier(carrier);
            lanes.carrier = None;
        }
    }
}

/// A page's carrier bound to a pipe.
pub(super) struct CarrierSeat {
    id: SeatId,
    stop: watch::Sender<bool>,
    session: Arc<Session>,
}

impl CarrierSeat {
    /// Signals the carrier to close, with code 0, without waiting.
    pub(super) fn stop(&self) {
        let _ = self.stop.send(true);
    }

    pub(super) fn link(&self) -> CarrierLink {
        CarrierLink(Arc::clone(&self.session))
    }
}

/// What a lane hands its datagrams to.
#[derive(Clone)]
pub(super) struct CarrierLink(Arc<Session>);

impl CarrierLink {
    /// One datagram to the page, never waiting: past quinn's buffer the oldest unsent one goes.
    pub(super) fn send(&self, datagram: Bytes) -> bool {
        let is_sent = self.0.send_datagram(datagram).is_ok();
        if !is_sent {
            DATAGRAM_SEND_DROPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        is_sent
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::Duration;

    use super::*;
    use crate::splice::lanes::tests::{fixture_with, Fixture};

    /// The fixture's pipe on a splice with a rig's endpoint, and that endpoint's tokens.
    fn served() -> (Fixture, Arc<Carriers>) {
        let any = SocketAddr::from(([127, 0, 0, 1], 0));
        let config = WebTransport::self_signed_rig(any, "https://localhost:4433").unwrap();
        let (carriers, _endpoint) = open(config).unwrap();
        let carriers = Arc::new(carriers);
        (fixture_with(Some(Arc::clone(&carriers))), carriers)
    }

    /// A guest token handed to the fixture's page at `at`.
    fn handed(fixture: &Fixture, carriers: &Arc<Carriers>, at: Instant) -> AttachToken {
        let mut token = None;
        fixture.slot(|slot| {
            let pairing = slot.pairing.as_mut().unwrap();
            let pipe = pairing.pipe;
            token = pairing
                .lanes
                .hand_token(carriers, Key::Link(fixture.id), pipe, at);
        });
        token.expect("a token")
    }

    /// A host token handed to the fixture's host at `at`.
    fn handed_host(fixture: &Fixture, carriers: &Arc<Carriers>, at: Instant) -> AttachToken {
        let mut token = None;
        fixture.slot(|slot| {
            let pairing = slot.pairing.as_mut().unwrap();
            let pipe = pairing.pipe;
            token = pairing
                .lanes
                .hand_host_token(carriers, Key::Link(fixture.id), pipe, at);
        });
        token.expect("a host token")
    }

    fn is_kept(carriers: &Carriers) -> bool {
        !carriers.tokens.lock().unwrap().by_key.is_empty()
    }

    /// A token opens a carrier once, only for its own role while it is younger than TOKEN_LIFE
    /// and its pipe is allowed; a role mismatch refuses without spending it, while one that is too
    /// old or whose pipe is not allowed is spent all the same.
    #[tokio::test]
    async fn a_token_is_taken_once_while_young_on_an_allowed_pipe() {
        let (fixture, carriers) = served();
        let young = fixture.now + TOKEN_LIFE - Duration::from_millis(1);
        let old = fixture.now + TOKEN_LIFE;
        let token = handed(&fixture, &carriers, fixture.now);
        let other = AttachToken::random().unwrap();
        assert!(
            claim(&fixture.hub, TokenRole::Guest, &other, fixture.now).is_none(),
            "never handed"
        );
        // Guest token is refused on the host role without spending it.
        assert!(
            claim(&fixture.hub, TokenRole::Host, &token, young).is_none(),
            "guest token on host role"
        );
        assert_eq!(
            claim(&fixture.hub, TokenRole::Guest, &token, young).map(|(key, _)| key),
            Some(Key::Link(fixture.id))
        );
        assert!(
            claim(&fixture.hub, TokenRole::Guest, &token, young).is_none(),
            "used"
        );

        let host_token = handed_host(&fixture, &carriers, fixture.now);
        // Host token is refused on the guest role without spending it.
        assert!(
            claim(&fixture.hub, TokenRole::Guest, &host_token, young).is_none(),
            "host token on guest role"
        );
        assert_eq!(
            claim(&fixture.hub, TokenRole::Host, &host_token, young).map(|(key, _)| key),
            Some(Key::Link(fixture.id))
        );
        assert!(
            claim(&fixture.hub, TokenRole::Host, &host_token, young).is_none(),
            "host token used"
        );

        let token = handed(&fixture, &carriers, fixture.now);
        assert!(
            claim(&fixture.hub, TokenRole::Guest, &token, old).is_none(),
            "too old"
        );
        assert!(
            claim(&fixture.hub, TokenRole::Guest, &token, fixture.now).is_none(),
            "and gone"
        );

        let token = handed(&fixture, &carriers, fixture.now);
        fixture.slot(|slot| slot.pairing.as_mut().unwrap().allowed = false);
        assert!(
            claim(&fixture.hub, TokenRole::Guest, &token, fixture.now).is_none(),
            "not allowed"
        );
        fixture.slot(|slot| slot.pairing.as_mut().unwrap().allowed = true);
        assert!(
            claim(&fixture.hub, TokenRole::Guest, &token, fixture.now).is_none(),
            "and spent"
        );
        assert!(!is_kept(&carriers));
    }

    /// The endpoint keeps no token past its pipe: not once the pipe's lanes stop, and not once
    /// its pairing goes, and none past TOKEN_LIFE once another is handed.
    #[tokio::test]
    async fn the_endpoint_forgets_a_pipes_tokens_with_the_pipe_and_with_age() {
        let (fixture, carriers) = served();
        let token = handed(&fixture, &carriers, fixture.now);
        let host_token = handed_host(&fixture, &carriers, fixture.now);
        fixture.slot(|slot| slot.pairing.as_mut().unwrap().lanes.stop());
        assert!(!is_kept(&carriers), "kept after the lanes stopped");
        assert!(claim(&fixture.hub, TokenRole::Guest, &token, fixture.now).is_none());
        assert!(claim(&fixture.hub, TokenRole::Host, &host_token, fixture.now).is_none());

        let (fixture, carriers) = served();
        handed(&fixture, &carriers, fixture.now);
        handed_host(&fixture, &carriers, fixture.now);
        fixture.slot(|slot| slot.pairing = None);
        assert!(!is_kept(&carriers), "kept after the pairing went");

        let (fixture, carriers) = served();
        handed(&fixture, &carriers, fixture.now);
        let later = handed(&fixture, &carriers, fixture.now + TOKEN_LIFE);
        assert_eq!(
            carriers.tokens.lock().unwrap().by_key.len(),
            1,
            "an old token kept"
        );
        assert!(claim(
            &fixture.hub,
            TokenRole::Guest,
            &later,
            fixture.now + TOKEN_LIFE
        )
        .is_some());
    }

    /// `--webtransport-url` goes verbatim into the page's Content-Security-Policy and into every
    /// `carrier` answer, so only an origin in the one spelling a browser compares is taken.
    #[test]
    fn the_url_is_an_origin_in_its_one_spelling() {
        assert_eq!(
            origin("https://relay.example:4433").unwrap().0,
            "https://relay.example:4433"
        );
        assert_eq!(
            origin("https://[2001:db8::1]:4433").unwrap().0,
            "https://[2001:db8::1]:4433"
        );
        assert_eq!(origin("https://192.0.2.1").unwrap().0, "https://192.0.2.1");
        for refused in [
            "http://relay.example",
            "https://relay.example/",
            "https://relay.example/l",
            "https://relay.example:443",
            "https://Relay.example",
            "https://relay.example?x",
            "https://user@relay.example",
            "relay.example",
            "",
        ] {
            assert_eq!(
                origin(refused).err(),
                Some(WebTransportError::Url),
                "{refused}"
            );
        }
    }

    /// Decodes a STUN Binding Success Response's `XOR-MAPPED-ADDRESS` attribute per RFC 5389 §15.2.
    fn decode_stun_xor_mapped(resp: &[u8], expected_txid: &[u8; 12]) -> Option<SocketAddr> {
        if resp.len() < 32 || resp[0..2] != [0x01, 0x01] || resp[4..8] != STUN_MAGIC_COOKIE {
            return None;
        }
        if &resp[8..20] != expected_txid {
            return None;
        }
        let body_len = u16::from_be_bytes([resp[2], resp[3]]) as usize;
        if resp.len() != STUN_HEADER_LEN + body_len {
            return None;
        }
        if resp[20..22] != STUN_ATTR_XOR_MAPPED_ADDRESS || resp[24] != 0x00 {
            return None;
        }
        let attr_len = u16::from_be_bytes([resp[22], resp[23]]) as usize;
        let port = u16::from_be_bytes([resp[26], resp[27]]) ^ 0x2112;
        match (resp[25], attr_len) {
            (0x01, 8) if resp.len() == 32 => {
                let mut ip = [0u8; 4];
                for i in 0..4 {
                    ip[i] = resp[28 + i] ^ STUN_MAGIC_COOKIE[i];
                }
                Some(SocketAddr::from((ip, port)))
            }
            (0x02, 20) if resp.len() == 44 => {
                let mut ip = [0u8; 16];
                for i in 0..4 {
                    ip[i] = resp[28 + i] ^ STUN_MAGIC_COOKIE[i];
                }
                for i in 0..12 {
                    ip[4 + i] = resp[32 + i] ^ expected_txid[i];
                }
                Some(SocketAddr::from((ip, port)))
            }
            _ => None,
        }
    }

    fn make_stun_request(txid: [u8; 12]) -> [u8; 20] {
        let mut req = [0u8; 20];
        req[0..2].copy_from_slice(&STUN_BINDING_REQUEST);
        req[4..8].copy_from_slice(&STUN_MAGIC_COOKIE);
        req[8..20].copy_from_slice(&txid);
        req
    }

    /// RFC 5389 STUN Binding Request detection, `XOR-MAPPED-ADDRESS` encoding for IPv4,
    /// IPv4-mapped IPv6, and IPv6, and `DemuxUdpSocket::poll_recv` demuxing alongside QUIC and
    /// RDXP probe packets.
    #[tokio::test]
    async fn stun_binding_round_trips_ipv4_and_ipv6_without_matching_quic_or_rdxp() {
        use std::sync::Mutex;

        #[derive(Debug, Default)]
        struct FakeSocket {
            incoming: Mutex<std::collections::VecDeque<(Vec<u8>, SocketAddr)>>,
            sent: Mutex<Vec<(SocketAddr, Vec<u8>)>>,
        }

        #[derive(Debug)]
        struct FakePoller;
        impl UdpPoller for FakePoller {
            fn poll_writable(self: Pin<&mut Self>, _: &mut Context) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        impl AsyncUdpSocket for FakeSocket {
            fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
                Box::pin(FakePoller)
            }
            fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
                self.sent
                    .lock()
                    .unwrap()
                    .push((transmit.destination, transmit.contents.to_vec()));
                Ok(())
            }
            fn poll_recv(
                &self,
                _: &mut Context,
                bufs: &mut [IoSliceMut<'_>],
                meta: &mut [RecvMeta],
            ) -> Poll<io::Result<usize>> {
                let mut q = self.incoming.lock().unwrap();
                let mut n = 0;
                while n < bufs.len() && n < meta.len() {
                    let Some((pkt, addr)) = q.pop_front() else {
                        break;
                    };
                    bufs[n][..pkt.len()].copy_from_slice(&pkt);
                    meta[n] = RecvMeta {
                        addr,
                        len: pkt.len(),
                        stride: pkt.len(),
                        ecn: None,
                        dst_ip: None,
                    };
                    n += 1;
                }
                if n == 0 {
                    Poll::Pending
                } else {
                    Poll::Ready(Ok(n))
                }
            }
            fn local_addr(&self) -> io::Result<SocketAddr> {
                Ok(SocketAddr::from(([127, 0, 0, 1], 4433)))
            }
        }

        let txid_v4 = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98,
        ];
        let txid_v6 = [
            0x10, 0x32, 0x54, 0x76, 0x98, 0xba, 0xdc, 0xfe, 0xef, 0xcd, 0xab, 0x89,
        ];
        let req_v4 = make_stun_request(txid_v4);
        let req_v6 = make_stun_request(txid_v6);
        assert!(is_stun_binding_request(&req_v4));

        // QUIC long/short headers (>= 0x40), RDXP probes, truncated, and bad-length STUN do not match.
        let mut quic_long = req_v4;
        quic_long[0] = 0xc0;
        assert!(!is_stun_binding_request(&quic_long));
        let mut quic_short = req_v4;
        quic_short[0] = 0x40;
        assert!(!is_stun_binding_request(&quic_short));
        let rdxp = rdx_guest::p2p::encode_probe_request(&[0xaa; 32], &[0xbb; 16]);
        assert!(!is_stun_binding_request(&rdxp));
        assert!(!is_stun_binding_request(&req_v4[..19]));
        let mut bad_len = req_v4;
        bad_len[3] = 4;
        assert!(!is_stun_binding_request(&bad_len));

        // IPv4 (32B), IPv4-mapped IPv6 (canonicalized to 32B IPv4), and IPv6 (44B).
        let v4: SocketAddr = "192.0.2.42:54321".parse().unwrap();
        let (buf, len) = encode_stun_binding_response(&req_v4, v4);
        assert_eq!(len, 32);
        assert_eq!(decode_stun_xor_mapped(&buf[..len], &txid_v4), Some(v4));

        let v4_mapped: SocketAddr = "[::ffff:192.0.2.42]:54321".parse().unwrap();
        let (buf, len) = encode_stun_binding_response(&req_v4, v4_mapped);
        assert_eq!(len, 32);
        assert_eq!(decode_stun_xor_mapped(&buf[..len], &txid_v4), Some(v4));

        let v6: SocketAddr = "[2001:db8::1234:5678]:41234".parse().unwrap();
        let (buf, len) = encode_stun_binding_response(&req_v6, v6);
        assert_eq!(len, 44);
        assert_eq!(decode_stun_xor_mapped(&buf[..len], &txid_v6), Some(v6));

        // DemuxUdpSocket answers STUN IPv4 & IPv6 requests, swallows RDXP probes, and forwards
        // QUIC packets untouched and compacted in order.
        let fake = Arc::new(FakeSocket::default());
        {
            let mut q = fake.incoming.lock().unwrap();
            q.push_back((req_v4.to_vec(), v4));
            q.push_back((quic_long.to_vec(), v4));
            q.push_back((req_v6.to_vec(), v6));
            q.push_back((rdxp.to_vec(), v4));
            q.push_back((quic_short.to_vec(), v6));
        }
        let now = Instant::now();
        let demux = DemuxUdpSocket {
            inner: Arc::clone(&fake) as Arc<dyn AsyncUdpSocket>,
            hub: Arc::new(OnceLock::new()),
            stun_rate: Mutex::new(RateLimiter::new(
                STUN_RESPONSES_PER_SECOND,
                STUN_PER_IP_PER_SECOND,
                MAX_RATE_LIMIT_ENTRIES,
                now,
            )),
            probe_rate: Mutex::new(RateLimiter::new(
                PROBE_RESPONSES_PER_SECOND,
                PROBE_PER_IP_PER_SECOND,
                MAX_RATE_LIMIT_ENTRIES,
                now,
            )),
        };
        let mut storage = [[0u8; 128]; 5];
        let mut bufs: Vec<IoSliceMut<'_>> = storage
            .iter_mut()
            .map(|slot| IoSliceMut::new(&mut slot[..]))
            .collect();
        let mut meta = [RecvMeta::default(); 5];
        let waker = futures_util::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let Poll::Ready(Ok(kept)) = demux.poll_recv(&mut cx, &mut bufs, &mut meta) else {
            panic!("expected compacted QUIC batch");
        };
        assert_eq!(kept, 2);
        assert_eq!(&bufs[0][..meta[0].len], &quic_long);
        assert_eq!(meta[0].addr, v4);
        assert_eq!(&bufs[1][..meta[1].len], &quic_short);
        assert_eq!(meta[1].addr, v6);

        let sent = fake.sent.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].0, v4);
        assert_eq!(sent[0].1.len(), 32);
        assert_eq!(decode_stun_xor_mapped(&sent[0].1, &txid_v4), Some(v4));
        assert_eq!(sent[1].0, v6);
        assert_eq!(sent[1].1.len(), 44);
        assert_eq!(decode_stun_xor_mapped(&sent[1].1, &txid_v6), Some(v6));
    }

    /// DemuxUdpSocket bounds consecutive demux-only batches to prevent starving QUIC, enforces
    /// per-IP (IPv4 `/32` and IPv6 `/64`) STUN fairness ahead of the global bucket, and drops
    /// requests from port 0.
    #[tokio::test]
    async fn demux_bounds_flood_iterations_enforces_stun_fairness_and_drops_port_zero() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering as AtomicOrdering},
            Mutex,
        };

        #[derive(Debug, Default)]
        struct FloodSocket {
            incoming: Mutex<VecDeque<(Vec<u8>, SocketAddr)>>,
            sent: Mutex<Vec<(SocketAddr, Vec<u8>)>>,
            recv_calls: AtomicUsize,
        }

        #[derive(Debug)]
        struct NoopPoller;
        impl UdpPoller for NoopPoller {
            fn poll_writable(self: Pin<&mut Self>, _: &mut Context) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        impl AsyncUdpSocket for FloodSocket {
            fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
                Box::pin(NoopPoller)
            }
            fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
                self.sent
                    .lock()
                    .unwrap()
                    .push((transmit.destination, transmit.contents.to_vec()));
                Ok(())
            }
            fn poll_recv(
                &self,
                _: &mut Context,
                bufs: &mut [IoSliceMut<'_>],
                meta: &mut [RecvMeta],
            ) -> Poll<io::Result<usize>> {
                self.recv_calls.fetch_add(1, AtomicOrdering::Relaxed);
                let mut q = self.incoming.lock().unwrap();
                let Some((pkt, addr)) = q.pop_front() else {
                    return Poll::Pending;
                };
                bufs[0][..pkt.len()].copy_from_slice(&pkt);
                meta[0] = RecvMeta {
                    addr,
                    len: pkt.len(),
                    stride: pkt.len(),
                    ecn: None,
                    dst_ip: None,
                };
                Poll::Ready(Ok(1))
            }
            fn local_addr(&self) -> io::Result<SocketAddr> {
                Ok(SocketAddr::from(([127, 0, 0, 1], 4433)))
            }
        }

        struct CountingWaker(AtomicUsize);
        impl std::task::Wake for CountingWaker {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, AtomicOrdering::Relaxed);
            }
            fn wake_by_ref(self: &Arc<Self>) {
                self.0.fetch_add(1, AtomicOrdering::Relaxed);
            }
        }

        let fake = Arc::new(FloodSocket::default());
        let txid = [0x11; 12];
        let req = make_stun_request(txid);
        let flooder_a: SocketAddr = "[2001:db8:aaaa:bbbb::1]:5000".parse().unwrap();
        let flooder_b: SocketAddr = "[2001:db8:aaaa:bbbb::2]:5001".parse().unwrap();
        let innocent: SocketAddr = "198.51.100.7:5002".parse().unwrap();
        let port_zero: SocketAddr = "192.0.2.9:0".parse().unwrap();
        {
            let mut q = fake.incoming.lock().unwrap();
            // Port 0 must be dropped without spending budget.
            q.push_back((req.to_vec(), port_zero));
            // 12 packets split across two host IDs in the same IPv6 /64 share one 8-packet burst.
            for i in 0..12 {
                let src = if i % 2 == 0 { flooder_a } else { flooder_b };
                q.push_back((req.to_vec(), src));
            }
            // Innocent sender after the flood still gets answered.
            q.push_back((req.to_vec(), innocent));
        }
        let now = Instant::now();
        let demux = DemuxUdpSocket {
            inner: Arc::clone(&fake) as Arc<dyn AsyncUdpSocket>,
            hub: Arc::new(OnceLock::new()),
            stun_rate: Mutex::new(RateLimiter::new(
                STUN_RESPONSES_PER_SECOND,
                STUN_PER_IP_PER_SECOND,
                MAX_RATE_LIMIT_ENTRIES,
                now,
            )),
            probe_rate: Mutex::new(RateLimiter::new(
                PROBE_RESPONSES_PER_SECOND,
                PROBE_PER_IP_PER_SECOND,
                MAX_RATE_LIMIT_ENTRIES,
                now,
            )),
        };
        let wake_count = Arc::new(CountingWaker(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(Arc::clone(&wake_count));
        let mut cx = Context::from_waker(&waker);
        let mut storage = [0u8; 128];
        let mut bufs = [IoSliceMut::new(&mut storage[..])];
        let mut meta = [RecvMeta::default(); 1];

        // First poll must yield after exactly MAX_DEMUX_BATCHES (8) batches and schedule a wakeup.
        assert!(matches!(
            demux.poll_recv(&mut cx, &mut bufs, &mut meta),
            Poll::Pending
        ));
        assert_eq!(
            fake.recv_calls.load(AtomicOrdering::Relaxed),
            MAX_DEMUX_BATCHES
        );
        assert_eq!(wake_count.0.load(AtomicOrdering::Relaxed), 1);

        // Drain the remaining 6 packets in a second poll.
        assert!(matches!(
            demux.poll_recv(&mut cx, &mut bufs, &mut meta),
            Poll::Pending
        ));
        let sent = fake.sent.lock().unwrap();
        let flooder_replies = sent
            .iter()
            .filter(|(addr, _)| *addr == flooder_a || *addr == flooder_b)
            .count();
        let innocent_replies = sent.iter().filter(|(addr, _)| *addr == innocent).count();
        let zero_replies = sent.iter().filter(|(addr, _)| *addr == port_zero).count();
        assert_eq!(zero_replies, 0, "port 0 STUN request answered");
        assert_eq!(
            flooder_replies, STUN_PER_IP_PER_SECOND as usize,
            "IPv6 /64 flooder exceeded per-IP burst"
        );
        assert_eq!(innocent_replies, 1, "innocent sender starved by flooder");
    }

    /// `claim_probe` verifies token, role, budget, and pipe liveness without locking `hub.slots`,
    /// so spoofed UDP probe traffic cannot contend on the splice slots mutex.
    #[tokio::test]
    async fn claim_probe_checks_liveness_without_locking_slots() {
        let (fixture, carriers) = served();
        let mut token = None;
        fixture.slot(|slot| {
            let pairing = slot.pairing.as_mut().unwrap();
            let pipe = pairing.pipe;
            token =
                pairing
                    .lanes
                    .hand_probe_token(&carriers, Key::Link(fixture.id), pipe, fixture.now);
        });
        let token = token.expect("probe token");

        // Hold `hub.slots` across `claim_probe`: any attempt to lock `hub.slots` would deadlock.
        {
            let _held = fixture.hub.slots.lock().unwrap();
            assert!(claim_probe(&fixture.hub, token.as_bytes(), fixture.now));
        }

        // Stopping the pipe's lanes flips `alive` to false and evicts its tokens.
        fixture.slot(|slot| slot.pairing.as_mut().unwrap().lanes.stop());
        assert!(!claim_probe(&fixture.hub, token.as_bytes(), fixture.now));
    }

    /// `Addresses` keys WebTransport connection permits by IPv4 `/32` (with IPv4-mapped IPv6
    /// unwrapped) and IPv6 `/64` so one `/64` allocation shares one `PER_ADDRESS` cap.
    #[test]
    fn addresses_caps_ipv6_by_64_prefix_and_unwraps_ipv4_mapped() {
        let addresses = Arc::new(Addresses::default());
        let mut held = Vec::new();
        for host in 1..=PER_ADDRESS {
            let ip: std::net::IpAddr = format!("2001:db8:1:2::{host:x}").parse().unwrap();
            held.push(
                Addresses::take(&addresses, IpPrefix::of(ip)).expect("within /64 per-address cap"),
            );
        }
        let extra_same_64: std::net::IpAddr = "2001:db8:1:2::ffff".parse().unwrap();
        assert!(
            Addresses::take(&addresses, IpPrefix::of(extra_same_64)).is_none(),
            "17th address in same /64 must be refused"
        );
        let other_64: std::net::IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert!(Addresses::take(&addresses, IpPrefix::of(other_64)).is_some());

        let v4: std::net::IpAddr = "192.0.2.10".parse().unwrap();
        let v4_mapped: std::net::IpAddr = "::ffff:192.0.2.10".parse().unwrap();
        assert_eq!(IpPrefix::of(v4), IpPrefix::of(v4_mapped));
    }

    /// `read_key_file` rejects non-regular files, oversized (>64 KiB) files, and (on Unix)
    /// world-accessible keys while accepting group-readable `0640` keys.
    #[test]
    fn read_key_file_rejects_oversized_non_file_and_world_readable() {
        let dir =
            std::env::temp_dir().join(format!("rdx-carrier-key-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(read_key_file(&dir).err(), Some(WebTransportError::Key));

        let big = dir.join("big.key");
        std::fs::write(&big, vec![b'a'; KEY_FILE_LIMIT + 1]).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&big, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_eq!(read_key_file(&big).err(), Some(WebTransportError::Key));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let key = dir.join("perm.key");
            std::fs::write(&key, b"dummy").unwrap();
            std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(read_key_file(&key).err(), Some(WebTransportError::Key));
            std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o640)).unwrap();
            assert!(read_key_file(&key).is_ok());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
