//! A guest link's datagram lane at the splice (§10 and §11.2 of
//! `docs/superpowers/specs/2026-11-18-guest-datagram-lane-design.md`): the `lane-offer` to a
//! lane-capable host seat, the host's lane (`/g/<id>?side=lane`), a page's `carrier?` and its
//! answer, and what moves between the lane and the page's carrier (`carrier`).
//!
//! Everything is bound to one pipe and lives in its [`Lanes`]: nothing is offered, attached,
//! handed or accepted unless the pairing is allowed, checked again at each step, and
//! `Slot::retire` stops it all with the pipe. The splice reads inside no datagram: one lane
//! message is one datagram to the page, and one datagram from the page one lane message. A
//! datagram is counted with the pipe's bytes once, as it is handed on; one the splice drops
//! (no peer, the ceiling, a full queue) is not. No relay text message is forwarded or counted.
//!
//! On a splice with no WebTransport endpoint nothing here is reached but the `no-carrier` that
//! answers a page's ask.

use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use rdx_guest::LinkId;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    sync::{
        mpsc::{self, error::TrySendError},
        watch, Notify,
    },
    time::{sleep_until, Instant},
};
use tokio_tungstenite::{
    tungstenite::{protocol::WebSocketConfig, Message},
    WebSocketStream,
};

use super::{
    carrier::{CarrierLink, CarrierSeat, TokenKey},
    pipe_name, upgrade, write_status, Carriers, ClaimHeader, Handing, Hub, Key, LaneHeader,
    Metering, Out, PipeCounts, ProofHeader, Request, RouteTicketHeader, SeatHeader, SeatId, Slot,
    TicketHeader, WebGrantHeader, Write, QUEUE,
};
#[cfg(feature = "webtransport")]
use crate::lane::HostCarrierOffer;
use crate::lane::{
    AttachToken, CarrierOffer, LaneProof, Nonce, RelayText, ASKS_PER_SEAT, LANE_WAIT, MAX_DATAGRAM,
    NONCE_LIFE, OFFERS_PER_PIPE,
};

/// RELAY_CEILING: 200 Mbit/s of lane messages to the carrier per pipe, from a bucket of 1 MiB.
pub(super) const RELAY_CEILING: u64 = 200_000_000 / 8;
pub(super) const CEILING_BUCKET: u64 = 1 << 20;
/// Minimum per-datagram wire overhead charged against [`RELAY_CEILING`] (IP+UDP+QUIC+WT headers)
/// so tiny datagrams cannot bypass bandwidth metering without altering payload billing totals.
const DATAGRAM_OVERHEAD: u64 = 48;
const MIN_DATAGRAM_CHARGE: u64 = 64;
/// Maximum host-lane datagrams per second per pipe (burst = 25,000) so tiny datagram floods are
/// dropped before contending on `hub.slots` or UDP transmit.
pub(super) const HOST_LANE_PPS: u64 = 25_000;

/// What the lane knows of a seat.
#[derive(Default)]
pub(super) struct SeatLane {
    /// A host seat that sent exactly one `x-rdx-lane: 1`.
    pub(super) is_capable: bool,
    /// A guest seat's asks for a carrier so far, and whether one waits for its answer.
    asks: u8,
    is_asking: bool,
}

impl SeatLane {
    pub(super) fn new(is_capable: bool) -> Self {
        Self {
            is_capable,
            ..Self::default()
        }
    }
}

/// Per-pipe datagram forwarding handle shared by the pipe's carrier and host lane tasks so
/// datagrams never contend on the global `hub.slots` mutex.
pub(super) struct DatagramRoute {
    pub(super) counts: Arc<PipeCounts>,
    stopped: AtomicBool,
    carrier: Mutex<Option<(SeatId, CarrierLink)>>,
    lane: Mutex<Option<(SeatId, LaneTransport)>>,
}

impl DatagramRoute {
    fn new(counts: Arc<PipeCounts>) -> Self {
        Self {
            counts,
            stopped: AtomicBool::new(false),
            carrier: Mutex::new(None),
            lane: Mutex::new(None),
        }
    }

    #[cfg(feature = "webtransport")]
    pub(super) fn set_carrier(&self, id: SeatId, link: CarrierLink) {
        *self.carrier.lock().expect("datagram route carrier") = Some((id, link));
    }

    #[cfg(feature = "webtransport")]
    pub(super) fn clear_carrier(&self, id: SeatId) {
        let mut slot = self.carrier.lock().expect("datagram route carrier");
        if slot.as_ref().is_some_and(|(own, _)| *own == id) {
            *slot = None;
        }
    }

    pub(super) fn set_lane(&self, id: SeatId, transport: LaneTransport) {
        *self.lane.lock().expect("datagram route lane") = Some((id, transport));
    }

    pub(super) fn clear_lane(&self, id: SeatId) {
        let mut slot = self.lane.lock().expect("datagram route lane");
        if slot.as_ref().is_some_and(|(own, _)| *own == id) {
            *slot = None;
        }
    }

    pub(super) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        *self.carrier.lock().expect("datagram route carrier") = None;
        *self.lane.lock().expect("datagram route lane") = None;
    }

    pub(super) fn active_carrier(
        &self,
        lane_id: SeatId,
        meter: Option<&Metering>,
    ) -> Option<(CarrierLink, Handing)> {
        if self.stopped.load(Ordering::Acquire) {
            return None;
        }
        let lane_matches = self
            .lane
            .lock()
            .expect("datagram route lane")
            .as_ref()
            .is_some_and(|(own, _)| *own == lane_id);
        if !lane_matches {
            return None;
        }
        let link = self
            .carrier
            .lock()
            .expect("datagram route carrier")
            .as_ref()
            .map(|(_, link)| link.clone())?;
        let handing = Handing::try_start(&self.counts, meter)?;
        Some((link, handing))
    }

    #[cfg(feature = "webtransport")]
    pub(super) fn active_lane(
        &self,
        carrier_id: SeatId,
        meter: Option<&Metering>,
    ) -> Option<(LaneTransport, Handing)> {
        if self.stopped.load(Ordering::Acquire) {
            return None;
        }
        let carrier_matches = self
            .carrier
            .lock()
            .expect("datagram route carrier")
            .as_ref()
            .is_some_and(|(own, _)| *own == carrier_id);
        if !carrier_matches {
            return None;
        }
        let transport = self
            .lane
            .lock()
            .expect("datagram route lane")
            .as_ref()
            .map(|(_, transport)| transport.clone())?;
        let handing = Handing::try_start(&self.counts, meter)?;
        Some((transport, handing))
    }
}

