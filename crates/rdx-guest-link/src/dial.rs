//! One dial of one link: out to the splice, a wait for the guest's message 1 until the link
//! ends, the handshake, and the answer. It does not listen, and it does not call the
//! Tailscale rule. While it waits, a handout from the splice opens a second seat at the direct
//! machine (`direct`), and the first of the two seats to bring a guest's message 1 is the dial.

mod direct;

pub(crate) use direct::{DirectRoute, Handout, HandoutCheck};

use std::{
    future::Future,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use futures_util::{stream::SplitSink, stream::SplitStream, SinkExt, StreamExt};
use rdx_guest::{
    datagram::FromPage, host::Hello, refusal_frame, Channel, GuestAnswer, GuestMessage,
    GuestRefusal, GuestViewport, HostHello, LinkId, Media, Now, HOST_CAP_DIRECT_P2P,
    HOST_CAP_VIEWPORT,
};
use rdx_protocol::HostInstance;
use tokio::time::{timeout, Duration};
use tokio_tungstenite::tungstenite::Message;

use crate::{
    lane::{AttachToken, Nonce, RelayText},
    links::{EndReason, GuestLinks, LinkWatch},
    relay_claim::{RelayClaim, RelaySigner},
    route::RelayRoute,
    wire::{self, DialFault, Socket},
};

pub type Clock = Arc<dyn Fn() -> Now + Send + Sync>;

/// TCP, TLS and the WebSocket upgrade together.
pub(crate) const CONNECT_LIMIT: Duration = Duration::from_secs(15);
/// From message 1 to message 3. Only a guest that has started is held to a time; the wait
/// for one lasts as long as the link.
const HANDSHAKE_LIMIT: Duration = Duration::from_secs(30);
/// How long sending the refusal may take before the dial is simply closed.
const REFUSAL_LIMIT: Duration = Duration::from_secs(5);

/// Whether a guest link minted with input (`rdx host guest --input`) lets its guest use keys as
/// well as the pointer. The owner decided on issue #763 (2026-11-16) that it does, as a Web
/// Connect session does: input means the pointer and, on a desktop that applies them, the keys.
const LINK_INPUT_TAKES_KEYS: bool = true;

const FREE: u64 = 0;
const UNAVAILABLE: u64 = u64::MAX;

/// The one screen every link of a host shares: one guest at a time.
#[derive(Clone)]
pub(crate) struct Screen {
    holder: Arc<AtomicU64>,
    next: Arc<AtomicU64>,
}

/// The screen while one guest holds it. Only this seat's own token frees it, so a stale
/// release cannot free a seat a later guest took.
pub(crate) struct Seat {
    holder: Arc<AtomicU64>,
    token: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Taken {
    Busy,
    Unavailable,
}

impl Screen {
    pub(crate) fn new() -> Self {
        Self {
            holder: Arc::new(AtomicU64::new(FREE)),
            next: Arc::new(AtomicU64::new(1)),
        }
    }

    pub(crate) fn try_take(&self) -> Result<Seat, Taken> {
        let token = self.next.fetch_add(1, Ordering::Relaxed);
        match self
            .holder
            .compare_exchange(FREE, token, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => Ok(Seat {
                holder: Arc::clone(&self.holder),
                token,
            }),
            Err(UNAVAILABLE) => Err(Taken::Unavailable),
            Err(_) => Err(Taken::Busy),
        }
    }

    /// The screen can no longer be captured: no guest is admitted again.
    pub(crate) fn fail(&self) {
        self.holder.store(UNAVAILABLE, Ordering::Release);
    }

    pub(crate) fn has_failed(&self) -> bool {
        self.holder.load(Ordering::Acquire) == UNAVAILABLE
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        let _ = self
            .holder
            .compare_exchange(self.token, FREE, Ordering::AcqRel, Ordering::Acquire);
    }
}

/// Why an admitted session's pipe stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PipeError {
    /// The guest's side closed.
    Closed,
    /// A frame did not open or did not decode.
    Damaged,
    Ended(EndReason),
}

/// Why a guest dial was not admitted. The guest is told nothing of which.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotAdmitted {
    Refused(GuestRefusal),
    /// Another guest holds the screen; the guest was told so.
    Busy,
    /// The screen can no longer be captured; the guest was told so.
    Unavailable,
    /// The guest started the handshake and did not finish it.
    Unfinished,
    /// The host was held for one of its owner's own sessions; the guest was told the one
    /// sentence.
    OwnerSession,
}

