//! Native viewer's relayed QUIC/WebTransport datagram carrier (`/l/<token>`), mirroring the
//! browser page's `crates/rdx-guest-link/page/datagram.js` and the host's
//! `crates/rdx-guest-link/src/wire/quic_lane.rs`:
//!
//! - Strict zero-dependency parser for relay text replies (`<= 1024 B`, no duplicate keys, strict
//!   URL/token/max/hex validation, `cert_sha256` rejected on non-loopback URLs).
//! - `quinn` + `web-transport-quinn` client dialing `{url}/{token}` at a fixed 1200-byte MTU with
//!   `FixedWindow` congestion control (6.25 MB), TLS 1.3 on `ring`, platform WebPKI verification in
//!   production, and `cert_sha256` pinning strictly restricted to loopback test rigs.
//! - Bounded ask timeout (7 s), connect timeout (3 s), and host-aligned periodic transient
//!   fallback backoff (10 s, 60 s, 120 s max) with 30 s healthy-session decay and immediate
//!   `network_changed()` retry, while permanently latching security/protocol failures off, with
//!   clean preemption by Direct UDP P2P (`guest/p2p.rs`) and zero leaked tasks or endpoints on
//!   shutdown.

use bytes::Bytes;
use futures_util::future::select_ok;
use quinn::{
    congestion::{Controller, ControllerFactory},
    crypto::rustls::QuicClientConfig,
};
use rdx_guest::{
    datagram::{Fallback, Refusal, Silence},
    LaneStep, PageSession,
};
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::CryptoProvider,
    pki_types::{CertificateDer, ServerName, UnixTime},
    ClientConfig, DigitallySignedStruct, SignatureScheme,
};
use rustls_platform_verifier::BuilderVerifierExt;
use std::any::Any;
use std::collections::VecDeque;
use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, OnceLock,
};
use std::time::{Duration, Instant as StdInstant};
use tokio::net::lookup_host;
use tokio::task::JoinHandle;
use tokio::time::{timeout, Instant};
use web_transport_quinn::{Session, SessionError, WebTransportError};

/// Relay text message sent to ask the splice for a WebTransport datagram carrier.
pub(super) const CARRIER_ASK_TEXT: &str = r#"{"v":1,"t":"carrier?"}"#;
/// Maximum byte length of a relay text message (§10.2); longer messages are ignored.
const MAX_TEXT: usize = 1024;
/// How long to wait for the splice's reply to `carrier?` before giving up asking on this stream.
const CARRIER_ASK_WAIT: Duration = Duration::from_secs(7);
/// Bounded connect timeout for dialing `{url}/{token}` over QUIC/WebTransport.
const CARRIER_OPEN_WAIT: Duration = Duration::from_secs(3);
/// Wait before retrying after the first transient fallback (or `Early`/`NoLane` refusal).
const RETRY_FIRST: Duration = Duration::from_secs(10);
/// Wait before retrying after the second transient fallback.
const RETRY_SECOND: Duration = Duration::from_secs(60);
/// Periodic backoff ceiling after 3+ transient fallbacks (2 min), aligned with the host's
/// `rdx_guest::datagram::RETRY_MAX` so transient network episodes recover back to datagrams.
const RETRY_MAX: Duration = Duration::from_secs(120);
/// Sustained healthy datagram streaming duration after which transient fallback backoff resets.
const HEALTHY_DECAY: Duration = Duration::from_secs(30);
/// Minimum negotiated datagram size accepted for an attempt (§3.1).
const MIN_DATAGRAM: u32 = 1024;

/// Fixed QUIC MTU: starts at 1200 and never discovers larger or drops below it.
const MTU: u16 = 1200;
/// `quinn` send buffer for datagrams (128 KiB); past it the oldest unsent datagram is dropped
/// so congested links cannot accumulate multi-frame stale bursts.
const SEND_BUFFER: usize = 128 * 1024;
/// `quinn` receive buffer for incoming datagrams before the session loop reads them.
const RECEIVE_BUFFER: usize = 128 * 1024;
/// Fixed congestion window (6.25 MB), matching `quic_lane.rs` and the splice's endpoint.
const WINDOW: u64 = 6_250_000;
/// Keeps an idle WebTransport carrier open while the stream carries the session.
const KEEP_ALIVE: Duration = Duration::from_secs(5);
/// Maximum resolved addresses raced concurrently during QUIC handshake.
const MAX_ADDRS: usize = 4;

/// Parsed carrier offer from a splice's `{"v":1,"t":"carrier",...}` reply.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct CarrierOffer {
    pub(super) url: String,
    pub(super) token: String,
    pub(super) max: u16,
    pub(super) cert_sha256: Option<[u8; 32]>,
}

impl fmt::Debug for CarrierOffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CarrierOffer")
            .field("url", &self.url)
            .field("token", &"..")
            .field("max", &self.max)
            .field("has_cert_sha256", &self.cert_sha256.is_some())
            .finish()
    }
}

/// Reply from the splice to `{"v":1,"t":"carrier?"}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CarrierReply {
    Offer(CarrierOffer),
    Unavailable,
}

/// An open WebTransport datagram carrier. Dropping it closes both the WebTransport session and
/// its `quinn::Endpoint` immediately without leaking tasks or UDP sockets.
pub(super) struct WtLane {
    endpoint: quinn::Endpoint,
    connection: quinn::Connection,
    session: Session,
    relay_max: u16,
    send_drops: AtomicU64,
}