/// A pipe's lane and carrier, and what is outstanding for them.
pub(super) struct Lanes {
    offers: u8,
    /// The outstanding `lane-offer`'s nonce, and when it was offered.
    pub(super) nonce: Option<(Nonce, Instant)>,
    /// The companion `/h/<token>` minted with the outstanding `lane-offer`, forgotten if the host
    /// attaches over the WS fallback lane instead of QUIC.
    pub(super) host_token: Option<TokenKey>,
    pub(super) lane: Option<LaneSeat>,
    pub(super) carrier: Option<CarrierSeat>,
    /// Per-pipe lock-free forwarding handle updated on attach/detach/stop.
    pub(super) route: Arc<DatagramRoute>,
    /// The tokens handed to this pipe's page or host, which the endpoint forgets as the lanes stop
    /// or go.
    handed: HandedTokens,
    /// Told whenever a lane attaches or the pipe's lanes stop, for the asks waiting on it.
    pub(super) attached: watch::Sender<()>,
    pub(super) is_stopped: bool,
}

impl Default for Lanes {
    fn default() -> Self {
        Self::new(Arc::default())
    }
}

impl Lanes {
    pub(super) fn new(counts: Arc<PipeCounts>) -> Self {
        Self {
            offers: 0,
            nonce: None,
            host_token: None,
            lane: None,
            carrier: None,
            route: Arc::new(DatagramRoute::new(counts)),
            handed: HandedTokens::default(),
            attached: watch::channel(()).0,
            is_stopped: false,
        }
    }

    /// Signals the carrier, then the lane, to stop, waiting on neither; nothing more is offered,
    /// attached, handed or accepted for this pipe.
    pub(super) fn stop(&mut self) {
        self.is_stopped = true;
        self.nonce = None;
        self.host_token = None;
        self.route.stop();
        self.handed.forget();
        if let Some(carrier) = self.carrier.take() {
            carrier.stop();
        }
        if let Some(lane) = self.lane.take() {
            lane.stop();
        }
        self.attached.send_replace(());
    }

    /// Forgets the companion `/h/<token>` minted with the outstanding `lane-offer`.
    pub(super) fn forget_host_token(&mut self) {
        if let Some(token_key) = self.host_token.take() {
            if let Some(index) = &self.handed.index {
                index.forget(&[token_key]);
            }
        }
    }

    /// A token for this pipe's page, kept in `carriers`' index until it is used, too old, or
    /// these lanes stop or go.
    pub(super) fn hand_token(
        &mut self,
        carriers: &Arc<Carriers>,
        key: Key,
        pipe: [u8; 16],
        now: Instant,
    ) -> Option<AttachToken> {
        let (token, token_key) = carriers.mint(key, pipe, now)?;
        self.handed.keys.push(token_key);
        self.handed.index = Some(Arc::clone(carriers));
        Some(token)
    }

    /// A single-use QUIC attach token for this pipe's host lane, forgotten with the pipe.
    #[cfg(feature = "webtransport")]
    pub(super) fn hand_host_token(
        &mut self,
        carriers: &Arc<Carriers>,
        key: Key,
        pipe: [u8; 16],
        now: Instant,
    ) -> Option<AttachToken> {
        let (token, token_key) = carriers.mint_host(key, pipe, now)?;
        self.handed.keys.push(token_key);
        self.handed.index = Some(Arc::clone(carriers));
        self.host_token = Some(token_key);
        Some(token)
    }

    /// A reflexive UDP probe token for this pipe, forgotten with the pipe.
    #[cfg(feature = "webtransport")]
    pub(super) fn hand_probe_token(
        &mut self,
        carriers: &Arc<Carriers>,
        key: Key,
        pipe: [u8; 16],
        now: Instant,
    ) -> Option<AttachToken> {
        let (token, token_key) =
            carriers.mint_probe(key, pipe, Arc::clone(&self.handed.alive), now)?;
        self.handed.keys.push(token_key);
        self.handed.index = Some(Arc::clone(carriers));
        Some(token)
    }
}

/// The keys of the tokens a pipe's page or host was handed, in the endpoint's index. A used or old
/// one may already be gone from the index; forgetting it again does nothing.
struct HandedTokens {
    keys: Vec<TokenKey>,
    index: Option<Arc<Carriers>>,
    /// Shared with probe tokens so `claim_probe` checks pipe liveness without locking `hub.slots`.
    alive: Arc<AtomicBool>,
}

impl Default for HandedTokens {
    fn default() -> Self {
        Self {
            keys: Vec::new(),
            index: None,
            alive: Arc::new(AtomicBool::new(true)),
        }
    }
}

impl HandedTokens {
    fn forget(&mut self) {
        self.alive.store(false, Ordering::Release);
        if let Some(index) = &self.index {
            index.forget(&self.keys);
        }
        self.keys.clear();
    }
}

/// A pairing that goes without its lanes stopped first takes its tokens with it.
impl Drop for HandedTokens {
    fn drop(&mut self) {
        self.forget();
    }
}

