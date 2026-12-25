//! A guest session's threads (`facade::GuestSession`): one runs the connection on a runtime of
//! its own, the other decodes the pictures and gives them to the shell (`picture`).
//!
//! The connection is the browser page's: the guest's side of the splice dialled
//! (`dial`), `rdx_guest::PageSession` asking for the pointer, each picture checked as it
//! arrives and handed to the painter, each video frame handed to the presenter the shell
//! attached (`video`), the host's sound played where the shell asked for it (`sound`), what the
//! guest is done with said `Shown` (`ledger`), and the shell's pointer sent back while the host
//! takes it (`pointer`). The session says what became of it once, last, after the painter
//! stopped and its sound was said unavailable, so no picture or sound state is given after
//! `Ended`.

mod carrier;
mod diagnostics;
mod dial;
mod ledger;
mod mic;
mod p2p;
mod picture;
mod pointer;
mod quality;
mod receiving;
mod recovery;
mod sound;
mod video;

pub(crate) use recovery::{spawn, Running};
pub(crate) use video::Video;

use crate::facade::{GuestEnd, GuestEvents, GuestPath, GuestRoute, GuestState};
use carrier::{CarrierEvent, GuestCarrier};
use diagnostics::{Collector, DiagEvent, FrameSample, LaneSnapshot, SampleInput};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{Sink, SinkExt, StreamExt};
use ledger::Ledger;
use mic::Lane as MicLane;
use p2p::{GuestP2p, P2pEvent, UdpAction};
use picture::Painter;
use pointer::{Next, Outbox};
use rdx_guest::{
    Codec, GuestAnswer, GuestRequest, GuestUrl, GuestViewport, LaneOutput, LaneStep, Media,
    PageSession, PageStep, Pointer, OFFERS_EXT_DIAGNOSTICS, OFFERS_EXT_MICROPHONE, OFFERS_QUALITY,
    OFFERS_SOUND,
};
use sound::Lane;
use std::collections::VecDeque;
use std::future::poll_fn;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Poll;
use std::time::Duration;
use tokio::sync::{watch, Notify};
use tokio::time::{timeout, timeout_at, Instant};
use tokio_tungstenite::tungstenite::{self, Message};

/// The close code of the relay for a guest link billing refused (`GUEST_CLOSE_REFUSED` in
/// `rdx-guest-link`'s splice, which this core does not depend on): such a link ends the
/// session at once, whether or not the host let it in. Every other close may pass and is
/// tried again.
const GUEST_CLOSE_REFUSED: u16 = 4003;
/// TCP, TLS and the WebSocket upgrade together, as a host's dial is held to.
const CONNECT_WITHIN: Duration = Duration::from_secs(15);
const FEEDBACK_EVERY: Duration = Duration::from_millis(100);
/// How long a leaving guest's last words (its presses and releases, a held button let go, the
/// close) may take before the connection is simply dropped.
const GOODBYE_WITHIN: Duration = Duration::from_secs(2);
/// Cadence for 1 Hz diagnostics sampling and WebTransport carrier RTT updates.
const DIAG_SAMPLE_EVERY: Duration = Duration::from_secs(1);

/// What the shell's calls and the connection share.
#[derive(Default)]
struct Shared {
    quality: quality::Control,
    p2p: p2p::Control,
    outbox: Mutex<Outbox>,
    /// Whether the host takes this guest's pointer: nothing is queued while it does not.
    is_granted: AtomicBool,
    pointed: Notify,
    has_left: AtomicBool,
    leave: Notify,
}

impl Shared {
    fn outbox(&self) -> MutexGuard<'_, Outbox> {
        self.outbox.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A shell that panics over a state loses that state, never the session.
fn tell(events: &dyn GuestEvents, state: GuestState) {
    let _ = catch_unwind(AssertUnwindSafe(|| events.on_guest_state(state)));
}

/// Where the host's frames go: JPEG to the painter, video to the presenter, sound to the shell's
/// output, and what the guest is done with to the ledger, which says it as `done` rises.
struct Routes<'a> {
    painter: &'a Painter,
    video: Arc<Video>,
    sound: Lane,
    mic: MicLane,
    ledger: Arc<Ledger>,
    done: watch::Receiver<u32>,
    diag: Arc<Collector>,
}

async fn run(
    url: &GuestUrl,
    viewport: Option<GuestViewport>,
    shared: &Shared,
    routes: Routes<'_>,
    events: &Arc<dyn GuestEvents>,
    was_admitted: bool,
) -> GuestEnd {
    routes.diag.on_session_start(was_admitted);
    let address = url.dial();
    let dialled = tokio::select! {
        biased;
        () = shared.leave.notified() => return GuestEnd::Disconnected,
        dialled = timeout(CONNECT_WITHIN, dial::connect(&address)) => dialled,
    };
    let Ok(Ok(socket)) = dialled else {
        return GuestEnd::Unreachable;
    };
    // The fragment's text is wiped as soon as the handshake has its key.
    let started = {
        let link = url.link();
        let (id, fragment) = (link.id().text(), link.fragment());
        let request = GuestRequest {
            input: true,
            viewport,
            codecs: routes.video.decoders_mask(),
        };
        PageSession::start(id.as_bytes(), fragment.as_bytes(), request)
    };
    let Ok((page, hello)) = started else {
        return GuestEnd::Refused;
    };
    let (write, read) = socket.split();
    let started_at = Instant::now();
    let p2p = GuestP2p::new(&address);
    let allow_cert_pinning = p2p.is_loopback();
    let mut connection = Connection {
        writer: Writer {
            sink: write,
            pending: None,
        },
        reply: None,
        choice: None,
        read,
        page,
        started: started_at,
        proof_sent_at: None,
        p2p,
        p2p_out: p2p::Out::default(),
        carrier: GuestCarrier::new(allow_cert_pinning),
        carrier_texts: VecDeque::new(),
        active_lane: ActiveLane::None,
        p2p_ready: false,
        datagram_hello_in_flight: false,
        next_dg_attempt: 0,
        active_codec: None,
        last_video_frame: None,
        is_admitted: false,
        was_admitted,
        has_chosen_video: false,
        last_move: None,
        last_sent: None,
        receiving: receiving::Watch::authenticating(started_at),
        last_feedback: None,
        video: routes.video,
        sound: routes.sound,
        mic: routes.mic,
        ledger: routes.ledger,
        done: routes.done,
        diag: routes.diag,
        last_diag_at: started_at,
        next_diag_at: started_at + DIAG_SAMPLE_EVERY,
        jpeg_bytes_window: 0,
        jpeg_frames_window: 0,
        jpeg_last_dims: None,
    };
    connection
        .serve(hello, shared, routes.painter, events.as_ref())
        .await
}

type Write = SplitSink<dial::Socket, Message>;
type Read = SplitStream<dial::Socket>;

enum Written {
    Nothing,
    /// Sealed message popped from `p2p_out.sealed` (may contain fallback stream input).
    Sealed,
    Pointer {
        pointer: Pointer,
        is_move: bool,
    },
    Choice(Codec),
}

struct Pending {
    message: Option<Message>,
    effect: Written,
}

struct Writer {
    sink: Write,
    pending: Option<Pending>,
}

impl Writer {
    fn begin(&mut self, bytes: Vec<u8>, effect: Written) {
        self.begin_message(Message::Binary(bytes.into()), effect);
    }

    fn begin_text(&mut self, text: String) {
        self.begin_message(Message::Text(text.into()), Written::Nothing);
    }

    fn begin_message(&mut self, message: Message, effect: Written) {
        assert!(self.pending.is_none());
        self.pending = Some(Pending {
            message: Some(message),
            effect,
        });
    }

