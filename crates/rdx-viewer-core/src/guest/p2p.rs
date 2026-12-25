//! Native viewer side of bilateral Direct UDP P2P for guest links:
//!
//! - Strict parser for the splice's reflexive probe text messages (`{"v":1,"t":"probe",...}` and
//!   `{"v":1,"t":"no-probe"}`), ignoring unknown or malformed relay text messages (§10.2).
//! - Reflexive UDP probe client (0 / 150 / 400 ms retries within 1.2 s) and routing-table LAN
//!   candidate gatherer (skipping loopback in production; allowing loopback on loopback splices).
//! - Simultaneous authenticated UDP hole puncher (100 ms pings, 2.5 s timeout, LAN preference over
//!   reflexive, peer-reflexive learning, transient Windows `WSAECONNRESET` handling).
//! - Bilateral consent & datagram-upgrade state machine [`GuestP2p`] synced with [`Control`].

use crate::facade::{give_guest_p2p, GuestEvents, GuestP2pStatus, GuestRoute};
use rdx_guest::{
    datagram::{Refusal, Silence},
    p2p::{
        encode_probe_request, random_bytes, verify_probe_response, PunchDir, PunchKeys, PunchKind,
        PunchPacket,
    },
    LaneStep, Media, P2pCandidate, P2pCandidateKind, P2pCandidates, P2pConsent, PageSession,
    MAX_P2P_CANDIDATES,
};
use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant as StdInstant};
use tokio::net::{lookup_host, UdpSocket};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{sleep_until, Instant};

/// Relay text message sent to ask the splice for a reflexive UDP probe address and token.
pub(super) const PROBE_ASK_TEXT: &str = r#"{"v":1,"t":"probe?"}"#;
/// Maximum length of a relay text message (§10.2); longer messages are ignored.
const MAX_TEXT: usize = 1024;
/// How long to wait for the splice's reply to `probe?` before proceeding with LAN candidates only.
const PROBE_ASK_WAIT: Duration = Duration::from_millis(1200);
/// Total budget for reflexive UDP probing before proceeding with LAN-only candidates.
const PROBE_TIMEOUT: Duration = Duration::from_millis(1200);
/// Retransmission offsets for reflexive UDP probe requests (0 ms, 150 ms, 400 ms).
const PROBE_RETRY_OFFSETS: [Duration; 3] = [
    Duration::from_millis(0),
    Duration::from_millis(150),
    Duration::from_millis(400),
];
/// How long to wait for the host's `P2pCandidates` after sending ours.
const REMOTE_CANDIDATES_WAIT: Duration = Duration::from_millis(4000);
/// Interval between authenticated UDP punch ping rounds.
const PUNCH_PING_EVERY: Duration = Duration::from_millis(100);
/// Total timeout for simultaneous UDP hole punching.
const PUNCH_TIMEOUT: Duration = Duration::from_millis(2500);
/// Short grace window after a reflexive Pong while LAN targets are still unanswered.
const LAN_PREFER_GRACE: Duration = Duration::from_millis(120);
/// Maximum recent ping nonces retained for RTT measurement.
const MAX_TRACKED_PINGS: usize = 64;
/// Delay before retrying `DATAGRAM_HELLO(CARRIER_DIRECT_UDP)` after `Refusal::NoLane`/`Early`.
const HELLO_RETRY_DELAY: Duration = Duration::from_millis(150);
/// Maximum `NoLane`/`Early` retries while waiting for the host to finish attaching its UDP socket.
const MAX_HELLO_RETRIES: u8 = 12;
/// Maximum datagram payload requested for Direct UDP P2P (`MAX_DATAGRAM`).
const DIRECT_UDP_MAX_DATAGRAM: u16 = 1148;
/// RFC 5389 STUN header constants for pure-Rust `probe_stun`.
const STUN_HEADER_LEN: usize = 20;
const STUN_BINDING_REQUEST: [u8; 2] = [0x00, 0x01];
const STUN_BINDING_SUCCESS: [u8; 2] = [0x01, 0x01];
const STUN_MAGIC_COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];
const STUN_ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// Thread-safe Direct P2P state shared between the facade (`Running`) and the connection loop.
pub(super) struct Control {
    local_allow: AtomicBool,
    host_supported: AtomicBool,
    network_changed: AtomicBool,
    route: AtomicU8,
    status: AtomicU8,
    pub(super) wake: Notify,
}

impl Default for Control {
    fn default() -> Self {
        Self {
            local_allow: AtomicBool::new(false),
            host_supported: AtomicBool::new(false),
            network_changed: AtomicBool::new(false),
            route: AtomicU8::new(route_to_u8(GuestRoute::Relayed)),
            status: AtomicU8::new(status_to_u8(GuestP2pStatus::Off)),
            wake: Notify::new(),
        }
    }
}

impl Control {
    pub(super) fn set_local_allow(&self, allow: bool) {
        self.local_allow.store(allow, Ordering::Release);
        self.wake.notify_one();
    }

    pub(super) fn notify_network_changed(&self) {
        self.network_changed.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    pub(super) fn take_network_changed(&self) -> bool {
        self.network_changed.swap(false, Ordering::AcqRel)
    }

    pub(super) fn local_allow(&self) -> bool {
        self.local_allow.load(Ordering::Acquire)
    }

    pub(super) fn set_host_supported(&self, supported: bool) {
        self.host_supported.store(supported, Ordering::Release);
    }

    pub(super) fn host_supported(&self) -> bool {
        self.host_supported.load(Ordering::Acquire)
    }

    pub(super) fn set_route(&self, route: GuestRoute) {
        self.route.store(route_to_u8(route), Ordering::Release);
    }

    pub(super) fn route(&self) -> GuestRoute {
        u8_to_route(self.route.load(Ordering::Acquire))
    }

    pub(super) fn set_status(&self, status: GuestP2pStatus) {
        self.status.store(status_to_u8(status), Ordering::Release);
    }

    pub(super) fn status(&self) -> GuestP2pStatus {
        u8_to_status(self.status.load(Ordering::Acquire))
    }
}

const fn route_to_u8(route: GuestRoute) -> u8 {
    match route {
        GuestRoute::Relayed => 0,
        GuestRoute::ConnectingDirect => 1,
        GuestRoute::Direct => 2,
    }
}

const fn u8_to_route(value: u8) -> GuestRoute {
    match value {
        1 => GuestRoute::ConnectingDirect,
        2 => GuestRoute::Direct,
        _ => GuestRoute::Relayed,
    }
}

const fn status_to_u8(status: GuestP2pStatus) -> u8 {
    match status {
        GuestP2pStatus::UnsupportedByHost => 0,
        GuestP2pStatus::Off => 1,
        GuestP2pStatus::WaitingForHost => 2,
        GuestP2pStatus::WaitingForGuest => 3,
        GuestP2pStatus::Connecting => 4,
        GuestP2pStatus::Direct => 5,
        GuestP2pStatus::Unavailable => 6,
        GuestP2pStatus::HostOff => 7,
    }
}

const fn u8_to_status(value: u8) -> GuestP2pStatus {
    match value {
        0 => GuestP2pStatus::UnsupportedByHost,
        1 => GuestP2pStatus::Off,
        2 => GuestP2pStatus::WaitingForHost,
        3 => GuestP2pStatus::WaitingForGuest,
        4 => GuestP2pStatus::Connecting,
        5 => GuestP2pStatus::Direct,
        6 => GuestP2pStatus::Unavailable,
        7 => GuestP2pStatus::HostOff,
        _ => GuestP2pStatus::Off,
    }
}

/// Outbound messages emitted by [`GuestP2p`] for `Connection` to send on the WebSocket.
#[derive(Default)]
pub(super) struct Out {
    /// Already-sealed Noise messages (`P2pConsent`, `P2pCandidates`, `DATAGRAM_HELLO`,
    /// `DATAGRAM_SILENT`), sent in strict FIFO order so Noise nonces never reorder and a guest
    /// consent revoke (`allow=false`) always reaches the host ahead of `DATAGRAM_SILENT`.
    pub(super) sealed: VecDeque<Vec<u8>>,
    /// Unencrypted relay JSON text messages (`{"v":1,"t":"probe?"}`).
    pub(super) texts: VecDeque<String>,
    /// Set strictly when `GuestP2p` seals and enqueues a `DATAGRAM_HELLO(CARRIER_DIRECT_UDP)`.
    pub(super) datagram_hello_sent: bool,
    /// Set when `GuestP2p` tears down a Direct UDP phase without leaving an open host-side attempt
    /// awaiting `LaneStep::Ended`/`Refused`.
    pub(super) datagram_attempt_dropped: bool,
}

/// Reply from the splice to `{"v":1,"t":"probe?"}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RelayProbeReply {
    Offered { addr: String, token: [u8; 32] },
    StunOnly { addr: String },
    Unavailable,
}