/// How the host's datagram lane reaches the splice: TCP/WS (`/g/<id>?side=lane`) or direct
/// QUIC/WebTransport (`/h/<token>`).
#[derive(Clone)]
pub(super) enum LaneTransport {
    Ws(Arc<ToLane>),
    #[cfg(feature = "webtransport")]
    Quic(Arc<web_transport_quinn::Session>),
}

/// The host's lane attached to a pipe.
pub(super) struct LaneSeat {
    pub(super) id: SeatId,
    stop: watch::Sender<bool>,
    pub(super) transport: LaneTransport,
}

impl LaneSeat {
    pub(super) fn ws(id: SeatId, stop: watch::Sender<bool>, queue: Arc<ToLane>) -> Self {
        Self {
            id,
            stop,
            transport: LaneTransport::Ws(queue),
        }
    }

    #[cfg(feature = "webtransport")]
    pub(super) fn quic(
        id: SeatId,
        stop: watch::Sender<bool>,
        session: Arc<web_transport_quinn::Session>,
    ) -> Self {
        Self {
            id,
            stop,
            transport: LaneTransport::Quic(session),
        }
    }

    /// Signals the lane to close without waiting, dropping any queued WS datagrams uncounted.
    pub(super) fn stop(&self) {
        self.clear_queue();
        let _ = self.stop.send(true);
    }

    fn clear_queue(&self) {
        match &self.transport {
            LaneTransport::Ws(queue) => queue.clear(),
            #[cfg(feature = "webtransport")]
            LaneTransport::Quic(_) => {}
        }
    }
}

/// The page's datagrams waiting for the lane's writer, each with its count started.
#[derive(Default)]
pub(super) struct ToLane {
    pub(super) items: Mutex<VecDeque<(Bytes, Handing)>>,
    pub(super) ready: Notify,
}

impl ToLane {
    fn pop(&self) -> Option<(Bytes, Handing)> {
        self.items.lock().expect("lane queue").pop_front()
    }

    /// Drops what waits, uncounted.
    fn clear(&self) {
        self.items.lock().expect("lane queue").clear();
    }
}

/// A text message for a seat, handed to its writer behind what it already holds.
pub(super) struct Offer {
    tx: mpsc::Sender<Out>,
    stop: watch::Receiver<bool>,
    text: String,
}

impl Offer {
    /// Hands the text to the seat's writer; with its queue full, a task waits for room, unless
    /// the seat stops first.
    pub(super) fn deliver(self) {
        let Self { tx, mut stop, text } = self;
        if let Err(TrySendError::Full(out)) = tx.try_send(Out::Text(text)) {
            tokio::spawn(async move {
                tokio::select! {
                    biased;
                    _ = stop.wait_for(|stopped| *stopped) => {}
                    _ = tx.send(out) => {}
                }
            });
        }
    }
}

/// Whether `host` may open or hold a datagram lane for `key`: it sent `x-rdx-lane: 1`, has not
/// stopped, and — for a guest link — holds a verified relay claim identity. Web Connect standbys
/// authenticate with their signed seat ticket rather than a relay claim.
pub(super) fn host_lane_ok(key: Key, host: &super::Seat) -> bool {
    let identity_ok = match key {
        Key::Link(_) => host.identity.is_some(),
        Key::Web(_) => true,
    };
    host.lane.is_capable && identity_ok && !*host.stop.borrow()
}

/// The `lane-offer` for `slot`'s pipe, once its pairing is allowed, to a lane-capable host seat
/// (with a claim identity for guest links), on a splice with an endpoint: at most
/// [`OFFERS_PER_PIPE`] a pipe, and again only once a lane that attached has closed. Its nonce
/// replaces any before it.
pub(super) fn offer(hub: &Hub, key: Key, slot: &mut Slot, now: Instant) -> Option<Offer> {
    let carriers = hub.carriers.as_ref()?;
    let host = slot.host.as_ref()?;
    if !host_lane_ok(key, host) {
        return None;
    }
    let pairing = slot.pairing.as_mut().filter(|pairing| pairing.allowed)?;
    let pipe = pairing.pipe;
    let lanes = &mut pairing.lanes;
    if lanes.is_stopped
        || lanes.lane.is_some()
        || lanes.nonce.is_some()
        || lanes.offers >= OFFERS_PER_PIPE
    {
        return None;
    }
    let nonce = Nonce::random()?;
    #[cfg(feature = "webtransport")]
    let quic = lanes
        .hand_host_token(carriers, key, pipe, now)
        .map(|token| HostCarrierOffer {
            url: carriers.host_carrier_url(),
            token,
            cert_sha256: carriers.cert_sha256(),
        });
    #[cfg(not(feature = "webtransport"))]
    let quic = {
        let _ = (carriers, key, pipe);
        None
    };
    let text = RelayText::LaneOffer {
        nonce: nonce.clone(),
        max: MAX_DATAGRAM as u16,
        quic,
    }
    .text();
    lanes.offers += 1;
    lanes.nonce = Some((nonce, now));
    Some(Offer {
        tx: host.tx.clone(),
        stop: host.stop.subscribe(),
        text,
    })
}

/// One lane message is at most one datagram; a longer one closes the lane.
fn lane_limits() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_DATAGRAM))
        .max_frame_size(Some(MAX_DATAGRAM))
}

/// What a lane's request carried: its proof, when it is an upgrade with exactly one proof and
/// none of a seat's headers (`x-rdx-relay-claim`, `x-rdx-ticket`, `x-rdx-web-seat`,
/// `x-rdx-lane`, `x-rdx-route-ticket`).
pub(super) struct LaneAsk(Option<LaneProof>);

impl LaneAsk {
    pub(super) fn of(request: Request<'_>) -> Self {
        let is_plain = matches!(request.ticket, TicketHeader::Absent)
            && matches!(request.claim, ClaimHeader::Absent)
            && matches!(request.seat, SeatHeader::Absent)
            && matches!(request.web_grant, WebGrantHeader::Absent)
            && request.lane_header == LaneHeader::Absent
            && matches!(request.route_ticket, RouteTicketHeader::Absent);
        match (request.upgrade, is_plain, request.proof) {
            (true, true, ProofHeader::One(proof)) => Self(Some(proof)),
            _ => Self(None),
        }
    }
}