    async fn sent(&mut self) -> Result<Written, ()> {
        poll_fn(|cx| {
            let pending = self.pending.as_mut().expect("a pending write");
            if pending.message.is_some() {
                std::task::ready!(Pin::new(&mut self.sink).poll_ready(cx)).map_err(|_| ())?;
                Pin::new(&mut self.sink)
                    .start_send(pending.message.take().unwrap())
                    .map_err(|_| ())?;
            }
            std::task::ready!(Pin::new(&mut self.sink).poll_flush(cx)).map_err(|_| ())?;
            Poll::Ready(Ok(self.pending.take().unwrap().effect))
        })
        .await
    }
}

/// What a message from the host came to.
enum Step {
    Go,
    Send(Vec<u8>),
    Choose(Codec),
    FlushDatagrams,
    End(GuestEnd),
}

/// Which datagram transport currently owns `PageSession`'s open or outstanding datagram attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveLane {
    None,
    WebTransport,
    DirectUdp,
}

struct Connection {
    writer: Writer,
    reply: Option<Vec<u8>>,
    choice: Option<Codec>,
    read: Read,
    page: PageSession,
    started: Instant,
    proof_sent_at: Option<Instant>,
    p2p: GuestP2p,
    p2p_out: p2p::Out,
    carrier: GuestCarrier,
    carrier_texts: VecDeque<String>,
    active_lane: ActiveLane,
    /// True once Direct UDP P2P has punched until it revokes or becomes unavailable.
    p2p_ready: bool,
    /// True while a Direct UDP `DATAGRAM_HELLO` attempt is open/in flight awaiting `Refused`/`Ended`.
    datagram_hello_in_flight: bool,
    /// Shared monotonic `DATAGRAM_HELLO` attempt counter across WebTransport and Direct UDP.
    next_dg_attempt: u8,
    /// Most recent codec chosen by this guest.
    active_codec: Option<Codec>,
    /// Most recent video frame number pushed to the presenter.
    last_video_frame: Option<u32>,
    /// Whether the host let this guest in.
    is_admitted: bool,
    /// Whether an earlier attempt of this session was let in.
    was_admitted: bool,
    /// Whether this guest chose a video codec, after which a video frame is the host's to send.
    has_chosen_video: bool,
    /// When the last move went out.
    last_move: Option<Instant>,
    /// The last pointer sent, which a leaving guest lets go of if its button is down.
    last_sent: Option<Pointer>,
    receiving: receiving::Watch,
    last_feedback: Option<Instant>,
    video: Arc<Video>,
    sound: Lane,
    mic: MicLane,
    ledger: Arc<Ledger>,
    /// The highest frame the guest is done with, which is said `Shown` as it rises.
    done: watch::Receiver<u32>,
    diag: Arc<Collector>,
    last_diag_at: Instant,
    next_diag_at: Instant,
    jpeg_bytes_window: u64,
    jpeg_frames_window: u32,
    jpeg_last_dims: Option<(u32, u32)>,
}

impl Connection {
    fn now_us(&self) -> u64 {
        u64::try_from(
            Instant::now()
                .saturating_duration_since(self.started)
                .as_micros(),
        )
        .unwrap_or(u64::MAX)
    }

    fn datagram_deadline(&self) -> Option<Instant> {
        self.page
            .datagram_wake()
            .map(|us| self.started + Duration::from_micros(us))
    }

    fn has_active_video(&self) -> bool {
        self.has_chosen_video
            && self.active_codec.is_some_and(|c| c.video().is_some())
            && self.choice.is_none()
    }

    fn can_try_carrier(&self) -> bool {
        self.is_admitted
            && self.has_active_video()
            && !self.p2p_ready
            && self.active_lane == ActiveLane::None
    }

    fn is_on_datagrams(&self, shared: &Shared) -> bool {
        match self.active_lane {
            ActiveLane::WebTransport => self.carrier.is_on_datagrams(),
            ActiveLane::DirectUdp => shared.p2p.route() == GuestRoute::Direct,
            ActiveLane::None => false,
        }
    }

    /// Whether pointer input may use the datagram lane now: never while earlier stream pointer or
    /// sealed fallback stream inputs are still queued or in flight on the stream writer (M40).
    fn can_send_datagram_input(&self, shared: &Shared) -> bool {
        let has_pending_stream_input = !self.p2p_out.sealed.is_empty()
            || matches!(
                self.writer.pending.as_ref().map(|pending| &pending.effect),
                Some(Written::Pointer { .. } | Written::Sealed)
            );
        !has_pending_stream_input
            && self.is_on_datagrams(shared)
            && self.page.can_send_datagram_input()
    }

    fn current_path(&self, shared: &Shared) -> GuestPath {
        match self.active_lane {
            ActiveLane::DirectUdp if shared.p2p.route() == GuestRoute::Direct => {
                if self.p2p.active_outcome().is_some_and(|o| o.is_lan) {
                    GuestPath::DirectP2pLan
                } else {
                    GuestPath::DirectP2pWan
                }
            }
            ActiveLane::WebTransport if self.carrier.is_on_datagrams() => GuestPath::WebTransport,
            _ => GuestPath::RelayedTcp,
        }
    }

    fn feed_srtt(&mut self, duration: Duration) {
        let us = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
        if us > 0 {
            self.page.set_datagram_srtt_us(us);
        }
    }

    fn emit_p2p(&mut self, shared: &Shared, events: &dyn GuestEvents) {
        if let Some((route, status)) = self.p2p.emit_if_changed(&shared.p2p, events) {
            self.diag
                .record_event(DiagEvent::P2pState { route, status });
        }
    }

    fn enter_relayed_stream(&mut self, shared: &Shared) {
        self.receiving.wait(Instant::now());
        shared.quality.cap_auto_fps(quality::PROXIED_AUTO_FPS_CAP);
        self.diag.record_event(DiagEvent::CarrierSwitch {
            path: GuestPath::RelayedTcp,
        });
    }

    fn sample_diagnostics(&mut self, shared: &Shared) {
        let now = Instant::now();
        let elapsed = now
            .saturating_duration_since(self.last_diag_at)
            .as_secs_f64();
        self.last_diag_at = now;
        self.next_diag_at = now + DIAG_SAMPLE_EVERY;

        let wt_rtt = self.carrier.rtt();
        record_webtransport_rtt(&mut self.page, self.active_lane, wt_rtt);
        let refresh_hz = self.video.display_refresh_hz();
        if refresh_hz > 0 {
            shared.quality.set_display_refresh_hz(refresh_hz);
        }

        let mut frames = self.video.take_sample(elapsed);
        let jpeg_frames = std::mem::take(&mut self.jpeg_frames_window);
        let jpeg_bytes = std::mem::take(&mut self.jpeg_bytes_window);
        if jpeg_frames > 0 && frames.fps.unwrap_or(0.0) == 0.0 && elapsed > 0.0 {
            frames = FrameSample {
                fps: Some(f64::from(jpeg_frames) / elapsed),
                mbps: Some((jpeg_bytes as f64 * 8.0) / (elapsed * 1_000_000.0)),
                decode_ms: None,
                width: self.jpeg_last_dims.map(|(w, _)| w),
                height: self.jpeg_last_dims.map(|(_, h)| h),
                codec: Some(Codec::Jpeg),
            };
        }
        if frames.codec.is_none() {
            frames.codec = self.active_codec;
        }

        let path = self.current_path(shared);
        let route = shared.p2p.route();
        let (carrier_name, phase_name) = match self.active_lane {
            ActiveLane::DirectUdp => (
                "udp",
                if route == GuestRoute::Direct {
                    "datagram"
                } else {
                    "probing"
                },
            ),
            ActiveLane::WebTransport => ("wt", self.carrier.phase_name()),
            ActiveLane::None => ("none", self.carrier.phase_name()),
        };
        let p2p_rtt_ms = self
            .p2p
            .active_outcome()
            .map(|o| o.rtt.as_secs_f64() * 1000.0);
        let lane = LaneSnapshot {
            phase: phase_name,
            carrier: carrier_name,
            datagram_size: self.carrier.max_datagram_size(),
            fallbacks: self.carrier.fallbacks(),
            is_off: self.carrier.is_off(),
            wt_rtt_ms: wt_rtt.map(|d| d.as_secs_f64() * 1000.0),
            p2p_rtt_ms,
        };
        self.diag.sample(SampleInput {
            path,
            route,
            frames,
            lane,
            datagram: self.page.datagram_stats(),
            quality_requested: shared.quality.status().requested,
            quality_effective: shared.quality.last_effective(),
            viewport: shared.quality.viewport(),
        });
    }