enum ProbeMode {
    Relay { addr: String, token: [u8; 32] },
    Stun { addr: String },
}

/// Successful hole-punch outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PunchOutcome {
    pub(super) peer: SocketAddr,
    pub(super) rtt: Duration,
    pub(super) is_lan: bool,
}

pub(super) struct Gathered {
    socket: Arc<UdpSocket>,
    candidates: Vec<P2pCandidate>,
}

pub(super) enum P2pEvent {
    Gathered(Option<Gathered>),
    Punched(Option<PunchOutcome>),
    Udp(std::io::Result<(usize, SocketAddr)>),
}

/// Punched Direct UDP socket attached to the guest session.
pub(super) struct DirectUdp {
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
    punch_keys: PunchKeys,
    attempt_id: u8,
    outcome: PunchOutcome,
}

/// What a received UDP packet on the punched Direct socket requires from `Connection`.
pub(super) enum UdpAction {
    /// Forward `buf[..len]` to `PageSession::datagram`.
    Datagram,
    /// Reply with an authenticated punch Pong to `SocketAddr`.
    Pong([u8; rdx_guest::p2p::PUNCH_PACKET_LEN], SocketAddr),
    /// Ignore the packet (wrong source, invalid punch MAC, or unexpected punch Pong).
    Ignore,
}

enum Phase {
    Idle,
    AwaitingProbe {
        attempt_id: u8,
        deadline: Instant,
        remote: Option<P2pCandidates>,
    },
    Gathering {
        attempt_id: u8,
        task: JoinHandle<Option<Gathered>>,
        remote: Option<P2pCandidates>,
    },
    AwaitingRemote {
        attempt_id: u8,
        socket: Arc<UdpSocket>,
        punch_keys: PunchKeys,
        deadline: Instant,
    },
    Punching {
        attempt_id: u8,
        socket: Arc<UdpSocket>,
        punch_keys: PunchKeys,
        task: JoinHandle<Option<PunchOutcome>>,
    },
    Direct {
        udp: DirectUdp,
        hello_sent: bool,
        switched: bool,
        retry_hello_at: Option<Instant>,
        hello_retries: u8,
    },
    Unavailable,
}

impl Phase {
    fn abort(&mut self) {
        match std::mem::replace(self, Self::Idle) {
            Self::Gathering { task, .. } => task.abort(),
            Self::Punching { task, .. } => task.abort(),
            _ => {}
        }
    }
}

/// Viewer-side bilateral Direct UDP P2P state machine for one connection attempt.
pub(super) struct GuestP2p {
    include_loopback: bool,
    admitted: bool,
    host_supported: bool,
    host_consent_seen: bool,
    host_allow: bool,
    announced_allow: Option<bool>,
    last_emitted: Option<(GuestRoute, GuestP2pStatus, bool)>,
    next_attempt_id: u8,
    phase: Phase,
}

impl Drop for GuestP2p {
    fn drop(&mut self) {
        self.phase.abort();
    }
}

impl GuestP2p {
    pub(super) fn new(splice_url: &str) -> Self {
        Self {
            include_loopback: is_loopback_splice(splice_url),
            admitted: false,
            host_supported: false,
            host_consent_seen: false,
            host_allow: false,
            announced_allow: None,
            last_emitted: None,
            next_attempt_id: 0,
            phase: Phase::Idle,
        }
    }

    pub(super) fn is_loopback(&self) -> bool {
        self.include_loopback
    }

    /// Outcome of the currently active Direct UDP punch, if one is active.
    pub(super) fn active_outcome(&self) -> Option<PunchOutcome> {
        match &self.phase {
            Phase::Direct { udp, .. } => Some(udp.outcome),
            _ => None,
        }
    }

    /// Emits `GuestEvents::on_guest_p2p` whenever `(route, status, host_supported)` changed.
    /// Returns `Some((route, status))` if a transition was emitted.
    pub(super) fn emit_if_changed(
        &mut self,
        shared: &Control,
        events: &dyn GuestEvents,
    ) -> Option<(GuestRoute, GuestP2pStatus)> {
        let current = (shared.route(), shared.status(), shared.host_supported());
        if self.last_emitted == Some(current) {
            return None;
        }
        self.last_emitted = Some(current);
        give_guest_p2p(events, current.0, current.1, current.2);
        Some((current.0, current.1))
    }

    pub(super) fn on_admitted(
        &mut self,
        host_supported: bool,
        shared: &Control,
        can_send_hello: bool,
        next_dg_attempt: &mut u8,
        page: &mut PageSession,
        out: &mut Out,
    ) {
        self.admitted = true;
        self.host_supported = host_supported;
        shared.set_host_supported(host_supported);
        self.sync(shared, can_send_hello, next_dg_attempt, page, out);
    }

    pub(super) fn on_host_consent(
        &mut self,
        consent: P2pConsent,
        shared: &Control,
        can_send_hello: bool,
        next_dg_attempt: &mut u8,
        page: &mut PageSession,
        out: &mut Out,
    ) {
        if !self.host_supported {
            return;
        }
        self.host_consent_seen = true;
        self.host_allow = consent.allow;
        self.sync(shared, can_send_hello, next_dg_attempt, page, out);
    }

    /// Re-gathers and re-punches after a network interface transition (such as Wi-Fi <-> cellular)
    /// whenever bilateral consent is active. Cycles `P2pConsent(false)` then `P2pConsent(true)` so
    /// the host also tears down the stale attempt and advances to the matching next `attempt_id`.
    pub(super) fn on_network_changed(
        &mut self,
        shared: &Control,
        can_send_hello: bool,
        next_dg_attempt: &mut u8,
        page: &mut PageSession,
        out: &mut Out,
    ) {
        if !self.is_bilateral(shared) || matches!(self.phase, Phase::Idle) {
            return;
        }
        out.texts.clear();
        if self.announced_allow == Some(true) {
            if let Ok(sealed) = page.seal(&Media::P2pConsent(P2pConsent {
                allow: false,
                can_probe: true,
            })) {
                out.sealed.push_back(sealed);
                self.announced_allow = Some(false);
            }
        }
        self.teardown_direct(page, out);
        self.sync(shared, can_send_hello, next_dg_attempt, page, out);
    }