impl WtLane {
    /// Smoothed QUIC RTT reported by `quinn::Connection::rtt`.
    fn rtt(&self) -> Duration {
        self.connection.rtt()
    }
    /// Sends one datagram without blocking; counts and drops silently if the send queue is full
    /// or the session has closed.
    fn send_datagram(&self, bytes: Vec<u8>) {
        if self.session.send_datagram(Bytes::from(bytes)).is_err() {
            self.send_drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Receives the next datagram from the WebTransport session, ignoring unknown-session frames
    /// and returning `None` once the session has closed or errored.
    async fn recv_datagram(&self) -> Option<Vec<u8>> {
        loop {
            match self.session.read_datagram().await {
                Ok(bytes) => return Some(bytes.to_vec()),
                Err(SessionError::WebTransportError(WebTransportError::UnknownSession)) => {}
                Err(_) => return None,
            }
        }
    }

    fn max_datagram_size(&self) -> u32 {
        u32::try_from(self.session.max_datagram_size()).unwrap_or(u32::MAX)
    }
}

impl Drop for WtLane {
    fn drop(&mut self) {
        self.session.close(0, b"");
        self.endpoint.close(0u32.into(), b"");
    }
}

/// Events produced asynchronously by [`GuestCarrier::next_event`].
pub(super) enum CarrierEvent {
    Opened(Option<Box<WtLane>>),
    Datagram(Vec<u8>),
    Closed,
}

/// Effects reported to `Connection` when [`GuestCarrier::on_lane_step`] processes a host message.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct CarrierStepEffect {
    /// Whether the `PageSession` datagram attempt ended (`Refused` or `Ended`).
    pub(super) attempt_ended: bool,
    /// Whether video returned to the stream and its media watch should resume.
    pub(super) back_on_stream: bool,
}

enum Phase {
    /// Idle on stream (may still hold a reusable open `WtLane` in `GuestCarrier::lane`).
    Stream,
    /// Sent `carrier?`, waiting up to 7 s for a reply from the splice.
    Asking { deadline: Instant },
    /// Dialing `{url}/{token}` asynchronously, bounded by 3 s.
    Opening { task: JoinHandle<Option<WtLane>> },
    /// Sent `DATAGRAM_HELLO(CARRIER_WEBTRANSPORT)`, awaiting `Answered` or `Refused`.
    Hello,
    /// Host accepted `HELLO`; exchanging PING/PONG probes until `Switched`.
    Probing,
    /// Host sent `SWITCH(Datagrams)`; media is flowing on WebTransport datagrams.
    Datagram,
    /// Preempted by Direct UDP P2P while an attempt was open; waiting for host's `OVER`/`SWITCH`
    /// or `Refused` without counting a fallback.
    Preempted,
}

/// Native viewer's relayed WebTransport datagram lane state machine for one guest connection.
pub(super) struct GuestCarrier {
    allow_cert_pinning: bool,
    phase: Phase,
    lane: Option<WtLane>,
    fallbacks: u8,
    next_try_at: Option<Instant>,
    datagram_since: Option<Instant>,
    is_off: bool,
    has_no_more_asks: bool,
    has_silent: bool,
}

impl Drop for GuestCarrier {
    fn drop(&mut self) {
        self.close();
    }
}

impl GuestCarrier {
    pub(super) fn new(allow_cert_pinning: bool) -> Self {
        Self {
            allow_cert_pinning,
            phase: Phase::Stream,
            lane: None,
            fallbacks: 0,
            next_try_at: None,
            datagram_since: None,
            is_off: false,
            has_no_more_asks: false,
            has_silent: false,
        }
    }

    /// Whether incoming WebTransport datagrams should be fed into `PageSession::datagram`.
    pub(super) fn accepts_datagrams(&self) -> bool {
        matches!(self.phase, Phase::Probing | Phase::Datagram)
    }

    /// Whether video is currently switched onto WebTransport datagrams.
    pub(super) fn is_on_datagrams(&self) -> bool {
        matches!(self.phase, Phase::Datagram)
    }

    /// Smoothed RTT of the open QUIC/WebTransport carrier, if one is open.
    pub(super) fn rtt(&self) -> Option<Duration> {
        self.lane.as_ref().map(WtLane::rtt)
    }

    pub(super) fn phase_name(&self) -> &'static str {
        match self.phase {
            Phase::Stream | Phase::Preempted => "stream",
            Phase::Asking { .. } => "asking",
            Phase::Opening { .. } => "opening",
            Phase::Hello => "hello",
            Phase::Probing => "probing",
            Phase::Datagram => "datagram",
        }
    }

    pub(super) fn fallbacks(&self) -> u8 {
        self.fallbacks
    }

    pub(super) fn is_off(&self) -> bool {
        self.is_off
    }

    pub(super) fn max_datagram_size(&self) -> Option<u32> {
        self.lane
            .as_ref()
            .map(|lane| lane.max_datagram_size().min(u32::from(lane.relay_max)))
    }