/// `/g/<id>?side=lane`, on a splice with an endpoint: refused before the upgrade unless it is
/// well formed (400), and unless every check of [`admit`] passes (403).
pub(super) async fn lane(
    stream: TcpStream,
    buf: Vec<u8>,
    policy: &str,
    hub: Arc<Hub>,
    id: LinkId,
    asked: LaneAsk,
) -> std::io::Result<()> {
    let LaneAsk(Some(proof)) = asked else {
        return write_status(stream, policy, 400, "Bad Request", &[]).await;
    };
    let Some(admitted) = admit(&hub, id, &proof, Instant::now()) else {
        return write_status(stream, policy, 403, "Forbidden", &[]).await;
    };
    let socket = match upgrade(stream, buf, lane_limits()).await {
        Ok(socket) => socket,
        Err(error) => {
            if let Some(offer) = closed(&hub, Key::Link(id), admitted.pipe, admitted.lane) {
                offer.deliver();
            }
            return Err(error);
        }
    };
    run_lane(hub, id, admitted, socket).await;
    Ok(())
}

/// A lane bound to its pipe.
struct Admitted {
    pipe: [u8; 16],
    lane: SeatId,
    stop: watch::Receiver<bool>,
    queue: Arc<ToLane>,
    route: Arc<DatagramRoute>,
}

/// What the checks found for a proof.
#[derive(PartialEq, Eq)]
struct Checked {
    public_key: [u8; 32],
    nonce: Nonce,
    pipe: [u8; 16],
}

/// The lane `proof` asks for, in §10.3's order: the slot holds a pinned identity, its host seat
/// was dialled with the proof's generation and sent `x-rdx-lane: 1`, the pipe is paired and
/// allowed, no lane is attached, the offer's nonce is outstanding and younger than
/// [`NONCE_LIFE`], and the signature verifies strictly against the pinned key. Then, and only
/// then, the nonce is spent and the lane bound to the pipe; a failed check spends nothing. The
/// signature is checked with the splice's lock let go, and everything else again under it.
fn admit(hub: &Hub, id: LinkId, proof: &LaneProof, now: Instant) -> Option<Admitted> {
    let checked = {
        let slots = hub.slots.lock().expect("splice slots");
        check(slots.get(&Key::Link(id))?, proof, now)?
    };
    if !proof.verify(id, &checked.public_key, &checked.nonce) {
        return None;
    }
    let mut slots = hub.slots.lock().expect("splice slots");
    let slot = slots.get_mut(&Key::Link(id))?;
    if check(slot, proof, now)? != checked {
        return None;
    }
    let lane = SeatId(pipe_name()?);
    let pairing = slot.pairing.as_mut()?;
    let (stop, stopped) = watch::channel(false);
    let queue = Arc::new(ToLane::default());
    pairing.lanes.nonce = None;
    pairing.lanes.forget_host_token();
    pairing
        .lanes
        .route
        .set_lane(lane, LaneTransport::Ws(Arc::clone(&queue)));
    pairing.lanes.lane = Some(LaneSeat::ws(lane, stop, Arc::clone(&queue)));
    let route = Arc::clone(&pairing.lanes.route);
    pairing.lanes.attached.send_replace(());
    Some(Admitted {
        pipe: checked.pipe,
        lane,
        stop: stopped,
        queue,
        route,
    })
}

fn check(slot: &Slot, proof: &LaneProof, now: Instant) -> Option<Checked> {
    let pinned = slot.identity?;
    let host = slot.host.as_ref().filter(|host| !*host.stop.borrow())?;
    let seated = host.identity?;
    if seated.generation != proof.generation() || seated.public_key != pinned.public_key {
        return None;
    }
    if !host.lane.is_capable {
        return None;
    }
    let pairing = slot.pairing.as_ref().filter(|pairing| pairing.allowed)?;
    let lanes = &pairing.lanes;
    if lanes.is_stopped || lanes.lane.is_some() {
        return None;
    }
    let (nonce, offered) = lanes.nonce.as_ref()?;
    if now.saturating_duration_since(*offered) >= NONCE_LIFE {
        return None;
    }
    Some(Checked {
        public_key: pinned.public_key,
        nonce: nonce.clone(),
        pipe: pairing.pipe,
    })
}