    fn is_bilateral(&self, shared: &Control) -> bool {
        self.admitted && self.host_supported && shared.local_allow() && self.host_allow
    }

    pub(super) fn on_host_candidates(&mut self, candidates: P2pCandidates, shared: &Control) {
        if !self.is_bilateral(shared) {
            return;
        }
        match &mut self.phase {
            Phase::AwaitingProbe {
                attempt_id, remote, ..
            }
            | Phase::Gathering {
                attempt_id, remote, ..
            } if candidates.attempt_id == *attempt_id => {
                *remote = Some(candidates);
            }
            Phase::AwaitingRemote { attempt_id, .. } if candidates.attempt_id == *attempt_id => {
                let Phase::AwaitingRemote {
                    attempt_id,
                    socket,
                    punch_keys,
                    ..
                } = std::mem::replace(&mut self.phase, Phase::Idle)
                else {
                    unreachable!();
                };
                self.start_punching(attempt_id, socket, punch_keys, candidates.candidates);
            }
            _ => {}
        }
    }

    pub(super) fn on_probe_reply(&mut self, reply: RelayProbeReply, shared: &Control) {
        if !matches!(self.phase, Phase::AwaitingProbe { .. }) {
            return;
        }
        if !self.is_bilateral(shared) {
            self.phase.abort();
            self.update_shared(shared);
            return;
        }
        let Phase::AwaitingProbe {
            attempt_id, remote, ..
        } = std::mem::replace(&mut self.phase, Phase::Idle)
        else {
            unreachable!();
        };
        let probe = match reply {
            RelayProbeReply::Offered { addr, token } => Some(ProbeMode::Relay { addr, token }),
            RelayProbeReply::StunOnly { addr } => Some(ProbeMode::Stun { addr }),
            RelayProbeReply::Unavailable => None,
        };
        self.start_gathering(attempt_id, probe, remote);
    }

    pub(super) fn on_gathered(
        &mut self,
        gathered: Option<Gathered>,
        shared: &Control,
        page: &mut PageSession,
        out: &mut Out,
    ) {
        let Phase::Gathering {
            attempt_id, remote, ..
        } = std::mem::replace(&mut self.phase, Phase::Idle)
        else {
            return;
        };
        if !self.is_bilateral(shared) {
            self.update_shared(shared);
            return;
        }
        let (Some(gathered), Some(binding)) = (gathered, page.binding()) else {
            self.phase = Phase::Unavailable;
            self.update_shared(shared);
            return;
        };
        if let Ok(sealed) = page.seal(&Media::P2pCandidates(P2pCandidates {
            attempt_id,
            candidates: gathered.candidates,
        })) {
            out.sealed.push_back(sealed);
        }
        let punch_keys = PunchKeys::derive(&binding, attempt_id);
        if let Some(remote) = remote.filter(|r| r.attempt_id == attempt_id) {
            self.start_punching(attempt_id, gathered.socket, punch_keys, remote.candidates);
        } else {
            self.phase = Phase::AwaitingRemote {
                attempt_id,
                socket: gathered.socket,
                punch_keys,
                deadline: Instant::now() + REMOTE_CANDIDATES_WAIT,
            };
        }
        self.update_shared(shared);
    }

    pub(super) fn on_punched(
        &mut self,
        outcome: Option<PunchOutcome>,
        shared: &Control,
        can_send_hello: bool,
        next_dg_attempt: &mut u8,
        page: &mut PageSession,
        out: &mut Out,
    ) {
        let Phase::Punching {
            attempt_id,
            socket,
            punch_keys,
            ..
        } = std::mem::replace(&mut self.phase, Phase::Idle)
        else {
            return;
        };
        if !self.is_bilateral(shared) {
            self.update_shared(shared);
            return;
        }
        let Some(outcome) = outcome else {
            self.phase = Phase::Unavailable;
            self.update_shared(shared);
            return;
        };
        self.phase = Phase::Direct {
            udp: DirectUdp {
                socket,
                peer: outcome.peer,
                punch_keys,
                attempt_id,
                outcome,
            },
            hello_sent: false,
            switched: false,
            retry_hello_at: None,
            hello_retries: 0,
        };
        self.try_send_hello(can_send_hello, next_dg_attempt, page, out);
        self.update_shared(shared);
    }

    pub(super) fn on_lane_step(&mut self, step: LaneStep, shared: &Control, out: &mut Out) {
        match step {
            LaneStep::Answered => {}
            LaneStep::Switched { .. } => {
                if let Phase::Direct { switched, .. } = &mut self.phase {
                    *switched = true;
                }
            }
            LaneStep::Refused(Refusal::NoLane | Refusal::Early) => {
                if let Phase::Direct {
                    hello_sent,
                    retry_hello_at,
                    hello_retries,
                    ..
                } = &mut self.phase
                {
                    if *hello_retries < MAX_HELLO_RETRIES {
                        *hello_sent = false;
                        *hello_retries += 1;
                        *retry_hello_at = Some(Instant::now() + HELLO_RETRY_DELAY);
                    } else {
                        self.phase.abort();
                        self.phase = Phase::Unavailable;
                    }
                }
            }
            LaneStep::Refused(_) => {
                self.phase.abort();
                if shared.local_allow() && self.host_allow {
                    self.phase = Phase::Unavailable;
                }
            }
            LaneStep::KeysFailed(bytes) => {
                out.sealed.push_back(bytes);
                self.phase.abort();
                if shared.local_allow() && self.host_allow {
                    self.phase = Phase::Unavailable;
                }
            }
            LaneStep::Ended { .. } => {
                if matches!(
                    self.phase,
                    Phase::Direct {
                        hello_sent: true,
                        ..
                    }
                ) {
                    self.phase.abort();
                    if shared.local_allow() && self.host_allow {
                        self.phase = Phase::Unavailable;
                    }
                }
            }
        }
        self.update_shared(shared);
    }

    /// Called when `PageSession::datagram` or `datagram_timer` produced a sealed `DATAGRAM_SILENT`.
    pub(super) fn on_datagram_silent(&mut self, shared: &Control) {
        if matches!(self.phase, Phase::Direct { .. }) {
            self.phase.abort();
            if shared.local_allow() && self.host_allow {
                self.phase = Phase::Unavailable;
            }
            self.update_shared(shared);
        }
    }

    /// Called when the Direct UDP socket hits a non-transient I/O error: closes the socket,
    /// signals the host over the stream if an attempt is open, and falls back to Relayed.
    pub(super) fn on_udp_error(&mut self, shared: &Control, page: &mut PageSession, out: &mut Out) {
        self.teardown_direct(page, out);
        if shared.local_allow() && self.host_allow {
            self.phase = Phase::Unavailable;
        }
        self.update_shared(shared);
    }