pub(crate) struct DialSpec<'a> {
    pub(crate) connect_limit: Duration,
    pub(crate) url: String,
    /// Where the protected seat's lane dials: its own relay.
    pub(crate) lane_url: String,
    pub(crate) id: LinkId,
    pub(crate) instance: HostInstance,
    pub(crate) session: [u8; 32],
    /// The protected seat's claim.
    pub(crate) relay_claim: RelayClaim,
    /// The link's claim key, which signs a direct seat's fresh claim.
    pub(crate) signer: &'a mut RelaySigner,
    pub(crate) ticket: Option<crate::Ticket>,
    pub(crate) clock: Clock,
    pub(crate) owner_session: crate::OwnerGate,
    /// Whether this link allows viewer-to-host microphone forwarding (`Control::Input && mic`).
    pub(crate) mic: bool,
}

pub(crate) enum DialOutcome {
    Admitted(Box<GuestPipe>),
    NotAdmitted(NotAdmitted),
    Unreachable(DialFault),
    /// The splice closed the dial before a guest's message 1.
    SpliceClosed,
    /// The link ended before a guest was admitted.
    Ended(EndReason),
}

pub(crate) type Write = SplitSink<Socket, Message>;
pub(crate) type Read = SplitStream<Socket>;

/// The splice's newest `lane-offer` on a guest link's seat (§10.2): the nonce a lane's proof
/// signs and the largest datagram the endpoint sends. A newer one replaces it.
#[derive(Debug, Clone)]
pub(crate) struct LaneOffer {
    pub(crate) nonce: Nonce,
    pub(crate) max: u16,
    pub(crate) quic: Option<crate::lane::HostCarrierOffer>,
}

/// Where a guest link's seat sits (§8.5 and §8.7 of
/// `docs/superpowers/specs/2026-11-23-guest-route-handout-design.md`): its route, the generation
/// of the claim it was dialled with, which its lane's proof carries, and its lane's address.
pub(crate) struct SeatRoute {
    pub(crate) route: RelayRoute,
    pub(crate) generation: u64,
    pub(crate) lane_url: String,
}

/// The splice's answer to a host seat's `probe?` ask.
#[derive(Debug, Clone)]
pub(crate) enum ProbeReply {
    Offered { addr: String, token: AttachToken },
    StunOnly { addr: String },
    Unavailable,
}

/// What a guest link's seat keeps of the relay's text messages (§10.1, route spec §8.2): its
/// newest `lane-offer`, reflexive probe reply, and, on the protected seat, the newest handout it
/// took.
pub(crate) struct SeatTexts {
    offer: Option<LaneOffer>,
    probe: Option<ProbeReply>,
    /// The protected seat's check of a handout; a direct seat takes none.
    handouts: Option<HandoutCheck>,
    held: Option<Handout>,
}

impl SeatTexts {
    pub(crate) fn protected(check: HandoutCheck) -> Self {
        Self {
            offer: None,
            probe: None,
            handouts: Some(check),
            held: None,
        }
    }

    pub(crate) fn take_handout(&mut self) -> Option<Handout> {
        self.held.take()
    }

    pub(crate) fn direct() -> Self {
        Self {
            offer: None,
            probe: None,
            handouts: None,
            held: None,
        }
    }