/// Carries the lane until it closes or is stopped: each binary message to the pipe's carrier as
/// one datagram, and the page's datagrams back from its queue. Text messages on the lane are
/// ignored.
async fn run_lane<S>(hub: Arc<Hub>, id: LinkId, admitted: Admitted, socket: WebSocketStream<S>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let Admitted {
        pipe,
        lane,
        mut stop,
        queue,
        route,
    } = admitted;
    let (write, mut read) = socket.split();
    let writer = tokio::spawn(write_lane(write, queue, stop.clone(), Arc::clone(&hub)));
    let now = Instant::now();
    let mut ceiling = Bucket::new(CEILING_BUCKET, RELAY_CEILING, now);
    let mut pps = Bucket::new(HOST_LANE_PPS, HOST_LANE_PPS, now);
    loop {
        tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => break,
            incoming = read.next() => match incoming {
                Some(Ok(Message::Binary(bytes))) => {
                    if !bytes.is_empty() && pps.take(1, Instant::now()) {
                        to_carrier(&hub, &route, lane, bytes, &mut ceiling);
                    }
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
        }
    }
    writer.abort();
    let _ = writer.await;
    let offer = closed(&hub, Key::Link(id), pipe, lane);
    // Aborting `writer` drops any in-flight `pending` `Handing`s without calling `finish`; wake
    // the meter once they have decremented `sending` if the pipe closed meanwhile.
    if let (true, Some(meter)) = (route.counts.is_closed(), &hub.meter) {
        meter.wake();
    }
    if let Some(offer) = offer {
        offer.deliver();
    }
}

/// Writes the page's datagrams to the lane in batched `feed` + single `flush` bursts, counting each
/// datagram once flushed.
async fn write_lane<S>(
    mut write: Write<S>,
    queue: Arc<ToLane>,
    mut stop: watch::Receiver<bool>,
    hub: Arc<Hub>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut pending: Vec<(u64, Handing)> = Vec::with_capacity(QUEUE);
    loop {
        while let Some((datagram, handing)) = queue.pop() {
            pending.clear();
            let length = datagram.len() as u64;
            let mut ok = tokio::select! {
                biased;
                _ = stop.wait_for(|stopped| *stopped) => false,
                fed = write.feed(Message::Binary(datagram)) => fed.is_ok(),
            };
            if ok {
                pending.push((length, handing));
                while pending.len() < QUEUE {
                    let Some((more, more_handing)) = queue.pop() else {
                        break;
                    };
                    let more_len = more.len() as u64;
                    ok = tokio::select! {
                        biased;
                        _ = stop.wait_for(|stopped| *stopped) => false,
                        fed = write.feed(Message::Binary(more)) => fed.is_ok(),
                    };
                    if ok {
                        pending.push((more_len, more_handing));
                    } else {
                        more_handing.finish(None, hub.meter.as_deref());
                        break;
                    }
                }
                if ok {
                    ok = tokio::select! {
                        biased;
                        _ = stop.wait_for(|stopped| *stopped) => false,
                        flushed = write.flush() => flushed.is_ok(),
                    };
                }
            } else {
                handing.finish(None, hub.meter.as_deref());
            }
            for (len, item_handing) in pending.drain(..) {
                item_handing.finish(ok.then_some(len), hub.meter.as_deref());
            }
            if !ok {
                return;
            }
        }
        tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => return,
            () = queue.ready.notified() => {}
        }
    }
}

/// Hands one lane message to the pipe's carrier via its per-pipe [`DatagramRoute`] (zero global
/// `hub.slots` locking), if one is bound and the ceiling has room, and counts it once handed.
pub(super) fn to_carrier(
    hub: &Hub,
    route: &DatagramRoute,
    lane: SeatId,
    datagram: Bytes,
    ceiling: &mut Bucket,
) {
    if datagram.is_empty() {
        return;
    }
    let Some((link, handing)) = route.active_carrier(lane, hub.meter.as_deref()) else {
        return;
    };
    let length = datagram.len() as u64;
    let is_sent = charge_ceiling(ceiling, length, Instant::now()) && link.send(datagram);
    handing.finish(is_sent.then_some(length), hub.meter.as_deref());
}

/// Charges `ceiling` for one datagram including its minimum wire-header overhead.
fn charge_ceiling(ceiling: &mut Bucket, payload_len: u64, now: Instant) -> bool {
    let charge = payload_len
        .saturating_add(DATAGRAM_OVERHEAD)
        .max(MIN_DATAGRAM_CHARGE);
    ceiling.take(charge, now)
}

/// The lane `lane` of `pipe` closed: it is let go, and while the pipe lives another lane is
/// offered.
pub(super) fn closed(hub: &Hub, key: Key, pipe: [u8; 16], lane: SeatId) -> Option<Offer> {
    let mut slots = hub.slots.lock().expect("splice slots");
    let slot = slots.get_mut(&key)?;
    let pairing = slot
        .pairing
        .as_mut()
        .filter(|pairing| pairing.pipe == pipe)?;
    if pairing.lanes.lane.as_ref().is_none_or(|own| own.id != lane) {
        return None;
    }
    pairing.lanes.route.clear_lane(lane);
    if let Some(own) = pairing.lanes.lane.take() {
        own.clear_queue();
    }
    offer(hub, key, slot, Instant::now())
}

/// A seat sent `text`: a guest's `carrier?` is answered, and either seat's `probe?`
/// is answered with a reflexive UDP probe target & token (or `no-probe`), each rate-limited by
/// [`ASKS_PER_SEAT`] in the seat's life; any other text is ignored.
pub(super) fn asked(hub: &Arc<Hub>, key: Key, side: super::Side, seat_id: SeatId, text: &str) {
    match (RelayText::parse(text), side) {
        (Some(RelayText::CarrierAsk), super::Side::Guest) => {
            {
                let mut slots = hub.slots.lock().expect("splice slots");
                let Some(guest) = slots
                    .get_mut(&key)
                    .and_then(|slot| slot.guest.as_mut())
                    .filter(|guest| guest.id == seat_id)
                else {
                    return;
                };
                if guest.lane.is_asking || guest.lane.asks >= ASKS_PER_SEAT {
                    return;
                }
                guest.lane.asks += 1;
                guest.lane.is_asking = true;
            }
            let deadline = Instant::now() + LANE_WAIT;
            tokio::spawn(answer(Arc::clone(hub), key, seat_id, deadline));
        }
        (Some(RelayText::ProbeAsk), side) => {
            if let Some(reply) = answer_probe(hub, key, side, seat_id, Instant::now()) {
                reply.deliver();
            }
        }
        _ => {}
    }
}