    fn sync_p2p(&mut self, shared: &Shared, events: &dyn GuestEvents) {
        let can_send_hello = self.has_active_video();
        if shared.p2p.take_network_changed() {
            let was_direct = self.p2p_ready || shared.p2p.route() == GuestRoute::Direct;
            self.diag.record_event(DiagEvent::NetworkChanged);
            self.carrier.on_network_changed();
            self.p2p.on_network_changed(
                &shared.p2p,
                can_send_hello,
                &mut self.next_dg_attempt,
                &mut self.page,
                &mut self.p2p_out,
            );
            // Drop `p2p_ready` across `network_changed()` so a failed re-punch never leaves
            // WebTransport locked out, and arm `receiving.wait()` if we tore down Direct UDP.
            self.p2p_ready = false;
            if was_direct {
                self.enter_relayed_stream(shared);
            }
        }
        self.p2p.sync(
            &shared.p2p,
            can_send_hello,
            &mut self.next_dg_attempt,
            &mut self.page,
            &mut self.p2p_out,
        );
        self.reconcile_p2p_lane(shared);
        self.emit_p2p(shared, events);
    }

    fn clear_dropped_datagram_attempt(&mut self) {
        if std::mem::take(&mut self.p2p_out.datagram_attempt_dropped) {
            self.datagram_hello_in_flight = false;
            if self.active_lane == ActiveLane::DirectUdp {
                self.active_lane = ActiveLane::None;
            }
        }
    }

    fn reconcile_p2p_lane(&mut self, shared: &Shared) {
        self.clear_dropped_datagram_attempt();
        if std::mem::take(&mut self.p2p_out.datagram_hello_sent) {
            self.datagram_hello_in_flight = true;
            if self.active_lane == ActiveLane::None {
                self.active_lane = ActiveLane::DirectUdp;
            }
        }
        if shared.p2p.route() == GuestRoute::Relayed {
            if self.p2p_ready {
                self.p2p_ready = false;
                self.enter_relayed_stream(shared);
            }
            if !self.datagram_hello_in_flight && self.active_lane == ActiveLane::DirectUdp {
                self.active_lane = ActiveLane::None;
            }
        }
    }

    fn sync_carrier(&mut self) {
        let can_try = self.can_try_carrier();
        if self.carrier.sync(
            can_try,
            Instant::now(),
            &mut self.next_dg_attempt,
            &mut self.page,
            &mut self.carrier_texts,
            &mut self.p2p_out.sealed,
        ) {
            self.active_lane = ActiveLane::WebTransport;
        }
    }