    /// Keeps what `text` says that this seat takes, and what it was; `None` for text it ignores:
    /// unknown, unreadable, over 1024 bytes, or a handout this seat does not take.
    fn take(&mut self, text: &str) -> Option<SeatRead> {
        match RelayText::parse(text)? {
            RelayText::LaneOffer { nonce, max, quic } => {
                self.offer = Some(LaneOffer { nonce, max, quic });
                Some(SeatRead::Offered)
            }
            RelayText::Probe { addr, token } => {
                self.probe = Some(ProbeReply::Offered { addr, token });
                Some(SeatRead::Probe)
            }
            RelayText::NoProbe => {
                self.probe = Some(ProbeReply::Unavailable);
                Some(SeatRead::Probe)
            }
            RelayText::NoProbeWithStun { stun } => {
                self.probe = Some(ProbeReply::StunOnly { addr: stun });
                Some(SeatRead::Probe)
            }
            RelayText::Handout { authority, ticket } => {
                self.held = Some(self.handouts.as_ref()?.take(authority, ticket)?);
                Some(SeatRead::Handout)
            }
            _ => None,
        }
    }
}

pub(crate) struct GuestPipe {
    channel: Channel,
    write: Write,
    read: Read,
    watch: LinkWatch,
    input: bool,
    keys: bool,
    viewport: Option<GuestViewport>,
    codecs: u8,
    /// A seat that said `x-rdx-lane: 1` and so reads the relay's text messages and datagram
    /// stream messages.
    reads_text: bool,
    texts: SeatTexts,
    seat: SeatRoute,
    _seat: Seat,
}

impl GuestPipe {
    /// A web session's pipe (`crate::web_host`), once its handshake let it in.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn web(
        channel: Channel,
        socket: (Write, Read),
        watch: LinkWatch,
        input: bool,
        keys: bool,
        viewport: Option<GuestViewport>,
        codecs: u8,
        seat: Seat,
        texts: SeatTexts,
    ) -> Self {
        Self {
            channel,
            write: socket.0,
            read: socket.1,
            watch,
            input,
            keys,
            viewport,
            codecs,
            reads_text: true,
            texts,
            seat: SeatRoute {
                route: RelayRoute::Proxied,
                generation: 0,
                lane_url: String::new(),
            },
            _seat: seat,
        }
    }

    /// The route the session runs on.
    pub(crate) fn route(&self) -> RelayRoute {
        self.seat.route
    }

    /// The generation of the claim this pipe's seat was dialled with: its lane's proof carries it.
    pub(crate) fn generation(&self) -> u64 {
        self.seat.generation
    }

    /// Where this pipe's lane dials: its own seat's relay.
    pub(crate) fn lane_url(&self) -> &str {
        &self.seat.lane_url
    }

    /// The newest handout the session's seat read, taken (§8.6).
    pub(crate) fn take_held(&mut self) -> Option<Handout> {
        self.texts.held.take()
    }

    /// Whether the guest asked for input and the link allows it.
    pub(crate) fn input(&self) -> bool {
        self.input
    }

    /// Whether this session lets its guest use keys when it has input and the desktop applies
    /// them: a Web Connect session does, and so does a guest link's ([`LINK_INPUT_TAKES_KEYS`]).
    pub(crate) fn keys(&self) -> bool {
        self.keys
    }

    /// The initial viewport the guest sent encrypted in message 3, if any.
    pub(crate) fn viewport(&self) -> Option<GuestViewport> {
        self.viewport
    }

    /// The video codec bitmask the guest sent encrypted in message 3, or `0` when omitted.
    pub(crate) fn codecs(&self) -> u8 {
        self.codecs
    }

    /// The link's end, for a session that waits on something other than the pipe.
    pub(crate) fn watch(&self) -> LinkWatch {
        self.watch.clone()
    }

    /// The pipe in two halves, so that a session reads its guest while a frame is still being
    /// written: the line seals what goes out and opens what comes in, both in order on the
    /// session's own task, and the writer only writes what the line sealed. Neither half watches
    /// the link's end: the session races it against both.
    pub(crate) fn split(&mut self) -> (PipeLine<'_>, PipeWriter<'_>) {
        let line = PipeLine {
            channel: &mut self.channel,
            read: &mut self.read,
            watch: &self.watch,
            reads_text: self.reads_text,
            texts: &mut self.texts,
        };
        (
            line,
            PipeWriter {
                write: &mut self.write,
            },
        )
    }
}

/// The half of a [`GuestPipe`] that seals, opens and reads.
pub(crate) struct PipeLine<'a> {
    channel: &'a mut Channel,
    read: &'a mut Read,
    watch: &'a LinkWatch,
    reads_text: bool,
    texts: &'a mut SeatTexts,
}