/// Answers `probe?` from either seat of a pipe: `probe` with a fresh probe token when the splice
/// has a WebTransport UDP endpoint and the pipe is paired and allowed; `no-probe` carrying the
/// configured `"stun"` endpoint when `carriers` is `None`, the pipe is paired and allowed, and
/// `hub.stun_addr` is configured; else plain `no-probe`.
fn answer_probe(
    hub: &Hub,
    key: Key,
    side: super::Side,
    seat_id: SeatId,
    now: Instant,
) -> Option<Offer> {
    let mut slots = hub.slots.lock().expect("splice slots");
    let slot = slots.get_mut(&key)?;
    let (tx, stop) = {
        let seat = match side {
            super::Side::Host => slot.host.as_mut(),
            super::Side::Guest => slot.guest.as_mut(),
        }
        .filter(|seat| seat.id == seat_id && !*seat.stop.borrow())?;
        if seat.lane.asks >= ASKS_PER_SEAT {
            return None;
        }
        seat.lane.asks += 1;
        (seat.tx.clone(), seat.stop.subscribe())
    };
    let both_seated = slot.host.is_some() && slot.guest.is_some();
    let active_pairing = slot
        .pairing
        .as_mut()
        .filter(|pairing| pairing.allowed && !pairing.lanes.is_stopped);
    let reply = match (both_seated, active_pairing) {
        (true, Some(pairing)) => {
            #[cfg(feature = "webtransport")]
            let offered = hub.carriers.as_ref().map(|carriers| {
                let pipe = pairing.pipe;
                match pairing.lanes.hand_probe_token(carriers, key, pipe, now) {
                    Some(token) => RelayText::Probe {
                        addr: carriers.probe_addr().to_owned(),
                        token,
                    },
                    None => RelayText::NoProbe,
                }
            });
            #[cfg(not(feature = "webtransport"))]
            let offered: Option<RelayText> = {
                let _ = (pairing, now);
                None
            };
            match offered {
                Some(reply) => reply,
                None => match &hub.stun_addr {
                    Some(stun) => RelayText::NoProbeWithStun { stun: stun.clone() },
                    None => RelayText::NoProbe,
                },
            }
        }
        _ => RelayText::NoProbe,
    };
    Some(Offer {
        tx,
        stop,
        text: reply.text(),
    })
}

/// What an ask comes to now.
enum Decision {
    /// The seat is gone or stopping: nobody to answer.
    Abandon,
    Say(Offer),
    /// The pipe may yet get its lane: wait for it, until the deadline.
    Wait(watch::Receiver<()>),
}

async fn answer(hub: Arc<Hub>, key: Key, seat_id: SeatId, deadline: Instant) {
    let said = loop {
        match decide(&hub, key, seat_id, Instant::now(), deadline) {
            Decision::Abandon => break None,
            Decision::Say(said) => break Some(said),
            Decision::Wait(mut attached) => {
                tokio::select! {
                    _ = attached.changed() => {}
                    () = sleep_until(deadline) => {}
                }
            }
        }
    };
    if let Some(Offer { tx, mut stop, text }) = said {
        tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => {}
            _ = tx.send(Out::Text(text)) => {}
        }
    }
    let mut slots = hub.slots.lock().expect("splice slots");
    if let Some(guest) = slots
        .get_mut(&key)
        .and_then(|slot| slot.guest.as_mut())
        .filter(|guest| guest.id == seat_id)
    {
        guest.lane.is_asking = false;
    }
}

/// `carrier` with a fresh token once the pipe is allowed and its host's lane attached;
/// `no-carrier` at once with no endpoint, a host seat without the header or a pipe not allowed,
/// and at `deadline` when no lane attached.
fn decide(hub: &Hub, key: Key, seat_id: SeatId, now: Instant, deadline: Instant) -> Decision {
    let mut slots = hub.slots.lock().expect("splice slots");
    let Some(slot) = slots.get_mut(&key) else {
        return Decision::Abandon;
    };
    let Some(guest) = slot
        .guest
        .as_ref()
        .filter(|guest| guest.id == seat_id && !*guest.stop.borrow())
    else {
        return Decision::Abandon;
    };
    let (tx, stop) = (guest.tx.clone(), guest.stop.subscribe());
    let say = |message: RelayText| {
        Decision::Say(Offer {
            tx,
            stop,
            text: message.text(),
        })
    };
    let has_lane_host = slot
        .host
        .as_ref()
        .is_some_and(|host| host_lane_ok(key, host));
    let (Some(carriers), true, Some(pairing)) = (
        hub.carriers.as_ref(),
        has_lane_host,
        slot.pairing
            .as_mut()
            .filter(|pairing| pairing.allowed && !pairing.lanes.is_stopped),
    ) else {
        return say(RelayText::NoCarrier);
    };
    let pipe = pairing.pipe;
    let lanes = &mut pairing.lanes;
    if lanes.lane.is_some() {
        let Some(token) = lanes.hand_token(carriers, key, pipe, now) else {
            return say(RelayText::NoCarrier);
        };
        return say(RelayText::Carrier(CarrierOffer {
            url: carriers.carrier_url(),
            token,
            max: MAX_DATAGRAM as u16,
            cert_sha256: carriers.cert_sha256(),
        }));
    }
    if now >= deadline {
        return say(RelayText::NoCarrier);
    }
    Decision::Wait(lanes.attached.subscribe())
}

/// A token bucket: at most `capacity` at once, refilled at `per_second`, counted in
/// billionths so that no fraction of a refill is lost between takes.
pub(super) struct Bucket {
    capacity: u128,
    per_second: u128,
    level: u128,
    at: Instant,
}

const NANOS: u128 = 1_000_000_000;

impl Bucket {
    pub(super) fn new(capacity: u64, per_second: u64, now: Instant) -> Self {
        Self {
            capacity: u128::from(capacity) * NANOS,
            per_second: u128::from(per_second),
            level: u128::from(capacity) * NANOS,
            at: now,
        }
    }

    /// Takes `amount` if the bucket holds it.
    pub(super) fn take(&mut self, amount: u64, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.at).as_nanos();
        self.at = now;
        self.level = (self.level + elapsed * self.per_second).min(self.capacity);
        let wanted = u128::from(amount) * NANOS;
        if wanted > self.level {
            return false;
        }
        self.level -= wanted;
        true
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    use ed25519_dalek::Signer;
    use rdx_guest::GuestLink;
    use tokio::time::Duration;

    use super::*;
    use crate::{
        lane::proof_message,
        relay_claim::RelayIdentity,
        splice::{Pairing, Seat},
    };

