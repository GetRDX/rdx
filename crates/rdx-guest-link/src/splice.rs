//! It finishes no handshake. A page that keeps the secret in the fragment
//! never sends that secret here, so the splice does not learn it.
//!
//! A splice built with `meter` and started with a [`crate::Meter`] asks billing before it
//! pairs a guest with a host, and reports what it copies (`crate::meter`). One without copies
//! unmetered, for development.
//!
//! Web Connect (`docs/web-connect.md`) meets at `/w/<host id>`, on a splice that has the grant key
//! (`RDX_WEB_GRANT_KEY`, compiled in): a computer waits there with a seat ticket the account
//! service signed for its account and host id, and a browser's first message is its grant, which
//! the splice checks and matches to the seat before billing is asked and anything is paired. The
//! grant then goes to the computer as its first message, which checks it again with the rest.
//! Each pairing takes the computer's standby away, and the computer dials a new one. A browser
//! refused before pairing is closed with one of the `WEB_CLOSE_*` codes.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock, Weak,
    },
    task::{Context, Poll},
};

use bytes::Bytes;
use ed25519_dalek::VerifyingKey;
use futures_util::{
    stream::{SplitSink, SplitStream},
    SinkExt, StreamExt,
};
use rdx_guest::{LinkId, MAX_MESSAGE};

#[cfg(feature = "meter")]
use crate::meter::{Billed, Meter, Metering};
#[cfg(not(feature = "webtransport"))]
use carrier::WebTransport;
use carrier::{Carriers, Endpoint};
#[cfg(feature = "webtransport")]
pub use carrier::{WebTransport, WebTransportError};
use handout::Desk;
pub use handout_key::{new_handout_key, read_handout_key, HandoutKeyError};
use lanes::{Lanes, SeatLane};
use unproxied::{Direct, Unseated};

use crate::{
    lane::{self, LaneProof},
    page_package::{self, JAVASCRIPT, PACKAGE_DIR, VERSION_PLACEHOLDER},
    relay_claim::{RelayClaim, RelayIdentity},
    route::{self, AcceptedKeys, Authority, HandoutKey, RouteTicket},
    ticket,
    web_grant::{RelayGrant, GRANT_LEN},
    web_seat::{SeatOf, SEAT_LEN},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpSocket, TcpStream},
    sync::{mpsc, oneshot, watch, Notify, Semaphore},
    task::JoinHandle,
    time::{timeout, Duration, Instant},
};
use tokio_tungstenite::{
    accept_async_with_config,
    tungstenite::{
        protocol::{frame::coding::CloseCode, CloseFrame, WebSocketConfig},
        Message,
    },
    WebSocketStream,
};
#[cfg(not(feature = "meter"))]
use unmetered::{Billed, Metering};

#[cfg(feature = "webtransport")]
mod carrier;
#[cfg(not(feature = "webtransport"))]
#[path = "splice/no_carrier.rs"]
mod carrier;
mod compress;
mod handout;
mod handout_key;
mod lanes;
mod unproxied;

const QUEUE: usize = 8;
/// Bounded kernel send buffer for accepted relay sockets: 512 KiB avoids BDP-capping
/// 100–140 ms WAN TCP legs at 15–21 Mbit/s while `Pace` and `TCP_NOTSENT_LOWAT` bound queue depth.
const SEND_BUF_BYTES: u32 = 512 * 1024;
/// What one side may have queued for a peer that has not dialled yet. A guest's message 1 is
/// under a hundred bytes; nothing larger needs to wait.
const QUEUE_BYTES: usize = 2 * MAX_MESSAGE;
const HEADER_LIMIT: usize = 8192;
/// How long a connection has to send its request line and headers.
const HEADER_TIME: Duration = Duration::from_secs(10);
/// Idle wait between consecutive HTTP/1.1 keep-alive static asset requests on one TCP socket.
const KEEP_ALIVE_IDLE: Duration = Duration::from_secs(5);
/// Maximum total wall time an HTTP/1.1 keep-alive connection stays open across static asset
/// requests before closing (bounds global connection-slot occupancy).
const KEEP_ALIVE_TOTAL: Duration = Duration::from_secs(30);
/// Maximum static HTTP/1.1 keep-alive requests served on a single TCP connection.
const KEEP_ALIVE_MAX_REQUESTS: usize = 64;
/// How long the WebSocket upgrade may take once the headers are read.
const UPGRADE_TIME: Duration = Duration::from_secs(10);
/// How long a seat waits with no peer and no traffic before the splice closes it. A host
/// that is still waiting dials again.
const LONE_IDLE: Duration = Duration::from_secs(300);
/// How long an unpaired guest waits for its host before the splice closes it.
const LONE_GUEST_IDLE: Duration = Duration::from_secs(60);
/// How long an open pipe waits with nothing received from a peer before sending a WebSocket Ping.
const PIPE_PING_EVERY: Duration = Duration::from_secs(5);
/// How long an open pipe waits for any frame (typically Pong) after a Ping before retiring the
/// silent half-open peer so reconnects are not blocked on a dead socket.
const PIPE_PONG_WAIT: Duration = Duration::from_secs(5);
/// How long an HTTP response write may block before closing the connection.
const WRITE_TIME: Duration = Duration::from_secs(30);
/// How often an idle Web Connect standby is pinged so proxies do not silently drop it.
const STANDBY_PING: Duration = Duration::from_secs(30);
/// How long a Web Connect browser waits for its computer's standby to sit down or roll over
/// before closing with [`WEB_CLOSE_OFFLINE`].
const STANDBY_WAIT: Duration = Duration::from_secs(2);
const MAX_CONNECTIONS: usize = 8192;
/// Active TCP/WS connections allowed per non-loopback client IP prefix (IPv4 `/32`, IPv6 `/64`).
const MAX_CONNECTIONS_PER_IP: usize = 64;
/// The most guest link ids seated at once; web pipes are bounded by the connections alone.
const MAX_SLOTS: usize = 512;
/// Maximum hostless (guest-only) link slots allowed at once so unauthenticated lone guests cannot
/// exhaust [`MAX_SLOTS`].
const MAX_HOSTLESS_SLOTS: usize = 64;
/// Maximum unpaired host seats per non-loopback IP prefix on metered / `--unproxied` relays so
/// one source cannot fill [`MAX_SLOTS`].
const MAX_UNPAIRED_HOSTS_PER_IP: usize = 8;
/// The most computers waiting for a browser at once.
const MAX_STANDBYS: usize = 4096;
/// The most computers with browsers waiting for their standby at once.
const MAX_STANDBY_WAITERS: usize = MAX_STANDBYS;
/// How long a stopped seat may take to send what its peer handed it before it left.
const DRAIN_TIME: Duration = Duration::from_secs(2);
/// Pause before retrying `TcpListener::accept` after resource exhaustion (`EMFILE`/`ENFILE`).
const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);
/// Header carrying a base64url-encoded `WebGrant` for authenticated `POST /w/<host>?side=handout`.
const WEB_GRANT_HEADER: &str = "x-rdx-web-grant";
/// How long a browser has to send its grant once its WebSocket is open.
const GRANT_TIME: Duration = Duration::from_secs(10);

/// Why a browser was closed before it was paired: its grant did not check, or named another
/// computer than its address.
pub const WEB_CLOSE_GRANT: u16 = 4001;
/// Billing refused the pairing, or could not be asked.
pub const WEB_CLOSE_REFUSED: u16 = 4003;
/// The computer is not waiting at this splice.
pub const WEB_CLOSE_OFFLINE: u16 = 4004;
/// The splice follows as many pipes as it can.
pub const WEB_CLOSE_BUSY: u16 = 4029;
/// Why a guest link's guest was closed: billing refused the link, its pairing or its open pipe
/// at a byte report. Every other close of a guest carries no code, since it may pass.
pub const GUEST_CLOSE_REFUSED: u16 = 4003;
/// The Content-Security-Policy of every response: the page runs only its own script, workers, and
/// WebAssembly, takes only its own style sheet, renders custom cursor shapes via `blob:` URLs
/// only, talks only to its own origin, and cannot be framed.
const POLICY: &str = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src blob:; worker-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
/// Strict CSP3 policy for static worker and AudioWorklet scripts that need neither WASM nor network
/// (`sound-worklet.js`, `mic-worklet.js`, `video-worker.js`).
const WORKER_SCRIPT_POLICY: &str = "default-src 'none'; script-src 'self'; connect-src 'none'; img-src 'none'; style-src 'none'; worker-src 'none'; base-uri 'none'; frame-ancestors 'none'";
/// Strict CSP3 policy for WASM-capable worker scripts (`password-worker.js`):
/// permits same-origin `.wasm` fetch and WASM compilation while forbidding nested workers and
/// external network access.
const PASSWORD_WORKER_POLICY: &str = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; connect-src 'self'; img-src 'none'; style-src 'none'; worker-src 'none'; base-uri 'none'; frame-ancestors 'none'";
/// Permissions-Policy header for guest session HTML pages: permits microphone access strictly
/// for this origin when the viewer explicitly enables it.
const PERMISSIONS_POLICY: &str = "microphone=(self)";
/// Permissions-Policy header for non-HTML and error responses.
const PERMISSIONS_POLICY_OFF: &str = "microphone=()";
/// The part of [`POLICY`] a WebTransport endpoint's origin joins.
const CONNECT_SELF: &str = "connect-src 'self'";
/// [`CONNECT_SELF`] on a relay with handouts: the page may open the direct machine's WebSocket
/// and its WebTransport carrier, which the handout names only after the person's choice, so no
/// response names the machine (U1-9). Only the relay's own scripts run to use it.
const CONNECT_HANDOUT: &str = "connect-src 'self' wss: https:";
/// The page's root element.
const PAGE_ROOT: &str = "<html lang=\"en\">";
/// The root of a page whose relay can give it a carrier: it says so, which is what lets the page offer
/// the route without the proxy at connect.
const CARRIER_PAGE_ROOT: &str = "<html lang=\"en\" data-carrier=\"wt\">";
/// A rig's root also says it is one, so its page may honour the development switch `datagrams=off`
/// (§13.2 of the datagram lane's spec).
const RIG_PAGE_ROOT: &str = "<html lang=\"en\" data-carrier=\"wt\" data-rig=\"1\">";
/// The root of a page whose relay hands out the direct route (§5.5).
const HANDOUT_PAGE_ROOT: &str = "<html lang=\"en\" data-route=\"handout\">";
/// A rig's, whose page may honour a direct machine's self-signed certificate (§9.3).
const RIG_HANDOUT_PAGE_ROOT: &str = "<html lang=\"en\" data-route=\"handout\" data-rig=\"1\">";

/// Where every cacheable file is served: `/v/<version>/<file>`.
const VERSION_DIR: &str = "/v/";
/// How many hex digits of the SHA-256 name a version: 64 bits, far more than the few versions a
/// cache ever holds at once.
const VERSION_DIGITS: usize = 16;
/// The answer to anything that may change under its address: the HTML entry, an error.
const NO_STORE: &str = "no-store";
/// The answer to a file whose address names its content, so that a cache keeps it for the most
/// time it honours, a year, and never asks again.
const IMMUTABLE: &str = "public, max-age=31536000, immutable";
const STYLESHEET: &str = "text/css; charset=utf-8";

pub(crate) const PAGE: &str = include_str!("../page/index.html");
/// The page's scripts, each served at its own path under the version: the entry and the
/// modules it imports. A path is served only if it is named here.
pub(crate) const SCRIPTS: [(&str, &str); 22] = [
    ("guest.js", include_str!("../page/guest.js")),
    ("chrome.js", include_str!("../page/chrome.js")),
    ("chooser.js", include_str!("../page/chooser.js")),
    ("datagram.js", include_str!("../page/datagram.js")),
    ("diagnostics.js", include_str!("../page/diagnostics.js")),
    ("frames.js", include_str!("../page/frames.js")),
    ("keys.js", include_str!("../page/keys.js")),
    ("mic.js", include_str!("../page/mic.js")),
    ("mic-worklet.js", include_str!("../page/mic-worklet.js")),
    ("p2p.js", include_str!("../page/p2p.js")),
    (
        "password-worker.js",
        include_str!("../page/password-worker.js"),
    ),
    ("picture.js", include_str!("../page/picture.js")),
    ("pointer.js", include_str!("../page/pointer.js")),
    ("quality.js", include_str!("../page/quality.js")),
    ("route.js", include_str!("../page/route.js")),
    ("sound.js", include_str!("../page/sound.js")),
    ("sound-worklet.js", include_str!("../page/sound-worklet.js")),
    ("toolbar.js", include_str!("../page/toolbar.js")),
    (
        "transport-worker.js",
        include_str!("../page/transport-worker.js"),
    ),
    ("video.js", include_str!("../page/video.js")),
    ("video-worker.js", include_str!("../page/video-worker.js")),
    ("web.js", include_str!("../page/web.js")),
];
const STYLE: &str = include_str!("../page/guest.css");

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Host,
    Guest,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SeatId([u8; 16]);

/// What a slot is for: a guest link's id, or one web pipe by its name.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Key {
    Link(LinkId),
    Web([u8; 16]),
}

/// What a seat's writer sends: a peer's message, or one of the relay's own text messages
/// (`lane`), in the order they were handed to it.
enum Out {
    Binary(Bytes),
    Text(String),
}

impl Out {
    fn message(self) -> Message {
        match self {
            Self::Binary(bytes) => Message::Binary(bytes),
            Self::Text(text) => Message::Text(text.into()),
        }
    }
}

/// Normalized client address key: IPv4 `/32` (with IPv4-mapped IPv6 unwrapped) or IPv6 `/64`
/// (host 64 bits zeroed) so one `/64` allocation cannot bypass per-address limits.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum IpPrefix {
    V4([u8; 4]),
    V6([u8; 8]),
}

impl IpPrefix {
    fn of(ip: IpAddr) -> Self {
        match ip.to_canonical() {
            IpAddr::V4(v4) => Self::V4(v4.octets()),
            IpAddr::V6(v6) => {
                let mut prefix = [0u8; 8];
                prefix.copy_from_slice(&v6.octets()[..8]);
                Self::V6(prefix)
            }
        }
    }
}

/// Returns the normalized [`IpPrefix`] for non-loopback addresses, or `None` for loopback so
/// local development and loopback tests are never throttled by per-IP limits.
fn non_loopback_prefix(ip: IpAddr) -> Option<IpPrefix> {
    let canonical = ip.to_canonical();
    (!canonical.is_loopback()).then(|| IpPrefix::of(canonical))
}

/// Active TCP/WS connections currently held by each non-loopback [`IpPrefix`].
#[derive(Default)]
struct PerIpConnections(Mutex<HashMap<IpPrefix, usize>>);

struct IpConnectionPermit {
    map: Arc<PerIpConnections>,
    prefix: IpPrefix,
}

impl PerIpConnections {
    fn try_acquire(this: &Arc<Self>, ip: IpAddr) -> Result<Option<IpConnectionPermit>, ()> {
        let Some(prefix) = non_loopback_prefix(ip) else {
            return Ok(None);
        };
        let mut counts = this.0.lock().expect("per-ip connections");
        let count = counts.entry(prefix).or_insert(0);
        if *count >= MAX_CONNECTIONS_PER_IP {
            return Err(());
        }
        *count += 1;
        Ok(Some(IpConnectionPermit {
            map: Arc::clone(this),
            prefix,
        }))
    }
}

impl Drop for IpConnectionPermit {
    fn drop(&mut self) {
        let mut counts = self.map.0.lock().expect("per-ip connections");
        if let Some(count) = counts.get_mut(&self.prefix) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.prefix);
            }
        }
    }
}

struct Seat {
    id: SeatId,
    identity: Option<RelayIdentity>,
    tx: mpsc::Sender<Out>,
    stop: watch::Sender<bool>,
    /// The code the connection's Close frame carries once it is stopped, set before the stop:
    /// only a guest link's guest billing refused has one. Any other stop closes with none.
    close_code: Arc<OnceLock<u16>>,
    /// A guest's address, which goes only to billing with its pairing. A host's is never kept.
    ip: Option<IpAddr>,
    /// A host seat's normalized non-loopback IP prefix on metered / `--unproxied` relays, used
    /// only to bound unpaired host seats per prefix; never sent to billing or logged.
    host_prefix: Option<IpPrefix>,
    /// What the datagram lane knows of this seat (`lanes`).
    lane: SeatLane,
    /// A guest link's host seat that sent exactly one `x-rdx-route: 1` (§5.2).
    is_route_capable: bool,
}

#[derive(Default)]
struct Slot {
    identity: Option<RelayIdentity>,
    empty_since: Option<Instant>,
    host: Option<Seat>,
    guest: Option<Seat>,
    to_host: Waiting,
    to_guest: Waiting,
    /// The seated host's ticket, which goes only to billing.
    ticket: Option<String>,
    /// The guest's pairing with the host, from the moment both seats are filled.
    pairing: Option<Pairing>,
    /// On a direct machine, the handout whose tickets the seats it holds came with (§6.5).
    /// It means something only while the slot holds a seat.
    handout: Option<[u8; 16]>,
}