    /// Reconciles local & host consent, timers, and pending `DATAGRAM_HELLO` sends.
    pub(super) fn sync(
        &mut self,
        shared: &Control,
        can_send_hello: bool,
        next_dg_attempt: &mut u8,
        page: &mut PageSession,
        out: &mut Out,
    ) {
        let local_allow = shared.local_allow();
        if !self.admitted {
            shared.set_route(GuestRoute::Relayed);
            shared.set_status(if local_allow {
                GuestP2pStatus::WaitingForHost
            } else {
                GuestP2pStatus::Off
            });
            return;
        }
        if !self.host_supported {
            self.phase.abort();
            self.update_shared(shared);
            return;
        }
        // Only send P2pConsent once the host advertised HOST_CAP_DIRECT_P2P. Seal it straight
        // into `out.sealed` so any revoke (`allow=false`) precedes `DATAGRAM_SILENT` on the wire.
        if self.announced_allow != Some(local_allow) {
            self.announced_allow = Some(local_allow);
            if let Ok(sealed) = page.seal(&Media::P2pConsent(P2pConsent {
                allow: local_allow,
                can_probe: true,
            })) {
                out.sealed.push_back(sealed);
            }
        }
        let bilateral = local_allow && self.host_allow;
        if !bilateral {
            out.texts.clear();
            if !matches!(self.phase, Phase::Idle) {
                self.teardown_direct(page, out);
            }
            self.update_shared(shared);
            return;
        }
        let now = Instant::now();
        match &mut self.phase {
            Phase::Idle => {
                let attempt_id = self.next_attempt_id;
                self.next_attempt_id = self.next_attempt_id.wrapping_add(1);
                out.texts.push_back(PROBE_ASK_TEXT.to_owned());
                self.phase = Phase::AwaitingProbe {
                    attempt_id,
                    deadline: now + PROBE_ASK_WAIT,
                    remote: None,
                };
            }
            Phase::AwaitingProbe { deadline, .. } if now >= *deadline => {
                let Phase::AwaitingProbe {
                    attempt_id, remote, ..
                } = std::mem::replace(&mut self.phase, Phase::Idle)
                else {
                    unreachable!();
                };
                self.start_gathering(attempt_id, None, remote);
            }
            Phase::AwaitingRemote { deadline, .. } if now >= *deadline => {
                self.phase = Phase::Unavailable;
            }
            Phase::Direct { .. } => {
                self.try_send_hello(can_send_hello, next_dg_attempt, page, out);
            }
            Phase::AwaitingProbe { .. }
            | Phase::AwaitingRemote { .. }
            | Phase::Gathering { .. }
            | Phase::Punching { .. }
            | Phase::Unavailable => {}
        }
        self.update_shared(shared);
    }

    fn teardown_direct(&mut self, page: &mut PageSession, out: &mut Out) {
        let had_attempt = matches!(
            self.phase,
            Phase::Direct {
                hello_sent: true,
                ..
            }
        );
        self.phase.abort();
        if had_attempt {
            if let Ok((inputs, silent)) = page.datagram_silent_with_fallback(Silence::Carrier) {
                out.sealed.extend(inputs);
                out.sealed.push_back(silent);
                return;
            }
            let (inputs, silent) = page.datagram_end_with_fallback();
            out.sealed.extend(inputs);
            if let Some(silent) = silent {
                out.sealed.push_back(silent);
                return;
            }
        }
        out.datagram_attempt_dropped = true;
    }

    fn try_send_hello(
        &mut self,
        can_send_hello: bool,
        next_dg_attempt: &mut u8,
        page: &mut PageSession,
        out: &mut Out,
    ) {
        if !can_send_hello {
            return;
        }
        let Phase::Direct {
            hello_sent,
            retry_hello_at,
            ..
        } = &mut self.phase
        else {
            return;
        };
        if *hello_sent {
            return;
        }
        if retry_hello_at.is_some_and(|at| Instant::now() < at) {
            return;
        }
        let attempt = *next_dg_attempt;
        if let Ok(hello) = page.datagram_hello_direct(attempt, DIRECT_UDP_MAX_DATAGRAM) {
            *next_dg_attempt = next_dg_attempt.wrapping_add(1);
            *hello_sent = true;
            *retry_hello_at = None;
            out.sealed.push_back(hello);
            out.datagram_hello_sent = true;
        }
    }

    fn start_gathering(
        &mut self,
        attempt_id: u8,
        probe: Option<ProbeMode>,
        remote: Option<P2pCandidates>,
    ) {
        let include_loopback = self.include_loopback;
        let task = tokio::spawn(async move {
            let socket = Arc::new(UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok()?);
            tune_udp_socket_buffers(&socket);
            let local_port = socket.local_addr().ok()?.port();
            let mut candidates = gather_lan_candidates(local_port, include_loopback);
            let observed = match probe {
                Some(ProbeMode::Relay { addr, token }) => {
                    probe_reflexive(&socket, &addr, &token, include_loopback).await
                }
                Some(ProbeMode::Stun { addr }) => {
                    probe_stun(&socket, &addr, include_loopback).await
                }
                None => None,
            };
            if let Some(observed) = observed {
                let candidate = P2pCandidate {
                    kind: P2pCandidateKind::Reflexive,
                    addr: observed,
                };
                if candidate.is_wire_valid()
                    && !candidates.iter().any(|c| c.addr == observed)
                    && candidates.len() < MAX_P2P_CANDIDATES
                {
                    candidates.push(candidate);
                }
            }
            Some(Gathered { socket, candidates })
        });
        self.phase = Phase::Gathering {
            attempt_id,
            task,
            remote,
        };
    }

    fn start_punching(
        &mut self,
        attempt_id: u8,
        socket: Arc<UdpSocket>,
        punch_keys: PunchKeys,
        remote_candidates: Vec<P2pCandidate>,
    ) {
        let sock = Arc::clone(&socket);
        let keys = punch_keys.clone();
        let task = tokio::spawn(async move {
            punch_simultaneous(&sock, &remote_candidates, &keys, attempt_id).await
        });
        self.phase = Phase::Punching {
            attempt_id,
            socket,
            punch_keys,
            task,
        };
    }

    fn update_shared(&self, shared: &Control) {
        if !self.host_supported {
            shared.set_route(GuestRoute::Relayed);
            shared.set_status(GuestP2pStatus::UnsupportedByHost);
            return;
        }
        let local = shared.local_allow();
        let (route, status) = match &self.phase {
            Phase::Direct { switched: true, .. } => (GuestRoute::Direct, GuestP2pStatus::Direct),
            Phase::AwaitingProbe { .. }
            | Phase::Gathering { .. }
            | Phase::AwaitingRemote { .. }
            | Phase::Punching { .. }
            | Phase::Direct {
                switched: false, ..
            } => (GuestRoute::ConnectingDirect, GuestP2pStatus::Connecting),
            Phase::Unavailable => (GuestRoute::Relayed, GuestP2pStatus::Unavailable),
            Phase::Idle => match (local, self.host_allow) {
                (false, false) => (GuestRoute::Relayed, GuestP2pStatus::Off),
                (true, false) if self.host_consent_seen => {
                    (GuestRoute::Relayed, GuestP2pStatus::HostOff)
                }
                (true, false) => (GuestRoute::Relayed, GuestP2pStatus::WaitingForHost),
                (false, true) => (GuestRoute::Relayed, GuestP2pStatus::WaitingForGuest),
                (true, true) => (GuestRoute::ConnectingDirect, GuestP2pStatus::Connecting),
            },
        };
        shared.set_route(route);
        shared.set_status(status);
    }

    pub(super) fn wake_at(&self) -> Option<Instant> {
        match &self.phase {
            Phase::AwaitingProbe { deadline, .. } | Phase::AwaitingRemote { deadline, .. } => {
                Some(*deadline)
            }
            Phase::Direct {
                hello_sent: false,
                retry_hello_at: Some(at),
                ..
            } => Some(*at),
            _ => None,
        }
    }

    pub(super) async fn next_event(&mut self, udp_buf: &mut [u8]) -> P2pEvent {
        match &mut self.phase {
            Phase::Gathering { task, .. } => P2pEvent::Gathered(task.await.ok().flatten()),
            Phase::Punching { task, .. } => P2pEvent::Punched(task.await.ok().flatten()),
            Phase::Direct { udp, .. } => P2pEvent::Udp(udp.socket.recv_from(udp_buf).await),
            _ => std::future::pending().await,
        }
    }