/// What a guest's next message was: media, one of the datagram lane's stream messages (a guest
/// link's pipe only), a newer `lane-offer`, or a reflexive probe answer from the splice.
pub(crate) enum Incoming {
    Media(Media),
    Lane(FromPage),
    Offered,
    Probe,
}

impl PipeLine<'_> {
    /// Seals one message for the writer, which must write the sealed messages in the order they
    /// were sealed.
    pub(crate) fn seal(&mut self, bytes: &[u8]) -> Result<Vec<u8>, PipeError> {
        self.channel.seal(bytes).map_err(|_| PipeError::Damaged)
    }

    /// The guest's next message. The link's end is checked once a frame arrives, so nothing
    /// received after the deadline or turn-off is handed on. Dropping it before it resolves loses
    /// nothing. A guest link's pipe also reads the lane's HELLO and SILENT, and the splice's text
    /// messages: a newer `lane-offer` is kept and said, a handout the seat takes is held for the
    /// session's end (route spec §8.6), any other text ignored (§10.1). A Web Connect pipe reads
    /// neither, as before.
    pub(crate) async fn open_media(&mut self) -> Result<Incoming, PipeError> {
        let sealed = if self.reads_text {
            loop {
                match read_seat(self.read, self.texts).await {
                    Ok(SeatRead::Binary(sealed)) => break sealed,
                    Ok(SeatRead::Offered) => return Ok(Incoming::Offered),
                    Ok(SeatRead::Probe) => return Ok(Incoming::Probe),
                    Ok(SeatRead::Handout) => {}
                    Err(()) => return Err(PipeError::Closed),
                }
            }
        } else {
            recv_bin(self.read).await.map_err(|_| PipeError::Closed)?
        };
        if let Some(reason) = self.watch.reason() {
            return Err(PipeError::Ended(reason));
        }
        let plain = self.channel.open(&sealed).map_err(|_| PipeError::Damaged)?;
        if !self.reads_text {
            return rdx_guest::decode(&plain)
                .map(Incoming::Media)
                .map_err(|_| PipeError::Damaged);
        }
        match rdx_guest::decode_message(&plain) {
            Ok(GuestMessage::Media(media)) => Ok(Incoming::Media(media)),
            Ok(GuestMessage::Datagram(message)) => Ok(Incoming::Lane(message)),
            Err(_) => Err(PipeError::Damaged),
        }
    }

    /// The splice's newest `lane-offer`, taken: a lane's proof spends its nonce, so one offer
    /// opens one lane.
    pub(crate) fn take_offer(&mut self) -> Option<LaneOffer> {
        self.texts.offer.take()
    }

    pub(crate) fn has_offer(&self) -> bool {
        self.texts.offer.is_some()
    }

    /// The splice's newest reflexive probe reply, taken.
    pub(crate) fn take_probe(&mut self) -> Option<ProbeReply> {
        self.texts.probe.take()
    }

    /// The Noise handshake hash, which the lane's keys are bound to.
    pub(crate) fn binding(&self) -> [u8; 32] {
        self.channel.binding()
    }
}

/// The half of a [`GuestPipe`] that writes what its line sealed.
pub(crate) struct PipeWriter<'a> {
    write: &'a mut Write,
}

impl PipeWriter<'_> {
    pub(crate) async fn feed(&mut self, sealed: Vec<u8>) -> Result<(), PipeError> {
        self.write
            .feed(Message::Binary(sealed.into()))
            .await
            .map_err(|_| PipeError::Closed)
    }

    pub(crate) async fn feed_text(&mut self, text: String) -> Result<(), PipeError> {
        self.write
            .feed(Message::Text(text.into()))
            .await
            .map_err(|_| PipeError::Closed)
    }

    pub(crate) async fn flush(&mut self) -> Result<(), PipeError> {
        self.write.flush().await.map_err(|_| PipeError::Closed)
    }
}