    async fn serve(
        &mut self,
        hello: Vec<u8>,
        shared: &Shared,
        painter: &Painter,
        events: &dyn GuestEvents,
    ) -> GuestEnd {
        self.writer.begin(hello, Written::Nothing);
        let mut udp_buf = [0u8; 2048];
        loop {
            if shared.has_left.load(Ordering::Acquire) {
                return self.leave(shared, Instant::now() + GOODBYE_WITHIN).await;
            }
            self.sync_p2p(shared, events);
            self.sync_carrier();
            if self.writer.pending.is_none() {
                if let Some(text) = self.p2p_out.texts.pop_front() {
                    self.writer.begin_text(text);
                } else if let Some(text) = self.carrier_texts.pop_front() {
                    self.writer.begin_text(text);
                } else if let Some(sealed) = self.p2p_out.sealed.pop_front() {
                    self.writer.begin(sealed, Written::Sealed);
                } else if let Some(reply) = self.reply.take() {
                    self.writer.begin(reply, Written::Nothing);
                } else if let Some(codec) = self.choice.take() {
                    if self
                        .begin(Media::Choose(codec), Written::Choice(codec))
                        .is_err()
                    {
                        return self.lost();
                    }
                } else if self.sound.is_due_to_listen() {
                    if self.begin(Media::Listen, Written::Nothing).is_err() {
                        return self.lost();
                    }
                    self.sound.listened(Instant::now());
                } else if let Some(request) = self.mic.take_due_request() {
                    if self
                        .begin(Media::MicRequest(request), Written::Nothing)
                        .is_err()
                    {
                        return self.lost();
                    }
                }
            }
            let can_seal = self.writer.pending.is_none()
                && self.p2p_out.sealed.is_empty()
                && self.p2p_out.texts.is_empty()
                && self.carrier_texts.is_empty()
                && self.reply.is_none()
                && self.choice.is_none();
            let can_datagram_input = self.can_send_datagram_input(shared);
            let can_datagram_mic =
                self.is_on_datagrams(shared) && self.page.can_send_datagram_mic();
            let feedback_deadline = self.feedback_deadline();
            let p2p_deadline = self.p2p.wake_at();
            let carrier_deadline = self.carrier.wake_at(self.can_try_carrier());
            let dg_deadline = self.datagram_deadline();
            let sent: Result<(), GuestEnd> = tokio::select! {
                () = shared.leave.notified() => {
                    return self.leave(shared, Instant::now() + GOODBYE_WITHIN).await
                }
                sent = self.writer.sent(), if self.writer.pending.is_some() => match sent {
                    Ok(effect) => {
                        self.written(effect);
                        Ok(())
                    }
                    Err(_) => Err(self.lost()),
                },
                () = stall(self.receiving.deadline()) => return self.waited_out(),
                () = shared.p2p.wake.notified() => Ok(()),
                () = stall(p2p_deadline) => Ok(()),
                () = stall(carrier_deadline) => Ok(()),
                () = stall(dg_deadline) => {
                    let output = self.page.datagram_timer(self.now_us());
                    self.handle_lane_output(output, shared, events).await
                }
                () = stall(Some(self.next_diag_at)) => {
                    self.sample_diagnostics(shared);
                    Ok(())
                }
                event = self.carrier.next_event() => match event {
                    CarrierEvent::Opened(opened) => {
                        let can_try = self.can_try_carrier();
                        if self.carrier.on_opened(
                            opened,
                            can_try,
                            self.p2p_ready || self.active_lane == ActiveLane::DirectUdp,
                            Instant::now(),
                            &mut self.next_dg_attempt,
                            &mut self.page,
                            &mut self.p2p_out.sealed,
                        ) {
                            self.active_lane = ActiveLane::WebTransport;
                        }
                        Ok(())
                    }
                    CarrierEvent::Datagram(mut bytes) => {
                        if self.active_lane == ActiveLane::WebTransport
                            && self.carrier.accepts_datagrams()
                        {
                            let output = self.page.datagram(&mut bytes, self.now_us());
                            self.handle_lane_output(output, shared, events).await
                        } else {
                            Ok(())
                        }
                    }
                    CarrierEvent::Closed => {
                        if self.carrier.on_closed(
                            Instant::now(),
                            &mut self.page,
                            &mut self.p2p_out.sealed,
                        ) {
                            self.enter_relayed_stream(shared);
                        }
                        Ok(())
                    }
                },
                event = self.p2p.next_event(&mut udp_buf) => match event {
                    P2pEvent::Gathered(gathered) => {
                        self.p2p.on_gathered(
                            gathered,
                            &shared.p2p,
                            &mut self.page,
                            &mut self.p2p_out,
                        );
                        self.emit_p2p(shared, events);
                        Ok(())
                    }
                    P2pEvent::Punched(outcome) => {
                        if let Some(punched) = outcome {
                            self.feed_srtt(punched.rtt);
                            self.p2p_ready = true;
                            self.carrier_texts.clear();
                            if self
                                .carrier
                                .preempt(&mut self.page, &mut self.p2p_out.sealed)
                            {
                                self.receiving.wait(Instant::now());
                            }
                        } else {
                            self.p2p_ready = false;
                        }
                        let can_send_hello = self.has_active_video();
                        self.p2p.on_punched(
                            outcome,
                            &shared.p2p,
                            can_send_hello,
                            &mut self.next_dg_attempt,
                            &mut self.page,
                            &mut self.p2p_out,
                        );
                        self.reconcile_p2p_lane(shared);
                        self.emit_p2p(shared, events);
                        Ok(())
                    }
                    P2pEvent::Udp(Ok((len, from))) => {
                        match self.p2p.classify_udp(&udp_buf[..len], from) {
                            UdpAction::Pong(pong, to) => {
                                self.p2p.send_udp_to(&pong, to).await;
                                Ok(())
                            }
                            UdpAction::Datagram => {
                                if self.active_lane == ActiveLane::DirectUdp {
                                    let output =
                                        self.page.datagram(&mut udp_buf[..len], self.now_us());
                                    self.handle_lane_output(output, shared, events).await
                                } else {
                                    Ok(())
                                }
                            }
                            UdpAction::Ignore => Ok(()),
                        }
                    }
                    P2pEvent::Udp(Err(err)) if p2p::is_transient_udp_error(err.kind()) => Ok(()),
                    P2pEvent::Udp(Err(_)) => {
                        self.p2p
                            .on_udp_error(&shared.p2p, &mut self.page, &mut self.p2p_out);
                        self.clear_dropped_datagram_attempt();
                        if shared.p2p.route() == GuestRoute::Relayed {
                            self.p2p_ready = false;
                            self.enter_relayed_stream(shared);
                        }
                        self.emit_p2p(shared, events);
                        Ok(())
                    }
                },
                () = shared.quality.changed.notified() => {
                    painter.quality(shared.quality.status());
                    Ok(())
                }
                () = stall(shared.quality.due_at()), if can_seal => {
                    match shared.quality.take_request(Instant::now()) {
                        Some(request) => self
                            .begin(Media::QualityRequest(request), Written::Nothing)
                            .map_err(|()| self.lost()),
                        None => Ok(()),
                    }
                }
                message = self.read.next() => match self.take(message, shared, painter, events) {
                    Step::Go => Ok(()),
                    Step::Send(bytes) => {
                        self.reply = Some(bytes);
                        Ok(())
                    }
                    Step::Choose(codec) => {
                        self.choose(codec);
                        Ok(())
                    }
                    Step::FlushDatagrams => {
                        let output = self.page.datagram_timer(self.now_us());
                        self.handle_lane_output(output, shared, events).await
                    }
                    Step::End(end) => return end,
                },
                Ok(()) = self.done.changed(), if can_seal => {
                    let frame = *self.done.borrow_and_update();
                    self.begin(Media::Shown(frame), Written::Nothing)
                        .map_err(|()| self.lost())
                }
                () = self.video.owed() => {
                    if let Some(codec) = self.video.take_owed() {
                        if self.is_on_datagrams(shared)
                            && self.active_codec == Some(codec)
                            && codec.video().is_some()
                        {
                            if let Some(frame) = self.last_video_frame {
                                let output =
                                    self.page.datagram_decode_failed(frame, self.now_us());
                                self.handle_lane_output(output, shared, events).await
                            } else {
                                self.choose(codec);
                                Ok(())
                            }
                        } else {
                            self.choose(codec);
                            Ok(())
                        }
                    } else {
                        Ok(())
                    }
                }
                () = stall(self.video.stall_deadline()), if self.writer.pending.is_none() && self.choice.is_none() => {
                    self.video.stalled(Instant::now());
                    Ok(())
                }
                () = self.sound.woken() => {
                    self.sound.due();
                    Ok(())
                }
                () = stall(self.sound.sample_at()) => {
                    self.sound.sample(Instant::now());
                    Ok(())
                }
                () = self.mic.shared.wake.notified() => {
                    self.mic.due();
                    Ok(())
                }
                Some(audio) = self.mic.out_rx.recv(), if can_datagram_mic || can_seal => {
                    if can_datagram_mic {
                        match self.page.send_mic_datagram(&audio) {
                            Ok(Some(datagram)) => {
                                match self.active_lane {
                                    ActiveLane::DirectUdp => {
                                        self.p2p.send_datagrams(&[datagram]).await;
                                    }
                                    ActiveLane::WebTransport => {
                                        self.carrier.send_datagrams(&[datagram]);
                                    }
                                    ActiveLane::None => {}
                                }
                                Ok(())
                            }
                            Ok(None) if can_seal => self
                                .begin(Media::MicAudio(audio), Written::Nothing)
                                .map_err(|()| self.lost()),
                            Ok(None) => Ok(()),
                            Err(_) => Err(self.lost()),
                        }
                    } else {
                        self.begin(Media::MicAudio(audio), Written::Nothing)
                            .map_err(|()| self.lost())
                    }
                }
                (pointer, is_move) = next_pointer(shared, self.last_move), if can_seal || can_datagram_input => {
                    if can_datagram_input {
                        match self
                            .page
                            .datagram_send_input(Media::Pointer(pointer), self.now_us())
                        {
                            Ok(output) => {
                                self.written(Written::Pointer { pointer, is_move });
                                self.handle_lane_output(output, shared, events).await
                            }
                            Err(_) => Err(self.lost()),
                        }
                    } else {
                        self.begin(Media::Pointer(pointer), Written::Pointer { pointer, is_move })
                            .map_err(|()| self.lost())
                    }
                }
                () = stall(feedback_deadline), if can_seal => {
                    match self.page.take_feedback() {
                        Ok(Some(bytes)) => {
                            self.writer.begin(bytes, Written::Nothing);
                            self.last_feedback = Some(Instant::now());
                            Ok(())
                        }
                        Ok(None) => Ok(()),
                        Err(_) => Err(self.lost()),
                    }
                }
            };
            if let Err(end) = sent {
                return if shared.has_left.load(Ordering::Acquire) {
                    GuestEnd::Disconnected
                } else {
                    end
                };
            }
        }
    }

    async fn handle_lane_output(
        &mut self,
        output: LaneOutput,
        shared: &Shared,
        events: &dyn GuestEvents,
    ) -> Result<(), GuestEnd> {
        if !output.datagrams.is_empty() {
            match self.active_lane {
                ActiveLane::DirectUdp => self.p2p.send_datagrams(&output.datagrams).await,
                ActiveLane::WebTransport => self.carrier.send_datagrams(&output.datagrams),
                ActiveLane::None => {}
            }
        }
        for video in output.frames {
            if self.has_chosen_video {
                self.ledger.received_datagram(video.frame);
                self.last_video_frame = Some(video.frame);
                self.receiving.complete(Instant::now());
                self.video.push(&video, Instant::now());
                if self.video.waiting_for_key() {
                    self.receiving.wait(Instant::now());
                }
            }
        }
        for sound in output.sounds {
            self.sound.heard(&sound);
        }
        // Enqueue stream-fallback inputs strictly BEFORE SILENT to preserve Noise nonce order.
        for sealed in output.stream_inputs {
            self.p2p_out.sealed.push_back(sealed);
        }
        if let Some(silent) = output.stream {
            self.p2p_out.sealed.push_back(silent);
            self.drain_input_fallback();
            match self.active_lane {
                ActiveLane::DirectUdp => {
                    self.p2p.on_datagram_silent(&shared.p2p);
                    if shared.p2p.route() == GuestRoute::Relayed {
                        self.p2p_ready = false;
                        self.enter_relayed_stream(shared);
                    }
                    self.emit_p2p(shared, events);
                }
                ActiveLane::WebTransport => {
                    if self.carrier.on_datagram_silent(Instant::now()) {
                        self.enter_relayed_stream(shared);
                    }
                }
                ActiveLane::None => {}
            }
        }
        Ok(())
    }