    pub(super) fn classify_udp(&self, bytes: &[u8], from: SocketAddr) -> UdpAction {
        let Phase::Direct { udp, .. } = &self.phase else {
            return UdpAction::Ignore;
        };
        if bytes.is_empty() {
            return UdpAction::Ignore;
        }
        if bytes[0] == 0x00 {
            // Answer late authenticated host punch pings so the host completes punching and keeps
            // NAT bindings warm.
            if let Some(pkt) =
                udp.punch_keys
                    .verify_punch(bytes, udp.attempt_id, PunchDir::HostToGuest)
            {
                if pkt.kind == PunchKind::Ping {
                    let pong = udp.punch_keys.encode_punch(PunchPacket {
                        kind: PunchKind::Pong,
                        attempt_id: udp.attempt_id,
                        dir: PunchDir::GuestToHost,
                        nonce: pkt.nonce,
                    });
                    return UdpAction::Pong(pong, from);
                }
            }
            return UdpAction::Ignore;
        }
        if from == udp.peer {
            UdpAction::Datagram
        } else {
            UdpAction::Ignore
        }
    }

    pub(super) async fn send_udp_to(&self, bytes: &[u8], to: SocketAddr) {
        if let Phase::Direct { udp, .. } = &self.phase {
            let _ = udp.socket.send_to(bytes, to).await;
        }
    }

    pub(super) async fn send_datagrams(&self, datagrams: &[Vec<u8>]) {
        if let Phase::Direct { udp, .. } = &self.phase {
            for dg in datagrams {
                let _ = udp.socket.send_to(dg, udp.peer).await;
            }
        }
    }
}

/// Returns whether a UDP `recv_from` error is transient (such as Windows `WSAECONNRESET` from an
/// ICMP Port Unreachable while punching) and should be ignored rather than ending the socket loop.
pub(super) fn is_transient_udp_error(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::ConnectionReset
            | ErrorKind::ConnectionRefused
            | ErrorKind::WouldBlock
            | ErrorKind::Interrupted
    )
}

/// Whether `ip` is loopback, unspecified, private, RFC 6598 shared/Tailscale CGNAT,
/// link-local, ULA, multicast, or broadcast (including IPv4-mapped IPv6 forms).
pub(super) fn is_non_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => is_non_public_ipv4(v4),
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_non_public_ipv4(mapped);
            }
            let first = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
        }
    }
}

fn is_non_public_ipv4(v4: Ipv4Addr) -> bool {
    let [a, b, _, _] = v4.octets();
    v4.is_loopback()
        || a == 0
        || v4.is_private()
        || (a == 100 && (b & 0xc0) == 64)
        || v4.is_link_local()
        || v4.is_multicast()
        || v4.is_broadcast()
}

/// Best-effort tuning of kernel UDP `SO_SNDBUF`/`SO_RCVBUF` to at least 2 MiB so 4K/60 keyframe
/// bursts do not overflow the OS default 64–256 KiB UDP buffers on macOS, iOS, or Linux.
fn tune_udp_socket_buffers(socket: &UdpSocket) {
    #[cfg(any(
        target_vendor = "apple",
        all(
            any(target_os = "linux", target_os = "android"),
            any(
                target_arch = "x86_64",
                target_arch = "aarch64",
                target_arch = "x86",
                target_arch = "arm",
                target_arch = "riscv64"
            )
        )
    ))]
    {
        use std::ffi::{c_int, c_void};
        use std::os::fd::AsRawFd;

        #[cfg(target_vendor = "apple")]
        const SOL_SOCKET: c_int = 0xffff;
        #[cfg(target_vendor = "apple")]
        const SO_SNDBUF: c_int = 0x1001;
        #[cfg(target_vendor = "apple")]
        const SO_RCVBUF: c_int = 0x1002;

        #[cfg(not(target_vendor = "apple"))]
        const SOL_SOCKET: c_int = 1;
        #[cfg(not(target_vendor = "apple"))]
        const SO_SNDBUF: c_int = 7;
        #[cfg(not(target_vendor = "apple"))]
        const SO_RCVBUF: c_int = 8;

        extern "C" {
            fn setsockopt(
                socket: c_int,
                level: c_int,
                option_name: c_int,
                option_value: *const c_void,
                option_len: u32,
            ) -> c_int;
        }

        const UDP_SOCKET_BUF_BYTES: c_int = 2 * 1024 * 1024;

        let fd = socket.as_raw_fd();
        let size: c_int = UDP_SOCKET_BUF_BYTES;
        let len = size_of::<c_int>() as u32;
        for opt in [SO_SNDBUF, SO_RCVBUF] {
            // SAFETY: valid open file descriptor from `socket` and stack-allocated `c_int` buffer.
            let _ = unsafe {
                setsockopt(
                    fd,
                    SOL_SOCKET,
                    opt,
                    (&size as *const c_int).cast::<c_void>(),
                    len,
                )
            };
        }
    }
    #[cfg(not(any(
        target_vendor = "apple",
        all(
            any(target_os = "linux", target_os = "android"),
            any(
                target_arch = "x86_64",
                target_arch = "aarch64",
                target_arch = "x86",
                target_arch = "arm",
                target_arch = "riscv64"
            )
        )
    )))]
    let _ = socket;
}