impl Slot {
    fn seat(&self, side: Side) -> Option<&Seat> {
        match side {
            Side::Host => self.host.as_ref(),
            Side::Guest => self.guest.as_ref(),
        }
    }

    /// Closes the pipe's counts, then signals its carrier, its lane, the host seat and the
    /// guest seat to stop, in that order, waiting on none of them.
    fn retire(&mut self) -> bool {
        let mut pairing = self.pairing.take();
        if let Some(pairing) = &mut pairing {
            pairing.counts.close();
            pairing.lanes.stop();
        }
        for seat in [self.host.take(), self.guest.take()].into_iter().flatten() {
            let _ = seat.stop.send(true);
        }
        self.to_host = Waiting::default();
        self.to_guest = Waiting::default();
        self.ticket = None;
        self.empty_since = Some(Instant::now());
        pairing.is_some_and(|pairing| pairing.allowed)
    }
}

/// One guest's pipe to the host. Nothing is copied between them until it is allowed: at once
/// on a splice that does not meter, else once billing answered `allow` or `throttle`.
struct Pairing {
    pipe: [u8; 16],
    allowed: bool,
    counts: Arc<PipeCounts>,
    /// The pipe's datagram lane and carrier, on a splice with a WebTransport endpoint.
    lanes: Lanes,
}

/// What billing said of a pairing.
#[cfg_attr(not(feature = "meter"), allow(dead_code))]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// `allow`, or `throttle`.
    Allowed,
    /// `refuse`, in an answer that read.
    Refused,
    /// No answer that read, or another decision: it may pass, so the guest may try again.
    Unanswered,
}

/// What one pipe copied, shared by its two connections and the meter.
#[derive(Default)]
pub(crate) struct PipeCounts {
    /// Bytes handed to a peer since the pairing, in both directions.
    pub(crate) copied: AtomicU64,
    /// Messages being handed to a peer now, whose bytes are not yet in `copied`.
    sending: AtomicU64,
    closed: AtomicBool,
    /// When the pipe first closed: a web pipe's time ends there.
    #[cfg(feature = "meter")]
    closed_at: std::sync::OnceLock<Instant>,
}

/// What a pipe copied so far, and whether that is all it will.
#[cfg(feature = "meter")]
pub(crate) struct Copied {
    pub(crate) total: u64,
    pub(crate) is_closed: bool,
}

impl PipeCounts {
    /// The pipe closed: nothing more is handed over in it.
    pub(crate) fn close(&self) {
        #[cfg(feature = "meter")]
        let _ = self.closed_at.set(Instant::now());
        self.closed.store(true, Ordering::SeqCst);
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// When the pipe first closed, once it has.
    #[cfg(feature = "meter")]
    pub(crate) fn closed_at(&self) -> Option<Instant> {
        self.closed_at.get().copied()
    }

    /// What the pipe copied so far. `None` while a message is still being handed over after the
    /// pipe closed: its bytes are part of the last total, which waits for them.
    #[cfg(feature = "meter")]
    pub(crate) fn settled(&self) -> Option<Copied> {
        // SeqCst pairs with `Handing::try_start` so a lock-free fast-path send either observes
        // `closed == true` and aborts before sending, or `settled()` observes `sending > 0`.
        let is_closed = self.closed.load(Ordering::SeqCst);
        if is_closed && self.sending.load(Ordering::SeqCst) > 0 {
            return None;
        }
        Some(Copied {
            total: self.copied.load(Ordering::Acquire),
            is_closed,
        })
    }
}

/// One message being handed to the peer of a pipe. May be started lock-free via [`Self::try_start`]
/// so hot-path forwarding never contends on the global `hub.slots` mutex.
struct Handing(Arc<PipeCounts>);

impl Handing {
    fn try_start(counts: &Arc<PipeCounts>, meter: Option<&Metering>) -> Option<Self> {
        counts.sending.fetch_add(1, Ordering::SeqCst);
        let handing = Self(Arc::clone(counts));
        if counts.is_closed() {
            handing.finish(None, meter);
            return None;
        }
        Some(handing)
    }

    /// The message was handed over, or not, and the meter is told if the pipe closed
    /// meanwhile, since its last report waited for this count.
    fn finish(self, handed: Option<u64>, meter: Option<&Metering>) {
        if let Some(length) = handed {
            self.0.copied.fetch_add(length, Ordering::Release);
        }
        let counts = Arc::clone(&self.0);
        drop(self);
        if let (true, Some(meter)) = (counts.is_closed(), meter) {
            meter.wake();
        }
    }
}

impl Drop for Handing {
    fn drop(&mut self) {
        self.0.sending.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Per-seat cached route to its paired peer, bypassing `hub.slots` on every forwarded frame once
/// the pairing is allowed.
#[derive(Clone)]
struct PeerRoute {
    tx: mpsc::Sender<Out>,
    counts: Arc<PipeCounts>,
}

#[derive(Default)]
struct Waiting {
    messages: VecDeque<Bytes>,
    bytes: usize,
}

impl Waiting {
    fn push(&mut self, message: Bytes) -> bool {
        self.push_bounded(message, QUEUE)
    }

    fn push_bounded(&mut self, message: Bytes, limit: usize) -> bool {
        if self.messages.len() >= limit || self.bytes + message.len() > QUEUE_BYTES {
            return false;
        }
        self.bytes += message.len();
        self.messages.push_back(message);
        true
    }
}

struct Hub {
    slots: Mutex<HashMap<Key, Slot>>,
    meter: Option<Arc<Metering>>,
    /// The WebTransport endpoint of the datagram lane, on a splice that has one.
    carriers: Option<Arc<Carriers>>,
    /// Optional STUN server (`<host:port>`) advertised on `no-probe` when `carriers` is `None`
    /// and a pipe is paired and allowed, enabling WAN Direct P2P behind a TCP-only proxy.
    stun_addr: Option<String>,
    /// Web Connect, on a splice that has the grant key.
    web: Option<Web>,
    role: Role,
}

/// Which of the relay's roles the splice plays (§5 and §6 of
/// `docs/superpowers/specs/2026-11-23-guest-route-handout-design.md`). Not
/// [`crate::route::RelayRoute`], the word a host prints of a session's route.
enum Role {
    /// Behind the proxy: it serves the page, and hands out the direct route when it has
    /// handouts.
    Proxied { handouts: Option<Box<Desk>> },
    /// The direct machine (`--unproxied`): it seats only hosts and guests that bring route
    /// tickets, and their lanes, and serves nothing else.
    Unproxied(Direct),
}

impl Role {
    fn handouts(&self) -> Option<&Desk> {
        match self {
            Self::Proxied { handouts } => handouts.as_deref(),
            Self::Unproxied(_) => None,
        }
    }

    fn direct(&self) -> Option<&Direct> {
        match self {
            Self::Proxied { .. } => None,
            Self::Unproxied(direct) => Some(direct),
        }
    }
}

/// Which role a splice is started in, with what that role needs.
enum Plays {
    Proxied(Option<Handouts>),
    Unproxied(AcceptedKeys),
}

struct Web {
    key: VerifyingKey,
    /// The computer waiting for a browser, by the account and host id its seat ticket names,
    /// together with any browsers briefly waiting for a standby to sit down or roll over.
    state: Mutex<WebState>,
    /// Direct-machine standbys keyed by `(handout_id, SeatOf)` when `--unproxied` carries Web
    /// Connect handouts, plus a waiter signal for browsers arriving slightly ahead of the host.
    direct_standbys: Mutex<HashMap<([u8; 16], SeatOf), Standby>>,
    direct_notify: tokio::sync::Notify,
}

#[derive(Default)]
struct WebState {
    standbys: HashMap<SeatOf, Standby>,
    /// Bumped whenever a standby sits down for that computer; removed when the last waiter drops.
    waiters: HashMap<SeatOf, watch::Sender<u64>>,
}

/// A browser's registration among those briefly waiting for a computer's standby to sit down.
struct StandbyWaiter<'a> {
    web: &'a Web,
    of: SeatOf,
    rx: Option<watch::Receiver<u64>>,
}

impl<'a> StandbyWaiter<'a> {
    fn register(web: &'a Web, of: SeatOf) -> Option<Self> {
        let mut state = web.state.lock().expect("web standbys");
        let rx = if let Some(tx) = state.waiters.get(&of) {
            let mut rx = tx.subscribe();
            let _ = rx.borrow_and_update();
            rx
        } else {
            if state.waiters.len() >= MAX_STANDBY_WAITERS {
                return None;
            }
            let (tx, mut rx) = watch::channel(0u64);
            let _ = rx.borrow_and_update();
            state.waiters.insert(of, tx);
            rx
        };
        Some(Self {
            web,
            of,
            rx: Some(rx),
        })
    }

    async fn changed(&mut self) -> bool {
        match self.rx.as_mut() {
            Some(rx) => rx.changed().await.is_ok(),
            None => false,
        }
    }
}

impl Drop for StandbyWaiter<'_> {
    fn drop(&mut self) {
        drop(self.rx.take());
        let mut state = self
            .web
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state
            .waiters
            .get(&self.of)
            .is_some_and(|tx| tx.receiver_count() == 0)
        {
            state.waiters.remove(&self.of);
        }
    }
}

/// A computer's socket waiting for a browser: its seat, where to tell it the pipe it was put in,
/// and a text channel for protected-relay direct handouts while it waits.
struct Standby {
    seat: Seat,
    assign: oneshot::Sender<Key>,
    handout_tx: mpsc::Sender<String>,
}

/// What a protected relay hands out (§5.1): the key it signs route tickets with, the direct
/// machine's authority it names, and whether it is a rig's.
pub struct Handouts {
    pub key: HandoutKey,
    pub authority: Authority,
    /// `--rig`: the page root says `data-rig="1"`, so a rig's page may honour a direct
    /// machine's self-signed certificate.
    pub is_rig: bool,
}

pub struct Splice {
    addr: SocketAddr,
    task: JoinHandle<()>,
    meter: Option<Arc<Metering>>,
    /// The one task that reports every pipe's bytes, on a splice that meters.
    reporter: Option<JoinHandle<()>>,
    /// The datagram lane's WebTransport endpoint, on a splice that has one.
    endpoint: Option<Endpoint>,
}

impl Splice {
    /// A splice that copies unmetered. It meets no Web Connect session: a web session is paired
    /// only once billing marks its grant used, so a grant opens one session at most.
    pub async fn bind(addr: SocketAddr, assets: Option<PathBuf>) -> std::io::Result<Self> {
        Self::bind_with_stun(addr, assets, None).await
    }

    /// Like [`Self::bind`], advertising optional `stun_addr` (`<host:port>`) on `no-probe`
    /// replies for paired sessions when no WebTransport endpoint is hosted.
    pub async fn bind_with_stun(
        addr: SocketAddr,
        assets: Option<PathBuf>,
        stun_addr: Option<String>,
    ) -> std::io::Result<Self> {
        Self::start(
            addr,
            assets,
            None,
            None,
            None,
            stun_addr,
            Plays::Proxied(None),
        )
        .await
    }

    /// An unmetered splice with the datagram lane's WebTransport endpoint
    /// (`docs/relay.md`): it offers lanes to the hosts that can take one and carriers to their
    /// pages.
    #[cfg(feature = "webtransport")]
    pub async fn bind_webtransport(
        addr: SocketAddr,
        assets: Option<PathBuf>,
        webtransport: WebTransport,
    ) -> std::io::Result<Self> {
        Self::bind_webtransport_with_stun(addr, assets, webtransport, None).await
    }

    /// Like [`Self::bind_webtransport`], also emitting own-relay `data-stun="stun:<addr>"` on the
    /// served guest page root when `stun_addr` is configured.
    #[cfg(feature = "webtransport")]
    pub async fn bind_webtransport_with_stun(
        addr: SocketAddr,
        assets: Option<PathBuf>,
        webtransport: WebTransport,
        stun_addr: Option<String>,
    ) -> std::io::Result<Self> {
        Self::start(
            addr,
            assets,
            None,
            None,
            Some(webtransport),
            stun_addr,
            Plays::Proxied(None),
        )
        .await
    }

    /// A metered splice with the datagram lane's WebTransport endpoint: no lane, token or
    /// carrier before billing allowed the pipe, and the datagrams it hands on counted with the
    /// pipe's bytes.
    #[cfg(all(feature = "meter", feature = "webtransport"))]
    pub async fn metered_webtransport(
        addr: SocketAddr,
        assets: Option<PathBuf>,
        meter: Meter,
        webtransport: WebTransport,
    ) -> std::io::Result<Self> {
        Self::metered_webtransport_with_stun(addr, assets, meter, webtransport, None).await
    }

    /// Like [`Self::metered_webtransport`], also emitting own-relay `data-stun="stun:<addr>"` on
    /// the served guest page root when `stun_addr` is configured.
    #[cfg(all(feature = "meter", feature = "webtransport"))]
    pub async fn metered_webtransport_with_stun(
        addr: SocketAddr,
        assets: Option<PathBuf>,
        meter: Meter,
        webtransport: WebTransport,
        stun_addr: Option<String>,
    ) -> std::io::Result<Self> {
        let key = crate::built_in_grant_key().ok();
        let metering = Some(Metering::new(meter));
        Self::start(
            addr,
            assets,
            metering,
            key,
            Some(webtransport),
            stun_addr,
            Plays::Proxied(None),
        )
        .await
    }

    /// A splice that pairs a guest only once billing allows it, and reports what it copies.
    #[cfg(feature = "meter")]
    pub async fn metered(
        addr: SocketAddr,
        assets: Option<PathBuf>,
        meter: Meter,
    ) -> std::io::Result<Self> {
        Self::metered_with_stun(addr, assets, meter, None).await
    }

    /// Like [`Self::metered`], advertising optional `stun_addr` on `no-probe` for allowed pipes.
    #[cfg(feature = "meter")]
    pub async fn metered_with_stun(
        addr: SocketAddr,
        assets: Option<PathBuf>,
        meter: Meter,
        stun_addr: Option<String>,
    ) -> std::io::Result<Self> {
        let key = crate::built_in_grant_key().ok();
        Self::start(
            addr,
            assets,
            Some(Metering::new(meter)),
            key,
            None,
            stun_addr,
            Plays::Proxied(None),
        )
        .await
    }

    /// An unmetered splice that meets Web Connect with `key` in place of a compiled-in one, for
    /// the tests.
    #[doc(hidden)]
    pub async fn bind_web(
        addr: SocketAddr,
        assets: Option<PathBuf>,
        key: VerifyingKey,
    ) -> std::io::Result<Self> {
        Self::start(
            addr,
            assets,
            None,
            Some(key),
            None,
            None,
            Plays::Proxied(None),
        )
        .await
    }

    /// An unmetered splice that meets Web Connect with `key` and serves a WebTransport datagram
    /// endpoint, for the tests.
    #[cfg(feature = "webtransport")]
    #[doc(hidden)]
    pub async fn bind_web_webtransport(
        addr: SocketAddr,
        assets: Option<PathBuf>,
        key: VerifyingKey,
        webtransport: WebTransport,
    ) -> std::io::Result<Self> {
        Self::start(
            addr,
            assets,
            None,
            Some(key),
            Some(webtransport),
            None,
            Plays::Proxied(None),
        )
        .await
    }

    /// A metered splice that meets Web Connect with `key`, for the tests. (A metered splice meets
    /// Web Connect only with a grant key compiled in.)
    #[cfg(feature = "meter")]
    #[doc(hidden)]
    pub async fn metered_web(
        addr: SocketAddr,
        assets: Option<PathBuf>,
        meter: Meter,
        key: VerifyingKey,
    ) -> std::io::Result<Self> {
        Self::start(
            addr,
            assets,
            Some(Metering::new(meter)),
            Some(key),
            None,
            None,
            Plays::Proxied(None),
        )
        .await
    }

    /// An unmetered protected relay that hands out the direct route (§5 of
    /// `docs/superpowers/specs/2026-11-23-guest-route-handout-design.md`).
    pub async fn bind_handouts(
        addr: SocketAddr,
        assets: Option<PathBuf>,
        handouts: Handouts,
    ) -> std::io::Result<Self> {
        Self::bind_handouts_with_stun(addr, assets, handouts, None).await
    }

    /// Like [`Self::bind_handouts`], advertising optional `stun_addr` on `no-probe`.
    pub async fn bind_handouts_with_stun(
        addr: SocketAddr,
        assets: Option<PathBuf>,
        handouts: Handouts,
        stun_addr: Option<String>,
    ) -> std::io::Result<Self> {
        Self::start(
            addr,
            assets,
            None,
            None,
            None,
            stun_addr,
            Plays::Proxied(Some(handouts)),
        )
        .await
    }