    /// Drives ask timeouts, healthy-session backoff decay, retry deadlines, and starting a new
    /// ask/hello when allowed. Returns `true` if a fresh `DATAGRAM_HELLO` was sealed into
    /// `sealed_out`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn sync(
        &mut self,
        can_try: bool,
        now: Instant,
        next_attempt: &mut u8,
        page: &mut PageSession,
        texts_out: &mut VecDeque<String>,
        sealed_out: &mut VecDeque<Vec<u8>>,
    ) -> bool {
        self.decay_if_healthy(now);
        if let Phase::Asking { deadline } = self.phase {
            if now >= deadline {
                self.has_no_more_asks = true;
                self.phase = Phase::Stream;
            }
            return false;
        }
        if !can_try || self.is_off || !matches!(self.phase, Phase::Stream) {
            return false;
        }
        if self.next_try_at.is_some_and(|at| now < at) {
            return false;
        }
        self.next_try_at = None;
        if self.lane.is_some() {
            return self.send_hello(now, next_attempt, page, sealed_out);
        }
        if !self.has_no_more_asks {
            self.phase = Phase::Asking {
                deadline: now + CARRIER_ASK_WAIT,
            };
            texts_out.push_back(CARRIER_ASK_TEXT.to_owned());
        }
        false
    }

    /// Handles a parsed relay text reply (`carrier` or `no-carrier`).
    pub(super) fn on_reply(&mut self, reply: CarrierReply) {
        if !matches!(self.phase, Phase::Asking { .. }) {
            return;
        }
        match reply {
            CarrierReply::Unavailable => {
                self.has_no_more_asks = true;
                self.phase = Phase::Stream;
            }
            CarrierReply::Offer(offer) => {
                let allow_cert_pinning = self.allow_cert_pinning;
                let task = tokio::spawn(connect_carrier(offer, allow_cert_pinning));
                self.phase = Phase::Opening { task };
            }
        }
    }

    /// Handles completion of the async WebTransport dial task.
    /// Returns `true` if `DATAGRAM_HELLO` was sealed into `sealed_out`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_opened(
        &mut self,
        opened: Option<Box<WtLane>>,
        can_try: bool,
        p2p_preempted: bool,
        now: Instant,
        next_attempt: &mut u8,
        page: &mut PageSession,
        sealed_out: &mut VecDeque<Vec<u8>>,
    ) -> bool {
        if !matches!(self.phase, Phase::Opening { .. }) {
            return false;
        }
        self.phase = Phase::Stream;
        if p2p_preempted {
            drop(opened);
            return false;
        }
        let Some(lane) = opened else {
            self.fail_opening(now);
            return false;
        };
        self.lane = Some(*lane);
        if can_try && !self.is_off {
            self.send_hello(now, next_attempt, page, sealed_out)
        } else {
            false
        }
    }

    /// Handles a host `LaneStep` while WebTransport owns the active attempt.
    pub(super) fn on_lane_step(
        &mut self,
        step: LaneStep,
        now: Instant,
        sealed_out: &mut VecDeque<Vec<u8>>,
    ) -> CarrierStepEffect {
        if matches!(self.phase, Phase::Preempted) {
            return match step {
                LaneStep::Answered => CarrierStepEffect::default(),
                LaneStep::Switched { .. } => CarrierStepEffect {
                    attempt_ended: false,
                    back_on_stream: true,
                },
                LaneStep::KeysFailed(bytes) => {
                    self.has_silent = true;
                    self.latch_off();
                    sealed_out.push_back(bytes);
                    CarrierStepEffect::default()
                }
                LaneStep::Refused(reason) => {
                    self.phase = Phase::Stream;
                    self.has_silent = false;
                    self.datagram_since = None;
                    if is_permanent_refusal(reason) {
                        self.latch_off();
                    }
                    CarrierStepEffect {
                        attempt_ended: true,
                        back_on_stream: false,
                    }
                }
                LaneStep::Ended { reason, from } => {
                    self.phase = Phase::Stream;
                    self.has_silent = false;
                    self.datagram_since = None;
                    if is_permanent_fallback(reason) {
                        self.latch_off();
                    }
                    CarrierStepEffect {
                        attempt_ended: true,
                        back_on_stream: from.is_some(),
                    }
                }
            };
        }

        match step {
            LaneStep::Answered => {
                self.phase = Phase::Probing;
                self.datagram_since = None;
                CarrierStepEffect::default()
            }
            LaneStep::Refused(reason) => {
                self.phase = Phase::Stream;
                self.has_silent = false;
                self.datagram_since = None;
                match reason {
                    Refusal::Off | Refusal::Size | Refusal::BadKey => self.latch_off(),
                    Refusal::Early | Refusal::NoLane => {
                        if matches!(reason, Refusal::NoLane) {
                            self.lane = None;
                        }
                        if !self.is_off {
                            let at = now + RETRY_FIRST;
                            self.next_try_at =
                                Some(self.next_try_at.map_or(at, |prev| prev.max(at)));
                        }
                    }
                    Refusal::NotVideo => self.fallback(now),
                }
                CarrierStepEffect {
                    attempt_ended: true,
                    back_on_stream: false,
                }
            }
            LaneStep::KeysFailed(bytes) => {
                self.has_silent = true;
                self.latch_off();
                self.phase = Phase::Probing;
                sealed_out.push_back(bytes);
                CarrierStepEffect::default()
            }
            LaneStep::Switched { .. } => {
                self.phase = Phase::Datagram;
                if !self.has_silent {
                    self.datagram_since = Some(now);
                }
                CarrierStepEffect {
                    attempt_ended: false,
                    back_on_stream: self.has_silent,
                }
            }
            LaneStep::Ended { reason, from } => {
                self.decay_if_healthy(now);
                self.phase = Phase::Stream;
                self.has_silent = false;
                self.datagram_since = None;
                if is_permanent_fallback(reason) {
                    self.latch_off();
                } else {
                    self.fallback(now);
                }
                CarrierStepEffect {
                    attempt_ended: true,
                    back_on_stream: from.is_some(),
                }
            }
        }
    }

    /// Handles unexpected closure of the open WebTransport session.
    /// Returns `true` if video was on datagrams and the stream watch should resume.
    pub(super) fn on_closed(
        &mut self,
        now: Instant,
        page: &mut PageSession,
        sealed_out: &mut VecDeque<Vec<u8>>,
    ) -> bool {
        self.decay_if_healthy(now);
        self.datagram_since = None;
        self.lane = None;
        match self.phase {
            Phase::Hello => {
                if !self.has_silent {
                    let (inputs, silent) = page.datagram_end_with_fallback();
                    sealed_out.extend(inputs);
                    if let Some(silent) = silent {
                        self.has_silent = true;
                        sealed_out.push_back(silent);
                    }
                }
                false
            }
            Phase::Probing | Phase::Datagram => {
                let was_datagram = matches!(self.phase, Phase::Datagram);
                if !self.has_silent {
                    self.has_silent = true;
                    if let Ok(silent) = page.datagram_silent(Silence::Carrier) {
                        sealed_out.push_back(silent);
                    }
                    while let Ok(Some(input)) = page.take_input_fallback() {
                        sealed_out.push_back(input);
                    }
                }
                was_datagram
            }
            Phase::Stream | Phase::Asking { .. } | Phase::Opening { .. } | Phase::Preempted => {
                false
            }
        }
    }

    /// Notes that `PageSession::datagram` or `datagram_timer` emitted a sealed `DATAGRAM_SILENT`.
    /// Returns `true` if video was on datagrams and the stream watch should resume.
    pub(super) fn on_datagram_silent(&mut self, now: Instant) -> bool {
        self.decay_if_healthy(now);
        self.datagram_since = None;
        self.has_silent = true;
        matches!(self.phase, Phase::Datagram)
    }

    /// Resets transient fallback backoff after an OS network path change (e.g. Wi-Fi <-> cellular)
    /// so WebTransport retries immediately on the new network. Permanently latched security or
    /// protocol failures (`is_off`) are never cleared.
    pub(super) fn on_network_changed(&mut self) {
        if self.is_off {
            return;
        }
        self.fallbacks = 0;
        self.next_try_at = None;
        if matches!(self.phase, Phase::Stream) {
            self.lane = None;
        }
    }

    /// Cleanly preempts WebTransport when Direct UDP P2P becomes ready: aborts any in-flight open,
    /// closes the `quinn::Endpoint` / WebTransport session immediately, and signals the host to
    /// end any active attempt without counting a WebTransport fallback.
    pub(super) fn preempt(
        &mut self,
        page: &mut PageSession,
        sealed_out: &mut VecDeque<Vec<u8>>,
    ) -> bool {
        self.datagram_since = None;
        self.lane = None;
        match std::mem::replace(&mut self.phase, Phase::Stream) {
            Phase::Opening { task } => {
                task.abort();
                false
            }
            Phase::Stream | Phase::Asking { .. } => false,
            Phase::Preempted => {
                self.phase = Phase::Preempted;
                false
            }
            Phase::Hello => {
                if !self.has_silent {
                    let (inputs, silent) = page.datagram_end_with_fallback();
                    sealed_out.extend(inputs);
                    if let Some(silent) = silent {
                        self.has_silent = true;
                        sealed_out.push_back(silent);
                    }
                }
                self.phase = Phase::Preempted;
                false
            }
            old @ (Phase::Probing | Phase::Datagram) => {
                let was_datagram = matches!(old, Phase::Datagram);
                if !self.has_silent {
                    self.has_silent = true;
                    if let Ok(silent) = page.datagram_silent(Silence::Carrier) {
                        sealed_out.push_back(silent);
                    }
                    while let Ok(Some(input)) = page.take_input_fallback() {
                        sealed_out.push_back(input);
                    }
                }
                self.phase = Phase::Preempted;
                was_datagram
            }
        }
    }

    /// Aborts any in-flight connect task and drops the WebTransport endpoint/session immediately.
    pub(super) fn close(&mut self) {
        self.datagram_since = None;
        self.lane = None;
        if let Phase::Opening { task } = std::mem::replace(&mut self.phase, Phase::Stream) {
            task.abort();
        }
    }

    /// Next timer wake needed by the carrier state machine (ask timeout or retry delay).
    pub(super) fn wake_at(&self, can_try: bool) -> Option<Instant> {
        match self.phase {
            Phase::Asking { deadline } => Some(deadline),
            Phase::Stream
                if can_try && !self.is_off && (self.lane.is_some() || !self.has_no_more_asks) =>
            {
                self.next_try_at
            }
            _ => None,
        }
    }

    /// Awaits the next async event from either the opening task or the open WebTransport session.
    pub(super) async fn next_event(&mut self) -> CarrierEvent {
        if let Phase::Opening { task } = &mut self.phase {
            return CarrierEvent::Opened(task.await.ok().flatten().map(Box::new));
        }
        if let Some(lane) = &self.lane {
            return match lane.recv_datagram().await {
                Some(bytes) => CarrierEvent::Datagram(bytes),
                None => CarrierEvent::Closed,
            };
        }
        std::future::pending().await
    }

    /// Sends outgoing datagrams on the open WebTransport session without blocking.
    pub(super) fn send_datagrams(&self, datagrams: &[Vec<u8>]) {
        if let Some(lane) = &self.lane {
            for dg in datagrams {
                lane.send_datagram(dg.clone());
            }
        }
    }

    fn send_hello(
        &mut self,
        now: Instant,
        next_attempt: &mut u8,
        page: &mut PageSession,
        sealed_out: &mut VecDeque<Vec<u8>>,
    ) -> bool {
        let Some(lane) = self.lane.as_ref() else {
            return false;
        };
        let carrier_max = lane.max_datagram_size();
        let relay_max = u32::from(lane.relay_max);
        if carrier_max.min(relay_max) < MIN_DATAGRAM {
            self.fail_opening(now);
            return false;
        }
        let attempt = *next_attempt;
        match page.datagram_hello(attempt, carrier_max, relay_max) {
            Ok(hello) => {
                *next_attempt = attempt.wrapping_add(1);
                self.has_silent = false;
                self.phase = Phase::Hello;
                sealed_out.push_back(hello);
                true
            }
            Err(_) => {
                self.fail_opening(now);
                false
            }
        }
    }

    fn fail_opening(&mut self, now: Instant) {
        self.lane = None;
        self.phase = Phase::Stream;
        self.fallback(now);
    }

    fn latch_off(&mut self) {
        self.is_off = true;
        self.lane = None;
        self.next_try_at = None;
        self.datagram_since = None;
    }

    fn decay_if_healthy(&mut self, now: Instant) {
        if matches!(self.phase, Phase::Datagram)
            && !self.has_silent
            && self.fallbacks > 0
            && self
                .datagram_since
                .is_some_and(|since| now.saturating_duration_since(since) >= HEALTHY_DECAY)
        {
            self.fallbacks = 0;
        }
    }

    fn fallback(&mut self, now: Instant) {
        self.datagram_since = None;
        if self.is_off {
            self.next_try_at = None;
            return;
        }
        self.fallbacks = self.fallbacks.saturating_add(1);
        let delay = match self.fallbacks {
            1 => RETRY_FIRST,
            2 => RETRY_SECOND,
            _ => RETRY_MAX,
        };
        self.next_try_at = Some(now + delay);
    }
}