    fn drain_input_fallback(&mut self) {
        while let Ok(Some(sealed)) = self.page.take_input_fallback() {
            self.p2p_out.sealed.push_back(sealed);
        }
    }

    fn feedback_deadline(&self) -> Option<Instant> {
        self.page.feedback_pending().then(|| {
            self.last_feedback
                .map_or_else(Instant::now, |last| last + FEEDBACK_EVERY)
        })
    }

    fn begin(&mut self, media: Media, effect: Written) -> Result<(), ()> {
        let sealed = self.page.seal(&media).map_err(|_| ())?;
        self.writer.begin(sealed, effect);
        Ok(())
    }

    fn written(&mut self, effect: Written) {
        match effect {
            Written::Nothing | Written::Sealed => {}
            Written::Pointer { pointer, is_move } => {
                self.last_sent = Some(pointer);
                if is_move {
                    self.last_move = Some(Instant::now());
                }
            }
            Written::Choice(codec) if codec.video().is_some() => {
                self.receiving.wait(Instant::now());
            }
            Written::Choice(_) => {}
        }
    }

    fn take(
        &mut self,
        message: Option<Result<Message, tungstenite::Error>>,
        shared: &Shared,
        painter: &Painter,
        events: &dyn GuestEvents,
    ) -> Step {
        match message {
            Some(Ok(Message::Binary(bytes))) => self.step(&bytes, shared, painter, events),
            Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => Step::Go,
            Some(Ok(Message::Text(text))) => {
                if let Some(reply) = p2p::parse_relay_probe_reply(&text) {
                    self.p2p.on_probe_reply(reply, &shared.p2p);
                } else if let Some(reply) = carrier::parse_reply(&text) {
                    self.carrier.on_reply(reply);
                }
                Step::Go
            }
            Some(Ok(Message::Close(Some(frame))))
                if u16::from(frame.code) == GUEST_CLOSE_REFUSED =>
            {
                Step::End(GuestEnd::Refused)
            }
            Some(Ok(Message::Close(_)) | Err(_)) | None => Step::End(self.lost()),
        }
    }

    fn step(
        &mut self,
        bytes: &[u8],
        shared: &Shared,
        painter: &Painter,
        events: &dyn GuestEvents,
    ) -> Step {
        let Ok(step) = self.page.take(bytes) else {
            return Step::End(self.damaged());
        };
        match step {
            PageStep::Send(proof) => {
                let now = Instant::now();
                let rtt = now.saturating_duration_since(self.started);
                self.feed_srtt(rtt);
                self.diag.set_handshake_rtt_ms(rtt.as_secs_f64() * 1000.0);
                self.proof_sent_at = Some(now);
                Step::Send(proof)
            }
            PageStep::Answer(GuestAnswer::Accepted { input }) => {
                if let Some(sent_at) = self.proof_sent_at.take() {
                    let rtt = Instant::now().saturating_duration_since(sent_at);
                    self.feed_srtt(rtt);
                    self.diag.set_handshake_rtt_ms(rtt.as_secs_f64() * 1000.0);
                }
                self.is_admitted = true;
                self.receiving.admitted(Instant::now());
                self.diag.record_event(DiagEvent::Admitted { input });
                // Taken before the shell is told, so that a pointer given at once is sent.
                shared.is_granted.store(input, Ordering::Release);
                let host_supported = self.page.host_supports_direct_p2p();
                let can_send_hello = self.has_active_video();
                self.p2p.on_admitted(
                    host_supported,
                    &shared.p2p,
                    can_send_hello,
                    &mut self.next_dg_attempt,
                    &mut self.page,
                    &mut self.p2p_out,
                );
                self.emit_p2p(shared, events);
                tell(events, GuestState::Connected { input });
                Step::Go
            }
            PageStep::Receiving(_) => {
                self.receiving.progress(Instant::now());
                Step::Go
            }
            PageStep::Answer(GuestAnswer::Busy) => Step::End(GuestEnd::Busy),
            PageStep::Answer(GuestAnswer::Unavailable) => Step::End(GuestEnd::Unavailable),
            // A host sends JPEG at any time, also to a guest that chose H.264: before it read
            // the choice, or once its encoder gave up.
            PageStep::Media(Media::Jpeg(jpeg)) => match picture::check(&jpeg) {
                Ok(()) => {
                    self.receiving.complete(Instant::now());
                    self.jpeg_bytes_window = self
                        .jpeg_bytes_window
                        .saturating_add(jpeg.bytes.len() as u64);
                    self.jpeg_frames_window = self.jpeg_frames_window.saturating_add(1);
                    if jpeg.width > 0 && jpeg.height > 0 {
                        self.jpeg_last_dims = Some((u32::from(jpeg.width), u32::from(jpeg.height)));
                    }
                    let received = jpeg.frame.map(|frame| self.ledger.received(frame));
                    if let Some(Err(_)) = received {
                        return Step::End(GuestEnd::Damaged);
                    }
                    let asks_key_frame = self.video.jpeg();
                    painter.offer(jpeg);
                    match asks_key_frame {
                        Some(codec) => Step::Choose(codec),
                        None => Step::Go,
                    }
                }
                Err(_) => Step::End(GuestEnd::Damaged),
            },
            // A shown is a guest's word, never a host's: the page refuses one too.
            PageStep::Media(Media::Shown(_)) => Step::End(GuestEnd::Damaged),
            // A host offers its codecs and its sound once, before any frame. This guest chooses
            // the best video codec its host offered that the shell's presenter decodes, and says
            // JPEG otherwise, where the page says nothing; the host goes on in JPEG either way.
            // It listens once it may (`serve`).
            PageStep::Media(Media::Offer(offered)) => {
                shared.quality.offered(offered & OFFERS_QUALITY != 0);
                if offered & OFFERS_SOUND != 0 {
                    self.sound.offered();
                }
                let codec = self.video.choose(offered);
                self.has_chosen_video = codec != Codec::Jpeg;
                if self.page.pre_negotiated_codec() == Some(codec) && codec.video().is_some() {
                    self.active_codec = Some(codec);
                    self.receiving.wait(Instant::now());
                    self.diag.record_event(DiagEvent::CodecChange { codec });
                    Step::Go
                } else {
                    Step::Choose(codec)
                }
            }
            PageStep::Media(Media::Video(video)) if self.has_chosen_video => {
                if self.ledger.received(video.frame).is_err() {
                    return Step::End(GuestEnd::Damaged);
                }
                self.last_video_frame = Some(video.frame);
                self.receiving.complete(Instant::now());
                self.video.push(&video, Instant::now());
                if self.video.waiting_for_key() {
                    self.receiving.wait(Instant::now());
                }
                Step::Go
            }
            // The reader takes sound only once this guest said it listens.
            PageStep::Media(Media::Sound(sound)) => {
                self.sound.heard(&sound);
                Step::Go
            }
            // A choice, a listen and a key are a guest's words, and video comes only to a guest
            // that chose it: the page refuses each too.
            PageStep::Media(
                Media::Choose(_)
                | Media::Listen
                | Media::Video(_)
                | Media::QualityRequest(_)
                | Media::ReceiveProgressEnabled
                | Media::ReceiveProgress(_)
                | Media::Key(_)
                | Media::ButtonPointer(_)
                | Media::Motion(_)
                | Media::Wheel(_)
                | Media::CursorMode(_)
                | Media::Cursor(_)
                | Media::DiagnosticsMode(_)
                | Media::MicRequest(_)
                | Media::MicAudio(_),
            ) => Step::End(GuestEnd::Damaged),
            PageStep::Media(Media::OfferExt(bits)) => {
                if bits & OFFERS_EXT_DIAGNOSTICS != 0 {
                    if let Ok(sealed) = self.page.seal(&Media::DiagnosticsMode(true)) {
                        self.p2p_out.sealed.push_back(sealed);
                        self.diag.record_event(DiagEvent::DiagnosticsEnabled);
                    }
                }
                if bits & OFFERS_EXT_MICROPHONE != 0 {
                    self.mic.offered();
                }
                Step::Go
            }
            PageStep::Media(Media::MicState(state)) => match self.mic.on_host_state(state) {
                Ok(()) => Step::Go,
                Err(()) => Step::End(GuestEnd::Damaged),
            },
            PageStep::Media(Media::PaceStats(stats)) => {
                if stats.rtt_ms > 0 {
                    self.page
                        .set_datagram_srtt_us(u64::from(stats.rtt_ms) * 1000);
                }
                self.diag.update_pace_stats(stats);
                Step::Go
            }
            PageStep::Media(Media::QualityState(state)) => {
                self.diag.update_quality_state(state);
                if let Some(status) = shared.quality.receive(state) {
                    painter.quality(status);
                }
                Step::Go
            }
            PageStep::Media(Media::P2pConsent(consent)) => {
                let can_send_hello = self.has_active_video();
                self.p2p.on_host_consent(
                    consent,
                    &shared.p2p,
                    can_send_hello,
                    &mut self.next_dg_attempt,
                    &mut self.page,
                    &mut self.p2p_out,
                );
                self.reconcile_p2p_lane(shared);
                self.emit_p2p(shared, events);
                Step::Go
            }
            PageStep::Media(Media::P2pCandidates(candidates)) => {
                self.p2p.on_host_candidates(candidates, &shared.p2p);
                self.emit_p2p(shared, events);
                Step::Go
            }
            // A host sends no pointer, and WebRTC signaling is browser-only; ignore both.
            PageStep::Media(Media::Pointer(_) | Media::P2pRtcSignal(_)) | PageStep::Pending => {
                Step::Go
            }
            PageStep::Datagram(lane_step) => {
                let flush_datagrams = matches!(lane_step, LaneStep::Switched { .. });
                match self.active_lane {
                    ActiveLane::WebTransport => {
                        let effect = self.carrier.on_lane_step(
                            lane_step,
                            Instant::now(),
                            &mut self.p2p_out.sealed,
                        );
                        if flush_datagrams {
                            shared.quality.cap_auto_fps(0);
                            self.diag.record_event(DiagEvent::CarrierSwitch {
                                path: GuestPath::WebTransport,
                            });
                        }
                        if effect.back_on_stream {
                            self.enter_relayed_stream(shared);
                        }
                        if effect.attempt_ended {
                            self.active_lane = ActiveLane::None;
                            self.drain_input_fallback();
                        }
                    }
                    ActiveLane::DirectUdp => {
                        let attempt_ended =
                            matches!(lane_step, LaneStep::Refused(_) | LaneStep::Ended { .. });
                        let back_on_stream =
                            matches!(lane_step, LaneStep::Ended { from: Some(_), .. });
                        self.p2p
                            .on_lane_step(lane_step, &shared.p2p, &mut self.p2p_out);
                        if flush_datagrams {
                            shared.quality.cap_auto_fps(0);
                            let path = self.current_path(shared);
                            self.diag.record_event(DiagEvent::CarrierSwitch { path });
                        }
                        if back_on_stream {
                            self.enter_relayed_stream(shared);
                        }
                        if attempt_ended {
                            self.datagram_hello_in_flight = false;
                            self.active_lane = ActiveLane::None;
                            self.drain_input_fallback();
                        }
                        if shared.p2p.route() == GuestRoute::Relayed && self.p2p_ready {
                            self.p2p_ready = false;
                            if !back_on_stream {
                                self.enter_relayed_stream(shared);
                            }
                        }
                        self.emit_p2p(shared, events);
                    }
                    ActiveLane::None => {}
                }
                if flush_datagrams {
                    Step::FlushDatagrams
                } else {
                    Step::Go
                }
            }
        }
    }