    /// A metered protected relay that hands out the direct route: Web Connect and billing as
    /// [`Self::metered`], and a handout ask never reaches billing.
    #[cfg(feature = "meter")]
    pub async fn metered_handouts(
        addr: SocketAddr,
        assets: Option<PathBuf>,
        meter: Meter,
        handouts: Handouts,
    ) -> std::io::Result<Self> {
        Self::metered_handouts_with_stun(addr, assets, meter, handouts, None).await
    }

    /// Like [`Self::metered_handouts`], advertising optional `stun_addr` on `no-probe`.
    #[cfg(feature = "meter")]
    pub async fn metered_handouts_with_stun(
        addr: SocketAddr,
        assets: Option<PathBuf>,
        meter: Meter,
        handouts: Handouts,
        stun_addr: Option<String>,
    ) -> std::io::Result<Self> {
        let key = crate::built_in_grant_key().ok();
        let metering = Some(Metering::new(meter));
        Self::start(
            addr,
            assets,
            metering,
            key,
            None,
            stun_addr,
            Plays::Proxied(Some(handouts)),
        )
        .await
    }

    /// An unmetered protected relay that hands out the direct route for both guest links and Web
    /// Connect standbys (with `key` in place of a compiled-in Web Connect grant key), for tests.
    #[doc(hidden)]
    pub async fn bind_web_handouts(
        addr: SocketAddr,
        assets: Option<PathBuf>,
        key: VerifyingKey,
        handouts: Handouts,
    ) -> std::io::Result<Self> {
        Self::start(
            addr,
            assets,
            None,
            Some(key),
            None,
            None,
            Plays::Proxied(Some(handouts)),
        )
        .await
    }

    /// An unmetered direct machine that accepts both guest-link and Web Connect signed route
    /// tickets (with `key` in place of a compiled-in Web Connect grant key), for tests.
    #[doc(hidden)]
    pub async fn bind_unproxied_web(
        addr: SocketAddr,
        accepted: AcceptedKeys,
        key: VerifyingKey,
    ) -> std::io::Result<Self> {
        Self::start(
            addr,
            None,
            None,
            Some(key),
            None,
            None,
            Plays::Unproxied(accepted),
        )
        .await
    }

    /// An unmetered direct machine (§6 of
    /// `docs/superpowers/specs/2026-11-23-guest-route-handout-design.md`): it seats a guest link's
    /// host and guest only on route tickets signed by one of `accepted`, pairs them only on
    /// tickets of one handout, and serves nothing else, no page and no Web Connect. Only a rig's:
    /// a direct machine that carries real guests meters (U1-14).
    pub async fn bind_unproxied(addr: SocketAddr, accepted: AcceptedKeys) -> std::io::Result<Self> {
        Self::bind_unproxied_with_stun(addr, accepted, None).await
    }

    /// Like [`Self::bind_unproxied`], advertising optional `stun_addr` on `no-probe`.
    pub async fn bind_unproxied_with_stun(
        addr: SocketAddr,
        accepted: AcceptedKeys,
        stun_addr: Option<String>,
    ) -> std::io::Result<Self> {
        Self::start(
            addr,
            None,
            None,
            None,
            None,
            stun_addr,
            Plays::Unproxied(accepted),
        )
        .await
    }

    /// An unmetered direct machine with the datagram lane's WebTransport endpoint.
    #[cfg(feature = "webtransport")]
    pub async fn bind_unproxied_webtransport(
        addr: SocketAddr,
        accepted: AcceptedKeys,
        webtransport: WebTransport,
    ) -> std::io::Result<Self> {
        Self::bind_unproxied_webtransport_with_stun(addr, accepted, webtransport, None).await
    }

    /// Like [`Self::bind_unproxied_webtransport`], advertising optional `stun_addr`.
    #[cfg(feature = "webtransport")]
    pub async fn bind_unproxied_webtransport_with_stun(
        addr: SocketAddr,
        accepted: AcceptedKeys,
        webtransport: WebTransport,
        stun_addr: Option<String>,
    ) -> std::io::Result<Self> {
        let plays = Plays::Unproxied(accepted);
        Self::start(addr, None, None, None, Some(webtransport), stun_addr, plays).await
    }

    /// A direct machine that asks billing before it pairs and reports what it copies, as
    /// [`Self::metered`] does, with the direct machine's own splice secret in `meter` (§7).
    #[cfg(feature = "meter")]
    pub async fn metered_unproxied(
        addr: SocketAddr,
        meter: Meter,
        accepted: AcceptedKeys,
    ) -> std::io::Result<Self> {
        Self::metered_unproxied_with_stun(addr, meter, accepted, None).await
    }

    /// Like [`Self::metered_unproxied`], advertising optional `stun_addr` on `no-probe`.
    #[cfg(feature = "meter")]
    pub async fn metered_unproxied_with_stun(
        addr: SocketAddr,
        meter: Meter,
        accepted: AcceptedKeys,
        stun_addr: Option<String>,
    ) -> std::io::Result<Self> {
        let key = crate::built_in_grant_key().ok();
        let metering = Some(Metering::new(meter));
        Self::start(
            addr,
            None,
            metering,
            key,
            None,
            stun_addr,
            Plays::Unproxied(accepted),
        )
        .await
    }

    /// A metered direct machine with the datagram lane's WebTransport endpoint.
    #[cfg(all(feature = "meter", feature = "webtransport"))]
    pub async fn metered_unproxied_webtransport(
        addr: SocketAddr,
        meter: Meter,
        accepted: AcceptedKeys,
        webtransport: WebTransport,
    ) -> std::io::Result<Self> {
        Self::metered_unproxied_webtransport_with_stun(addr, meter, accepted, webtransport, None)
            .await
    }

    /// Like [`Self::metered_unproxied_webtransport`], advertising optional `stun_addr`.
    #[cfg(all(feature = "meter", feature = "webtransport"))]
    pub async fn metered_unproxied_webtransport_with_stun(
        addr: SocketAddr,
        meter: Meter,
        accepted: AcceptedKeys,
        webtransport: WebTransport,
        stun_addr: Option<String>,
    ) -> std::io::Result<Self> {
        let key = crate::built_in_grant_key().ok();
        let metering = Some(Metering::new(meter));
        let plays = Plays::Unproxied(accepted);
        Self::start(
            addr,
            None,
            metering,
            key,
            Some(webtransport),
            stun_addr,
            plays,
        )
        .await
    }

    async fn start(
        addr: SocketAddr,
        assets: Option<PathBuf>,
        meter: Option<Arc<Metering>>,
        web_key: Option<VerifyingKey>,
        webtransport: Option<WebTransport>,
        stun_addr: Option<String>,
        plays: Plays,
    ) -> std::io::Result<Self> {
        if let Some(stun) = &stun_addr {
            if !is_safe_stun_attr_addr(stun) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "invalid stun address",
                ));
            }
        }
        let (carriers, mut endpoint) = match webtransport {
            Some(config) => {
                let (carriers, endpoint) = carrier::open(config)?;
                (Some(Arc::new(carriers)), Some(endpoint))
            }
            None => (None, None),
        };
        // A direct machine's clock starts here: a ticket issued before this and the skew is
        // refused for the rest of its run (§3.2, check 5c).
        let role = match plays {
            Plays::Proxied(handouts) => Role::Proxied {
                handouts: handouts.map(|h| Box::new(Desk::new(h))),
            },
            Plays::Unproxied(accepted) => Role::Unproxied(Direct::new(accepted)),
        };
        // A direct machine serves no page, and its policy is the plain one (§6.2).
        let site = Arc::new(match &role {
            Role::Proxied { handouts } => Site::load(
                assets.as_deref(),
                carriers.as_deref(),
                handouts.as_deref(),
                stun_addr.as_deref(),
            )?,
            Role::Unproxied(_) => Site::load(None, None, None, None)?,
        });
        let socket = match addr {
            SocketAddr::V4(_) => TcpSocket::new_v4()?,
            SocketAddr::V6(_) => TcpSocket::new_v6()?,
        };
        #[cfg(not(windows))]
        let _ = socket.set_reuseaddr(true);
        let _ = socket.set_keepalive(true);
        let _ = socket.set_send_buffer_size(SEND_BUF_BYTES);
        socket.bind(addr)?;
        let listener = socket.listen(1024)?;
        let addr = listener.local_addr()?;
        let reporter = meter.clone().map(|meter| tokio::spawn(meter.report()));
        let meter_of_hub = meter.clone();
        let hub = Arc::new(Hub {
            slots: Mutex::new(HashMap::new()),
            meter,
            carriers,
            stun_addr,
            web: web_key.map(|key| Web {
                key,
                state: Mutex::default(),
                direct_standbys: Mutex::new(HashMap::new()),
                direct_notify: tokio::sync::Notify::new(),
            }),
            role,
        });
        if let Some(endpoint) = &mut endpoint {
            endpoint.serve(Arc::clone(&hub));
        }
        let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        let ip_connections = Arc::new(PerIpConnections::default());
        let behind_proxy = hub
            .meter
            .as_ref()
            .is_some_and(|meter| meter.client_ip_header().is_some());
        let task = tokio::spawn(async move {
            loop {
                let (stream, from) = match listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(err) => match classify_accept_error(&err) {
                        AcceptError::RetryNow => continue,
                        AcceptError::Backoff => {
                            tokio::time::sleep(ACCEPT_BACKOFF).await;
                            continue;
                        }
                        AcceptError::Fatal => break,
                    },
                };
                // Pointer moves and frame acknowledgements are small and late ones are worthless,
                // so they go out as they are written. A connection that cannot take that is closed.
                let Ok(()) = crate::wire::tune_tcp(&stream) else {
                    continue;
                };
                // A connection past the cap is closed at once.
                let Ok(permit) = Arc::clone(&connections).try_acquire_owned() else {
                    continue;
                };
                // Direct (non-proxied) listeners cap active connections per client IP prefix at
                // accept time so a single source cannot exhaust MAX_CONNECTIONS; behind a reverse
                // proxy the per-client cap is applied in `handle` using the trusted header.
                let ip_permit = if !behind_proxy {
                    let Ok(ip_permit) = PerIpConnections::try_acquire(&ip_connections, from.ip())
                    else {
                        continue;
                    };
                    ip_permit
                } else {
                    None
                };
                let hub = Arc::clone(&hub);
                let site = Arc::clone(&site);
                let ip_connections = Arc::clone(&ip_connections);
                tokio::spawn(async move {
                    let _ = handle(stream, from.ip(), hub, site, ip_connections).await;
                    drop(ip_permit);
                    drop(permit);
                });
            }
        });
        Ok(Self {
            addr,
            task,
            meter: meter_of_hub,
            reporter,
            endpoint,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// The UDP address the WebTransport endpoint listens on, on a splice that has one.
    #[cfg(feature = "webtransport")]
    pub fn webtransport_addr(&self) -> Option<SocketAddr> {
        self.endpoint.as_ref().and_then(Endpoint::local_addr)
    }

    /// Completes if the TCP accept loop exits unexpectedly (for instance on a fatal listener
    /// error). Does not return while the splice is accepting connections.
    pub async fn exited(&mut self) {
        let _ = (&mut self.task).await;
    }

    /// Takes no more connections and, on a splice that meters, reports what its pipes copied
    /// so far, waiting for that for at most two seconds. Dropping the splice does the same
    /// without waiting: the reporter ends by itself, if the runtime lets it run that long.
    pub async fn close(mut self) {
        self.stop();
        if let Some(reporter) = self.reporter.take() {
            let _ = reporter.await;
        }
    }

    fn stop(&self) {
        self.task.abort();
        if let Some(endpoint) = &self.endpoint {
            endpoint.stop();
        }
        if let Some(meter) = &self.meter {
            meter.stop();
        }
    }
}

impl Drop for Splice {
    fn drop(&mut self) {
        self.stop();
    }
}

/// `from` is the connection's peer, which is the guest's address only on a splice that is not
/// behind a proxy. Supports HTTP/1.1 keep-alive for consecutive static GET requests on one TCP
/// connection while closing cleanly on WebSocket upgrades, POST handouts, errors, or idle timeout.
async fn handle(
    mut stream: TcpStream,
    from: IpAddr,
    hub: Arc<Hub>,
    site: Arc<Site>,
    ip_connections: Arc<PerIpConnections>,
) -> std::io::Result<()> {
    let policy = site.policy.as_str();
    let ip_header = hub
        .meter
        .as_ref()
        .and_then(|meter| meter.client_ip_header());
    let mut leftover = Vec::new();
    let mut requests_served = 0usize;
    let mut client_ip_permit: Option<IpConnectionPermit> = None;
    let keep_alive_deadline = Instant::now() + KEEP_ALIVE_TOTAL;
    loop {
        let wait = if requests_served == 0 {
            HEADER_TIME
        } else {
            let remaining = keep_alive_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(());
            }
            KEEP_ALIVE_IDLE.min(remaining)
        };
        let buffered = match timeout(wait, read_headers(stream, leftover)).await {
            Ok(Ok(buffered)) => buffered,
            Ok(Err(err))
                if requests_served > 0 && err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                return Ok(());
            }
            Ok(Err(err)) => return Err(err),
            Err(_) if requests_served > 0 => return Ok(()),
            Err(_) => return Err(std::io::Error::other("guest splice header timed out")),
        };
        stream = buffered.stream;
        let buf = buffered.bytes;
        leftover = buffered.leftover;
        let Some(request) = parse_request(&buf, ip_header) else {
            return write_status(stream, policy, 400, "Bad Request", &[]).await;
        };
        if ip_header.is_some() {
            // Fail closed when `--client-ip-header` is configured and the header is absent or
            // malformed so per-IP DoS controls cannot be bypassed. Keep the acquired permit scoped
            // outside the keep-alive loop so idle keep-alive sockets stay counted against the IP.
            let Some(client_ip) = request.client_ip.address() else {
                return write_status(stream, policy, 400, "Bad Request", &[]).await;
            };
            let wanted_prefix = non_loopback_prefix(client_ip);
            let same_prefix =
                client_ip_permit.as_ref().map(|permit| permit.prefix) == wanted_prefix;
            if !same_prefix {
                drop(client_ip_permit.take());
                match PerIpConnections::try_acquire(&ip_connections, client_ip) {
                    Ok(permit) => client_ip_permit = permit,
                    Err(()) => {
                        return write_status(stream, policy, 429, "Too Many Requests", &[]).await;
                    }
                }
            }
        }
        let effective_prefix =
            guest_ip(request.client_ip, ip_header, from).and_then(non_loopback_prefix);
        if hub.role.direct().is_some() {
            let asked = unproxied::Asked::of(request);
            let mut full = buf;
            full.extend_from_slice(&leftover);
            return unproxied::handle(stream, full, from, asked, hub, policy).await;
        }
        // A route ticket seats a host only at the direct machine (§5.2).
        if !matches!(request.route_ticket, RouteTicketHeader::Absent) {
            return write_status(stream, policy, 400, "Bad Request", &[]).await;
        }
        // Judged before the method, which an ask may not share with the page (§5.3).
        if request.is_handout {
            return handout::ask(stream, policy, &hub, &request, effective_prefix).await;
        }
        // A splice with no WebTransport endpoint reads `side=lane` as it always read an unknown side.
        if request.is_lane && hub.carriers.is_none() {
            return write_status(stream, policy, 400, "Bad Request", &[]).await;
        }
        if request.method != "GET" {
            return write_status(stream, policy, 405, "Method Not Allowed", &[]).await;
        }
        let keep_alive = request.keep_alive
            && requests_served + 1 < KEEP_ALIVE_MAX_REQUESTS
            && Instant::now() < keep_alive_deadline;
        if let Some(file) = request.path.strip_prefix(VERSION_DIR) {
            let ok = serve_versioned(
                &mut stream,
                &site,
                file,
                request.accept_encoding,
                request.if_none_match,
                keep_alive,
            )
            .await?;
            if ok && keep_alive {
                requests_served += 1;
                continue;
            }
            return Ok(());
        }
        if let Some(host_text) = request.path.strip_prefix("/w/") {
            let asked = WebAsk {
                host: host_id(host_text),
                upgrade: request.upgrade,
                is_plain: matches!(request.ticket, TicketHeader::Absent)
                    && matches!(request.claim, ClaimHeader::Absent)
                    && matches!(request.web_grant, WebGrantHeader::Absent),
                side: request.side,
                seat: request.seat,
                client_ip: request.client_ip,
                lane_header: request.lane_header,
                route_header: request.route_header,
            };
            let mut full = buf;
            full.extend_from_slice(&leftover);
            return handle_web(stream, full, from, asked, hub, policy).await;
        }
        let Some(id) = link_of(request.path) else {
            return write_status(stream, policy, 404, "Not Found", &[]).await;
        };
        if request.is_lane {
            let asked = lanes::LaneAsk::of(request);
            let mut full = buf;
            full.extend_from_slice(&leftover);
            return lanes::lane(stream, full, policy, hub, id, asked).await;
        }
        if !request.upgrade {
            if request.side.is_some() {
                return write_status(stream, policy, 400, "Bad Request", &[]).await;
            }
            let (encoding, body) = site.html_for(request.accept_encoding);
            write_response_ext(
                &mut stream,
                policy,
                200,
                "OK",
                "text/html; charset=utf-8",
                NO_STORE,
                encoding,
                true,
                None,
                keep_alive,
                body,
            )
            .await?;
            if keep_alive {
                requests_served += 1;
                continue;
            }
            return Ok(());
        }
        let Some(side) = request.side else {
            return write_status(stream, policy, 400, "Bad Request", &[]).await;
        };
        // A ticket is the host's alone, and a splice that meters pairs no host without one.
        let ticket = match (side, request.ticket) {
            (Side::Host, TicketHeader::One(ticket)) => Some(ticket),
            (Side::Host, TicketHeader::Absent) if hub.meter.is_none() => None,
            (Side::Guest, TicketHeader::Absent) => None,
            _ => return write_status(stream, policy, 400, "Bad Request", &[]).await,
        };
        // Behind a proxy only its header names the guest; else the guest is the connection's peer.
        let ip = match side {
            Side::Host => None,
            Side::Guest => guest_ip(request.client_ip, ip_header, from),
        };
        // On metered relays, bound unpaired host seats per non-loopback IP prefix so one source cannot
        // exhaust MAX_SLOTS; never stored as `seat.ip` or sent to billing.
        let host_prefix = match side {
            Side::Host if hub.meter.is_some() => effective_prefix,
            _ => None,
        };
        let identity = match (side, request.claim) {
            (_, ClaimHeader::Absent) => None,
            (Side::Host, ClaimHeader::One(claim)) => match claim.verify(id) {
                Some(identity) => Some(identity),
                None => return write_status(stream, policy, 400, "Bad Request", &[]).await,
            },
            _ => return write_status(stream, policy, 400, "Bad Request", &[]).await,
        };
        if !matches!(request.seat, SeatHeader::Absent)
            || !matches!(request.web_grant, WebGrantHeader::Absent)
        {
            return write_status(stream, policy, 400, "Bad Request", &[]).await;
        }
        // Exactly one `x-rdx-lane: 1` makes a host seat lane-capable; anything else does not, and
        // never refuses the seat.
        let lane = SeatLane::new(side == Side::Host && request.lane_header == LaneHeader::One);
        // So does exactly one `x-rdx-route: 1` make it route-capable (§5.2).
        let is_route_capable = side == Side::Host && request.route_header == RouteHeader::One;
        let mut full = buf;
        full.extend_from_slice(&leftover);
        let socket = upgrade(stream, full, limits()).await?;
        peer(
            hub,
            id,
            side,
            identity,
            ticket,
            ip,
            host_prefix,
            lane,
            is_route_capable,
            None,
            socket,
        )
        .await;
        return Ok(());
    }
}