/// Dials once. `on_waiting` runs once the splice has taken the dial. `direct` is the link's
/// direct route: a seat it opened before this dial (after a session, D3) races this dial's own,
/// and a handout this dial's seat reads opens one (§8.3, §8.4).
pub(crate) async fn dial(
    links: &GuestLinks,
    screen: &Screen,
    mut spec: DialSpec<'_>,
    direct: &mut DirectRoute,
    on_waiting: impl FnOnce(),
) -> DialOutcome {
    let Some(mut watch) = links.watch(spec.id, Arc::clone(&spec.clock)) else {
        return DialOutcome::Ended(EndReason::LinkOff);
    };
    if let Some(reason) = watch.reason() {
        return DialOutcome::Ended(reason);
    }
    let won = match first_message(&mut watch, &mut spec, direct, on_waiting).await {
        Ok(won) => won,
        Err(outcome) => return outcome,
    };
    answer(links, screen, &spec, watch, won, direct).await
}

/// The seat whose guest's message 1 came first, with that message: what the dial proceeds on.
pub(crate) struct Won {
    write: Write,
    read: Read,
    first: Vec<u8>,
    texts: SeatTexts,
    seat: SeatRoute,
}

/// Waits for the first guest's message 1 on either seat: the protected seat, dialled now, or the
/// link's direct seat. The direct seat is asked first, so one whose guest already came wins over
/// a protected seat that failed (D1); otherwise a protected seat that fails before any guest ends
/// the dial as today, and the direct seat closes with it.
async fn first_message(
    watch: &mut LinkWatch,
    spec: &mut DialSpec<'_>,
    direct: &mut DirectRoute,
    on_waiting: impl FnOnce(),
) -> Result<Won, DialOutcome> {
    let connecting = wire::connect(&spec.url, spec.ticket.as_ref(), &spec.relay_claim);
    let connected = tokio::select! {
        biased;
        reason = watch.ended() => return Err(DialOutcome::Ended(reason)),
        won = direct.delivered() => return Ok(won),
        connected = timeout(spec.connect_limit, connecting) => connected,
    };
    let socket = match connected {
        Ok(Ok(socket)) => socket,
        Ok(Err(fault)) => return Err(unreachable(direct, fault)),
        Err(_) => return Err(unreachable(direct, DialFault::Timeout)),
    };
    on_waiting();
    either_seat(watch, spec, direct, socket).await
}

fn unreachable(direct: &mut DirectRoute, fault: DialFault) -> DialOutcome {
    direct.close();
    DialOutcome::Unreachable(fault)
}

/// The protected seat's wait for message 1, raced against the direct seat's. A handout it reads
/// replaces the direct seat (§8.3); a close before any guest ends the dial, and the direct seat
/// with it (D1). The seat that loses is dropped as the other wins, with no message (§8.4).
async fn either_seat(
    watch: &mut LinkWatch,
    spec: &mut DialSpec<'_>,
    direct: &mut DirectRoute,
    socket: Socket,
) -> Result<Won, DialOutcome> {
    let (write, mut read) = socket.split();
    // The splice may offer a lane as soon as a guest seats, before its message 1.
    let mut texts = SeatTexts::protected(direct.check());
    loop {
        let next = tokio::select! {
            biased;
            reason = watch.ended() => return Err(DialOutcome::Ended(reason)),
            won = direct.delivered() => return Ok(won),
            next = read_seat(&mut read, &mut texts) => next,
        };
        match next {
            Ok(SeatRead::Binary(first)) => {
                direct.close();
                let seat = SeatRoute {
                    route: RelayRoute::Proxied,
                    generation: spec.relay_claim.generation(),
                    lane_url: spec.lane_url.clone(),
                };
                return Ok(Won {
                    write,
                    read,
                    first,
                    texts,
                    seat,
                });
            }
            Ok(SeatRead::Offered | SeatRead::Probe) => {}
            Ok(SeatRead::Handout) => {
                if let Some(handout) = texts.held.take() {
                    direct.dial(handout, spec.signer);
                }
            }
            Err(()) => {
                direct.close();
                return Err(DialOutcome::SpliceClosed);
            }
        }
    }
}