    /// The bucket refills by the time that passed, keeps what a refill too small to take left
    /// behind, and never holds more than its capacity.
    #[test]
    fn a_bucket_takes_what_it_holds_and_refills_by_the_time_that_passed() {
        let start = Instant::now();
        let mut bucket = Bucket::new(500, 500, start);
        assert!((0..500).all(|_| bucket.take(1, start)));
        assert!(!bucket.take(1, start));
        // A token's worth comes in two halves.
        assert!(!bucket.take(1, start + Duration::from_millis(1)));
        assert!(bucket.take(1, start + Duration::from_millis(2)));
        assert!(!bucket.take(1, start + Duration::from_millis(2)));
        let later = start + Duration::from_secs(60);
        assert!((0..500).all(|_| bucket.take(1, later)));
        assert!(!bucket.take(1, later));
    }

    /// A slot as a seated, lane-capable host with a claim and an allowed pairing leave it, with
    /// a nonce offered at `now`; each case below spoils one thing.
    pub(in crate::splice) struct Fixture {
        pub(in crate::splice) hub: Hub,
        pub(in crate::splice) id: LinkId,
        key: ed25519_dalek::SigningKey,
        nonce: Nonce,
        pub(in crate::splice) now: Instant,
    }

    pub(in crate::splice) fn fixture() -> Fixture {
        fixture_with(None)
    }

    /// The fixture on a splice whose endpoint is `carriers`.
    pub(in crate::splice) fn fixture_with(
        carriers: Option<Arc<super::super::Carriers>>,
    ) -> Fixture {
        let id = GuestLink::mint().unwrap().id();
        let key = ed25519_dalek::SigningKey::from_bytes(&[0x42; 32]);
        let identity = RelayIdentity {
            public_key: key.verifying_key().to_bytes(),
            generation: 2,
        };
        let seat = |identity, is_capable| {
            let (tx, _) = mpsc::channel(8);
            let (stop, _) = watch::channel(false);
            Seat {
                id: SeatId(pipe_name().unwrap()),
                identity,
                tx,
                stop,
                close_code: Arc::default(),
                ip: None,
                host_prefix: None,
                lane: SeatLane::new(is_capable),
                is_route_capable: false,
            }
        };
        let nonce = Nonce::random().unwrap();
        let now = Instant::now();
        let lanes = Lanes {
            nonce: Some((nonce.clone(), now)),
            offers: 1,
            ..Lanes::default()
        };
        let slot = Slot {
            identity: Some(identity),
            host: Some(seat(Some(identity), true)),
            guest: Some(seat(None, false)),
            pairing: Some(Pairing {
                pipe: pipe_name().unwrap(),
                allowed: true,
                counts: Arc::default(),
                lanes,
            }),
            ..Slot::default()
        };
        let hub = Hub {
            slots: Mutex::new(HashMap::from([(Key::Link(id), slot)])),
            meter: None,
            carriers,
            stun_addr: None,
            web: None,
            role: crate::splice::Role::Proxied { handouts: None },
        };
        Fixture {
            hub,
            id,
            key,
            nonce,
            now,
        }
    }

    impl Fixture {
        fn proof(&self, generation: u64) -> LaneProof {
            let message = proof_message(self.id, generation, &self.nonce);
            LaneProof {
                generation,
                signature: self.key.sign(&message).to_bytes(),
            }
        }

        pub(in crate::splice) fn slot(&self, change: impl FnOnce(&mut Slot)) {
            let mut slots = self.hub.slots.lock().unwrap();
            change(slots.get_mut(&Key::Link(self.id)).unwrap());
        }
    }

    /// §10.3's checks each refuse the lane on their own, and none of them spends the nonce: once
    /// the spoiled thing is put back, the same proof is taken. Once taken it is spent.
    #[test]
    fn each_check_of_the_lane_refuses_alone_and_spends_nothing() {
        type Spoil = fn(&mut Slot);
        let cases: [(&str, Spoil, Spoil); 6] = [
            (
                "no pinned identity",
                |slot| slot.identity = None,
                |slot| slot.identity = slot.host.as_ref().unwrap().identity,
            ),
            (
                "a seat that never sent x-rdx-lane",
                |slot| slot.host.as_mut().unwrap().lane.is_capable = false,
                |slot| slot.host.as_mut().unwrap().lane.is_capable = true,
            ),
            (
                "a pipe not allowed",
                |slot| slot.pairing.as_mut().unwrap().allowed = false,
                |slot| slot.pairing.as_mut().unwrap().allowed = true,
            ),
            (
                "a stopped host seat",
                |slot| {
                    slot.host.as_ref().unwrap().stop.send_replace(true);
                },
                |slot| {
                    slot.host.as_ref().unwrap().stop.send_replace(false);
                },
            ),
            (
                "the pipe's lanes stopped",
                |slot| slot.pairing.as_mut().unwrap().lanes.is_stopped = true,
                |slot| slot.pairing.as_mut().unwrap().lanes.is_stopped = false,
            ),
            (
                "another host's key pinned",
                |slot| slot.identity.as_mut().unwrap().public_key = [9; 32],
                |slot| slot.identity = slot.host.as_ref().unwrap().identity,
            ),
        ];
        let fixture = fixture();
        let proof = fixture.proof(2);
        for (name, spoil, mend) in cases {
            fixture.slot(spoil);
            assert!(
                admit(&fixture.hub, fixture.id, &proof, fixture.now).is_none(),
                "{name}"
            );
            fixture.slot(mend);
        }
        assert!(admit(&fixture.hub, fixture.id, &fixture.proof(3), fixture.now).is_none());
        let stale = fixture.now + NONCE_LIFE;
        assert!(admit(&fixture.hub, fixture.id, &proof, stale).is_none());
        let mut forged = fixture.proof(2);
        forged.signature[0] ^= 1;
        assert!(admit(&fixture.hub, fixture.id, &forged, fixture.now).is_none());

        let just_in_time = fixture.now + NONCE_LIFE - Duration::from_millis(1);
        assert!(admit(&fixture.hub, fixture.id, &proof, just_in_time).is_some());
        assert!(admit(&fixture.hub, fixture.id, &proof, just_in_time).is_none());
    }