/// The guest link a path `/g/<id>` names, with nothing after the id.
fn link_of(path: &str) -> Option<LinkId> {
    let id_text = path.strip_prefix("/g/")?;
    if id_text.is_empty() || id_text.contains('/') {
        return None;
    }
    LinkId::parse(id_text.as_bytes()).ok()
}

/// The guest's address: behind a proxy only its header names it; else the connection's peer.
fn guest_ip(client_ip: ClientIp, ip_header: Option<&str>, from: IpAddr) -> Option<IpAddr> {
    match ip_header {
        Some(_) => client_ip.address(),
        None => Some(from),
    }
    .map(|ip| ip.to_canonical())
}

async fn upgrade(
    stream: TcpStream,
    buf: Vec<u8>,
    limits: WebSocketConfig,
) -> std::io::Result<WebSocketStream<Prefixed<TcpStream>>> {
    let prefixed = Prefixed {
        prefix: std::io::Cursor::new(buf),
        inner: stream,
    };
    timeout(
        UPGRADE_TIME,
        accept_async_with_config(prefixed, Some(limits)),
    )
    .await
    .map_err(|_| std::io::Error::other("guest splice upgrade timed out"))?
    .map_err(|err| std::io::Error::other(err.to_string()))
}

/// What a request to `/w/<host id>` carried.
struct WebAsk {
    host: Option<[u8; 16]>,
    upgrade: bool,
    /// No guest link ticket and no relay claim.
    is_plain: bool,
    side: Option<Side>,
    seat: SeatHeader,
    client_ip: ClientIp,
    lane_header: LaneHeader,
    route_header: RouteHeader,
}

/// `/w/<host id>`: a computer's standby with its seat ticket, or a browser.
async fn handle_web(
    stream: TcpStream,
    buf: Vec<u8>,
    from: IpAddr,
    asked: WebAsk,
    hub: Arc<Hub>,
    policy: &str,
) -> std::io::Result<()> {
    let (Some(web), Some(host)) = (hub.web.as_ref(), asked.host) else {
        return write_status(stream, policy, 404, "Not Found", &[]).await;
    };
    let (true, true, Some(side)) = (asked.upgrade, asked.is_plain, asked.side) else {
        return write_status(stream, policy, 400, "Bad Request", &[]).await;
    };
    match (side, &asked.seat) {
        (Side::Host, SeatHeader::One(text)) => {
            let seat = SeatOf::check(text, &web.key, std::time::SystemTime::now());
            let Some(seat) = seat.filter(|seat| seat.host == host) else {
                return write_status(stream, policy, 403, "Forbidden", &[]).await;
            };
            let socket = upgrade(stream, buf, limits()).await?;
            web_standby(
                hub,
                seat,
                asked.lane_header == LaneHeader::One,
                asked.route_header == RouteHeader::One,
                socket,
            )
            .await;
        }
        (Side::Guest, SeatHeader::Absent) => {
            let ip_header = hub
                .meter
                .as_ref()
                .and_then(|meter| meter.client_ip_header());
            let ip = guest_ip(asked.client_ip, ip_header, from);
            let socket = upgrade(stream, buf, limits()).await?;
            web_browser(hub, host, ip, socket).await;
        }
        _ => return write_status(stream, policy, 400, "Bad Request", &[]).await,
    }
    Ok(())
}

/// A host id in its canonical spelling, lower-case hex with its four hyphens, as its 16 bytes.
fn host_id(text: &str) -> Option<[u8; 16]> {
    let bytes = text.as_bytes();
    if bytes.len() != 36 {
        return None;
    }
    let mut id = [0u8; 16];
    let mut digits = bytes
        .iter()
        .enumerate()
        .filter(|(index, _)| !matches!(index, 8 | 13 | 18 | 23));
    for byte in &mut id {
        let mut pair = 0u8;
        for _ in 0..2 {
            let (_, digit) = digits.next()?;
            let value = match digit {
                b'0'..=b'9' => digit - b'0',
                b'a'..=b'f' => digit - b'a' + 10,
                _ => return None,
            };
            pair = pair << 4 | value;
        }
        *byte = pair;
    }
    let hyphens = [8, 13, 18, 23].iter().all(|index| bytes[*index] == b'-');
    hyphens.then_some(id)
}

/// One Noise message is the most either side sends in a WebSocket message.
fn limits() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE))
}

struct Buffered {
    stream: TcpStream,
    bytes: Vec<u8>,
    leftover: Vec<u8>,
}

fn has_bare_cr_or_lf(head: &[u8]) -> bool {
    for (index, &byte) in head.iter().enumerate() {
        if byte == b'\r' && head.get(index + 1) != Some(&b'\n') {
            return true;
        }
        if byte == b'\n' && (index == 0 || head[index - 1] != b'\r') {
            return true;
        }
    }
    false
}

async fn read_headers(mut stream: TcpStream, mut bytes: Vec<u8>) -> std::io::Result<Buffered> {
    use tokio::io::AsyncReadExt;
    let mut tmp = [0u8; 1024];
    let end = loop {
        if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            if has_bare_cr_or_lf(&bytes[..end]) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "guest splice header has bare CR or LF",
                ));
            }
            break end;
        }
        if bytes.len() >= HEADER_LIMIT {
            return Err(std::io::Error::other("guest splice header is too large"));
        }
        let to_read = (HEADER_LIMIT - bytes.len()).min(tmp.len());
        let read = stream.read(&mut tmp[..to_read]).await?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "guest splice header ended",
            ));
        }
        bytes.extend_from_slice(&tmp[..read]);
    };
    let leftover = bytes.split_off(end + 4);
    Ok(Buffered {
        stream,
        bytes,
        leftover,
    })
}

struct Request<'a> {
    method: &'a str,
    path: &'a str,
    upgrade: bool,
    side: Option<Side>,
    ticket: TicketHeader,
    claim: ClaimHeader,
    client_ip: ClientIp,
    seat: SeatHeader,
    web_grant: WebGrantHeader,
    /// `side=lane`: the host's datagram lane (`lanes`).
    is_lane: bool,
    lane_header: LaneHeader,
    proof: ProofHeader,
    /// `side=handout`: a page's handout ask (`handout`).
    is_handout: bool,
    route_header: RouteHeader,
    route_ticket: RouteTicketHeader,
    /// Any `Upgrade` header, of whatever value.
    has_upgrade_header: bool,
    length: Length,
    has_transfer_encoding: bool,
    accept_encoding: compress::AcceptEncoding,
    if_none_match: Option<&'a str>,
    keep_alive: bool,
}

/// The `x-rdx-route` headers a request carried.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RouteHeader {
    Absent,
    /// Exactly one, of value `1`.
    One,
    /// Another value, or more than one.
    Other,
}

impl RouteHeader {
    fn add(self, value: &str) -> Self {
        match self {
            Self::Absent if value == "1" => Self::One,
            _ => Self::Other,
        }
    }
}

/// The `x-rdx-route-ticket` headers a request carried.
enum RouteTicketHeader {
    Absent,
    One(RouteTicket),
    /// One not of a ticket's text form, or more than one.
    Bad,
}

impl RouteTicketHeader {
    fn add(self, value: &str) -> Self {
        match self {
            Self::Absent => RouteTicket::parse(value).map_or(Self::Bad, Self::One),
            _ => Self::Bad,
        }
    }
}

/// The `Content-Length` headers a request carried.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Length {
    Absent,
    /// Exactly one, of value `0`.
    Zero,
    /// Another value, or more than one.
    Other,
}

impl Length {
    fn add(self, value: &str) -> Self {
        match self {
            Self::Absent if value == "0" => Self::Zero,
            _ => Self::Other,
        }
    }
}

/// The `x-rdx-lane` headers a request carried.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LaneHeader {
    Absent,
    /// Exactly one, of value `1`.
    One,
    /// Another value, or more than one.
    Other,
}

impl LaneHeader {
    fn add(self, value: &str) -> Self {
        match self {
            Self::Absent if value == "1" => Self::One,
            _ => Self::Other,
        }
    }
}

/// The `x-rdx-lane-proof` headers a request carried.
enum ProofHeader {
    Absent,
    One(LaneProof),
    /// One not of a proof's form, or more than one.
    Bad,
}

impl ProofHeader {
    fn add(self, value: &str) -> Self {
        match self {
            Self::Absent => LaneProof::parse(value).map_or(Self::Bad, Self::One),
            _ => Self::Bad,
        }
    }
}

/// The `x-rdx-web-seat` headers a request carried.
enum SeatHeader {
    Absent,
    One(String),
    /// Longer than a seat ticket's spelling, or more than one.
    Bad,
}

impl SeatHeader {
    fn add(self, value: &str) -> Self {
        // 121 bytes are 162 characters of unpadded base64url; the ticket itself is checked later.
        match self {
            Self::Absent if value.len() == SEAT_LEN.div_ceil(3) * 4 - 2 => {
                Self::One(value.to_owned())
            }
            _ => Self::Bad,
        }
    }
}

/// The `x-rdx-web-grant` headers a request carried: canonical unpadded base64url of a 206-byte
/// `WebGrant`, used only on `POST /w/<host>?side=handout`.
enum WebGrantHeader {
    Absent,
    One(Vec<u8>),
    /// Not a canonical unpadded base64url spelling of `GRANT_LEN` bytes, or more than one.
    Bad,
}

impl WebGrantHeader {
    fn add(self, value: &str) -> Self {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        // 206 bytes are 275 characters of unpadded base64url (68*4 + 3 = 275).
        let expected_len = GRANT_LEN.div_ceil(3) * 4 - 1;
        match self {
            Self::Absent if value.len() == expected_len => match URL_SAFE_NO_PAD.decode(value) {
                Ok(bytes)
                    if bytes.len() == GRANT_LEN && URL_SAFE_NO_PAD.encode(&bytes) == value =>
                {
                    Self::One(bytes)
                }
                _ => Self::Bad,
            },
            _ => Self::Bad,
        }
    }
}

enum ClaimHeader {
    Absent,
    One(RelayClaim),
    Bad,
}

impl ClaimHeader {
    fn add(self, value: &str) -> Self {
        match self {
            Self::Absent => RelayClaim::parse(value).map_or(Self::Bad, Self::One),
            _ => Self::Bad,
        }
    }
}

/// The `x-rdx-ticket` headers a request carried.
enum TicketHeader {
    Absent,
    One(String),
    /// One not of a ticket's form, or more than one.
    Bad,
}

impl TicketHeader {
    fn add(self, value: &str) -> Self {
        match self {
            Self::Absent if ticket::is_ticket(value) => Self::One(value.to_owned()),
            _ => Self::Bad,
        }
    }
}

/// The headers named by a splice's `--client-ip-header` a request carried, read as the guest's
/// address only when there is exactly one and it is exactly one IP address.
#[derive(Clone, Copy)]
enum ClientIp {
    Absent,
    One(IpAddr),
    /// Not an address, or more than one header.
    Bad,
}

impl ClientIp {
    fn add(self, value: &str) -> Self {
        match (self, value.parse()) {
            (Self::Absent, Ok(ip)) => Self::One(ip),
            _ => Self::Bad,
        }
    }

    fn address(self) -> Option<IpAddr> {
        match self {
            Self::One(ip) => Some(ip),
            Self::Absent | Self::Bad => None,
        }
    }
}

/// `ip_header`, lower case, is the header a proxy names the guest's address in, if any.
fn parse_request<'a>(bytes: &'a [u8], ip_header: Option<&str>) -> Option<Request<'a>> {
    let end = bytes.windows(4).position(|window| window == b"\r\n\r\n")?;
    if has_bare_cr_or_lf(&bytes[..end]) {
        return None;
    }
    let text = std::str::from_utf8(&bytes[..end]).ok()?;
    let mut lines = text.split("\r\n");
    let mut parts = lines.next()?.split(' ');
    let method = parts.next()?;
    let target = parts.next()?;
    let version = parts.next().unwrap_or("");
    if target.contains('#') {
        return None;
    }
    let (path, query) = target
        .split_once('?')
        .map(|(path, query)| (path, Some(query)))
        .unwrap_or((target, None));
    let mut upgrade = false;
    let mut ticket = TicketHeader::Absent;
    let mut claim = ClaimHeader::Absent;
    let mut client_ip = ClientIp::Absent;
    let mut seat = SeatHeader::Absent;
    let mut web_grant = WebGrantHeader::Absent;
    let mut lane_header = LaneHeader::Absent;
    let mut proof = ProofHeader::Absent;
    let mut route_header = RouteHeader::Absent;
    let mut route_ticket = RouteTicketHeader::Absent;
    let mut has_upgrade_header = false;
    let mut length = Length::Absent;
    let mut has_transfer_encoding = false;
    let mut accept_encoding = compress::AcceptEncoding::default();
    let mut if_none_match = None;
    let mut connection_close = false;
    let mut connection_keep_alive = false;
    for line in lines {
        let (name, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.trim();
        if name.eq_ignore_ascii_case("upgrade") {
            has_upgrade_header = true;
            if value.eq_ignore_ascii_case("websocket") {
                upgrade = true;
            }
        }
        if name.eq_ignore_ascii_case("accept-encoding") {
            accept_encoding.add(value);
        }
        if name.eq_ignore_ascii_case("if-none-match") {
            if_none_match = Some(value);
        }
        if name.eq_ignore_ascii_case("connection") {
            for token in value.split(',') {
                let token = token.trim();
                if token.eq_ignore_ascii_case("close") {
                    connection_close = true;
                } else if token.eq_ignore_ascii_case("keep-alive") {
                    connection_keep_alive = true;
                }
            }
        }
        if name.eq_ignore_ascii_case(route::ROUTE_HEADER) {
            route_header = route_header.add(value);
        }
        if name.eq_ignore_ascii_case(route::ROUTE_TICKET_HEADER) {
            route_ticket = route_ticket.add(value);
        }
        if name.eq_ignore_ascii_case("content-length") {
            length = length.add(value);
        }
        if name.eq_ignore_ascii_case("transfer-encoding") {
            has_transfer_encoding = true;
        }
        if name.eq_ignore_ascii_case("x-rdx-ticket") {
            ticket = ticket.add(value);
        }
        if name.eq_ignore_ascii_case("x-rdx-relay-claim") {
            claim = claim.add(value);
        }
        if name.eq_ignore_ascii_case("x-rdx-web-seat") {
            seat = seat.add(value);
        }
        if name.eq_ignore_ascii_case(WEB_GRANT_HEADER) {
            web_grant = web_grant.add(value);
        }
        if ip_header.is_some_and(|header| name.eq_ignore_ascii_case(header)) {
            client_ip = client_ip.add(value);
        }
        if name.eq_ignore_ascii_case(lane::LANE_HEADER) {
            lane_header = lane_header.add(value);
        }
        if name.eq_ignore_ascii_case(lane::PROOF_HEADER) {
            proof = proof.add(value);
        }
    }
    let (side, is_lane, is_handout) = match query_side(query) {
        SideQuery::Absent => (None, false, false),
        SideQuery::Host => (Some(Side::Host), false, false),
        SideQuery::Guest => (Some(Side::Guest), false, false),
        SideQuery::Lane => (None, true, false),
        SideQuery::Handout => (None, false, true),
        SideQuery::Bad => return None,
    };
    let keep_alive = !connection_close
        && !upgrade
        && !has_transfer_encoding
        && length != Length::Other
        && (version == "HTTP/1.1" || (version == "HTTP/1.0" && connection_keep_alive));
    Some(Request {
        method,
        path,
        upgrade,
        side,
        ticket,
        claim,
        client_ip,
        seat,
        web_grant,
        is_lane,
        lane_header,
        proof,
        is_handout,
        route_header,
        route_ticket,
        has_upgrade_header,
        length,
        has_transfer_encoding,
        accept_encoding,
        if_none_match,
        keep_alive,
    })
}