/// Shared UDP probe retry loop (0, 150, 400 ms within 1.2 s) with non-public IP SSRF guard.
async fn probe_udp_retries<F>(
    socket: &UdpSocket,
    probe_addr: &str,
    request: &[u8],
    allow_non_public: bool,
    mut verify: F,
) -> Option<SocketAddr>
where
    F: FnMut(&[u8], SocketAddr, SocketAddr) -> Option<SocketAddr>,
{
    let local_is_v6 = socket.local_addr().ok()?.is_ipv6();
    let target = lookup_host(probe_addr).await.ok()?.find(|addr| {
        addr.is_ipv6() == local_is_v6 && (allow_non_public || !is_non_public_ip(addr.ip()))
    })?;

    let start = Instant::now();
    let deadline = start + PROBE_TIMEOUT;
    let mut next_send_idx = 0usize;
    let mut buf = [0u8; 256];

    loop {
        let now = Instant::now();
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
                    if let Some(observed) = verify(&buf[..len], from, target) {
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
/// When `allow_non_public` is `false`, resolved addresses in private/loopback/Tailscale/link-local
/// ranges are refused to prevent SSRF via untrusted relay probe addresses.
async fn probe_reflexive(
    socket: &UdpSocket,
    probe_addr: &str,
    token: &[u8; 32],
    allow_non_public: bool,
) -> Option<SocketAddr> {
    let nonce: [u8; 16] = random_bytes()?;
    let request = encode_probe_request(token, &nonce);
    probe_udp_retries(
        socket,
        probe_addr,
        &request,
        allow_non_public,
        |packet, _from, _target| verify_probe_response(packet, token, &nonce),
    )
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

/// Parses an RFC 5389 STUN Binding Success Response (`0x0101`), verifying magic cookie, 12-byte
/// transaction ID, TLV bounds, IPv4/IPv6 `XOR-MAPPED-ADDRESS` (`0x0020`), and wire-valid P2P
/// candidate address rules.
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
/// 400 ms within a 1.2 s budget), strictly enforcing the non-public IP SSRF guard, matching reply
/// source address/port, `0x0101`, magic cookie, 12-byte transaction ID, and `XOR-MAPPED-ADDRESS`.
async fn probe_stun(
    socket: &UdpSocket,
    stun_addr: &str,
    allow_non_public: bool,
) -> Option<SocketAddr> {
    let txid: [u8; 12] = random_bytes()?;
    let request = encode_stun_binding_request(&txid);
    probe_udp_retries(
        socket,
        stun_addr,
        &request,
        allow_non_public,
        |packet, from, target| {
            let from_matches = from.port() == target.port()
                && from.ip().to_canonical() == target.ip().to_canonical();
            from_matches
                .then(|| parse_stun_binding_response(packet, &txid))
                .flatten()
        },
    )
    .await
}

/// Discovers local unicast LAN candidate addresses for `local_port` without emitting any packets.
/// Loopback is excluded in production and included only when `include_loopback` is true.
fn gather_lan_candidates(local_port: u16, include_loopback: bool) -> Vec<P2pCandidate> {
    if local_port == 0 {
        return Vec::new();
    }
    let mut addrs: Vec<IpAddr> = Vec::new();
    for probe in [
        SocketAddr::from((Ipv4Addr::new(192, 0, 2, 1), 9)),
        SocketAddr::from((Ipv4Addr::new(10, 255, 255, 254), 9)),
        SocketAddr::from((Ipv4Addr::new(192, 168, 0, 1), 9)),
    ] {
        if let Ok(sock) = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) {
            if sock.connect(probe).is_ok() {
                if let Ok(local) = sock.local_addr() {
                    let ip = local.ip().to_canonical();
                    if is_usable_lan_ip(ip, include_loopback) && !addrs.contains(&ip) {
                        addrs.push(ip);
                    }
                }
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

fn is_lan_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_private() || v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback() || (v6.segments()[0] & 0xfe00 == 0xfc00),
    }
}

/// Whether a splice URL targets loopback (`127.x.x.x`, `::1`, or `localhost`).
pub(super) fn is_loopback_splice(url: &str) -> bool {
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

/// Runs simultaneous authenticated UDP hole punching as the guest (`GuestToHost` / `HostToGuest`).
async fn punch_simultaneous(
    socket: &UdpSocket,
    remote_candidates: &[P2pCandidate],
    punch_keys: &PunchKeys,
    attempt_id: u8,
) -> Option<PunchOutcome> {
    let local_is_v6 = socket.local_addr().ok()?.is_ipv6();
    let (send_dir, recv_dir) = (PunchDir::GuestToHost, PunchDir::HostToGuest);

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

    let deadline = Instant::now() + PUNCH_TIMEOUT;
    let mut next_ping_at = Instant::now();
    let mut sent_pings: Vec<([u8; 8], SocketAddr, StdInstant, bool)> = Vec::new();
    let mut best: Option<PunchOutcome> = None;
    let mut grace_deadline: Option<Instant> = None;
    let mut buf = [0u8; 256];

    loop {
        let now_timer = Instant::now();
        if grace_deadline.is_some_and(|grace| now_timer >= grace) || now_timer >= deadline {
            return best;
        }
        if now_timer >= next_ping_at {
            let now_std = StdInstant::now();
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
                                    sent_pings.push((nonce, from, StdInstant::now(), is_lan));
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
                            let rtt = StdInstant::now().saturating_duration_since(sent_at);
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
                            grace_deadline.get_or_insert_with(|| {
                                (Instant::now() + LAN_PREFER_GRACE).min(deadline)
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

// ---- Strict zero-dependency relay JSON probe parser (§10.2) -----------------------------------

/// Parses a relay text message for reflexive probe answers (`probe` / `no-probe`), returning
/// `None` for any unknown, oversized, duplicate-key, or malformed message (which is ignored).
pub(super) fn parse_relay_probe_reply(text: &str) -> Option<RelayProbeReply> {
    if text.len() > MAX_TEXT {
        return None;
    }
    let mut parser = JsonParser::new(text);
    let fields = parser.parse_top_object()?;
    parser.skip_ws();
    if !parser.is_eof() {
        return None;
    }
    let mut version_ok = false;
    let mut kind: Option<&str> = None;
    let mut addr: Option<&str> = None;
    let mut token: Option<&str> = None;
    let mut stun: Option<&str> = None;
    for (k, v) in &fields {
        match k.as_str() {
            "v" => match v {
                JsonValue::IntOne => version_ok = true,
                _ => return None,
            },
            "t" => match v {
                JsonValue::Str(s) => kind = Some(s.as_str()),
                _ => return None,
            },
            "addr" => match v {
                JsonValue::Str(s) => addr = Some(s.as_str()),
                _ => return None,
            },
            "token" => match v {
                JsonValue::Str(s) => token = Some(s.as_str()),
                _ => return None,
            },
            "stun" => {
                if let JsonValue::Str(s) = v {
                    stun = Some(s.as_str());
                }
            }
            _ => {}
        }
    }
    if !version_ok {
        return None;
    }
    match kind? {
        "no-probe" => match stun.filter(|addr| is_probe_addr(addr)) {
            Some(addr) => Some(RelayProbeReply::StunOnly {
                addr: addr.to_owned(),
            }),
            None => Some(RelayProbeReply::Unavailable),
        },
        "probe" => {
            let addr = addr?;
            if !is_probe_addr(addr) {
                return None;
            }
            let token = decode_base64url_32(token?)?;
            Some(RelayProbeReply::Offered {
                addr: addr.to_owned(),
                token,
            })
        }
        _ => None,
    }
}

fn is_probe_addr(addr: &str) -> bool {
    if addr.is_empty()
        || addr.contains(['/', '?', '#', '@'])
        || addr
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return false;
    }
    if let Some(rest) = addr.strip_prefix('[') {
        let Some((ip, port)) = rest.split_once("]:") else {
            return false;
        };
        ip.parse::<Ipv6Addr>().is_ok() && port.parse::<u16>().is_ok_and(|port| port != 0)
    } else {
        let Some((host, port)) = addr.rsplit_once(':') else {
            return false;
        };
        !host.is_empty() && !host.contains(':') && port.parse::<u16>().is_ok_and(|port| port != 0)
    }
}

/// Strictly decodes 43 canonical base64url-without-padding characters into 32 bytes.
fn decode_base64url_32(text: &str) -> Option<[u8; 32]> {
    let bytes = text.as_bytes();
    if bytes.len() != 43 {
        return None;
    }
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'-' => Some(62),
            b'_' => Some(63),
            _ => None,
        }
    };
    let mut out = [0u8; 32];
    let mut oi = 0usize;
    for chunk in bytes[..40].as_chunks::<4>().0 {
        let (a, b, c, d) = (
            val(chunk[0])?,
            val(chunk[1])?,
            val(chunk[2])?,
            val(chunk[3])?,
        );
        out[oi] = (a << 2) | (b >> 4);
        out[oi + 1] = (b << 4) | (c >> 2);
        out[oi + 2] = (c << 6) | d;
        oi += 3;
    }
    // Last 3 chars carry 18 bits: 16 bits for bytes 30..32, plus 2 trailing zero bits.
    let (a, b, c) = (val(bytes[40])?, val(bytes[41])?, val(bytes[42])?);
    if c & 0b11 != 0 {
        return None;
    }
    out[30] = (a << 2) | (b >> 4);
    out[31] = (b << 4) | (c >> 2);
    Some(out)
}

enum JsonValue {
    IntOne,
    Str(String),
    Other,
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            bytes: text.as_bytes(),
            pos: 0,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn parse_top_object(&mut self) -> Option<Vec<(String, JsonValue)>> {
        self.skip_ws();
        if self.next()? != b'{' {
            return None;
        }
        let mut fields: Vec<(String, JsonValue)> = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Some(fields);
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            if fields.iter().any(|(seen, _)| *seen == key) {
                return None;
            }
            self.skip_ws();
            if self.next()? != b':' {
                return None;
            }
            self.skip_ws();
            let value = self.parse_value(0)?;
            fields.push((key, value));
            self.skip_ws();
            match self.next()? {
                b',' => continue,
                b'}' => return Some(fields),
                _ => return None,
            }
        }
    }

    fn parse_value(&mut self, depth: u8) -> Option<JsonValue> {
        if depth > 16 {
            return None;
        }
        self.skip_ws();
        match self.peek()? {
            b'"' => self.parse_string().map(JsonValue::Str),
            b'{' => {
                self.skip_object(depth + 1)?;
                Some(JsonValue::Other)
            }
            b'[' => {
                self.skip_array(depth + 1)?;
                Some(JsonValue::Other)
            }
            b't' => self.expect_literal(b"true").map(|()| JsonValue::Other),
            b'f' => self.expect_literal(b"false").map(|()| JsonValue::Other),
            b'n' => self.expect_literal(b"null").map(|()| JsonValue::Other),
            b'-' | b'0'..=b'9' => {
                let start = self.pos;
                self.skip_number()?;
                if &self.bytes[start..self.pos] == b"1" {
                    Some(JsonValue::IntOne)
                } else {
                    Some(JsonValue::Other)
                }
            }
            _ => None,
        }
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Option<()> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Some(())
        } else {
            None
        }
    }

    fn parse_string(&mut self) -> Option<String> {
        if self.next()? != b'"' {
            return None;
        }
        let mut out = String::new();
        while let Some(b) = self.next() {
            match b {
                b'"' => return Some(out),
                b'\\' => {
                    let esc = self.next()?;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&code) {
                                if self.next()? != b'\\' || self.next()? != b'u' {
                                    return None;
                                }
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return None;
                                }
                                let scalar = 0x10000
                                    + (((u32::from(code) - 0xD800) << 10)
                                        | (u32::from(low) - 0xDC00));
                                out.push(char::from_u32(scalar)?);
                            } else {
                                out.push(char::from_u32(u32::from(code))?);
                            }
                        }
                        _ => return None,
                    }
                }
                0x00..=0x1F => return None,
                first if first < 0x80 => out.push(first as char),
                _ => {
                    let start = self.pos - 1;
                    let rest = std::str::from_utf8(&self.bytes[start..]).ok()?;
                    let ch = rest.chars().next()?;
                    out.push(ch);
                    self.pos = start + ch.len_utf8();
                }
            }
        }
        None
    }

    fn parse_hex4(&mut self) -> Option<u16> {
        let slice = self.bytes.get(self.pos..self.pos + 4)?;
        self.pos += 4;
        let text = std::str::from_utf8(slice).ok()?;
        u16::from_str_radix(text, 16).ok()
    }

    fn skip_number(&mut self) -> Option<()> {
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.next()? {
            b'0' => {}
            b'1'..=b'9' => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return None,
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.next(), Some(b'0'..=b'9')) {
                return None;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.next(), Some(b'0'..=b'9')) {
                return None;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Some(())
    }

    fn skip_object(&mut self, depth: u8) -> Option<()> {
        if depth > 16 || self.next()? != b'{' {
            return None;
        }
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Some(());
        }
        loop {
            self.skip_ws();
            let _ = self.parse_string()?;
            self.skip_ws();
            if self.next()? != b':' {
                return None;
            }
            let _ = self.parse_value(depth)?;
            self.skip_ws();
            match self.next()? {
                b',' => continue,
                b'}' => return Some(()),
                _ => return None,
            }
        }
    }

    fn skip_array(&mut self, depth: u8) -> Option<()> {
        if depth > 16 || self.next()? != b'[' {
            return None;
        }
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Some(());
        }
        loop {
            let _ = self.parse_value(depth)?;
            self.skip_ws();
            match self.next()? {
                b',' => continue,
                b']' => return Some(()),
                _ => return None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// §10.3's 32-byte vector `0x80..=0x9f` in base64url without padding.
    const VECTOR_TOKEN: &str = "gIGCg4SFhoeIiYqLjI2Oj5CRkpOUlZaXmJmam5ydnp8";

    /// The parser accepts valid `probe` and `no-probe` relay text messages (including forward
    /// compatible extra fields) and ignores unknown kinds, duplicate keys, non-canonical tokens,
    /// wrong versions, and malformed addresses.
    #[test]
    fn relay_probe_parser_accepts_valid_messages_and_ignores_others() {
        let offered = format!(
            r#"{{"v":1,"t":"probe","addr":"127.0.0.1:4433","token":"{VECTOR_TOKEN}","extra":[1,true,null]}}"#
        );
        let expected_token: [u8; 32] = std::array::from_fn(|i| 0x80 + i as u8);
        assert_eq!(
            parse_relay_probe_reply(&offered),
            Some(RelayProbeReply::Offered {
                addr: "127.0.0.1:4433".to_owned(),
                token: expected_token,
            })
        );
        let ipv6 = format!(
            r#"{{"v":1,"t":"probe","addr":"[2001:db8::1]:4433","token":"{VECTOR_TOKEN}"}}"#
        );
        assert!(matches!(
            parse_relay_probe_reply(&ipv6),
            Some(RelayProbeReply::Offered { addr, .. }) if addr == "[2001:db8::1]:4433"
        ));
        assert_eq!(
            parse_relay_probe_reply(r#"{"v":1,"t":"no-probe"}"#),
            Some(RelayProbeReply::Unavailable)
        );
        for ignored in [
            r#"{"v":1,"t":"no-carrier"}"#.to_owned(),
            r#"{"v":2,"t":"no-probe"}"#.to_owned(),
            r#"{"v":1.0,"t":"no-probe"}"#.to_owned(),
            r#"{"v":1,"t":"no-probe","t":"no-probe"}"#.to_owned(),
            format!(r#"{{"v":1,"t":"probe","addr":"relay.example:0","token":"{VECTOR_TOKEN}"}}"#),
            format!(
                r#"{{"v":1,"t":"probe","addr":"https://relay.example:4433","token":"{VECTOR_TOKEN}"}}"#
            ),
            // Non-canonical trailing bits in last base64url character (`9` has low bits 0b01).
            format!(
                r#"{{"v":1,"t":"probe","addr":"127.0.0.1:4433","token":"{}9"}}"#,
                &VECTOR_TOKEN[..42]
            ),
            "not json".to_owned(),
        ] {
            assert_eq!(parse_relay_probe_reply(&ignored), None, "{ignored}");
        }
    }

    /// `no-probe` with a valid `"stun"` field produces `StunOnly`, while invalid or non-string
    /// `"stun"` degrades safely to `Unavailable` instead of dropping the reply.
    #[test]
    fn no_probe_stun_parses_valid_addresses_and_degrades_invalid_to_unavailable() {
        assert_eq!(
            parse_relay_probe_reply(r#"{"v":1,"t":"no-probe","stun":"stun.example.net:3478"}"#),
            Some(RelayProbeReply::StunOnly {
                addr: "stun.example.net:3478".to_owned(),
            })
        );
        assert_eq!(
            parse_relay_probe_reply(r#"{"v":1,"t":"no-probe","stun":"[2001:db8::1]:3478"}"#),
            Some(RelayProbeReply::StunOnly {
                addr: "[2001:db8::1]:3478".to_owned(),
            })
        );
        for degraded in [
            r#"{"v":1,"t":"no-probe","stun":"http://stun.example.net:3478"}"#,
            r#"{"v":1,"t":"no-probe","stun":"stun.example.net:0"}"#,
            r#"{"v":1,"t":"no-probe","stun":3478}"#,
        ] {
            assert_eq!(
                parse_relay_probe_reply(degraded),
                Some(RelayProbeReply::Unavailable),
                "{degraded}"
            );
        }
    }

    fn build_stun_response(txid: &[u8; 12], mapped: SocketAddr) -> Vec<u8> {
        let mut attr = Vec::new();
        let xport = mapped.port() ^ 0x2112;
        attr.extend_from_slice(&STUN_ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
        match mapped.ip() {
            IpAddr::V4(v4) => {
                attr.extend_from_slice(&8u16.to_be_bytes());
                attr.push(0);
                attr.push(0x01);
                attr.extend_from_slice(&xport.to_be_bytes());
                let o = v4.octets();
                for i in 0..4 {
                    attr.push(o[i] ^ STUN_MAGIC_COOKIE[i]);
                }
            }
            IpAddr::V6(v6) => {
                attr.extend_from_slice(&20u16.to_be_bytes());
                attr.push(0);
                attr.push(0x02);
                attr.extend_from_slice(&xport.to_be_bytes());
                let o = v6.octets();
                for i in 0..4 {
                    attr.push(o[i] ^ STUN_MAGIC_COOKIE[i]);
                }
                for i in 0..12 {
                    attr.push(o[4 + i] ^ txid[i]);
                }
            }
        }
        let mut pkt = Vec::with_capacity(STUN_HEADER_LEN + attr.len());
        pkt.extend_from_slice(&STUN_BINDING_SUCCESS);
        pkt.extend_from_slice(&(attr.len() as u16).to_be_bytes());
        pkt.extend_from_slice(&STUN_MAGIC_COOKIE);
        pkt.extend_from_slice(txid);
        pkt.extend_from_slice(&attr);
        pkt
    }

    /// RFC 5389 STUN parser decodes both IPv4 and IPv6 `XOR-MAPPED-ADDRESS` responses and rejects
    /// mismatched transaction IDs, wrong magic cookies, bad message types, or invalid wire IPs.
    #[test]
    fn stun_response_parser_decodes_v4_v6_and_rejects_invalid_packets() {
        let txid = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 42)), 54321);
        let pkt_v4 = build_stun_response(&txid, v4);
        assert_eq!(parse_stun_binding_response(&pkt_v4, &txid), Some(v4));

        let v6 = SocketAddr::new(
            IpAddr::V6("2001:db8::cafe".parse::<Ipv6Addr>().unwrap()),
            44321,
        );
        let pkt_v6 = build_stun_response(&txid, v6);
        assert_eq!(parse_stun_binding_response(&pkt_v6, &txid), Some(v6));

        // Wrong txid, wrong message type, wrong magic cookie, and unspecified wire address fail.
        assert_eq!(parse_stun_binding_response(&pkt_v4, &[0u8; 12]), None);
        let mut bad_type = pkt_v4.clone();
        bad_type[0] = 0x00;
        assert_eq!(parse_stun_binding_response(&bad_type, &txid), None);
        let mut bad_cookie = pkt_v4.clone();
        bad_cookie[4] ^= 0xff;
        assert_eq!(parse_stun_binding_response(&bad_cookie, &txid), None);
        let unspec = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
        assert_eq!(
            parse_stun_binding_response(&build_stun_response(&txid, unspec), &txid),
            None
        );
    }

    /// `probe_stun` discovers the reflexive address from a STUN responder when allowed, and
    /// refuses non-public (loopback) targets when `allow_non_public == false` (SSRF guard).
    #[tokio::test]
    async fn probe_stun_discovers_reflexive_address_and_enforces_ssrf_guard() {
        let server = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let server_addr = server.local_addr().unwrap();
        let observed = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7)), 41000);
        let responder = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            if let Ok((len, from)) = server.recv_from(&mut buf).await {
                if len == STUN_HEADER_LEN
                    && buf[0..2] == STUN_BINDING_REQUEST
                    && buf[4..8] == STUN_MAGIC_COOKIE
                {
                    let txid: [u8; 12] = buf[8..20].try_into().unwrap();
                    let reply = build_stun_response(&txid, observed);
                    let _ = server.send_to(&reply, from).await;
                }
            }
        });

        let client = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.unwrap();
        tune_udp_socket_buffers(&client);
        let target = server_addr.to_string();

        // SSRF guard blocks loopback when `allow_non_public` is false.
        assert_eq!(probe_stun(&client, &target, false).await, None);
        // With loopback permitted (rig mode), STUN probe succeeds and decodes `observed`.
        assert_eq!(probe_stun(&client, &target, true).await, Some(observed));
        let _ = responder.await;
    }

    /// `GuestP2p` distinguishes `WaitingForHost` (before host consent arrives) from `HostOff`
    /// (after host explicitly reported `allow: false`) and pushes changes via `on_guest_p2p`.
    #[test]
    fn guest_p2p_distinguishes_host_off_from_waiting_and_emits_push_callback() {
        #[cfg(not(feature = "bindings"))]
        use std::sync::Mutex;

        #[derive(Default)]
        struct Capture {
            #[cfg(not(feature = "bindings"))]
            seen: Mutex<Vec<(GuestRoute, GuestP2pStatus, bool)>>,
        }
        impl GuestEvents for Capture {
            fn on_guest_state(&self, _: crate::facade::GuestState) {}
            fn on_guest_picture(&self, _: crate::facade::GuestPicture) {}
            fn on_guest_quality(&self, _: crate::facade::QualityStatus) {}
            #[cfg(not(feature = "bindings"))]
            fn on_guest_p2p(
                &self,
                route: GuestRoute,
                status: GuestP2pStatus,
                host_supported: bool,
            ) {
                self.seen
                    .lock()
                    .unwrap()
                    .push((route, status, host_supported));
            }
        }

        let link = rdx_guest::GuestLink::mint().unwrap();
        let (mut page, _) = rdx_guest::PageSession::start(
            link.id().text().as_bytes(),
            link.fragment().as_bytes(),
            rdx_guest::GuestRequest::new(false),
        )
        .unwrap();
        let shared = Control::default();
        let mut p2p = GuestP2p::new("wss://relay.example/g/id?side=guest");
        let mut out = Out::default();
        let mut next_dg = 0u8;
        let capture = Capture::default();

        shared.set_local_allow(true);
        p2p.on_admitted(true, &shared, false, &mut next_dg, &mut page, &mut out);
        p2p.emit_if_changed(&shared, &capture);
        assert_eq!(shared.status(), GuestP2pStatus::WaitingForHost);

        p2p.on_host_consent(
            P2pConsent {
                allow: false,
                can_probe: true,
            },
            &shared,
            false,
            &mut next_dg,
            &mut page,
            &mut out,
        );
        p2p.emit_if_changed(&shared, &capture);
        assert_eq!(shared.status(), GuestP2pStatus::HostOff);

        #[cfg(not(feature = "bindings"))]
        {
            let seen = capture.seen.lock().unwrap().clone();
            assert_eq!(
                seen,
                [
                    (GuestRoute::Relayed, GuestP2pStatus::WaitingForHost, true),
                    (GuestRoute::Relayed, GuestP2pStatus::HostOff, true),
                ]
            );
        }
    }
}