/// The handshake on the seat that won, and its answer. A handout the protected seat read
/// meanwhile stays with the pipe for the session's end, or, when nobody was admitted, with the
/// link for its next dial (D2).
async fn answer(
    links: &GuestLinks,
    screen: &Screen,
    spec: &DialSpec<'_>,
    mut watch: LinkWatch,
    won: Won,
    direct: &mut DirectRoute,
) -> DialOutcome {
    let Won {
        mut write,
        mut read,
        first,
        mut texts,
        seat,
    } = won;
    let check = watch.clone();
    let answered = race(
        &mut watch,
        handshake(
            links,
            screen,
            spec,
            (&mut write, &mut read),
            (first, &mut texts),
            &check,
        ),
    )
    .await;
    // A guest whose message 1 arrived and who was not admitted is told the same as any
    // refused guest, whatever stopped it, unless it was already answered busy or unavailable.
    match answered {
        Err(Stop::Ended(reason)) => {
            send_refusal(&mut write).await;
            DialOutcome::Ended(reason)
        }
        Err(Stop::Not(not)) => {
            if not == NotAdmitted::Unfinished {
                send_refusal(&mut write).await;
            }
            direct.hold(texts.held.take());
            DialOutcome::NotAdmitted(not)
        }
        Ok((channel, input, viewport, codecs, taken)) => {
            DialOutcome::Admitted(Box::new(GuestPipe {
                channel,
                write,
                read,
                watch,
                input,
                keys: input && LINK_INPUT_TAKES_KEYS,
                viewport,
                codecs,
                reads_text: true,
                texts,
                seat,
                _seat: taken,
            }))
        }
    }
}

/// Why a handshake admitted nobody.
enum Stop {
    Not(NotAdmitted),
    /// The link ended mid-handshake.
    Ended(EndReason),
}

impl From<NotAdmitted> for Stop {
    fn from(not: NotAdmitted) -> Self {
        Self::Not(not)
    }
}

/// The rest of the handshake, bounded in time once message 1 has arrived. The link's end is
/// raced against all of it; a link that ends mid-handshake admits nobody.
async fn race<T>(
    watch: &mut LinkWatch,
    work: impl Future<Output = Result<T, Stop>>,
) -> Result<T, Stop> {
    tokio::select! {
        biased;
        reason = watch.ended() => Err(Stop::Ended(reason)),
        done = timeout(HANDSHAKE_LIMIT, work) => done.unwrap_or(Err(Stop::Not(NotAdmitted::Unfinished))),
    }
}

async fn handshake(
    links: &GuestLinks,
    screen: &Screen,
    spec: &DialSpec<'_>,
    (write, read): (&mut Write, &mut Read),
    (first, texts): (Vec<u8>, &mut SeatTexts),
    check: &LinkWatch,
) -> Result<(Channel, bool, Option<GuestViewport>, u8, Seat), Stop> {
    // Every failure before message 2 sends the refusal frame, so a guest cannot tell an
    // unknown id from a wrong secret or an expired link.
    let Ok(hello) = Hello::read(&first) else {
        return Err(refuse(write, GuestRefusal::Unproven).await.into());
    };
    if hello.link() != spec.id {
        return Err(refuse(write, GuestRefusal::Unknown).await.into());
    }
    let judgment = match links.judge(spec.id, (spec.clock)()) {
        Ok(judgment) => judgment,
        Err(reason) => return Err(refuse(write, reason).await.into()),
    };
    let capabilities = HOST_CAP_VIEWPORT
        | HOST_CAP_DIRECT_P2P
        | rdx_guest::HOST_CAP_CODECS
        | rdx_guest::HOST_CAP_DATAGRAM_INPUT
        | rdx_guest::HOST_CAP_DATAGRAM_NACK
        | if spec.mic {
            rdx_guest::HOST_CAP_DATAGRAM_MIC
        } else {
            0
        }
        | if cfg!(feature = "webrtc-p2p") {
            rdx_guest::HOST_CAP_WEBRTC_P2P
        } else {
            0
        };
    let host_hello =
        HostHello::with_capabilities(spec.instance.clone(), spec.session, capabilities);
    let (answering, reply) = match hello.answer(&judgment, &host_hello) {
        Ok(answered) => answered,
        Err(reason) => return Err(refuse(write, reason).await.into()),
    };
    send_bin(write, reply)
        .await
        .map_err(|_| NotAdmitted::Unfinished)?;
    let proof = recv_seat(read, texts)
        .await
        .map_err(|_| NotAdmitted::Unfinished)?;
    // After message 2 a bad message 3 is a damaged or spliced connection: it is refused.
    let (mut channel, asked) = answering
        .confirm(&proof)
        .map_err(|_| NotAdmitted::Unfinished)?;
    // The race reads the clock only every tick, so the deadline is read again here, last,
    // before the screen is taken and the guest told it is in.
    if let Some(reason) = check.reason() {
        return Err(Stop::Ended(reason));
    }
    // The owner's own session is read last too, so a guest is told the one sentence while
    // one is open. One that begins after this read takes the screen from the guest.
    if (spec.owner_session)() {
        send_refusal(write).await;
        return Err(NotAdmitted::OwnerSession.into());
    }
    let (answer, outcome) = match screen.try_take() {
        Ok(seat) => {
            let answer = GuestAnswer::settle(judgment.control(), asked);
            (answer, Ok(seat))
        }
        Err(Taken::Busy) => (GuestAnswer::Busy, Err(NotAdmitted::Busy)),
        Err(Taken::Unavailable) => (GuestAnswer::Unavailable, Err(NotAdmitted::Unavailable)),
    };
    let sealed = channel
        .seal(&answer.bytes())
        .map_err(|_| NotAdmitted::Unfinished)?;
    send_bin(write, sealed)
        .await
        .map_err(|_| NotAdmitted::Unfinished)?;
    let seat = outcome?;
    let input = matches!(answer, GuestAnswer::Accepted { input: true });
    Ok((channel, input, asked.viewport, asked.codecs, seat))
}