enum SideQuery {
    Absent,
    Host,
    Guest,
    Lane,
    Handout,
    Bad,
}

fn query_side(query: Option<&str>) -> SideQuery {
    let Some(query) = query else {
        return SideQuery::Absent;
    };
    let mut found = SideQuery::Absent;
    for pair in query.split('&') {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        if name != "side" {
            continue;
        }
        if !matches!(found, SideQuery::Absent) {
            return SideQuery::Bad;
        }
        found = match value {
            "host" => SideQuery::Host,
            "guest" => SideQuery::Guest,
            lane::LANE_SIDE => SideQuery::Lane,
            route::HANDOUT_SIDE => SideQuery::Handout,
            _ => return SideQuery::Bad,
        };
    }
    found
}

/// One file of the page set, served as it was read at start, with pre-compressed Gzip (and
/// optional pre-built `.br` Brotli) variants computed once at startup.
struct File {
    content_type: &'static str,
    body: Vec<u8>,
    gzip: Option<Vec<u8>>,
    brotli: Option<Vec<u8>>,
}

impl File {
    fn body_for(&self, accept: compress::AcceptEncoding) -> (compress::Encoding, &[u8]) {
        match accept.choose(self.brotli.is_some(), self.gzip.is_some()) {
            compress::Encoding::Brotli => (
                compress::Encoding::Brotli,
                self.brotli.as_deref().unwrap_or(&self.body),
            ),
            compress::Encoding::Gzip => (
                compress::Encoding::Gzip,
                self.gzip.as_deref().unwrap_or(&self.body),
            ),
            compress::Encoding::Identity => (compress::Encoding::Identity, &self.body),
        }
    }
}

/// Everything the splice serves of the page, read once at start and never changed after: a
/// splice that reads a file per request could answer one version's address with another's
/// bytes, which a cache would then keep for a year.
struct Site {
    /// The HTML entry, with every address under `/v/<version>/`.
    html: String,
    html_gzip: Option<Vec<u8>>,
    version: String,
    /// The cacheable files by their path under the version, in the order the version hashes
    /// them.
    files: BTreeMap<String, File>,
    /// The Content-Security-Policy of every response: [`POLICY`], with the WebTransport
    /// endpoint's origin in `connect-src` on a splice that has one.
    policy: String,
    transport_worker_policy: String,
}

impl Site {
    fn html_for(&self, accept: compress::AcceptEncoding) -> (compress::Encoding, &[u8]) {
        match accept.choose(false, self.html_gzip.is_some()) {
            compress::Encoding::Gzip => (
                compress::Encoding::Gzip,
                self.html_gzip.as_deref().unwrap_or(self.html.as_bytes()),
            ),
            _ => (compress::Encoding::Identity, self.html.as_bytes()),
        }
    }

    /// Reads the page package from `assets`, if the splice has one. A directory that cannot be
    /// read, or a package the page cannot run on, is an error, so that the splice does not start
    /// and serve a page that cannot load.
    ///
    /// `carriers` is the splice's WebTransport endpoint, if it has one: the page may then
    /// connect to its origin, and a rig's page root says it is one (`data-rig="1"`). `handouts`
    /// is its handouts, if it has them, which a splice with an endpoint never has: the page may
    /// then connect to any `wss:` and `https:` origin, and its root says so.
    fn load(
        assets: Option<&Path>,
        carriers: Option<&Carriers>,
        handouts: Option<&Desk>,
        stun_addr: Option<&str>,
    ) -> std::io::Result<Self> {
        let mut files = BTreeMap::new();
        for (name, script) in SCRIPTS {
            files.insert(
                name.to_owned(),
                file(JAVASCRIPT, script.as_bytes().to_vec(), None),
            );
        }
        files.insert(
            "guest.css".to_owned(),
            file(STYLESHEET, STYLE.as_bytes().to_vec(), None),
        );
        if let Some(dir) = assets {
            let package = page_package::load(dir).map_err(page_package::into_io)?;
            for (name, content_type, body) in package {
                let brotli = std::fs::read(dir.join(format!("{name}.br")))
                    .ok()
                    .filter(|br| !br.is_empty() && br.len() < body.len());
                files.insert(
                    format!("{PACKAGE_DIR}{name}"),
                    file(content_type, body, brotli),
                );
            }
        }
        let version = version_of(&files);
        let mut html = PAGE.replace(VERSION_PLACEHOLDER, &format!("{VERSION_DIR}{version}"));
        let mut policy = POLICY.to_owned();
        let mut transport_worker_policy = PASSWORD_WORKER_POLICY.to_owned();
        let base_root = if let Some(carriers) = carriers {
            let connect = format!("{CONNECT_SELF} {}", carriers.origin());
            policy = POLICY.replace(CONNECT_SELF, &connect);
            transport_worker_policy = PASSWORD_WORKER_POLICY.replace(CONNECT_SELF, &connect);
            if carriers.is_rig() {
                RIG_PAGE_ROOT
            } else {
                CARRIER_PAGE_ROOT
            }
        } else if let Some(handouts) = handouts {
            policy = POLICY.replace(CONNECT_SELF, CONNECT_HANDOUT);
            transport_worker_policy = PASSWORD_WORKER_POLICY.replace(CONNECT_SELF, CONNECT_HANDOUT);
            if handouts.is_rig() {
                RIG_HANDOUT_PAGE_ROOT
            } else {
                HANDOUT_PAGE_ROOT
            }
        } else {
            PAGE_ROOT
        };
        let root = match stun_addr {
            Some(stun) => {
                if !is_safe_stun_attr_addr(stun) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "invalid stun address",
                    ));
                }
                let prefix = base_root.strip_suffix('>').unwrap_or(base_root);
                format!("{prefix} data-stun=\"stun:{stun}\">")
            }
            None => base_root.to_owned(),
        };
        if root != PAGE_ROOT {
            html = html.replacen(PAGE_ROOT, &root, 1);
        }
        let html_gzip = compress::gzip_if_smaller(html.as_bytes());
        Ok(Self {
            html,
            html_gzip,
            version,
            files,
            policy,
            transport_worker_policy,
        })
    }
}

pub fn is_safe_stun_attr_addr(addr: &str) -> bool {
    lane::is_probe_addr(addr)
        && addr
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'[' | b']' | b'-'))
}

fn file(content_type: &'static str, body: Vec<u8>, brotli: Option<Vec<u8>>) -> File {
    let gzip = compress::gzip_if_smaller(&body);
    File {
        content_type,
        body,
        gzip,
        brotli,
    }
}

/// The first hex digits of a SHA-256 over every file's path and bytes, each length-prefixed so
/// that no two sets of files run together into the same input.
fn version_of(files: &BTreeMap<String, File>) -> String {
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    for (path, file) in files {
        for part in [path.as_bytes(), &file.body] {
            hash.update(&(part.len() as u64).to_be_bytes());
            hash.update(part);
        }
    }
    let digest = hash.finish();
    let hex: String = digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    hex[..VERSION_DIGITS].to_owned()
}

/// Selects the strict CSP3 header for a versioned asset under `/v/<version>/<path>`.
fn policy_for_asset<'a>(site: &'a Site, path: &str) -> &'a str {
    match path {
        "sound-worklet.js" | "mic-worklet.js" | "video-worker.js" => WORKER_SCRIPT_POLICY,
        "password-worker.js" => PASSWORD_WORKER_POLICY,
        "transport-worker.js" => &site.transport_worker_policy,
        _ => &site.policy,
    }
}

fn etag_matches(if_none_match: &str, etag: &str) -> bool {
    if_none_match.split(',').any(|raw| {
        let candidate = raw.trim();
        candidate == "*"
            || candidate == etag
            || candidate
                .strip_prefix("W/")
                .is_some_and(|weak| weak == etag)
    })
}

async fn serve_versioned(
    stream: &mut TcpStream,
    site: &Site,
    file: &str,
    accept: compress::AcceptEncoding,
    if_none_match: Option<&str>,
    keep_alive: bool,
) -> std::io::Result<bool> {
    let served = file
        .split_once('/')
        .filter(|(version, _)| *version == site.version)
        .and_then(|(_, path)| site.files.get(path).map(|file| (path, file)));
    match served {
        Some((path, file)) => {
            let (encoding, body) = file.body_for(accept);
            let etag = format!("\"{}-{}\"", site.version, encoding.etag_tag());
            let not_modified = if_none_match.is_some_and(|hdr| etag_matches(hdr, &etag));
            if not_modified {
                write_response_ext(
                    stream,
                    policy_for_asset(site, path),
                    304,
                    "Not Modified",
                    file.content_type,
                    IMMUTABLE,
                    encoding,
                    true,
                    Some(&etag),
                    keep_alive,
                    &[],
                )
                .await?;
            } else {
                write_response_ext(
                    stream,
                    policy_for_asset(site, path),
                    200,
                    "OK",
                    file.content_type,
                    IMMUTABLE,
                    encoding,
                    true,
                    Some(&etag),
                    keep_alive,
                    body,
                )
                .await?;
            }
            Ok(true)
        }
        None => {
            write_response_ext(
                stream,
                &site.policy,
                404,
                "Not Found",
                "text/plain; charset=utf-8",
                NO_STORE,
                compress::Encoding::Identity,
                false,
                None,
                false,
                &[],
            )
            .await?;
            Ok(false)
        }
    }
}

async fn write_status(
    mut stream: TcpStream,
    policy: &str,
    status: u16,
    reason: &str,
    body: &[u8],
) -> std::io::Result<()> {
    write_response_ext(
        &mut stream,
        policy,
        status,
        reason,
        "text/plain; charset=utf-8",
        NO_STORE,
        compress::Encoding::Identity,
        false,
        None,
        false,
        body,
    )
    .await
}

async fn write_response(
    mut stream: TcpStream,
    policy: &str,
    status: u16,
    reason: &str,
    content_type: &str,
    cache_control: &str,
    body: &[u8],
) -> std::io::Result<()> {
    write_response_ext(
        &mut stream,
        policy,
        status,
        reason,
        content_type,
        cache_control,
        compress::Encoding::Identity,
        false,
        None,
        false,
        body,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn write_response_ext(
    stream: &mut TcpStream,
    policy: &str,
    status: u16,
    reason: &str,
    content_type: &str,
    cache_control: &str,
    encoding: compress::Encoding,
    vary_encoding: bool,
    etag: Option<&str>,
    keep_alive: bool,
    body: &[u8],
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let encoding_headers = match (encoding.header_value(), vary_encoding) {
        (Some(value), _) if status != 304 => {
            format!("Content-Encoding: {value}\r\nVary: Accept-Encoding\r\n")
        }
        (_, true) => "Vary: Accept-Encoding\r\n".to_string(),
        (None, false) => String::new(),
        (Some(_), false) => String::new(),
    };
    let etag_header = match etag {
        Some(tag) => format!("ETag: {tag}\r\n"),
        None => String::new(),
    };
    let content_headers = if status == 304 {
        String::new()
    } else {
        format!(
            "Content-Type: {content_type}\r\nContent-Length: {}\r\n",
            body.len()
        )
    };
    let connection = if keep_alive { "keep-alive" } else { "close" };
    let permissions_policy = if status == 200 && content_type.starts_with("text/html") {
        PERMISSIONS_POLICY
    } else {
        PERMISSIONS_POLICY_OFF
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\n{content_headers}{encoding_headers}{etag_header}Cache-Control: {cache_control}\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: {policy}\r\nPermissions-Policy: {permissions_policy}\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nCross-Origin-Opener-Policy: same-origin\r\nConnection: {connection}\r\n\r\n"
    );
    timeout(WRITE_TIME, async {
        stream.write_all(head.as_bytes()).await?;
        if status != 304 && !body.is_empty() {
            stream.write_all(body).await?;
        }
        Ok(())
    })
    .await
    .map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "guest splice response write timed out",
        )
    })?
}

/// What taking a seat came to.
enum Seated {
    /// Copy at once: what waited for this side, if anything.
    Go(VecDeque<Bytes>),
    /// Both seats are filled on a splice that meters: ask billing first.
    Ask {
        pipe: [u8; 16],
        ticket: Option<String>,
        /// The guest's address, if the splice knows it.
        ip: Option<IpAddr>,
    },
}

/// Seats one connection of a guest link and copies it. `handout` is the handout of a direct
/// machine's seat, which sits down under §6.5's rule and waits under §6.6's; `None` on a
/// protected relay.
#[allow(clippy::too_many_arguments)]
async fn peer<S>(
    hub: Arc<Hub>,
    id: LinkId,
    side: Side,
    identity: Option<RelayIdentity>,
    ticket: Option<String>,
    ip: Option<IpAddr>,
    host_prefix: Option<IpPrefix>,
    lane: SeatLane,
    is_route_capable: bool,
    handout: Option<[u8; 16]>,
    mut socket: WebSocketStream<S>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::channel(QUEUE);
    let (stop, stop_rx) = watch::channel(false);
    let Some(seat_id) = pipe_name().map(SeatId) else {
        return;
    };
    let pipe = pipe_name();
    let close_code = Arc::new(OnceLock::new());
    let mut offer = None;
    let seated = pipe.ok_or(Unseated::Refused).and_then(|pipe| {
        let seat = Seat {
            id: seat_id,
            identity,
            tx: tx.clone(),
            stop,
            close_code: Arc::clone(&close_code),
            ip,
            host_prefix,
            lane,
            is_route_capable,
        };
        let mut slots = hub.slots.lock().expect("splice slots");
        let is_unmetered = hub.meter.is_none();
        let seated = match handout {
            None => take_seat(
                &mut slots,
                id,
                side,
                seat,
                ticket,
                pipe,
                is_unmetered,
                false,
            )
            .ok_or(Unseated::Refused),
            Some(handout) => unproxied::sit(
                &mut slots,
                id,
                side,
                seat,
                ticket,
                pipe,
                is_unmetered,
                handout,
            ),
        };
        // An unmetered pairing is allowed as both seats are filled.
        if let (Ok(Seated::Go(_)), Some(slot)) = (&seated, slots.get_mut(&Key::Link(id))) {
            offer = lanes::offer(&hub, Key::Link(id), slot, Instant::now());
        }
        seated
    });
    let seated = match seated {
        Ok(seated) => seated,
        Err(unseated) => {
            match unseated.code(side, handout.is_some()) {
                Some(code) => unproxied::close_with(socket, code).await,
                None => {
                    let _ = socket.close(None).await;
                }
            }
            return;
        }
    };
    if handout.is_some() {
        unproxied::wait_alone(&hub, id, side, seat_id, stop_rx.clone());
    }
    // With the slots lock let go: a handout ask waiting for this link's host is woken.
    if let (Side::Host, Some(handouts)) = (side, hub.role.handouts()) {
        handouts.wake(handout::Target::Link(id));
    }
    if identity.is_some() {
        if let Some(meter) = &hub.meter {
            meter.wake();
        }
    }
    let key = Key::Link(id);
    match seated {
        Seated::Go(queued) => {
            for message in queued {
                if tx.try_send(Out::Binary(message)).is_err() {
                    release(&hub, key, side, seat_id);
                    return;
                }
            }
            // After what waited for the host, so that the offer takes none of its queue.
            if let Some(offer) = offer {
                offer.deliver();
            }
        }
        Seated::Ask { pipe, ticket, ip } => ask(&hub, id, pipe, ticket.as_deref(), ip).await,
    }
    drop(tx);
    let (write, read) = socket.split();
    run(
        hub, key, side, seat_id, write, read, rx, stop_rx, close_code,
    )
    .await;
}