    /// A lane is offered only on a splice with an endpoint, to a pipe billing allowed whose
    /// lanes still run, held by a lane-capable host seat with a claim, and with none attached or
    /// outstanding; at most three times a pipe. Each condition refuses alone.
    #[cfg(feature = "webtransport")]
    #[tokio::test]
    async fn a_lane_is_offered_only_where_every_condition_holds() {
        use super::super::carrier::{open, WebTransport};
        type Spoil = fn(&mut Slot);
        let any = std::net::SocketAddr::from(([127, 0, 0, 1], 0));
        let config = WebTransport::self_signed_rig(any, "https://localhost:4433").unwrap();
        let (carriers, _endpoint) = open(config).unwrap();
        let unserved = fixture();
        unserved.slot(|slot| slot.pairing.as_mut().unwrap().lanes.nonce = None);
        let offered = |fixture: &Fixture| {
            let mut slots = fixture.hub.slots.lock().unwrap();
            let slot = slots.get_mut(&Key::Link(fixture.id)).unwrap();
            offer(&fixture.hub, Key::Link(fixture.id), slot, fixture.now).is_some()
        };
        assert!(!offered(&unserved), "a splice without an endpoint");

        let fixture = fixture_with(Some(Arc::new(carriers)));
        fixture.slot(|slot| slot.pairing.as_mut().unwrap().lanes.nonce = None);
        let cases: [(&str, Spoil, Spoil); 6] = [
            (
                "a pipe not allowed",
                |slot| slot.pairing.as_mut().unwrap().allowed = false,
                |slot| slot.pairing.as_mut().unwrap().allowed = true,
            ),
            (
                "a seat that never sent x-rdx-lane",
                |slot| slot.host.as_mut().unwrap().lane.is_capable = false,
                |slot| slot.host.as_mut().unwrap().lane.is_capable = true,
            ),
            (
                "a seat without a claim",
                |slot| slot.host.as_mut().unwrap().identity = None,
                |slot| slot.host.as_mut().unwrap().identity = slot.identity,
            ),
            (
                "a stopped host seat",
                |slot| {
                    slot.host.as_ref().unwrap().stop.send_replace(true);
                },
                |slot| {
                    slot.host.as_ref().unwrap().stop.send_replace(false);
                },
            ),
            (
                "the pipe's lanes stopped",
                |slot| slot.pairing.as_mut().unwrap().lanes.is_stopped = true,
                |slot| slot.pairing.as_mut().unwrap().lanes.is_stopped = false,
            ),
            (
                "three offers made",
                |slot| slot.pairing.as_mut().unwrap().lanes.offers = OFFERS_PER_PIPE,
                |slot| slot.pairing.as_mut().unwrap().lanes.offers = 1,
            ),
        ];
        for (name, spoil, mend) in cases {
            fixture.slot(spoil);
            assert!(!offered(&fixture), "{name}");
            fixture.slot(mend);
        }
        assert!(offered(&fixture));
        assert!(!offered(&fixture), "an offer outstanding");

        // A Web Connect slot (`Key::Web`) needs no relay claim identity, only `x-rdx-lane: 1`.
        let web_pipe = pipe_name().unwrap();
        let web_key = Key::Web(web_pipe);
        fixture.slot(|slot| {
            slot.identity = None;
            slot.host.as_mut().unwrap().identity = None;
            slot.pairing.as_mut().unwrap().lanes.nonce = None;
        });
        let web_slot = fixture
            .hub
            .slots
            .lock()
            .unwrap()
            .remove(&Key::Link(fixture.id))
            .unwrap();
        fixture.hub.slots.lock().unwrap().insert(web_key, web_slot);
        {
            let mut slots = fixture.hub.slots.lock().unwrap();
            let slot = slots.get_mut(&web_key).unwrap();
            slot.host.as_mut().unwrap().lane.is_capable = false;
            assert!(offer(&fixture.hub, web_key, slot, fixture.now).is_none());
            slot.host.as_mut().unwrap().lane.is_capable = true;
            assert!(offer(&fixture.hub, web_key, slot, fixture.now).is_some());
        }
    }

    /// Empty datagrams are dropped before taking any lock, and non-empty datagrams charge a
    /// minimum per-datagram wire overhead against the ceiling bucket.
    #[test]
    fn empty_datagrams_are_dropped_and_tiny_datagrams_charge_minimum_wire_overhead() {
        let fixture = fixture();
        let route = Arc::clone(
            &fixture
                .hub
                .slots
                .lock()
                .unwrap()
                .get(&Key::Link(fixture.id))
                .unwrap()
                .pairing
                .as_ref()
                .unwrap()
                .lanes
                .route,
        );
        let lane = SeatId(pipe_name().unwrap());
        let mut ceiling = Bucket::new(MIN_DATAGRAM_CHARGE, 0, fixture.now);
        // Forwarding via DatagramRoute never acquires `hub.slots`, even while it is held.
        {
            let _held = fixture.hub.slots.lock().unwrap();
            to_carrier(&fixture.hub, &route, lane, Bytes::new(), &mut ceiling);
            to_carrier(
                &fixture.hub,
                &route,
                lane,
                Bytes::from_static(&[1, 2, 3]),
                &mut ceiling,
            );
        }
        // A 1-byte datagram consumes at least MIN_DATAGRAM_CHARGE (64 B), so a 64 B bucket
        // admits the first tiny datagram and rejects a second one at the same instant.
        assert!(charge_ceiling(&mut ceiling, 1, fixture.now));
        assert!(!charge_ceiling(&mut ceiling, 1, fixture.now));
    }
}