fn is_permanent_refusal(reason: Refusal) -> bool {
    match reason {
        Refusal::Off | Refusal::Size | Refusal::BadKey => true,
        Refusal::NoLane | Refusal::NotVideo | Refusal::Early => false,
    }
}

fn is_permanent_fallback(reason: Fallback) -> bool {
    match reason {
        Fallback::Forged | Fallback::Damaged => true,
        Fallback::Quiet
        | Fallback::PageQuiet
        | Fallback::Storm
        | Fallback::Carrier
        | Fallback::Probe
        | Fallback::Host => false,
    }
}

// ---- QUIC / WebTransport client --------------------------------------------------------------

/// Closes its `quinn::Endpoint` immediately if dropped before ownership moves into [`WtLane`]
/// (on race loss in `select_ok`, error, timeout, or task abort).
struct EndpointGuard(Option<quinn::Endpoint>);

impl EndpointGuard {
    fn into_inner(mut self) -> quinn::Endpoint {
        self.0.take().expect("endpoint still held")
    }
}

impl Drop for EndpointGuard {
    fn drop(&mut self) {
        if let Some(endpoint) = self.0.take() {
            endpoint.close(0u32.into(), b"");
        }
    }
}

async fn connect_carrier(offer: CarrierOffer, allow_cert_pinning: bool) -> Option<WtLane> {
    timeout(CARRIER_OPEN_WAIT, connect_inner(&offer, allow_cert_pinning))
        .await
        .ok()?
        .ok()
}

async fn connect_inner(offer: &CarrierOffer, allow_cert_pinning: bool) -> Result<WtLane, ()> {
    let full_url = format!("{}/{}", offer.url, offer.token);
    let parsed = url::Url::parse(&full_url).map_err(|_| ())?;
    if parsed.scheme() != "https" {
        return Err(());
    }
    // Defense in depth: never allow certificate hash pinning unless both the dialed splice
    // and the carrier URL are loopback.
    if offer.cert_sha256.is_some() && (!allow_cert_pinning || !is_loopback_host(parsed.host())) {
        return Err(());
    }
    let server_name = match parsed.host().ok_or(())? {
        url::Host::Domain(domain) => domain.to_owned(),
        url::Host::Ipv4(ip) => ip.to_string(),
        url::Host::Ipv6(ip) => ip.to_string(),
    };
    let port = parsed.port().unwrap_or(443);
    if port == 0 {
        return Err(());
    }
    let config = quic_client_config(offer.cert_sha256)?;

    let resolved = lookup_host((server_name.as_str(), port))
        .await
        .map_err(|_| ())?;
    let addrs = filter_carrier_addrs(resolved, allow_cert_pinning, offer.cert_sha256.is_some());
    if addrs.is_empty() {
        return Err(());
    }

    // Race only the QUIC handshakes across resolved addresses so only the winner sends the
    // HTTP/3 CONNECT that spends the single-use attach token.
    let attempts: Vec<_> = addrs
        .into_iter()
        .map(|addr| {
            let config = config.clone();
            let server_name = server_name.clone();
            Box::pin(async move { handshake_one(addr, config, &server_name).await })
        })
        .collect();
    let ((endpoint, connection), _rest) = select_ok(attempts).await.map_err(|_| ())?;

    let session = Session::connect(connection.clone(), parsed)
        .await
        .map_err(|_| ())?;
    Ok(WtLane {
        endpoint: endpoint.into_inner(),
        connection,
        session,
        relay_max: offer.max,
        send_drops: AtomicU64::new(0),
    })
}