type Write<S> = SplitSink<WebSocketStream<S>, Message>;
type Read<S> = SplitStream<WebSocketStream<S>>;

/// Copies one seated connection: what its peer sends it from `rx`, and what it sends to its peer,
/// until either side ends or the seat is stopped, which closes it with `close_code` if one was
/// set.
#[allow(clippy::too_many_arguments)]
async fn run<S>(
    hub: Arc<Hub>,
    key: Key,
    side: Side,
    seat_id: SeatId,
    write: Write<S>,
    mut read: Read<S>,
    rx: mpsc::Receiver<Out>,
    stop_rx: watch::Receiver<bool>,
    close_code: Arc<OnceLock<u16>>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut stop_rx = stop_rx;
    let writer_stop = stop_rx.clone();
    let lone_idle = match side {
        Side::Host => LONE_IDLE,
        Side::Guest => LONE_GUEST_IDLE,
    };
    let idle = tokio::time::sleep(lone_idle);
    tokio::pin!(idle);
    let ping = Arc::new(Notify::new());
    let liveness = tokio::time::sleep(PIPE_PING_EVERY);
    tokio::pin!(liveness);
    let mut ping_sent = false;
    let mut writer = tokio::spawn(write_seat(
        write,
        rx,
        writer_stop,
        Arc::clone(&close_code),
        Arc::clone(&ping),
    ));
    let mut cached_route: Option<PeerRoute> = None;
    let was_stopped = loop {
        tokio::select! {
            biased;
            _ = async { drop(stop_rx.wait_for(|stopped| *stopped).await) } => break true,
            () = &mut idle => {
                if cached_route.is_none() && !has_peer(&hub, key, side, seat_id) {
                    break false;
                }
                idle.as_mut().reset(Instant::now() + lone_idle);
            }
            () = &mut liveness => {
                if is_open_pipe(&hub, key, side, seat_id) {
                    if ping_sent {
                        break false;
                    }
                    ping_sent = true;
                    ping.notify_one();
                    liveness.as_mut().reset(Instant::now() + PIPE_PONG_WAIT);
                } else {
                    ping_sent = false;
                    liveness.as_mut().reset(Instant::now() + PIPE_PING_EVERY);
                }
            }
            incoming = read.next() => {
                let Some(Ok(message)) = incoming else { break false };
                if matches!(message, Message::Close(_)) {
                    break false;
                }
                ping_sent = false;
                liveness.as_mut().reset(Instant::now() + PIPE_PING_EVERY);
                let Message::Binary(bytes) = message else {
                    // A page (guest link or Web Connect) may ask for a carrier, and either seat
                    // may ask for a reflexive UDP probe; no text is ever forwarded.
                    if let Message::Text(text) = &message {
                        lanes::asked(&hub, key, side, seat_id, text);
                    }
                    continue;
                };
                if !forward(&hub, key, side, seat_id, bytes, &mut cached_route, &mut stop_rx).await {
                    // A seat stopped while its message waited still sends the frame due to it;
                    // any other is let go at once, as one held up by its peer always was.
                    break close_code.get().is_some() && *stop_rx.borrow();
                }
            }
        }
    };
    // A peer that reads nothing does not hold the seat open.
    let drained = if was_stopped {
        timeout(DRAIN_TIME, &mut writer).await.ok()
    } else {
        None
    };
    let has_sent_close = match drained {
        Some(sent) => sent.unwrap_or(false),
        None => {
            writer.abort();
            let _ = writer.await;
            false
        }
    };
    release(&hub, key, side, seat_id);
    // With its seat let go, a connection sent a Close frame reads up to the peer's answer, so
    // that it ends with nothing unread: what is left unread turns its end into a reset, which a
    // proxy in between may pass on in place of the frame.
    if has_sent_close {
        let _ = timeout(DRAIN_TIME, async {
            while let Some(Ok(message)) = read.next().await {
                if matches!(message, Message::Close(_)) {
                    break;
                }
            }
        })
        .await;
    }
}

/// Sends a seat what its peer hands it until the seat is stopped, then what was handed over
/// before the stop and the Close frame its code calls for, if any. Whether that frame went out.
async fn write_seat<S>(
    mut write: Write<S>,
    mut rx: mpsc::Receiver<Out>,
    mut stop: watch::Receiver<bool>,
    close_code: Arc<OnceLock<u16>>,
    ping: Arc<Notify>,
) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    break;
                }
            }
            _ = ping.notified() => {
                if write.send(Message::Ping(Vec::new().into())).await.is_err() {
                    return false;
                }
            }
            incoming = rx.recv() => {
                // A seat that was let go is stopped too, and may have its frame due.
                let Some(out) = incoming else { break };
                if write.feed(out.message()).await.is_err() {
                    return false;
                }
                let mut batched = 1usize;
                while batched < QUEUE {
                    let Ok(more) = rx.try_recv() else { break };
                    if write.feed(more.message()).await.is_err() {
                        return false;
                    }
                    batched += 1;
                }
                if write.flush().await.is_err() {
                    return false;
                }
            }
        }
    }
    // What the peer handed over before the seat was stopped still goes out, as a refusal sent
    // just before its sender left: it was allowed and counted as it was handed over.
    let mut fed = false;
    while let Ok(out) = rx.try_recv() {
        if write.feed(out.message()).await.is_err() {
            return false;
        }
        fed = true;
    }
    if fed && write.flush().await.is_err() {
        return false;
    }
    let Some(&code) = close_code.get() else {
        return false;
    };
    let frame = CloseFrame {
        code: CloseCode::from(code),
        reason: "".into(),
    };
    write.send(Message::Close(Some(frame))).await.is_ok()
}

/// A computer waiting for a browser under the account and host id its seat ticket names. The
/// newest standby of a computer takes the place of an older one, which is closed. It sends
/// nothing until it is paired: anything but a ping ends it.
async fn web_standby<S>(
    hub: Arc<Hub>,
    of: SeatOf,
    is_lane_capable: bool,
    is_route_capable: bool,
    socket: WebSocketStream<S>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let Some(web) = hub.web.as_ref() else {
        return;
    };
    let (tx, rx) = mpsc::channel(QUEUE);
    let (stop, stop_rx) = watch::channel(false);
    let Some(seat_id) = pipe_name().map(SeatId) else {
        return;
    };
    let (assign, mut assigned) = oneshot::channel();
    let (handout_tx, mut handout_rx) = mpsc::channel(QUEUE);
    let close_code = Arc::new(OnceLock::new());
    let older = {
        let mut state = web.state.lock().expect("web standbys");
        if state.standbys.len() >= MAX_STANDBYS && !state.standbys.contains_key(&of) {
            None
        } else {
            let seat = Seat {
                id: seat_id,
                identity: None,
                tx,
                stop,
                close_code: Arc::clone(&close_code),
                ip: None,
                host_prefix: None,
                lane: SeatLane::new(is_lane_capable),
                is_route_capable,
            };
            let older = state.standbys.insert(
                of,
                Standby {
                    seat,
                    assign,
                    handout_tx,
                },
            );
            if let Some(waiters) = state.waiters.get(&of) {
                waiters.send_modify(|version| *version = version.wrapping_add(1));
            }
            Some(older)
        }
    };
    let mut socket = socket;
    let Some(older) = older else {
        let _ = socket.close(None).await;
        return;
    };
    if let Some(older) = older {
        let _ = older.seat.stop.send(true);
    }
    if is_route_capable {
        if let Some(handouts) = hub.role.handouts() {
            handouts.wake(handout::Target::Web(of));
        }
    }
    let (mut write, mut read) = socket.split();
    let mut stopped = stop_rx.clone();
    let idle = tokio::time::sleep(LONE_IDLE);
    tokio::pin!(idle);
    let mut ping = tokio::time::interval_at(Instant::now() + STANDBY_PING, STANDBY_PING);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut awaiting_pong = false;
    let key = loop {
        let outbound = tokio::select! {
            biased;
            // A pipe it was put in goes first, even one already stopped: the pipe then hands
            // on what waits for this side before it closes.
            key = &mut assigned => break key.ok(),
            _ = async { drop(stopped.wait_for(|stopped| *stopped).await) } => break None,
            () = &mut idle => break None,
            _ = ping.tick() => {
                if awaiting_pong {
                    break None;
                }
                awaiting_pong = true;
                Some(Message::Ping(Bytes::new()))
            }
            Some(text) = handout_rx.recv() => Some(Message::Text(text.into())),
            incoming = read.next() => match incoming {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {
                    awaiting_pong = false;
                    None
                }
                _ => break None,
            },
        };
        if let Some(frame) = outbound {
            let sent = tokio::select! {
                biased;
                key = &mut assigned => break key.ok(),
                _ = async { drop(stopped.wait_for(|stopped| *stopped).await) } => break None,
                () = &mut idle => break None,
                sent = timeout(DRAIN_TIME, write.send(frame)) => sent,
            };
            if !matches!(sent, Ok(Ok(()))) {
                break None;
            }
        }
    };
    let Some(key) = key else {
        let still_waiting = {
            let mut state = web.state.lock().expect("web standbys");
            let is_own = state
                .standbys
                .get(&of)
                .is_some_and(|standby| standby.seat.id == seat_id);
            if is_own {
                state.standbys.remove(&of);
            }
            is_own
        };
        // A browser that took this standby as it ended put it in a pipe, which ends with it.
        // Closed first, so that a browser that has not yet said which pipe fails to and lets
        // the pipe go itself.
        if !still_waiting {
            assigned.close();
            if let Ok(key) = assigned.try_recv() {
                release(&hub, key, Side::Host, seat_id);
            }
        }
        return;
    };
    run(
        hub,
        key,
        Side::Host,
        seat_id,
        write,
        read,
        rx,
        stop_rx,
        close_code,
    )
    .await;
}

/// The next binary message, skipping pings, or `None` for anything else.
async fn next_binary<R>(read: &mut R) -> Option<Bytes>
where
    R: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        match read.next().await? {
            Ok(Message::Binary(bytes)) => return Some(bytes),
            Ok(Message::Ping(_) | Message::Pong(_)) => {}
            _ => return None,
        }
    }
}

async fn refuse<S>(mut write: Write<S>, code: u16)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let frame = CloseFrame {
        code: CloseCode::from(code),
        reason: "".into(),
    };
    let _ = write.send(Message::Close(Some(frame))).await;
}

enum StandbyWait<T> {
    Ready(T),
    Offline,
    Closed,
}

/// Waits up to `deadline` for `try_now` to find a live standby for `of`, waking as soon as one
/// sits down and ending at once if the browser closes. Any binary message the browser sends ahead
/// of pairing is buffered in `early` (leaving room for the grant ahead of it).
async fn await_standby<R, T>(
    web: &Web,
    of: SeatOf,
    read: &mut R,
    early: &mut Waiting,
    deadline: Instant,
    mut try_now: impl FnMut(&mut HashMap<SeatOf, Standby>) -> Option<T>,
) -> StandbyWait<T>
where
    R: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    {
        let mut state = web.state.lock().expect("web standbys");
        if let Some(found) = try_now(&mut state.standbys) {
            return StandbyWait::Ready(found);
        }
    }
    let Some(mut waiter) = StandbyWaiter::register(web, of) else {
        return StandbyWait::Offline;
    };
    loop {
        {
            let mut state = web.state.lock().expect("web standbys");
            if let Some(found) = try_now(&mut state.standbys) {
                return StandbyWait::Ready(found);
            }
        }
        tokio::select! {
            biased;
            changed = waiter.changed() => {
                if !changed {
                    return StandbyWait::Offline;
                }
            }
            () = tokio::time::sleep_until(deadline) => return StandbyWait::Offline,
            incoming = read.next() => match incoming {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Binary(bytes))) => {
                    if !early.push_bounded(bytes, QUEUE - 1) {
                        return StandbyWait::Closed;
                    }
                }
                _ => return StandbyWait::Closed,
            },
        }
    }
}

/// A browser at `/w/<host>`: its first message is its grant. Checked, and matched to a waiting
/// computer of the account it names (waiting briefly if the computer's standby is rolling over),
/// billing is asked; only then is the computer's standby taken and the two paired, with the grant
/// as the computer's first message. A grant billing allowed for a computer that rolled over
/// meanwhile waits briefly for its replacement standby before failing.
async fn web_browser<S>(
    hub: Arc<Hub>,
    host: [u8; 16],
    ip: Option<IpAddr>,
    socket: WebSocketStream<S>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let Some(web) = hub.web.as_ref() else {
        return;
    };
    let (write, mut read) = socket.split();
    let Ok(Some(grant)) = timeout(GRANT_TIME, next_binary(&mut read)).await else {
        return refuse(write, WEB_CLOSE_GRANT).await;
    };
    let checked = (grant.len() == GRANT_LEN)
        .then(|| RelayGrant::check(&grant, &web.key, std::time::SystemTime::now()).ok())
        .flatten()
        .filter(|checked| checked.host == host);
    let Some(checked) = checked else {
        return refuse(write, WEB_CLOSE_GRANT).await;
    };
    let of = SeatOf {
        holder: checked.holder,
        host: checked.host,
    };
    let mut early = Waiting::default();
    let (Some(pipe), Some(seat_id)) = (pipe_name(), pipe_name().map(SeatId)) else {
        return;
    };
    let place = match &hub.meter {
        None => None,
        Some(meter) => {
            let has_live = |standbys: &mut HashMap<SeatOf, Standby>| {
                if standbys
                    .get(&of)
                    .is_some_and(|standby| standby.assign.is_closed())
                {
                    standbys.remove(&of);
                }
                standbys.contains_key(&of).then_some(())
            };
            match await_standby(
                web,
                of,
                &mut read,
                &mut early,
                Instant::now() + STANDBY_WAIT,
                has_live,
            )
            .await
            {
                StandbyWait::Ready(()) => {}
                StandbyWait::Offline => return refuse(write, WEB_CLOSE_OFFLINE).await,
                StandbyWait::Closed => return,
            }
            let Some(place) = meter.reserve() else {
                return refuse(write, WEB_CLOSE_BUSY).await;
            };
            let verdict = meter.paired(Billed::Web { grant: &grant }, &pipe, ip).await;
            if verdict != Verdict::Allowed {
                return refuse(write, WEB_CLOSE_REFUSED).await;
            }
            Some(place)
        }
    };
    let take_live = |standbys: &mut HashMap<SeatOf, Standby>| {
        let standby = standbys.remove(&of)?;
        (!standby.assign.is_closed()).then_some(standby)
    };
    let standby = match await_standby(
        web,
        of,
        &mut read,
        &mut early,
        Instant::now() + STANDBY_WAIT,
        take_live,
    )
    .await
    {
        StandbyWait::Ready(standby) => standby,
        StandbyWait::Offline => return refuse(write, WEB_CLOSE_OFFLINE).await,
        StandbyWait::Closed => return,
    };
    let (tx, rx) = mpsc::channel(QUEUE);
    let (stop, stop_rx) = watch::channel(false);
    let close_code = Arc::new(OnceLock::new());
    let key = Key::Web(pipe);
    let (is_handed, offer) = {
        let mut slots = hub.slots.lock().expect("splice slots");
        let counts = Arc::new(PipeCounts::default());
        let mut is_handed = standby.seat.tx.try_send(Out::Binary(grant.clone())).is_ok();
        if is_handed {
            counts
                .copied
                .fetch_add(grant.len() as u64, Ordering::Release);
            for message in early.messages {
                let length = message.len() as u64;
                if standby.seat.tx.try_send(Out::Binary(message)).is_err() {
                    is_handed = false;
                    break;
                }
                counts.copied.fetch_add(length, Ordering::Release);
            }
        }
        if let (Some(meter), Some(place)) = (&hub.meter, place) {
            let close = closer(Arc::downgrade(&hub), key, pipe);
            meter.register(
                place,
                Billed::Web { grant: &grant },
                &pipe,
                Arc::clone(&counts),
                close,
            );
        }
        let guest = Seat {
            id: seat_id,
            identity: None,
            tx,
            stop,
            close_code: Arc::clone(&close_code),
            ip,
            host_prefix: None,
            lane: SeatLane::default(),
            is_route_capable: false,
        };
        slots.insert(
            key,
            Slot {
                host: Some(standby.seat),
                guest: Some(guest),
                pairing: Some(Pairing {
                    pipe,
                    allowed: true,
                    lanes: Lanes::new(Arc::clone(&counts)),
                    counts,
                }),
                ..Slot::default()
            },
        );
        let offer = if is_handed {
            slots
                .get_mut(&key)
                .and_then(|slot| lanes::offer(&hub, key, slot, Instant::now()))
        } else {
            None
        };
        (is_handed, offer)
    };
    if !is_handed || standby.assign.send(key).is_err() {
        release(&hub, key, Side::Guest, seat_id);
        return;
    }
    if let Some(offer) = offer {
        offer.deliver();
    }
    run(
        hub,
        key,
        Side::Guest,
        seat_id,
        write,
        read,
        rx,
        stop_rx,
        close_code,
    )
    .await;
}