    fn choose(&mut self, codec: Codec) {
        self.active_codec = Some(codec);
        self.has_chosen_video |= codec.video().is_some();
        self.diag.record_event(DiagEvent::CodecChange { codec });
        if codec == Codec::Jpeg {
            self.video.end_attempt();
        }
        self.choice = Some(codec);
    }

    /// Before the host let this guest in, anything wrong is a refusal, as the page tells it.
    fn damaged(&self) -> GuestEnd {
        if self.is_admitted {
            GuestEnd::Damaged
        } else {
            GuestEnd::Refused
        }
    }

    /// A connection lost before the host let this guest in is tried again within recovery's
    /// tries, as one that never opened is, so it ends as unreachable.
    fn lost(&self) -> GuestEnd {
        if self.is_admitted {
            GuestEnd::Closed
        } else {
            GuestEnd::Unreachable
        }
    }

    /// A link that is over leaves its guest waiting at the relay with no host to answer, so a
    /// session never let in whose hello went unanswered for the whole wait is refused and dials
    /// no more (the page's `waitRanOut`). Any other wait that ran out is a transport gone quiet.
    fn waited_out(&self) -> GuestEnd {
        if !self.is_admitted && !self.was_admitted {
            GuestEnd::Refused
        } else {
            self.lost()
        }
    }

    /// The guest's goodbye: its presses and releases still waiting, its held button let go at
    /// the last place it sent, then the close, all by `by`: [`GOODBYE_WITHIN`] after the guest
    /// asked to leave, a message it was sending then included.
    async fn leave(&mut self, shared: &Shared, by: Instant) -> GuestEnd {
        self.mic.stop(false);
        self.diag.record_event(DiagEvent::Disconnected);
        self.carrier.close();
        if let Some(reply) = self.reply.take() {
            self.p2p_out.sealed.push_back(reply);
        }
        let (fallback, silent) = self.page.datagram_end_with_fallback();
        self.p2p_out.sealed.extend(fallback);
        if let Some(silent) = silent {
            self.p2p_out.sealed.push_back(silent);
        }
        let changes = shared.outbox().changes();
        let goodbye = async {
            if self.writer.pending.is_some() {
                let effect = self.writer.sent().await?;
                self.written(effect);
            }
            while let Some(sealed) = self.p2p_out.sealed.pop_front() {
                self.writer.begin(sealed, Written::Nothing);
                let effect = self.writer.sent().await?;
                self.written(effect);
            }
            for pointer in changes {
                self.seal_pointer(pointer).await?;
            }
            if let Some(held) = self.last_sent.filter(|pointer| pointer.down) {
                let up = Pointer {
                    down: false,
                    ..held
                };
                self.seal_pointer(up).await?;
            }
            self.writer
                .sink
                .send(Message::Close(None))
                .await
                .map_err(|_| ())?;
            // Let quinn's EndpointDriver poll once to transmit CONNECTION_CLOSE before the
            // session runtime shuts down.
            tokio::task::yield_now().await;
            Ok::<(), ()>(())
        };
        let _ = timeout_at(by, goodbye).await;
        GuestEnd::Disconnected
    }

    /// A pointer sent as the guest leaves, which nothing more is raced against.
    async fn seal_pointer(&mut self, pointer: Pointer) -> Result<(), ()> {
        self.begin(
            Media::Pointer(pointer),
            Written::Pointer {
                pointer,
                is_move: false,
            },
        )?;
        let effect = self.writer.sent().await?;
        self.written(effect);
        Ok(())
    }
}