/// Filters resolved carrier endpoints to prevent SSRF onto private/loopback/CGNAT/ULA hosts on
/// production relays and to enforce that `cert_sha256` pinning only dials actual loopback IPs
/// (never trusting a hostname like `"localhost"` that resolves elsewhere).
fn filter_carrier_addrs(
    resolved: impl IntoIterator<Item = SocketAddr>,
    allow_non_public: bool,
    has_cert_pin: bool,
) -> Vec<SocketAddr> {
    let mut addrs = Vec::with_capacity(MAX_ADDRS);
    for addr in resolved {
        if !allow_non_public && super::p2p::is_non_public_ip(addr.ip()) {
            continue;
        }
        if has_cert_pin && !addr.ip().is_loopback() {
            continue;
        }
        if !addrs.contains(&addr) {
            addrs.push(addr);
            if addrs.len() >= MAX_ADDRS {
                break;
            }
        }
    }
    addrs
}

async fn handshake_one(
    addr: SocketAddr,
    config: quinn::ClientConfig,
    server_name: &str,
) -> Result<(EndpointGuard, quinn::Connection), ()> {
    let endpoint = EndpointGuard(Some(endpoint_for(addr)?));
    let connecting = endpoint
        .0
        .as_ref()
        .expect("endpoint just created")
        .connect_with(config, addr, server_name)
        .map_err(|_| ())?;
    let connection = connecting.await.map_err(|_| ())?;
    Ok((endpoint, connection))
}

fn endpoint_for(addr: SocketAddr) -> Result<quinn::Endpoint, ()> {
    let bind: SocketAddr = match addr {
        SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    };
    let mut config = quinn::EndpointConfig::default();
    config.max_udp_payload_size(MTU).map_err(|_| ())?;
    let socket = std::net::UdpSocket::bind(bind).map_err(|_| ())?;
    quinn::Endpoint::new(config, None, socket, Arc::new(quinn::TokioRuntime)).map_err(|_| ())
}

fn quic_client_config(cert_sha256: Option<[u8; 32]>) -> Result<quinn::ClientConfig, ()> {
    let crypto = match cert_sha256 {
        None => platform_crypto()?,
        Some(hash) => pinned_crypto(hash)?,
    };
    let mut config = quinn::ClientConfig::new(crypto);
    config.transport_config(Arc::new(transport()));
    Ok(config)
}

fn platform_crypto() -> Result<Arc<QuicClientConfig>, ()> {
    static CRYPTO: OnceLock<Option<Arc<QuicClientConfig>>> = OnceLock::new();
    CRYPTO
        .get_or_init(|| {
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let mut tls = ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .ok()?
                .with_platform_verifier()
                .ok()?
                .with_no_client_auth();
            tls.alpn_protocols = vec![web_transport_quinn::ALPN.as_bytes().to_vec()];
            QuicClientConfig::try_from(tls).ok().map(Arc::new)
        })
        .clone()
        .ok_or(())
}

fn pinned_crypto(cert_sha256: [u8; 32]) -> Result<Arc<QuicClientConfig>, ()> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let pinned = Arc::new(Pinned {
        cert_sha256,
        provider: Arc::clone(&provider),
    });
    let mut tls = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| ())?
        .dangerous()
        .with_custom_certificate_verifier(pinned)
        .with_no_client_auth();
    tls.alpn_protocols = vec![web_transport_quinn::ALPN.as_bytes().to_vec()];
    QuicClientConfig::try_from(tls)
        .map(Arc::new)
        .map_err(|_| ())
}

fn transport() -> quinn::TransportConfig {
    let mut transport = quinn::TransportConfig::default();
    transport
        .initial_mtu(MTU)
        .min_mtu(MTU)
        .mtu_discovery_config(None)
        .congestion_controller_factory(Arc::new(FixedWindow))
        .datagram_send_buffer_size(SEND_BUFFER)
        .datagram_receive_buffer_size(Some(RECEIVE_BUFFER))
        .keep_alive_interval(Some(KEEP_ALIVE));
    transport
}