fn pipe_name() -> Option<[u8; 16]> {
    let mut pipe = [0u8; 16];
    getrandom::getrandom(&mut pipe).ok()?;
    Some(pipe)
}

/// Whether `slot` outlives the pruning [`take_seat`] does at `now`: it holds a seat, or has been
/// empty for less than [`LONE_IDLE`].
fn is_kept(slot: &Slot, now: Instant) -> bool {
    slot.host.is_some()
        || slot.guest.is_some()
        || slot
            .empty_since
            .is_none_or(|since| now.duration_since(since) < LONE_IDLE)
}

/// Whether a seat of `key` finds room among the guest link slots at `now`, as [`take_seat`]
/// judges it: its own slot is kept, fewer than [`MAX_SLOTS`] are, or one of them holds no seat
/// and can be let go for it.
fn has_room(slots: &HashMap<Key, Slot>, key: Key, now: Instant) -> bool {
    if slots.get(&key).is_some_and(|slot| is_kept(slot, now)) {
        return true;
    }
    let kept = || {
        slots
            .iter()
            .filter(|(key, slot)| matches!(key, Key::Link(_)) && is_kept(slot, now))
            .map(|(_, slot)| slot)
    };
    kept().count() < MAX_SLOTS
        || kept()
            .any(|slot| slot.host.is_none() && slot.guest.is_none() && slot.empty_since.is_some())
}

/// Whether seating a host from `host_prefix` on `key` stays within [`MAX_UNPAIRED_HOSTS_PER_IP`].
/// A slot that already holds a guest (immediate pairing) or already holds a host seat (replacement
/// in the same slot) does not add a net new unpaired host seat.
fn unpaired_host_has_room(
    slots: &HashMap<Key, Slot>,
    key: Key,
    host_prefix: Option<IpPrefix>,
) -> bool {
    let Some(prefix) = host_prefix else {
        return true;
    };
    if slots
        .get(&key)
        .is_some_and(|slot| slot.guest.is_some() || slot.host.is_some())
    {
        return true;
    }
    let unpaired = slots
        .iter()
        .filter(|(k, slot)| {
            matches!(k, Key::Link(_))
                && slot.guest.is_none()
                && slot
                    .host
                    .as_ref()
                    .is_some_and(|host| host.host_prefix == Some(prefix))
        })
        .count();
    unpaired < MAX_UNPAIRED_HOSTS_PER_IP
}

/// The generation rule for a host seat claiming `next` in `slot`: a slot that pins an identity
/// takes only a greater generation of the same key; one that pins none takes a claimed host
/// only while it holds no host, and an unclaimed one always.
fn admits_host(slot: &Slot, next: Option<RelayIdentity>) -> bool {
    match (slot.identity, next) {
        (Some(previous), Some(next)) => {
            previous.public_key == next.public_key && next.generation > previous.generation
        }
        (Some(_), None) => false,
        (None, Some(_)) => slot.host.is_none(),
        (None, None) => true,
    }
}

#[allow(clippy::too_many_arguments)]
fn take_seat(
    slots: &mut HashMap<Key, Slot>,
    id: LinkId,
    side: Side,
    seat: Seat,
    ticket: Option<String>,
    pipe: [u8; 16],
    is_unmetered: bool,
    is_direct: bool,
) -> Option<Seated> {
    let now = Instant::now();
    slots.retain(|_, slot| is_kept(slot, now));
    let key = Key::Link(id);
    if side == Side::Host && !unpaired_host_has_room(slots, key, seat.host_prefix) {
        return None;
    }
    if side == Side::Guest && !is_direct && !slots.get(&key).is_some_and(|slot| slot.host.is_some())
    {
        let hostless = slots
            .iter()
            .filter(|(k, slot)| {
                matches!(k, Key::Link(_)) && slot.host.is_none() && slot.guest.is_some()
            })
            .count();
        if hostless >= MAX_HOSTLESS_SLOTS {
            return None;
        }
    }
    let links = slots
        .keys()
        .filter(|key| matches!(key, Key::Link(_)))
        .count();
    if links >= MAX_SLOTS && !slots.contains_key(&key) {
        let protect_pinned = side == Side::Guest && !is_direct;
        let oldest = slots
            .iter()
            .filter(|(key, _)| matches!(key, Key::Link(_)))
            .filter(|(_, slot)| {
                slot.host.is_none()
                    && slot.guest.is_none()
                    && (!protect_pinned || slot.identity.is_none())
            })
            .filter_map(|(id, slot)| slot.empty_since.map(|since| (*id, since)))
            .min_by_key(|(_, since)| *since)
            .map(|(id, _)| id);
        let oldest = oldest?;
        slots.remove(&oldest);
    }
    let slot = slots.entry(key).or_default();
    if side == Side::Host {
        if !admits_host(slot, seat.identity) {
            return None;
        }
        if let Some(next) = seat.identity {
            // A newer claim of the key the slot pins retires what the slot held.
            if slot.identity.is_some() && (slot.host.is_some() || slot.pairing.is_some()) {
                slot.retire();
            }
            slot.identity = Some(next);
        }
    }
    let (own, waiting) = match side {
        Side::Host => (&mut slot.host, &mut slot.to_host),
        Side::Guest => (&mut slot.guest, &mut slot.to_guest),
    };
    if own.is_some() {
        return None;
    }
    *own = Some(seat);
    slot.empty_since = None;
    let queued = std::mem::take(waiting);
    if side == Side::Host {
        slot.ticket = ticket;
    }
    if slot.host.is_none() || slot.guest.is_none() {
        return Some(Seated::Go(queued.messages));
    }
    let counts = Arc::new(PipeCounts::default());
    slot.pairing = Some(Pairing {
        pipe,
        allowed: is_unmetered,
        lanes: Lanes::new(Arc::clone(&counts)),
        counts,
    });
    if is_unmetered {
        return Some(Seated::Go(queued.messages));
    }
    // Nothing waiting is copied before billing allows it: restore the whole `Waiting`
    // (including `bytes`) so further queued messages stay bounded by `QUEUE_BYTES`.
    match side {
        Side::Host => slot.to_host = queued,
        Side::Guest => slot.to_guest = queued,
    }
    let ticket = slot.ticket.clone();
    let ip = slot.guest.as_ref().and_then(|guest| guest.ip);
    Some(Seated::Ask { pipe, ticket, ip })
}

/// Asks billing about the pairing `pipe` of `id`, holding this connection's place among the
/// splice's connections while it waits. Anything but a pairing billing allowed closes the
/// guest, before any byte is copied. A place among the pipes the meter follows is taken
/// first, so billing is never asked (and a pass never spends its credit) for a pairing the
/// splice would then refuse.
async fn ask(hub: &Arc<Hub>, id: LinkId, pipe: [u8; 16], ticket: Option<&str>, ip: Option<IpAddr>) {
    let Some(meter) = hub.meter.as_ref() else {
        return;
    };
    let place = meter.reserve();
    let verdict = match (ticket, &place) {
        (Some(ticket), Some(_)) => {
            let billed = Billed::Link { link: id, ticket };
            meter.paired(billed, &pipe, ip).await
        }
        _ => Verdict::Unanswered,
    };
    let mut slots = hub.slots.lock().expect("splice slots");
    let Some(slot) = slots.get_mut(&Key::Link(id)) else {
        return;
    };
    // A guest that left while billing was asked took its pairing with it.
    let Some(counts) = slot
        .pairing
        .as_ref()
        .filter(|pairing| pairing.pipe == pipe)
        .map(|pairing| Arc::clone(&pairing.counts))
    else {
        return;
    };
    let mut is_paired = false;
    let mut offer = None;
    let is_allowed = verdict == Verdict::Allowed;
    if let (true, Some(place), Some(ticket)) = (is_allowed, place, slot.ticket.as_deref()) {
        let close = closer(Arc::downgrade(hub), Key::Link(id), pipe);
        let billed = Billed::Link { link: id, ticket };
        meter.register(place, billed, &pipe, counts, close);
        is_paired = flush(slot);
        // A lane is offered only now, once billing allowed the pipe.
        if is_paired {
            offer = lanes::offer(hub, Key::Link(id), slot, Instant::now());
        }
    }
    if !is_paired {
        if let Some(guest) = &slot.guest {
            if verdict == Verdict::Refused {
                let _ = guest.close_code.set(GUEST_CLOSE_REFUSED);
            }
            let _ = guest.stop.send(true);
        }
    }
    drop(slots);
    if let Some(offer) = offer {
        offer.deliver();
    }
}

/// Hands both seats what waited for them, once the pairing is allowed, and counts it.
fn flush(slot: &mut Slot) -> bool {
    let (Some(host), Some(guest), Some(pairing)) = (&slot.host, &slot.guest, slot.pairing.as_mut())
    else {
        return false;
    };
    pairing.allowed = true;
    for (seat, waiting) in [(host, &mut slot.to_host), (guest, &mut slot.to_guest)] {
        for message in std::mem::take(waiting).messages {
            let length = message.len() as u64;
            if seat.tx.try_send(Out::Binary(message)).is_err() {
                return false;
            }
            pairing.counts.copied.fetch_add(length, Ordering::Release);
        }
    }
    true
}

/// Closes both seats of `pipe`, if it is still the pairing of `id`: billing said `end`. A guest
/// link's guest is told that billing refused it.
fn closer(hub: Weak<Hub>, id: Key, pipe: [u8; 16]) -> Arc<dyn Fn() + Send + Sync> {
    Arc::new(move || {
        let Some(hub) = hub.upgrade() else {
            return;
        };
        let mut slots = hub.slots.lock().expect("splice slots");
        let Some(slot) = slots.get_mut(&id) else {
            return;
        };
        let Some(pairing) = slot.pairing.as_mut().filter(|pairing| pairing.pipe == pipe) else {
            return;
        };
        // The carrier and the lane first, as `Slot::retire` orders them, then both seats.
        pairing.lanes.stop();
        if let (Key::Link(_), Some(guest)) = (id, &slot.guest) {
            let _ = guest.close_code.set(GUEST_CLOSE_REFUSED);
        }
        for seat in [&slot.host, &slot.guest].into_iter().flatten() {
            let _ = seat.stop.send(true);
        }
    })
}

async fn forward(
    hub: &Hub,
    id: Key,
    side: Side,
    seat_id: SeatId,
    bytes: Bytes,
    cached_route: &mut Option<PeerRoute>,
    stop: &mut watch::Receiver<bool>,
) -> bool {
    let (tx, handing) = if let Some(route) = cached_route.as_ref() {
        if *stop.borrow() {
            return false;
        }
        let Some(handing) = Handing::try_start(&route.counts, hub.meter.as_deref()) else {
            return false;
        };
        (route.tx.clone(), handing)
    } else {
        let mut slots = hub.slots.lock().expect("splice slots");
        let Some(slot) = slots.get_mut(&id) else {
            return false;
        };
        if slot
            .seat(side)
            .is_none_or(|seat| seat.id != seat_id || *seat.stop.borrow())
        {
            return false;
        }
        let peer = match side {
            Side::Host => slot.guest.as_ref(),
            Side::Guest => slot.host.as_ref(),
        };
        match (peer, slot.pairing.as_ref()) {
            (Some(peer), Some(pairing)) if pairing.allowed => {
                let Some(handing) = Handing::try_start(&pairing.counts, hub.meter.as_deref())
                else {
                    return false;
                };
                *cached_route = Some(PeerRoute {
                    tx: peer.tx.clone(),
                    counts: Arc::clone(&pairing.counts),
                });
                (peer.tx.clone(), handing)
            }
            // No peer yet, or one billing has not allowed: the message waits, within bounds.
            _ => {
                let queue = match side {
                    Side::Host => &mut slot.to_guest,
                    Side::Guest => &mut slot.to_host,
                };
                return queue.push(bytes);
            }
        }
    };
    let length = bytes.len() as u64;
    let is_sent = tokio::select! {
        biased;
        _ = stop.wait_for(|stopped| *stopped) => false,
        sent = tx.send(Out::Binary(bytes)) => sent.is_ok(),
    };
    handing.finish(is_sent.then_some(length), hub.meter.as_deref());
    is_sent
}

fn has_peer(hub: &Hub, id: Key, side: Side, seat_id: SeatId) -> bool {
    let slots = hub.slots.lock().expect("splice slots");
    slots.get(&id).is_some_and(|slot| {
        slot.seat(side).is_some_and(|seat| seat.id == seat_id)
            && match side {
                Side::Host => slot.guest.is_some(),
                Side::Guest => slot.host.is_some(),
            }
    })
}

fn is_open_pipe(hub: &Hub, id: Key, side: Side, seat_id: SeatId) -> bool {
    let slots = hub.slots.lock().expect("splice slots");
    slots.get(&id).is_some_and(|slot| {
        slot.pairing.as_ref().is_some_and(|pairing| pairing.allowed)
            && slot.seat(side).is_some_and(|seat| seat.id == seat_id)
            && match side {
                Side::Host => slot.guest.is_some(),
                Side::Guest => slot.host.is_some(),
            }
    })
}

fn release(hub: &Hub, id: Key, side: Side, seat_id: SeatId) {
    let has_closed_pipe = {
        let mut slots = hub.slots.lock().expect("splice slots");
        let Some(slot) = slots.get_mut(&id) else {
            return;
        };
        if slot.seat(side).is_none_or(|seat| seat.id != seat_id) {
            return;
        }
        if side == Side::Host && hub.role.direct().is_some() {
            unproxied::host_leaves(slot);
        }
        let closed = slot.retire();
        if slot.identity.is_none() {
            slots.remove(&id);
        }
        closed
    };
    if let (true, Some(meter)) = (has_closed_pipe, &hub.meter) {
        meter.wake();
    }
}

/// A splice built without `meter` holds no meter, so none of this is reached.
#[cfg(not(feature = "meter"))]
mod unmetered {
    use std::sync::Arc;

    use std::net::IpAddr;

    use rdx_guest::LinkId;

    use super::{PipeCounts, Verdict};

    /// Built so that the splice reads the same without a meter; nothing reads it.
    #[allow(dead_code)]
    #[derive(Clone, Copy)]
    pub(crate) enum Billed<'a> {
        Link { link: LinkId, ticket: &'a str },
        Web { grant: &'a [u8] },
    }

    pub(crate) enum Metering {}

    pub(crate) enum Place {}

    impl Metering {
        pub(crate) fn reserve(self: &Arc<Self>) -> Option<Place> {
            match **self {}
        }

        pub(crate) fn client_ip_header(&self) -> Option<&str> {
            match *self {}
        }

        pub(crate) async fn paired(
            &self,
            _: Billed<'_>,
            _: &[u8; 16],
            _: Option<IpAddr>,
        ) -> Verdict {
            match *self {}
        }

        pub(crate) fn register(
            &self,
            _: Place,
            _: Billed<'_>,
            _: &[u8; 16],
            _: Arc<PipeCounts>,
            _: Arc<dyn Fn() + Send + Sync>,
        ) {
            match *self {}
        }

        pub(crate) fn wake(&self) {
            match *self {}
        }

        pub(crate) fn stop(&self) {
            match *self {}
        }

        pub(crate) async fn report(self: Arc<Self>) {
            match *self {}
        }
    }
}

struct Prefixed<S> {
    prefix: std::io::Cursor<Vec<u8>>,
    inner: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for Prefixed<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let position = self.prefix.position() as usize;
        let available = self.prefix.get_ref().len();
        if position < available {
            let rest = &self.prefix.get_ref()[position..];
            let count = rest.len().min(buf.remaining());
            buf.put_slice(&rest[..count]);
            self.prefix.set_position((position + count) as u64);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Prefixed<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod standby_tests {
    use super::*;
    use tokio_tungstenite::tungstenite::protocol::Role as WsRole;

    /// An idle Web Connect standby is pinged every `STANDBY_PING` so proxies do not silently
    /// drop it, stays seated while it answers Pong, and is dropped and evicted once a ping goes
    /// unanswered.
    #[tokio::test(start_paused = true)]
    async fn an_idle_web_standby_is_pinged_and_dropped_if_it_stops_answering() {
        let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]).verifying_key();
        let hub = Arc::new(Hub {
            slots: Mutex::new(HashMap::new()),
            meter: None,
            carriers: None,
            stun_addr: None,
            web: Some(Web {
                key,
                state: Mutex::default(),
                direct_standbys: Mutex::new(HashMap::new()),
                direct_notify: tokio::sync::Notify::new(),
            }),
            role: Role::Proxied { handouts: None },
        });
        let of = SeatOf {
            holder: [0x11; 16],
            host: [0x22; 16],
        };
        let (server_io, client_io) = tokio::io::duplex(4096);
        let server_ws = WebSocketStream::from_raw_socket(server_io, WsRole::Server, None).await;
        let mut client_ws = WebSocketStream::from_raw_socket(client_io, WsRole::Client, None).await;
        let task = tokio::spawn(web_standby(Arc::clone(&hub), of, false, false, server_ws));

        tokio::task::yield_now().await;
        let is_seated = || {
            hub.web
                .as_ref()
                .unwrap()
                .state
                .lock()
                .unwrap()
                .standbys
                .contains_key(&of)
        };
        assert!(is_seated(), "standby registered");

        // After STANDBY_PING the splice sends a Ping; answering Pong keeps the standby seated.
        tokio::time::advance(STANDBY_PING).await;
        let first = timeout(Duration::from_secs(1), client_ws.next())
            .await
            .expect("first ping in time");
        assert!(matches!(first, Some(Ok(Message::Ping(_)))));
        client_ws.send(Message::Pong(Bytes::new())).await.unwrap();
        tokio::task::yield_now().await;
        assert!(is_seated(), "standby stays seated after pong");

        // After the next STANDBY_PING a second Ping arrives; leaving it unanswered drops and
        // evicts the standby on the following tick rather than waiting for LONE_IDLE.
        tokio::time::advance(STANDBY_PING).await;
        let second = timeout(Duration::from_secs(1), client_ws.next())
            .await
            .expect("second ping in time");
        assert!(matches!(second, Some(Ok(Message::Ping(_)))));

        tokio::time::advance(STANDBY_PING).await;
        timeout(Duration::from_secs(1), task)
            .await
            .expect("unresponsive standby exited")
            .expect("standby task");
        assert!(!is_seated(), "dead standby evicted");
    }
}

#[cfg(all(test, feature = "meter"))]
mod tests {
    use super::*;
    use crate::{
        fake_http::{json, FakeHttp},
        meter::MOST_PIPES,
    };
    use zeroize::Zeroizing;