/// Routes the open WebTransport carrier's single-leg QUIC RTT (viewer <-> relay) into
/// `PageSession`'s carrier RTT slot when WebTransport is active, keeping authenticated E2E
/// `srtt_us` untouched.
fn record_webtransport_rtt(
    page: &mut PageSession,
    active_lane: ActiveLane,
    wt_rtt: Option<Duration>,
) {
    if active_lane == ActiveLane::WebTransport {
        if let Some(rtt) = wt_rtt {
            let us = u64::try_from(rtt.as_micros()).unwrap_or(u64::MAX);
            if us > 0 {
                page.set_datagram_carrier_rtt_us(us);
            }
        }
    }
}

/// Returns at `deadline`, the end of the wait the video is in, and never while it waits for
/// nothing. The deadline is read again each time round the loop, so a wait a report ended
/// early is only looked at again.
async fn stall(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// The next pointer to send, once it may go: a press or a release at once, a move once the
/// last move is old enough. Nothing is taken from the outbox until it is returned, so a pointer
/// is not lost when another branch wins.
async fn next_pointer(shared: &Shared, last_move: Option<Instant>) -> (Pointer, bool) {
    loop {
        let next = shared.outbox().take(Instant::now(), last_move);
        match next {
            Next::Send { pointer, is_move } => return (pointer, is_move),
            Next::Wait(due) => {
                tokio::select! {
                    () = tokio::time::sleep_until(due) => {}
                    () = shared.pointed.notified() => {}
                }
            }
            Next::Empty => shared.pointed.notified().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facade::{GuestPicture, GuestSession, QualityStatus};
    use rdx_guest::{
        decode_message, encode_offer, encode_offer_ext, encode_pace_stats, host, judge, Control,
        Deadline, GuestLink, GuestMessage, HostHello, LiveLink, Now, PaceBottleneck, PaceCutReason,
        PaceLaneKind, PaceStats, Psk,
    };
    use std::time::{Instant as StdInstant, SystemTime};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    struct StateSink(mpsc::UnboundedSender<GuestState>);
    impl GuestEvents for StateSink {
        fn on_guest_state(&self, state: GuestState) {
            let _ = self.0.send(state);
        }
        fn on_guest_picture(&self, _: GuestPicture) {}
        fn on_guest_quality(&self, _: QualityStatus) {}
    }

    /// When a host advertises `OFFERS_EXT_DIAGNOSTICS`, the native guest viewer opts in with
    /// `DiagnosticsMode(true)`, accepts `PaceStats` without tearing down the session, populates
    /// `GuestSession::stats()`, and exports a privacy-safe diagnostic text without link secrets,
    /// IDs, IPs, or ports.
    #[tokio::test]
    async fn guest_opts_into_diagnostics_accepts_pace_stats_and_exports_privacy_safe_snapshot() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let link = GuestLink::mint().unwrap();
        let link_id = link.id().text().to_owned();
        let link_secret = link.fragment().as_str().to_owned();
        let url_text = format!("http://{addr}/g/{link_id}#{link_secret}");

        let (state_tx, mut state_rx) = mpsc::unbounded_channel();
        let session = GuestSession::open_with_viewport(
            url_text,
            390,
            844,
            2000,
            120,
            Arc::new(StateSink(state_tx)),
        )
        .unwrap();

        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let now = Now {
            mono: StdInstant::now(),
            wall: SystemTime::now(),
        };
        let live = LiveLink::new(
            Psk::of(&link),
            Control::ViewOnly,
            Deadline::new(
                now.mono + Duration::from_secs(60),
                now.wall + Duration::from_secs(60),
            ),
        );
        let judgment = judge(Some(&live), now).expect("admitted");
        let hello = HostHello {
            instance: "a".repeat(64).parse().unwrap(),
            session: [9; 32],
        };
        let msg1 = match ws.next().await.unwrap().unwrap() {
            Message::Binary(b) => b,
            other => panic!("expected binary hello, got {other:?}"),
        };
        let (answering, msg2) = host::Hello::read(&msg1)
            .unwrap()
            .answer(&judgment, &hello)
            .unwrap();
        ws.send(Message::Binary(msg2.into())).await.unwrap();
        let msg3 = match ws.next().await.unwrap().unwrap() {
            Message::Binary(b) => b,
            other => panic!("expected binary proof, got {other:?}"),
        };
        let (mut channel, asked) = answering.confirm(&msg3).unwrap();
        let accepted = channel
            .seal(&GuestAnswer::settle(Control::ViewOnly, asked).bytes())
            .unwrap();
        ws.send(Message::Binary(accepted.into())).await.unwrap();

        // Offer quality + extended diagnostics capability.
        let offer = channel
            .seal(&encode_offer(OFFERS_QUALITY).unwrap())
            .unwrap();
        let offer_ext = channel
            .seal(&encode_offer_ext(OFFERS_EXT_DIAGNOSTICS).unwrap())
            .unwrap();
        ws.send(Message::Binary(offer.into())).await.unwrap();
        ws.send(Message::Binary(offer_ext.into())).await.unwrap();

        // Wait until the guest sends `Media::DiagnosticsMode(true)`.
        let mut saw_diag_mode = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !saw_diag_mode {
            let msg = timeout_at(deadline, ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if let Message::Binary(bytes) = msg {
                let plain = channel.open(&bytes).unwrap();
                if let Ok(GuestMessage::Media(Media::DiagnosticsMode(true))) =
                    decode_message(&plain)
                {
                    saw_diag_mode = true;
                }
            }
        }
        assert!(
            saw_diag_mode,
            "guest must opt in with DiagnosticsMode(true)"
        );

        // Send a PaceStats snapshot and ensure the guest accepts it cleanly without ending.
        let pace = PaceStats {
            on_datagrams: false,
            stalled: false,
            dg_held: false,
            proxied: true,
            lane_kind: PaceLaneKind::None,
            bottleneck: PaceBottleneck::Queue,
            last_cut_reason: PaceCutReason::Queue,
            max_qp: 31,
            target_kbps: 15_000,
            measured_kbps: 14_200,
            carry_cap_kbps: 18_000,
            ceiling_kbps: 20_000,
            rtt_ms: 24,
            min_rtt_ms: 19,
            jitter_ms: 4,
            queue_ms: 6,
            fec_overhead_permille: 0,
            encode_ms: 5,
            sizer_cap_permille: 1000,
            target_fps: 60,
            in_flight: 1,
            cuts: 1,
            loss_cuts: 0,
            stall_cuts: 0,
            raises: 2,
        };
        let sealed_pace = channel.seal(&encode_pace_stats(&pace)).unwrap();
        ws.send(Message::Binary(sealed_pace.into())).await.unwrap();

        let stats_deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let stats = session.stats();
            if stats.rtt_ms == Some(24) && stats.host_target_kbps == Some(15_000) {
                assert_eq!(stats.min_rtt_ms, Some(19));
                assert_eq!(stats.jitter_ms, Some(4));
                assert_eq!(stats.host_bottleneck.as_deref(), Some("queue"));
                assert_eq!(stats.host_last_cut_reason.as_deref(), Some("queue"));
                break;
            }
            assert!(
                Instant::now() < stats_deadline,
                "timed out waiting for PaceStats to update GuestStats: {stats:?}"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        let export = session.diagnostics();
        assert!(export.contains("RDX Guest Diagnostics\n"));
        assert!(export.contains("diagnostics_enabled"));
        assert!(export.contains("bottleneck=queue last_cut=queue"));
        for sensitive in [
            "127.0.0.1",
            &addr.port().to_string(),
            &link_id,
            &link_secret,
            "http://",
        ] {
            assert!(
                !export.contains(sensitive),
                "diagnostics export must not leak {sensitive}: {export}"
            );
        }

        // Verify session remained connected (never ended with Damaged) until disconnect.
        session.disconnect();
        let mut ended = None;
        while let Ok(Some(state)) = timeout(Duration::from_secs(3), state_rx.recv()).await {
            if let GuestState::Ended { end, .. } = state {
                ended = Some(end);
                break;
            }
        }
        assert_eq!(ended, Some(GuestEnd::Disconnected));
    }

    /// H33: `Connection::leave` transmits the sealed `SILENT(Carrier)` returned by
    /// `datagram_end_with_fallback()` when a `DATAGRAM_HELLO` is unanswered, keeping Noise
    /// transport nonces synchronized for subsequent goodbye button-release messages.
    #[tokio::test]
    async fn leave_sends_silent_carrier_on_unanswered_hello_preserving_noise_nonces() {
        use rdx_guest::datagram::{FromPage, Silence};
        use rdx_guest::VideoCodec;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let link = GuestLink::mint().unwrap();
        let url_text = format!(
            "http://{addr}/g/{}#{}",
            link.id().text(),
            link.fragment().as_str()
        );
        let url = GuestUrl::parse(&url_text).unwrap();
        let dial_addr = url.dial();

        let accept = async {
            let (server_tcp, _) = listener.accept().await.expect("server tcp");
            tokio_tungstenite::accept_async(server_tcp)
                .await
                .expect("server ws")
        };
        let (client_res, mut server_ws) = tokio::join!(dial::connect(&dial_addr), accept);
        let client_ws = client_res.expect("client ws");

        let (mut page, msg1) = PageSession::start(
            link.id().text().as_bytes(),
            link.fragment().as_str().as_bytes(),
            GuestRequest::new(true),
        )
        .unwrap();
        let now = Now {
            mono: StdInstant::now(),
            wall: SystemTime::now(),
        };
        let live = LiveLink::new(
            Psk::of(&link),
            Control::Input,
            Deadline::new(
                now.mono + Duration::from_secs(60),
                now.wall + Duration::from_secs(60),
            ),
        );
        let judgment = judge(Some(&live), now).expect("admitted");
        let hello = HostHello {
            instance: "a".repeat(64).parse().unwrap(),
            session: [9; 32],
        };
        let (answering, msg2) = host::Hello::read(&msg1)
            .unwrap()
            .answer(&judgment, &hello)
            .unwrap();
        let PageStep::Send(msg3) = page.take(&msg2).unwrap() else {
            panic!("expected msg3");
        };
        let (mut channel, asked) = answering.confirm(&msg3).unwrap();
        let accepted = channel
            .seal(&GuestAnswer::settle(Control::Input, asked).bytes())
            .unwrap();
        assert!(matches!(page.take(&accepted), Ok(PageStep::Answer(_))));
        let offer = channel
            .seal(&encode_offer(VideoCodec::H264.bit()).unwrap())
            .unwrap();
        assert!(matches!(
            page.take(&offer),
            Ok(PageStep::Media(Media::Offer(_)))
        ));
        let choose = page.seal(&Media::Choose(Codec::H264)).unwrap();
        channel.open(&choose).unwrap();

        // Send an unanswered DATAGRAM_HELLO so `datagram_end_with_fallback()` seals SILENT(Carrier).
        let dg_hello = page.datagram_hello(0, 1148, 1148).unwrap();
        assert!(matches!(
            decode_message(&channel.open(&dg_hello).unwrap()),
            Ok(GuestMessage::Datagram(FromPage::Hello(_)))
        ));

        let (write, read) = client_ws.split();
        let (ledger, done) = Ledger::new();
        let (state_tx, _state_rx) = mpsc::unbounded_channel();
        let painter = Painter::start(Arc::new(StateSink(state_tx)), Arc::clone(&ledger)).unwrap();
        let video = Video::new(Arc::clone(&ledger), painter.showing());
        let started_at = Instant::now();
        let mut conn = Connection {
            writer: Writer {
                sink: write,
                pending: None,
            },
            reply: None,
            choice: None,
            read,
            page,
            started: started_at,
            proof_sent_at: None,
            p2p: GuestP2p::new(&dial_addr),
            p2p_out: p2p::Out::default(),
            carrier: GuestCarrier::new(true),
            carrier_texts: VecDeque::new(),
            active_lane: ActiveLane::WebTransport,
            p2p_ready: false,
            datagram_hello_in_flight: false,
            next_dg_attempt: 1,
            active_codec: Some(Codec::H264),
            last_video_frame: None,
            is_admitted: true,
            was_admitted: true,
            has_chosen_video: true,
            last_move: None,
            last_sent: Some(Pointer {
                x: 42,
                y: 84,
                down: true,
            }),
            receiving: receiving::Watch::authenticating(started_at),
            last_feedback: None,
            video,
            sound: Lane::new(sound::GuestSound::new()),
            mic: MicLane::new(mic::GuestMic::new()),
            ledger,
            done,
            diag: Arc::new(Collector::new()),
            last_diag_at: started_at,
            next_diag_at: started_at + DIAG_SAMPLE_EVERY,
            jpeg_bytes_window: 0,
            jpeg_frames_window: 0,
            jpeg_last_dims: None,
        };
        let shared = Shared::default();
        let end = conn.leave(&shared, Instant::now() + GOODBYE_WITHIN).await;
        assert_eq!(end, GuestEnd::Disconnected);

        // Server must decrypt SILENT(Carrier) first and then the goodbye button release.
        let mut decoded = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while let Ok(Some(Ok(msg))) = timeout_at(deadline, server_ws.next()).await {
            match msg {
                Message::Binary(bytes) => {
                    let plain = channel
                        .open(&bytes)
                        .expect("Noise nonces must stay synchronized across leave()");
                    decoded.push(decode_message(&plain).expect("valid guest message"));
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        assert_eq!(
            decoded.len(),
            2,
            "expected SILENT(Carrier) + button release: {decoded:?}"
        );
        assert!(matches!(
            decoded[0],
            GuestMessage::Datagram(FromPage::Silent(s)) if s.reason == Silence::Carrier
        ));
        assert_eq!(
            decoded[1],
            GuestMessage::Media(Media::Pointer(Pointer {
                x: 42,
                y: 84,
                down: false,
            }))
        );
    }

    /// Single-leg QUIC/WebTransport carrier RTT (viewer <-> relay) must populate `carrier_rtt_us`
    /// without overwriting authenticated end-to-end `srtt_us` or leaking into E2E SRTT on a
    /// cold-start session.
    #[test]
    fn webtransport_carrier_rtt_does_not_clobber_end_to_end_srtt() {
        let link = GuestLink::mint().expect("random source");
        let (mut page, _hello) = PageSession::start(
            link.id().text().as_bytes(),
            link.fragment().as_bytes(),
            GuestRequest::new(true),
        )
        .expect("start");

        // Cold-start before E2E SRTT exists: single-leg carrier RTT must not populate E2E srtt_us.
        record_webtransport_rtt(
            &mut page,
            ActiveLane::WebTransport,
            Some(Duration::from_millis(8)),
        );
        assert_eq!(page.datagram_carrier_rtt_us(), Some(8_000));
        assert_eq!(page.datagram_stats().srtt_us, 0);

        // Once E2E SRTT is established (e.g. 140 ms from handshake / PaceStats), periodic 1 Hz
        // WebTransport QUIC RTT sampling (8 ms viewer <-> relay) must never overwrite E2E srtt_us.
        page.set_datagram_srtt_us(140_000);
        record_webtransport_rtt(
            &mut page,
            ActiveLane::WebTransport,
            Some(Duration::from_millis(9)),
        );
        assert_eq!(page.datagram_carrier_rtt_us(), Some(9_000));
        assert_eq!(page.datagram_stats().srtt_us, 140_000);

        // Non-WebTransport lanes ignore WebTransport carrier RTT updates.
        record_webtransport_rtt(
            &mut page,
            ActiveLane::DirectUdp,
            Some(Duration::from_millis(25)),
        );
        assert_eq!(page.datagram_carrier_rtt_us(), Some(9_000));
        assert_eq!(page.datagram_stats().srtt_us, 140_000);
    }
}