async fn refuse(write: &mut Write, reason: GuestRefusal) -> NotAdmitted {
    send_refusal(write).await;
    NotAdmitted::Refused(reason)
}

pub(crate) async fn send_refusal(write: &mut Write) {
    send_frame(write, refusal_frame()).await;
}

/// A refusal of a few bytes, within the time a refusal is given.
pub(crate) async fn send_frame(write: &mut Write, frame: &[u8]) {
    let _ = timeout(REFUSAL_LIMIT, send_bin(write, frame.to_vec())).await;
}

pub(crate) async fn send_bin(write: &mut Write, bytes: Vec<u8>) -> Result<(), ()> {
    write
        .send(Message::Binary(bytes.into()))
        .await
        .map_err(|_| ())
}

/// What a guest link's seat read: a binary message, a newer `lane-offer`, a reflexive probe
/// reply, or a handout, which it kept.
pub(crate) enum SeatRead {
    Binary(Vec<u8>),
    Offered,
    Probe,
    Handout,
}

/// The next message of a seat that said `x-rdx-lane: 1`, which reads the relay's text messages
/// at every read (§10.1): a `lane-offer` replaces the one before, so does a handout the seat
/// takes, and any other text (unknown, unparseable, over 1024 bytes, or a handout it does not
/// take) is ignored and never closes the seat.
pub(crate) async fn read_seat(read: &mut Read, texts: &mut SeatTexts) -> Result<SeatRead, ()> {
    loop {
        match read.next().await {
            Some(Ok(Message::Binary(bytes))) => return Ok(SeatRead::Binary(bytes.to_vec())),
            Some(Ok(Message::Text(text))) => {
                if let Some(kept) = texts.take(&text) {
                    return Ok(kept);
                }
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            _ => return Err(()),
        }
    }
}

/// The seat's next binary message, keeping any `lane-offer` or handout that comes first.
pub(crate) async fn recv_seat(read: &mut Read, texts: &mut SeatTexts) -> Result<Vec<u8>, ()> {
    loop {
        if let SeatRead::Binary(bytes) = read_seat(read, texts).await? {
            return Ok(bytes);
        }
    }
}

pub(crate) async fn recv_bin(read: &mut Read) -> Result<Vec<u8>, ()> {
    loop {
        match read.next().await {
            Some(Ok(Message::Binary(bytes))) => return Ok(bytes.to_vec()),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            _ => return Err(()),
        }
    }
}