    const TICKET: &str = "oJql9HpnWYAv-VX43C0qFKXJnSO-l_hkEn_5ODRVpPAbNo-SlC3a8xVGFtbvdYiiLKKguO3MfrdLADBk2OgSpLMxNnxNqpOs9umP-D6UZRWlM1PzX-bXGzXSJXRyduYN";

    /// Seats a host with the ticket and then a guest on a fresh id, as two dials would, and
    /// returns the id, the pipe billing would be asked about and the guest's stop.
    fn seated(hub: &Hub) -> (LinkId, [u8; 16], watch::Receiver<bool>) {
        let id = rdx_guest::GuestLink::mint().expect("random source").id();
        let pipe = pipe_name().expect("random source");
        let mut slots = hub.slots.lock().unwrap();
        let seat = || {
            let (tx, _) = mpsc::channel(QUEUE);
            let (stop, stopped) = watch::channel(false);
            (
                Seat {
                    id: SeatId(pipe_name().unwrap()),
                    identity: None,
                    tx,
                    stop,
                    close_code: Arc::default(),
                    ip: None,
                    host_prefix: None,
                    lane: SeatLane::default(),
                    is_route_capable: false,
                },
                stopped,
            )
        };
        let (host, _) = seat();
        let ticket = Some(TICKET.to_owned());
        assert!(matches!(
            take_seat(&mut slots, id, Side::Host, host, ticket, pipe, false, false),
            Some(Seated::Go(_))
        ));
        let (guest, stopped) = seat();
        assert!(matches!(
            take_seat(&mut slots, id, Side::Guest, guest, None, pipe, false, false),
            Some(Seated::Ask { .. })
        ));
        (id, pipe, stopped)
    }

    /// A pairing the splice could not follow is refused before billing hears of it, so no
    /// pass spends its credit on a pipe that is never copied. With a place free again, billing
    /// is asked as before.
    #[tokio::test]
    async fn a_pairing_past_the_pipes_the_meter_follows_is_refused_before_billing_is_asked() {
        let relay = FakeHttp::start(Arc::new(|_| {
            json(200, serde_json::json!({ "decision": "allow" }))
        }));
        let secret = Zeroizing::new("a-splice-secret-of-at-least-32-characters".to_owned());
        let metering = Metering::new(Meter::new(&relay.url(), &secret).expect("meter"));
        let mut places: Vec<_> = (0..MOST_PIPES)
            .map(|_| metering.reserve().expect("a place"))
            .collect();
        let hub = Arc::new(Hub {
            slots: Mutex::new(HashMap::new()),
            meter: Some(Arc::clone(&metering)),
            carriers: None,
            stun_addr: None,
            web: None,
            role: Role::Proxied { handouts: None },
        });

        let (id, pipe, refused) = seated(&hub);
        ask(&hub, id, pipe, Some(TICKET), None).await;
        assert!(*refused.borrow(), "the guest was let in");
        assert!(relay.arrives(Duration::from_millis(300)).await.is_none());
        // Billing did not refuse it, and a place may come free: its page may try again.
        let code = hub.slots.lock().unwrap()[&Key::Link(id)]
            .guest
            .as_ref()
            .and_then(|guest| guest.close_code.get().copied());
        assert_eq!(code, None, "closed as billing's refusal");

        places.pop();
        let (id, pipe, allowed) = seated(&hub);
        ask(&hub, id, pipe, Some(TICKET), None).await;
        let asked = relay
            .arrives(Duration::from_secs(5))
            .await
            .expect("billing was asked");
        assert_eq!(asked.body["event"], "paired");
        assert!(!*allowed.borrow(), "an allowed guest was closed");
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    fn test_seat(host_prefix: Option<IpPrefix>, identity: Option<RelayIdentity>) -> Seat {
        let (tx, _) = mpsc::channel(QUEUE);
        let (stop, _) = watch::channel(false);
        Seat {
            id: SeatId(pipe_name().unwrap()),
            identity,
            tx,
            stop,
            close_code: Arc::default(),
            ip: None,
            host_prefix,
            lane: SeatLane::default(),
            is_route_capable: false,
        }
    }

    /// `PerIpConnections` caps non-loopback IPv4 `/32` and IPv6 `/64` prefixes at
    /// `MAX_CONNECTIONS_PER_IP` while exempting loopback addresses.
    #[test]
    fn per_ip_connections_caps_non_loopback_prefixes_and_exempts_loopback() {
        let map = Arc::new(PerIpConnections::default());
        let mut held = Vec::new();
        for host in 1..=MAX_CONNECTIONS_PER_IP {
            let ip: IpAddr = format!("2001:db8:cafe:babe::{host:x}").parse().unwrap();
            held.push(
                PerIpConnections::try_acquire(&map, ip)
                    .expect("within per-ip cap")
                    .expect("non-loopback permit"),
            );
        }
        let overflow: IpAddr = "2001:db8:cafe:babe::ffff".parse().unwrap();
        assert!(PerIpConnections::try_acquire(&map, overflow).is_err());

        let other: IpAddr = "198.51.100.42".parse().unwrap();
        assert!(PerIpConnections::try_acquire(&map, other).is_ok());

        for loopback in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            assert!(
                PerIpConnections::try_acquire(&map, loopback.parse().unwrap())
                    .unwrap()
                    .is_none(),
                "{loopback}"
            );
        }
        held.pop();
        assert!(PerIpConnections::try_acquire(&map, overflow).is_ok());
    }

    /// Unauthenticated guests are capped at `MAX_HOSTLESS_SLOTS`, cannot evict empty slots with a
    /// pinned host identity, and unpaired hosts from one non-loopback IP prefix are capped at
    /// `MAX_UNPAIRED_HOSTS_PER_IP` while immediate pairing with a waiting guest is still allowed.
    #[test]
    fn slot_bounds_protect_pinned_identities_and_cap_hostless_and_unpaired_host_seats() {
        let mut slots = HashMap::new();
        for _ in 0..MAX_HOSTLESS_SLOTS {
            let id = rdx_guest::GuestLink::mint().unwrap().id();
            let seat = test_seat(None, None);
            assert!(take_seat(
                &mut slots,
                id,
                Side::Guest,
                seat,
                None,
                pipe_name().unwrap(),
                true,
                false,
            )
            .is_some());
        }
        let extra_guest_id = rdx_guest::GuestLink::mint().unwrap().id();
        assert!(
            take_seat(
                &mut slots,
                extra_guest_id,
                Side::Guest,
                test_seat(None, None),
                None,
                pipe_name().unwrap(),
                true,
                false,
            )
            .is_none(),
            "hostless guest cap must refuse the 65th lone guest"
        );

        // Fill MAX_SLOTS with empty slots that each hold a pinned host identity.
        let mut pinned_slots = HashMap::new();
        let identity = RelayIdentity {
            public_key: [0x11; 32],
            generation: 1,
        };
        let now = Instant::now();
        for _ in 0..MAX_SLOTS {
            let id = rdx_guest::GuestLink::mint().unwrap().id();
            pinned_slots.insert(
                Key::Link(id),
                Slot {
                    identity: Some(identity),
                    empty_since: Some(now),
                    ..Slot::default()
                },
            );
        }
        let attacker_id = rdx_guest::GuestLink::mint().unwrap().id();
        assert!(
            take_seat(
                &mut pinned_slots,
                attacker_id,
                Side::Guest,
                test_seat(None, None),
                None,
                pipe_name().unwrap(),
                true,
                false,
            )
            .is_none(),
            "unauthenticated guest must not evict an empty slot with a pinned identity"
        );
        assert_eq!(pinned_slots.len(), MAX_SLOTS);
        assert!(!pinned_slots.contains_key(&Key::Link(attacker_id)));

        // Unpaired host seats per non-loopback IP prefix are capped at MAX_UNPAIRED_HOSTS_PER_IP.
        let mut host_slots = HashMap::new();
        let prefix = Some(IpPrefix::of("2001:db8:10:20::1".parse().unwrap()));
        for _ in 0..MAX_UNPAIRED_HOSTS_PER_IP {
            let id = rdx_guest::GuestLink::mint().unwrap().id();
            assert!(take_seat(
                &mut host_slots,
                id,
                Side::Host,
                test_seat(prefix, None),
                None,
                pipe_name().unwrap(),
                true,
                false,
            )
            .is_some());
        }
        let ninth_id = rdx_guest::GuestLink::mint().unwrap().id();
        assert!(
            take_seat(
                &mut host_slots,
                ninth_id,
                Side::Host,
                test_seat(prefix, None),
                None,
                pipe_name().unwrap(),
                true,
                false,
            )
            .is_none(),
            "9th unpaired host seat from same prefix must be refused"
        );
        // If a guest is already waiting on `ninth_id`, the host pairs immediately and is allowed.
        assert!(take_seat(
            &mut host_slots,
            ninth_id,
            Side::Guest,
            test_seat(None, None),
            None,
            pipe_name().unwrap(),
            true,
            false,
        )
        .is_some());
        assert!(
            take_seat(
                &mut host_slots,
                ninth_id,
                Side::Host,
                test_seat(prefix, None),
                None,
                pipe_name().unwrap(),
                true,
                false,
            )
            .is_some(),
            "host pairing with an already-waiting guest must not be blocked by unpaired cap"
        );
    }

    /// `query_side` rejects duplicate `side=` query parameters and `parse_request` rejects bare
    /// CR or LF inside the header block.
    #[test]
    fn parser_rejects_duplicate_side_and_bare_cr_or_lf() {
        assert!(matches!(
            query_side(Some("side=guest&side=host")),
            SideQuery::Bad
        ));
        assert!(matches!(
            query_side(Some("side=host&side=host")),
            SideQuery::Bad
        ));
        assert!(matches!(
            query_side(Some("a=1&side=guest&b=2")),
            SideQuery::Guest
        ));

        assert!(parse_request(b"GET / HTTP/1.1\r\nHost: x\nEvil: 1\r\n\r\n", None).is_none());
        assert!(parse_request(b"GET / HTTP/1.1\r\nHost: x\rEvil: 1\r\n\r\n", None).is_none());
        assert!(parse_request(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n", None).is_some());
    }

    /// Transient `TcpListener::accept` errors retry immediately (`ECONNABORTED`/`ECONNRESET`/
    /// `EPROTO`) or after backoff (`EMFILE`/`ENFILE`/`ENOBUFS`/`ENOMEM`), while fatal listener
    /// errors (`EBADF`) stop the accept loop so the daemon exits non-zero.
    #[test]
    fn accept_error_classification_retries_transient_and_breaks_on_fatal() {
        use std::io::{Error, ErrorKind};

        for kind in [
            ErrorKind::ConnectionAborted,
            ErrorKind::ConnectionReset,
            ErrorKind::ConnectionRefused,
            ErrorKind::Interrupted,
        ] {
            assert_eq!(
                classify_accept_error(&Error::from(kind)),
                AcceptError::RetryNow
            );
        }
        for kind in [ErrorKind::OutOfMemory, ErrorKind::WouldBlock] {
            assert_eq!(
                classify_accept_error(&Error::from(kind)),
                AcceptError::Backoff
            );
        }
        #[cfg(unix)]
        {
            assert_eq!(
                classify_accept_error(&Error::from_raw_os_error(libc::EPROTO)),
                AcceptError::RetryNow
            );
            for code in [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM] {
                assert_eq!(
                    classify_accept_error(&Error::from_raw_os_error(code)),
                    AcceptError::Backoff,
                    "errno {code}"
                );
            }
            assert_eq!(
                classify_accept_error(&Error::from_raw_os_error(libc::EBADF)),
                AcceptError::Fatal
            );
        }
    }

    #[test]
    fn etag_and_if_none_match_matching() {
        let req = parse_request(
            b"GET /v/abcd1234/guest.js HTTP/1.1\r\nHost: example.com\r\nAccept-Encoding: gzip\r\nIf-None-Match: \"abcd1234-gz\"\r\n\r\n",
            None,
        )
        .expect("valid request");
        assert_eq!(req.if_none_match, Some("\"abcd1234-gz\""));
        assert!(etag_matches("\"abcd1234-gz\"", "\"abcd1234-gz\""));
        assert!(etag_matches("W/\"abcd1234-gz\"", "\"abcd1234-gz\""));
        assert!(etag_matches(
            "\"other\", \"abcd1234-gz\"",
            "\"abcd1234-gz\""
        ));
        assert!(etag_matches("*", "\"abcd1234-gz\""));
        assert!(!etag_matches("\"abcd1234-id\"", "\"abcd1234-gz\""));
    }

    #[test]
    fn transport_worker_script_is_registered_gzipped_and_policy_scoped() {
        let site = Site::load(None, None, None, None).expect("site load");
        let asset = site
            .files
            .get("transport-worker.js")
            .expect("transport-worker.js registered");
        assert_eq!(asset.content_type, JAVASCRIPT);
        assert_eq!(
            asset.body,
            include_str!("../page/transport-worker.js").as_bytes()
        );
        assert!(asset.gzip.is_some());
        let policy = policy_for_asset(&site, "transport-worker.js");
        assert_eq!(policy, PASSWORD_WORKER_POLICY);
        assert!(policy.contains("'wasm-unsafe-eval'"));
        assert!(policy.contains("worker-src 'none'"));
        assert!(policy.contains("connect-src 'self'"));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AcceptError {
    RetryNow,
    Backoff,
    Fatal,
}

/// Classifies `TcpListener::accept` errors so transient peer/resource faults never permanently
/// kill the public relay accept loop, while fatal listener errors exit so the daemon can fail.
fn classify_accept_error(err: &std::io::Error) -> AcceptError {
    use std::io::ErrorKind;
    match err.kind() {
        ErrorKind::ConnectionAborted
        | ErrorKind::ConnectionReset
        | ErrorKind::ConnectionRefused
        | ErrorKind::Interrupted => return AcceptError::RetryNow,
        ErrorKind::OutOfMemory | ErrorKind::WouldBlock => return AcceptError::Backoff,
        _ => {}
    }
    #[cfg(target_os = "linux")]
    if let Some(code) = err.raw_os_error() {
        match code {
            71 => return AcceptError::RetryNow,                // EPROTO
            12 | 23 | 24 | 105 => return AcceptError::Backoff, // ENOMEM, ENFILE, EMFILE, ENOBUFS
            _ => {}
        }
    }
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    if let Some(code) = err.raw_os_error() {
        match code {
            100 => return AcceptError::RetryNow,              // EPROTO
            12 | 23 | 24 | 55 => return AcceptError::Backoff, // ENOMEM, ENFILE, EMFILE, ENOBUFS
            _ => {}
        }
    }
    #[cfg(windows)]
    if matches!(err.raw_os_error(), Some(10024 | 10055)) {
        return AcceptError::Backoff; // WSAEMFILE, WSAENOBUFS
    }
    AcceptError::Fatal
}