#[derive(Debug)]
struct Pinned {
    cert_sha256: [u8; 32],
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let digest = ring::digest::digest(&ring::digest::SHA256, end_entity.as_ref());
        if digest.as_ref() == self.cert_sha256 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "certificate digest mismatch".to_owned(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        rustls::crypto::verify_tls12_signature(message, cert, dss, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        rustls::crypto::verify_tls13_signature(message, cert, dss, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Constant 6.25 MB congestion window (`wt-fixed`), matching `quic_lane.rs` and the splice's
/// WebTransport endpoint.
#[derive(Clone)]
struct FixedWindow;

impl ControllerFactory for FixedWindow {
    fn build(self: Arc<Self>, _now: StdInstant, _current_mtu: u16) -> Box<dyn Controller> {
        Box::new(FixedWindow)
    }
}

impl Controller for FixedWindow {
    fn on_congestion_event(
        &mut self,
        _now: StdInstant,
        _sent: StdInstant,
        _is_persistent_congestion: bool,
        _lost_bytes: u64,
    ) {
    }

    fn on_mtu_update(&mut self, _new_mtu: u16) {}

    fn window(&self) -> u64 {
        WINDOW
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        WINDOW
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

// ---- Strict zero-dependency relay JSON carrier parser (§10.2) --------------------------------

/// Parses a splice text reply to `carrier?` (`carrier` or `no-carrier`), returning `None` for any
/// message over 1024 bytes, malformed JSON, duplicate top-level key, wrong `v`, unknown kind,
/// invalid URL/token/max/cert_sha256, or `cert_sha256` on a non-loopback URL.
pub(super) fn parse_reply(text: &str) -> Option<CarrierReply> {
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
    let mut carrier: Option<&str> = None;
    let mut url: Option<&str> = None;
    let mut token: Option<&str> = None;
    let mut max: Option<u64> = None;
    let mut cert_present = false;
    let mut cert_sha256: Option<&str> = None;
    for (k, v) in &fields {
        match k.as_str() {
            "v" => match v {
                JsonValue::Uint(1) => version_ok = true,
                _ => return None,
            },
            "t" => match v {
                JsonValue::Str(s) => kind = Some(s.as_str()),
                _ => return None,
            },
            "carrier" => match v {
                JsonValue::Str(s) => carrier = Some(s.as_str()),
                _ => return None,
            },
            "url" => match v {
                JsonValue::Str(s) => url = Some(s.as_str()),
                _ => return None,
            },
            "token" => match v {
                JsonValue::Str(s) => token = Some(s.as_str()),
                _ => return None,
            },
            "max" => match v {
                JsonValue::Uint(n) => max = Some(*n),
                _ => return None,
            },
            "cert_sha256" => {
                cert_present = true;
                match v {
                    JsonValue::Str(s) => cert_sha256 = Some(s.as_str()),
                    _ => return None,
                }
            }
            _ => {}
        }
    }
    if !version_ok {
        return None;
    }
    match kind? {
        "no-carrier" => Some(CarrierReply::Unavailable),
        "carrier" => {
            if carrier != Some("wt") {
                return None;
            }
            let url_str = url?;
            let parsed = validate_carrier_url(url_str)?;
            let token_str = token?;
            if !is_valid_token(token_str) {
                return None;
            }
            let max = u16::try_from(max?).ok().filter(|&m| m > 0)?;
            let cert = if cert_present {
                if !is_loopback_host(parsed.host()) {
                    return None;
                }
                Some(parse_hex_32(cert_sha256?)?)
            } else {
                None
            };
            Some(CarrierReply::Offer(CarrierOffer {
                url: url_str.to_owned(),
                token: token_str.to_owned(),
                max,
                cert_sha256: cert,
            }))
        }
        _ => None,
    }
}

/// Validates `^https://[A-Za-z0-9.:\[\]-]+/l$` and parses with `url::Url` to verify scheme,
/// host, non-zero port, empty userinfo/query/fragment, and exact `/l` path.
fn validate_carrier_url(text: &str) -> Option<url::Url> {
    let rest = text.strip_prefix("https://")?;
    let authority = rest.strip_suffix("/l")?;
    if authority.is_empty()
        || !authority
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'[' | b']' | b'-'))
    {
        return None;
    }
    let parsed = url::Url::parse(text).ok()?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() != "/l"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || parsed.host().is_none()
        || parsed.port() == Some(0)
    {
        return None;
    }
    Some(parsed)
}

/// Whether `host` is a loopback address (`127.0.0.0/8`, `::1`, or `localhost`).
fn is_loopback_host(host: Option<url::Host<&str>>) -> bool {
    match host {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Validates 43 canonical unpadded base64url characters (`[A-Za-z0-9_-]{43}`) representing 32 bytes.
fn is_valid_token(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 43 {
        return false;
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
    if !bytes.iter().all(|&b| val(b).is_some()) {
        return false;
    }
    // 43rd char carries 6 bits: 4 data bits + 2 trailing zero bits for 32 bytes (256 bits).
    val(bytes[42]).is_some_and(|last| last & 0b11 == 0)
}

/// Strictly parses 64 lowercase hexadecimal digits into 32 bytes.
fn parse_hex_32(text: &str) -> Option<[u8; 32]> {
    let bytes = text.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            _ => None,
        }
    };
    let mut out = [0u8; 32];
    for (slot, pair) in out.iter_mut().zip(bytes.as_chunks::<2>().0) {
        *slot = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Some(out)
}

enum JsonValue {
    Uint(u64),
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
                let is_plain_uint = self.skip_number()?;
                if is_plain_uint {
                    let raw = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
                    match raw.parse::<u64>() {
                        Ok(n) => Some(JsonValue::Uint(n)),
                        Err(_) => Some(JsonValue::Other),
                    }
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

    /// Validates a JSON number and returns `true` only when it is a non-negative plain integer
    /// (no minus sign, decimal fraction, or exponent).
    fn skip_number(&mut self) -> Option<bool> {
        let mut is_plain_uint = true;
        if self.peek() == Some(b'-') {
            is_plain_uint = false;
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
            is_plain_uint = false;
            self.pos += 1;
            if !matches!(self.next(), Some(b'0'..=b'9')) {
                return None;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_plain_uint = false;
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
        Some(is_plain_uint)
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
    use rdx_guest::{GuestLink, GuestRequest};

    /// §10.3's 32-byte vector `0x80..=0x9f` in canonical unpadded base64url.
    const VECTOR_TOKEN: &str = "gIGCg4SFhoeIiYqLjI2Oj5CRkpOUlZaXmJmam5ydnp8";
    const SAMPLE_HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn sample_hash_bytes() -> [u8; 32] {
        parse_hex_32(SAMPLE_HASH).expect("valid hex")
    }

    fn dummy_page() -> PageSession {
        let link = GuestLink::mint().expect("random source");
        let (page, _hello) = PageSession::start(
            link.id().text().as_bytes(),
            link.fragment().as_bytes(),
            GuestRequest::new(true),
        )
        .expect("start");
        page
    }

    /// Protects the §10.2/§10.4 relay carrier reply contract: valid `carrier` and `no-carrier`
    /// replies parse with exact fields, while `cert_sha256` pinning is accepted ONLY on loopback
    /// hosts and strictly rejected on production hosts, along with oversized, duplicate-key, and
    /// malformed replies.
    #[test]
    fn parse_reply_enforces_strict_schema_and_loopback_only_cert_pinning() {
        let prod = format!(
            r#"{{"v":1,"t":"carrier","carrier":"wt","url":"https://relay.example.test:4433/l","token":"{VECTOR_TOKEN}","max":1148,"extra":[1,true,null]}}"#
        );
        assert_eq!(
            parse_reply(&prod),
            Some(CarrierReply::Offer(CarrierOffer {
                url: "https://relay.example.test:4433/l".to_owned(),
                token: VECTOR_TOKEN.to_owned(),
                max: 1148,
                cert_sha256: None,
            }))
        );
        assert_eq!(
            parse_reply(r#"{"v":1,"t":"no-carrier"}"#),
            Some(CarrierReply::Unavailable)
        );

        // Loopback hosts allow cert_sha256 pinning for self-signed test rigs.
        for loopback_url in [
            "https://127.0.0.1:4433/l",
            "https://[::1]:4433/l",
            "https://localhost:4433/l",
            "https://LOCALHOST/l",
        ] {
            let msg = format!(
                r#"{{"v":1,"t":"carrier","carrier":"wt","url":"{loopback_url}","token":"{VECTOR_TOKEN}","max":1148,"cert_sha256":"{SAMPLE_HASH}"}}"#
            );
            assert_eq!(
                parse_reply(&msg),
                Some(CarrierReply::Offer(CarrierOffer {
                    url: loopback_url.to_owned(),
                    token: VECTOR_TOKEN.to_owned(),
                    max: 1148,
                    cert_sha256: Some(sample_hash_bytes()),
                })),
                "{loopback_url}"
            );
        }

        // Non-loopback hosts MUST reject cert_sha256 pinning so production uses platform WebPKI.
        for non_loopback_url in [
            "https://relay.example.test/l",
            "https://relay.example.test:4433/l",
            "https://localhost.example.test:4433/l",
            "https://192.0.2.1:4433/l",
            "https://[2001:db8::1]:4433/l",
        ] {
            let msg = format!(
                r#"{{"v":1,"t":"carrier","carrier":"wt","url":"{non_loopback_url}","token":"{VECTOR_TOKEN}","max":1148,"cert_sha256":"{SAMPLE_HASH}"}}"#
            );
            assert_eq!(
                parse_reply(&msg),
                None,
                "cert_sha256 must be rejected on non-loopback {non_loopback_url}"
            );
        }

        // Oversize (> 1024 bytes) must be rejected even if otherwise valid JSON.
        let pad = "a".repeat(1024);
        let oversize = format!(r#"{{"v":1,"t":"no-carrier","pad":"{pad}"}}"#);
        assert!(oversize.len() > MAX_TEXT);
        assert_eq!(parse_reply(&oversize), None);

        // Invalid variants: duplicate keys (raw & escaped), bad version, bad carrier/URL/token/max/cert.
        for rejected in [
            r#"{"v":1,"t":"no-probe"}"#.to_owned(),
            r#"{"v":2,"t":"no-carrier"}"#.to_owned(),
            r#"{"v":1.0,"t":"no-carrier"}"#.to_owned(),
            r#"{"v":1,"t":"no-carrier","t":"no-carrier"}"#.to_owned(),
            r#"{"v":1,"t":"no-carrier","\u0074":"no-carrier"}"#.to_owned(),
            format!(
                r#"{{"v":1,"t":"carrier","carrier":"udp","url":"https://relay.example.test/l","token":"{VECTOR_TOKEN}","max":1148}}"#
            ),
            format!(
                r#"{{"v":1,"t":"carrier","carrier":"wt","url":"http://127.0.0.1:4433/l","token":"{VECTOR_TOKEN}","max":1148}}"#
            ),
            format!(
                r#"{{"v":1,"t":"carrier","carrier":"wt","url":"https://127.0.0.1:4433/h","token":"{VECTOR_TOKEN}","max":1148}}"#
            ),
            format!(
                r#"{{"v":1,"t":"carrier","carrier":"wt","url":"https://127.0.0.1:4433/l?x=1","token":"{VECTOR_TOKEN}","max":1148}}"#
            ),
            format!(
                r#"{{"v":1,"t":"carrier","carrier":"wt","url":"https://user@127.0.0.1:4433/l","token":"{VECTOR_TOKEN}","max":1148}}"#
            ),
            format!(
                r#"{{"v":1,"t":"carrier","carrier":"wt","url":"https://127.0.0.1:0/l","token":"{VECTOR_TOKEN}","max":1148}}"#
            ),
            r#"{"v":1,"t":"carrier","carrier":"wt","url":"https://127.0.0.1:4433/l","token":"short","max":1148}"#.to_owned(),
            // Non-canonical trailing bits in last base64url char (`9` has low bits 0b01).
            format!(
                r#"{{"v":1,"t":"carrier","carrier":"wt","url":"https://127.0.0.1:4433/l","token":"{}9","max":1148}}"#,
                &VECTOR_TOKEN[..42]
            ),
            format!(
                r#"{{"v":1,"t":"carrier","carrier":"wt","url":"https://127.0.0.1:4433/l","token":"{VECTOR_TOKEN}","max":0}}"#
            ),
            format!(
                r#"{{"v":1,"t":"carrier","carrier":"wt","url":"https://127.0.0.1:4433/l","token":"{VECTOR_TOKEN}","max":65536}}"#
            ),
            format!(
                r#"{{"v":1,"t":"carrier","carrier":"wt","url":"https://127.0.0.1:4433/l","token":"{VECTOR_TOKEN}","max":1148.0}}"#
            ),
            format!(
                r#"{{"v":1,"t":"carrier","carrier":"wt","url":"https://127.0.0.1:4433/l","token":"{VECTOR_TOKEN}","max":1148,"cert_sha256":"{}"}}"#,
                SAMPLE_HASH.to_uppercase()
            ),
            format!(
                r#"{{"v":1,"t":"carrier","carrier":"wt","url":"https://127.0.0.1:4433/l","token":"{VECTOR_TOKEN}","max":1148,"cert_sha256":null}}"#
            ),
            "not json".to_owned(),
            r#"{"v":1,"t":"no-carrier"} trailing"#.to_owned(),
        ] {
            assert_eq!(parse_reply(&rejected), None, "must reject: {rejected}");
        }
    }

    /// Protects the ask-timeout (7 s), host-aligned periodic transient fallback backoff
    /// (10 s -> 60 s -> 120 s max without permanent disable), 30 s healthy-session decay, and
    /// `network_changed()` immediate retry in `GuestCarrier` without requiring real network delays.
    #[test]
    fn ask_timeout_periodic_backoff_healthy_decay_and_network_changed_recovery() {
        let mut page = dummy_page();
        let mut texts = VecDeque::new();
        let mut sealed = VecDeque::new();
        let mut next_attempt = 0u8;
        let t0 = Instant::now();

        // 1. Ask timeout after 7 s stops further asks for the rest of the connection.
        let mut ask_carrier = GuestCarrier::new(false);
        assert!(!ask_carrier.sync(
            true,
            t0,
            &mut next_attempt,
            &mut page,
            &mut texts,
            &mut sealed
        ));
        assert_eq!(texts.pop_front().as_deref(), Some(CARRIER_ASK_TEXT));
        assert_eq!(ask_carrier.wake_at(true), Some(t0 + CARRIER_ASK_WAIT));
        assert!(!ask_carrier.sync(
            true,
            t0 + CARRIER_ASK_WAIT,
            &mut next_attempt,
            &mut page,
            &mut texts,
            &mut sealed
        ));
        assert!(texts.is_empty());
        assert_eq!(ask_carrier.wake_at(true), None);
        assert!(!ask_carrier.sync(
            true,
            t0 + CARRIER_ASK_WAIT + Duration::from_secs(60),
            &mut next_attempt,
            &mut page,
            &mut texts,
            &mut sealed
        ));
        assert!(texts.is_empty());

        // 2. Transient failures back off 10 s -> 60 s -> 120 s -> 120 s and recover instead of
        // permanently latching `is_off`.
        let mut carrier = GuestCarrier::new(false);
        let mut now = t0;
        for (i, expected) in [RETRY_FIRST, RETRY_SECOND, RETRY_MAX, RETRY_MAX]
            .into_iter()
            .enumerate()
        {
            if i == 0 {
                carrier.fail_opening(now);
            } else {
                let reason = match i {
                    1 => Fallback::Quiet,
                    2 => Fallback::Storm,
                    _ => Fallback::Carrier,
                };
                carrier.phase = Phase::Datagram;
                carrier.on_lane_step(
                    LaneStep::Ended {
                        reason,
                        from: Some(i as u32),
                    },
                    now,
                    &mut sealed,
                );
            }
            assert!(!carrier.is_off(), "transient fallback must never latch off");
            let want = now + expected;
            assert_eq!(carrier.wake_at(true), Some(want));
            assert!(!carrier.sync(
                true,
                want - Duration::from_millis(1),
                &mut next_attempt,
                &mut page,
                &mut texts,
                &mut sealed
            ));
            assert!(texts.is_empty());
            now = want;
        }
        // Once the 4th fallback's 120 s backoff elapses, carrier retries again.
        assert!(!carrier.sync(
            true,
            now,
            &mut next_attempt,
            &mut page,
            &mut texts,
            &mut sealed
        ));
        assert_eq!(texts.pop_front().as_deref(), Some(CARRIER_ASK_TEXT));

        // 3. Healthy-session decay: < 30 s on datagrams keeps backoff at 120 s; >= 30 s resets
        // transient fallback count so the next drop backs off only 10 s.
        carrier.phase = Phase::Probing;
        carrier.on_lane_step(LaneStep::Switched { from: 10 }, now, &mut sealed);
        let short_drop = now + HEALTHY_DECAY - Duration::from_secs(1);
        carrier.on_lane_step(
            LaneStep::Ended {
                reason: Fallback::PageQuiet,
                from: Some(20),
            },
            short_drop,
            &mut sealed,
        );
        assert_eq!(carrier.wake_at(true), Some(short_drop + RETRY_MAX));

        let resumed = short_drop + RETRY_MAX;
        carrier.phase = Phase::Probing;
        carrier.on_lane_step(LaneStep::Switched { from: 21 }, resumed, &mut sealed);
        // Sync after 30 s of healthy datagram flow resets fallback streak.
        let healthy_at = resumed + HEALTHY_DECAY;
        assert!(!carrier.sync(
            true,
            healthy_at,
            &mut next_attempt,
            &mut page,
            &mut texts,
            &mut sealed
        ));
        assert_eq!(carrier.fallbacks(), 0);
        let later_drop = healthy_at + Duration::from_secs(5);
        carrier.on_lane_step(
            LaneStep::Ended {
                reason: Fallback::Probe,
                from: Some(30),
            },
            later_drop,
            &mut sealed,
        );
        assert_eq!(carrier.fallbacks(), 1);
        assert_eq!(carrier.wake_at(true), Some(later_drop + RETRY_FIRST));

        // 4. `on_network_changed()` clears transient backoff and retries immediately.
        carrier.fail_opening(later_drop + RETRY_FIRST);
        carrier.fail_opening(later_drop + RETRY_FIRST + RETRY_SECOND);
        assert_eq!(carrier.fallbacks(), 3);
        let backoff_at = later_drop + RETRY_FIRST + RETRY_SECOND;
        assert_eq!(carrier.wake_at(true), Some(backoff_at + RETRY_MAX));
        carrier.on_network_changed();
        assert_eq!(carrier.fallbacks(), 0);
        assert_eq!(carrier.wake_at(true), None);
        assert!(!carrier.sync(
            true,
            backoff_at + Duration::from_secs(1),
            &mut next_attempt,
            &mut page,
            &mut texts,
            &mut sealed
        ));
        assert_eq!(texts.pop_front().as_deref(), Some(CARRIER_ASK_TEXT));
    }

    #[test]
    fn filter_carrier_addrs_blocks_non_public_ips_and_requires_loopback_ip_for_cert_pin() {
        use std::net::{Ipv4Addr, Ipv6Addr};
        let public_v4: SocketAddr = "203.0.113.10:443".parse().unwrap();
        let private_v4 = SocketAddr::from((Ipv4Addr::new(10, 0, 0, 5), 443));
        let cgnat_v4 = SocketAddr::from((Ipv4Addr::new(100, 64, 1, 2), 443));
        let loopback_v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, 443));
        let ula_v6 = SocketAddr::from((Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 1), 443));
        let loopback_v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, 443));

        // Production offers reject RFC1918, loopback, CGNAT, and ULA targets.
        let prod = filter_carrier_addrs(
            [private_v4, cgnat_v4, loopback_v4, ula_v6, public_v4],
            false,
            false,
        );
        assert_eq!(prod, vec![public_v4]);

        // Pinned offers only accept resolved loopback IPs, rejecting non-loopback resolutions even
        // when `allow_non_public` is set (e.g., poisoned "localhost" -> RFC1918 / public IP).
        let pinned = filter_carrier_addrs(
            [private_v4, public_v4, loopback_v4, loopback_v6],
            true,
            true,
        );
        assert_eq!(pinned, vec![loopback_v4, loopback_v6]);
    }

    /// Security/protocol failures (`Forged`, `Damaged`, `Refusal::Off`, `Refusal::Size`,
    /// `Refusal::BadKey`, `KeysFailed`) must permanently latch `is_off = true` on first occurrence
    /// (including while preempted) and must NEVER be cleared by timers or `on_network_changed()`.
    #[test]
    fn security_and_protocol_failures_permanently_latch_off() {
        let mut page = dummy_page();
        let mut texts = VecDeque::new();
        let mut sealed = VecDeque::new();
        let mut next_attempt = 0u8;
        let t0 = Instant::now();

        for preempted in [false, true] {
            for step in [
                LaneStep::Refused(Refusal::Off),
                LaneStep::Refused(Refusal::Size),
                LaneStep::Refused(Refusal::BadKey),
                LaneStep::Ended {
                    reason: Fallback::Forged,
                    from: Some(1),
                },
                LaneStep::Ended {
                    reason: Fallback::Damaged,
                    from: None,
                },
                LaneStep::KeysFailed(vec![0xaa]),
            ] {
                let mut carrier = GuestCarrier::new(false);
                carrier.phase = if preempted {
                    Phase::Preempted
                } else {
                    Phase::Probing
                };
                carrier.on_lane_step(step.clone(), t0, &mut sealed);
                assert!(
                    carrier.is_off(),
                    "preempted={preempted} {step:?} must permanently latch is_off"
                );
                assert_eq!(
                    carrier.wake_at(true),
                    None,
                    "preempted={preempted} {step:?} must not schedule retry"
                );
                // Neither network switches nor long elapsed time may clear a security latch.
                carrier.on_network_changed();
                assert!(
                    carrier.is_off(),
                    "preempted={preempted} {step:?} must remain off across network_changed()"
                );
                assert!(!carrier.sync(
                    true,
                    t0 + Duration::from_secs(600),
                    &mut next_attempt,
                    &mut page,
                    &mut texts,
                    &mut sealed
                ));
                assert!(texts.is_empty());
            }
        }
    }
}
