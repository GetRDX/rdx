//! End-to-end bilateral Direct UDP P2P integration tests with a real WebTransport splice,
//! real `GuestService` host, and a simulated native guest (`PageSession` + real UDP sockets):
//!
//! 1. Single-side consent (host-only or guest-only) never opens UDP / stays Relayed.
//! 2. Bilateral consent queries the splice's demuxed reflexive probe, exchanges encrypted
//!    candidates, punches simultaneously over real UDP, and upgrades to Direct UDP datagram video.
//! 3. 1-click revoke from EITHER side (host or guest) immediately tears down UDP and reverts
//!    video seamlessly to the Relayed WebSocket stream without dropping the session.
//! 4. Older peers (`caps == 0` or guests that never send `P2pConsent`) stay Relayed cleanly even
//!    when host Direct P2P consent is enabled.

#![cfg(feature = "webtransport")]

use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc as std_mpsc, Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime},
};

use ed25519_dalek::SigningKey;
use futures_util::{SinkExt, StreamExt};
use rdx_guest::{
    datagram::{Fallback, Refusal},
    p2p::{PunchDir, PunchKeys, PunchKind, PunchPacket},
    Codec, Control, GuestAnswer, GuestLink, GuestRequest, LaneStep, Media, P2pCandidate,
    P2pCandidateKind, P2pCandidates, P2pConsent, PageSession, PageStep, Picture, Pointer,
    VideoCodec,
};
use rdx_guest_link::{
    lane::RelayText,
    p2p::{gather_lan_candidates, probe_reflexive, punch_simultaneous},
    sign, Clock, DesktopFault, FrameWake, GuestService, Latched, LinkEvent, LinkEventKind,
    MintRequest, Minted, ServiceConfig, SessionSummary, SharedDesktop, Splice, VideoFault,
    VideoFrame, VideoPoll, VideoRate, VideoSource, WebTransport,
};
use tokio::{
    net::{TcpStream, UdpSocket},
    sync::mpsc,
};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const WAIT: Duration = Duration::from_secs(10);
const QUIET: Duration = Duration::from_millis(350);
const HELLO_RETRY_DELAY: Duration = Duration::from_millis(150);
const MAX_HELLO_RETRIES: u8 = 12;
const SIDE: u16 = 64;

struct Manual {
    mono: Instant,
    wall: SystemTime,
    offset_ms: AtomicU64,
}

impl Manual {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            mono: Instant::now(),
            wall: SystemTime::now(),
            offset_ms: AtomicU64::new(0),
        })
    }

    fn advance(&self, by: Duration) {
        let ms = u64::try_from(by.as_millis()).expect("ms");
        self.offset_ms.fetch_add(ms, Ordering::SeqCst);
    }

    fn us(&self) -> u64 {
        self.offset_ms.load(Ordering::SeqCst) * 1000
    }

    fn clock(self: &Arc<Self>) -> Clock {
        let manual = Arc::clone(self);
        Arc::new(move || {
            let offset = Duration::from_millis(manual.offset_ms.load(Ordering::SeqCst));
            rdx_guest::Now {
                mono: manual.mono + offset,
                wall: manual.wall + offset,
            }
        })
    }
}

#[derive(Default)]
struct ScreenState {
    colour: [u8; 3],
    count: u64,
    wake: Option<FrameWake>,
    output_wake: Option<FrameWake>,
    pending: Option<VideoPoll>,
    encoded: u32,
}

#[derive(Clone, Default)]
struct Screen(Arc<Mutex<ScreenState>>);

impl Screen {
    fn show(&self, colour: [u8; 3]) {
        let wake = {
            let mut screen = self.0.lock().unwrap();
            screen.colour = colour;
            screen.count += 1;
            screen.wake.clone()
        };
        if let Some(wake) = wake {
            wake.frame();
        }
    }
}

struct Desktop {
    screen: Screen,
    summaries: std_mpsc::Sender<SessionSummary>,
    given: u64,
}

struct Painter {
    screen: Screen,
    seen: u64,
}

impl SharedDesktop for Desktop {
    fn begin(&mut self) -> Result<(), DesktopFault> {
        Ok(())
    }

    fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
        let screen = self.screen.0.lock().unwrap();
        let is_new = screen.count > self.given;
        self.given = screen.count;
        let [r, g, b] = screen.colour;
        Ok(is_new.then(|| Picture {
            width: SIDE,
            height: SIDE,
            rgba: [r, g, b, 0xff].repeat(usize::from(SIDE) * usize::from(SIDE)),
        }))
    }

    fn point(&mut self, _: Pointer, _: (u16, u16)) -> Result<(), DesktopFault> {
        Ok(())
    }

    fn end(&mut self) {}

    fn video(&mut self) -> Option<Box<dyn VideoSource>> {
        Some(Box::new(Painter {
            screen: self.screen.clone(),
            seen: 0,
        }))
    }

    fn watch(&mut self, wake: FrameWake) {
        self.screen.0.lock().unwrap().wake = Some(wake);
    }

    fn summary(&mut self, summary: &SessionSummary) {
        let _ = self.summaries.send(summary.clone());
    }
}

impl VideoSource for Painter {
    fn codecs(&self) -> u8 {
        Codec::H264.bit()
    }

    fn latch(&mut self) -> Result<Option<Latched>, VideoFault> {
        let screen = self.screen.0.lock().unwrap();
        let is_new = screen.count > self.seen;
        self.seen = screen.count;
        Ok((screen.count > 0).then_some(Latched {
            width: SIDE,
            height: SIDE,
            is_new,
        }))
    }

    fn submit(&mut self, _: (u16, u16), _: VideoCodec, key: bool) -> Result<(), VideoFault> {
        let wake = {
            let mut screen = self.screen.0.lock().unwrap();
            let mut annex_b = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
            annex_b.extend_from_slice(&screen.colour);
            screen.encoded += 1;
            annex_b.extend_from_slice(&screen.encoded.to_be_bytes());
            screen.pending = Some(VideoPoll::Frame(VideoFrame { key, annex_b }));
            screen.output_wake.clone()
        };
        if let Some(wake) = wake {
            wake.frame();
        }
        Ok(())
    }

    fn poll(&mut self) -> VideoPoll {
        self.screen
            .0
            .lock()
            .unwrap()
            .pending
            .take()
            .unwrap_or(VideoPoll::Pending)
    }

    fn watch_output(&mut self, wake: FrameWake) {
        self.screen.0.lock().unwrap().output_wake = Some(wake);
    }

    fn set_rate(&mut self, _: VideoRate) {}
}

fn forward<T: Send + 'static>(from: std_mpsc::Receiver<T>) -> mpsc::UnboundedReceiver<T> {
    let (to, received) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for item in from {
            if to.send(item).is_err() {
                break;
            }
        }
    });
    received
}

fn plan_key() -> SigningKey {
    SigningKey::from_bytes(&[0x11; 32])
}

fn plan() -> Vec<u8> {
    sign(
        SystemTime::now() + Duration::from_secs(7200),
        &[7; 16],
        &plan_key(),
    )
    .expect("sign")
}

struct Host {
    splice: Splice,
    service: GuestService,
    events: mpsc::UnboundedReceiver<LinkEvent>,
    summaries: mpsc::UnboundedReceiver<SessionSummary>,
    screen: Screen,
    manual: Arc<Manual>,
}

impl Host {
    async fn start() -> Self {
        let any = SocketAddr::from(([127, 0, 0, 1], 0));
        let mut last_err = None;
        let mut bound = None;
        for _ in 0..8 {
            let probe = std::net::UdpSocket::bind(any).expect("probe udp");
            let wt_addr = probe.local_addr().expect("probe addr");
            drop(probe);
            let origin = format!("https://127.0.0.1:{}", wt_addr.port());
            let endpoint = WebTransport::self_signed_rig(wt_addr, &origin).expect("endpoint");
            match Splice::bind_webtransport(any, None, endpoint).await {
                Ok(splice) => {
                    bound = Some(splice);
                    break;
                }
                Err(err) => last_err = Some(err),
            }
        }
        let splice = bound.unwrap_or_else(|| panic!("bind: {last_err:?}"));
        let manual = Manual::new();
        let screen = Screen::default();
        let (summaries, summaries_rx) = std_mpsc::channel();
        let desktop = Desktop {
            screen: screen.clone(),
            summaries,
            given: 0,
        };
        let config = ServiceConfig {
            plan_key: plan_key().verifying_key(),
            clock: manual.clock(),
            owner_session: Arc::new(|| false),
            host_name: "studio".into(),
        };
        let (service, events) = GuestService::start(config, Box::new(desktop)).expect("start");
        Self {
            splice,
            service,
            events: forward(events),
            summaries: forward(summaries_rx),
            screen,
            manual,
        }
    }

    fn mint(&self) -> Minted {
        self.service
            .mint(&MintRequest {
                splice: &format!("ws://{}", self.splice.local_addr()),
                page: "http://127.0.0.1:9",
                plan: &plan(),
                seconds: 3600,
                control: Control::Input,
                sound: false,
                mic: false,
                billing: None,
            })
            .expect("mint")
    }

    async fn waiting(&mut self) {
        loop {
            let event = tokio::time::timeout(WAIT, self.events.recv())
                .await
                .expect("event in time")
                .expect("event");
            if event.kind == LinkEventKind::Waiting {
                return;
            }
        }
    }

    fn has_ended(&mut self) -> bool {
        let mut ended = false;
        while let Ok(event) = self.events.try_recv() {
            ended |= matches!(event.kind, LinkEventKind::SessionEnded(_));
        }
        ended
    }
}

struct NativeGuest {
    socket: Socket,
    page: PageSession,
    pending: VecDeque<PageStep>,
    next_dg_attempt: u8,
}

impl NativeGuest {
    /// Connects to the host's minted link, completes Noise handshake, reads Offer, selects H.264,
    /// and shows + acknowledges one initial stream video frame so stream RTT is measured.
    async fn connect(host: &mut Host, minted: &Minted) -> Self {
        let (path, fragment) = minted.url.split_once('#').expect("fragment");
        let id = path.rsplit('/').next().expect("id");
        let link = GuestLink::parse(id.as_bytes(), fragment.as_bytes()).expect("link");
        let (mut page, m1) = PageSession::start(
            link.id().text().as_bytes(),
            link.fragment().as_bytes(),
            GuestRequest::new(true),
        )
        .expect("start");
        let url = format!(
            "ws://{}/g/{}?side=guest",
            host.splice.local_addr(),
            minted.id.text()
        );
        let (mut socket, _) = connect_async(&url).await.expect("guest ws");
        socket.send(Message::Binary(m1.into())).await.unwrap();
        let m2 = recv_bin(&mut socket).await;
        let PageStep::Send(m3) = page.take(&m2).expect("m2") else {
            panic!("expected m3");
        };
        assert!(
            page.host_supports_direct_p2p(),
            "host advertises DIRECT_P2P"
        );
        socket.send(Message::Binary(m3.into())).await.unwrap();
        let ans = recv_bin(&mut socket).await;
        assert!(matches!(
            page.take(&ans),
            Ok(PageStep::Answer(GuestAnswer::Accepted { input: true }))
        ));

        let mut guest = Self {
            socket,
            page,
            pending: VecDeque::new(),
            next_dg_attempt: 0,
        };
        loop {
            if matches!(guest.next_step().await, PageStep::Media(Media::Offer(_))) {
                break;
            }
        }
        guest.send_media(&Media::Choose(Codec::H264)).await;
        // Drive one relayed H.264 frame and acknowledge it so host measures stream RTT.
        host.screen.show([10, 20, 30]);
        let frame = guest.next_stream_video().await;
        host.manual.advance(Duration::from_millis(30));
        guest.send_media(&Media::Shown(frame)).await;
        guest
    }

    async fn send_media(&mut self, media: &Media) {
        let sealed = self.page.seal(media).expect("seal");
        self.socket
            .send(Message::Binary(sealed.into()))
            .await
            .unwrap();
    }

    async fn send_direct_hello(&mut self) {
        let dg_hello = self
            .page
            .datagram_hello_direct(self.next_dg_attempt, 1148)
            .expect("datagram_hello_direct");
        self.next_dg_attempt = self.next_dg_attempt.wrapping_add(1);
        self.send_bin(dg_hello).await;
    }

    async fn send_bin(&mut self, sealed: Vec<u8>) {
        self.socket
            .send(Message::Binary(sealed.into()))
            .await
            .unwrap();
    }

    async fn next_step(&mut self) -> PageStep {
        if let Some(step) = self.pending.pop_front() {
            return step;
        }
        loop {
            let msg = tokio::time::timeout(WAIT, self.socket.next())
                .await
                .expect("ws message in time")
                .expect("ws open")
                .expect("ws ok");
            match msg {
                Message::Binary(bytes) => {
                    return self.page.take(&bytes).expect("page take");
                }
                Message::Text(_) | Message::Ping(_) | Message::Pong(_) => {}
                other => panic!("unexpected ws message: {other:?}"),
            }
        }
    }

    async fn next_stream_video(&mut self) -> u32 {
        loop {
            if let PageStep::Media(Media::Video(video)) = self.next_step().await {
                return video.frame;
            }
        }
    }

    /// Runs the full guest side of bilateral Direct P2P: sends consent, probes the splice's
    /// demuxed reflexive UDP port, exchanges candidates, punches simultaneously, sends
    /// `CARRIER_DIRECT_UDP` HELLO, probes to SWITCH(Datagrams), and returns the punched UDP socket
    /// + first video frame received over Direct UDP.
    async fn upgrade_to_direct_udp(
        &mut self,
        host: &mut Host,
        p2p_attempt_id: u8,
    ) -> (UdpSocket, SocketAddr, PunchKeys, u32) {
        // Ask splice for reflexive probe token on the guest seat.
        self.socket
            .send(Message::Text(RelayText::ProbeAsk.text().into()))
            .await
            .unwrap();
        let probe_reply = loop {
            let msg = tokio::time::timeout(WAIT, self.socket.next())
                .await
                .expect("probe reply in time")
                .expect("ws open")
                .expect("ws ok");
            if let Message::Text(text) = msg {
                if let Some(parsed) = RelayText::parse(&text) {
                    break parsed;
                }
            } else if let Message::Binary(bytes) = msg {
                self.pending
                    .push_back(self.page.take(&bytes).expect("stream step"));
            }
        };
        let RelayText::Probe { addr, token } = probe_reply else {
            panic!("expected RelayText::Probe, got {probe_reply:?}");
        };

        let udp = UdpSocket::bind("0.0.0.0:0").await.expect("guest udp");
        let observed = probe_reflexive(&udp, &addr, &token)
            .await
            .expect("reflexive probe succeeds on splice demuxed UDP port");
        let mut candidates = gather_lan_candidates(udp.local_addr().unwrap().port(), true);
        if !candidates.iter().any(|c| c.addr == observed) {
            candidates.push(P2pCandidate {
                kind: P2pCandidateKind::Reflexive,
                addr: observed,
            });
        }

        // Send bilateral consent and our candidates.
        self.send_media(&Media::P2pConsent(P2pConsent {
            allow: true,
            can_probe: true,
        }))
        .await;
        self.send_media(&Media::P2pCandidates(P2pCandidates {
            attempt_id: p2p_attempt_id,
            candidates,
        }))
        .await;

        // Wait for host's P2pConsent { allow: true } and P2pCandidates.
        let mut host_consented = false;
        let host_candidates = loop {
            match self.next_step().await {
                PageStep::Media(Media::P2pConsent(consent)) => {
                    assert!(consent.allow, "expected host allow=true");
                    host_consented = true;
                }
                PageStep::Media(Media::P2pCandidates(list)) => {
                    assert_eq!(list.attempt_id, p2p_attempt_id);
                    assert!(!list.candidates.is_empty());
                    break list.candidates;
                }
                PageStep::Media(Media::Video(v)) => {
                    self.send_media(&Media::Shown(v.frame)).await;
                }
                _ => {}
            }
        };
        assert!(
            host_consented,
            "host must send P2pConsent before candidates"
        );

        let binding = self.page.binding().expect("binding");
        let punch_keys = PunchKeys::derive(&binding, p2p_attempt_id);
        let outcome =
            punch_simultaneous(&udp, &host_candidates, &punch_keys, p2p_attempt_id, false)
                .await
                .expect("simultaneous punch succeeds");

        while let Some(step) = self.pending.pop_front() {
            match step {
                PageStep::Media(Media::Video(v)) => {
                    self.send_media(&Media::Shown(v.frame)).await;
                }
                other => panic!("unexpected queued step before direct UDP handshake: {other:?}"),
            }
        }

        self.send_direct_hello().await;

        // Wait for ANSWER -> PING/PONG probe over direct UDP -> SWITCH(Datagrams) -> UDP video frame.
        let mut answered = false;
        let mut switched = false;
        let mut hello_retries = 0u8;
        let mut retry_hello_at = None;
        let mut udp_buf = [0u8; 2048];
        let mut step_tick = tokio::time::interval(Duration::from_millis(15));
        let deadline = tokio::time::Instant::now() + WAIT;
        let mut colour = 40u8;

        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {
                    panic!("timed out upgrading to direct UDP (answered={answered}, switched={switched})");
                }
                _ = step_tick.tick() => {
                    host.manual.advance(Duration::from_millis(20));
                    if retry_hello_at.is_some_and(|at| tokio::time::Instant::now() >= at) {
                        retry_hello_at = None;
                        self.send_direct_hello().await;
                    }
                    if switched {
                        colour = colour.wrapping_add(1);
                        host.screen.show([colour, 100, 200]);
                    }
                    let out = self.page.datagram_timer(host.manual.us());
                    for dg in out.datagrams {
                        let _ = udp.send_to(&dg, outcome.peer).await;
                    }
                }
                msg = self.socket.next() => {
                    if let Some(Ok(Message::Binary(bytes))) = msg {
                        match self.page.take(&bytes).expect("page take") {
                            PageStep::Datagram(LaneStep::Answered) => answered = true,
                            PageStep::Datagram(LaneStep::Switched { .. }) => {
                                switched = true;
                                colour = colour.wrapping_add(1);
                                host.screen.show([colour, 100, 200]);
                            }
                            PageStep::Media(Media::Video(v)) => {
                                self.send_media(&Media::Shown(v.frame)).await;
                            }
                            PageStep::Datagram(LaneStep::Refused(Refusal::NoLane | Refusal::Early)) if hello_retries < MAX_HELLO_RETRIES => {
                                hello_retries += 1;
                                retry_hello_at = Some(tokio::time::Instant::now() + HELLO_RETRY_DELAY);
                            }
                            PageStep::Datagram(LaneStep::Refused(r)) => {
                                panic!("unexpected datagram refusal after {hello_retries} transient retries: {r:?}");
                            }
                            _ => {}
                        }
                    }
                }
                recv = udp.recv_from(&mut udp_buf) => {
                    let Ok((len, from)) = recv else { continue };
                    if len == 0 {
                        continue;
                    }
                    if udp_buf[0] == 0x00 {
                        // Answer any late host punch pings cleanly.
                        if let Some(pkt) = punch_keys.verify_punch(&udp_buf[..len], p2p_attempt_id, PunchDir::HostToGuest) {
                            if pkt.kind == PunchKind::Ping {
                                let pong = punch_keys.encode_punch(PunchPacket {
                                    kind: PunchKind::Pong,
                                    attempt_id: p2p_attempt_id,
                                    dir: PunchDir::GuestToHost,
                                    nonce: pkt.nonce,
                                });
                                let _ = udp.send_to(&pong, from).await;
                            }
                        }
                        continue;
                    }
                    let out = self.page.datagram(&mut udp_buf[..len], host.manual.us());
                    for dg in out.datagrams {
                        let _ = udp.send_to(&dg, outcome.peer).await;
                    }
                    if let Some(frame) = out.frames.first() {
                        return (udp, outcome.peer, punch_keys, frame.frame);
                    }
                }
            }
        }
    }
}

async fn recv_bin(socket: &mut Socket) -> Vec<u8> {
    loop {
        match tokio::time::timeout(WAIT, socket.next())
            .await
            .expect("binary in time")
            .expect("open")
            .expect("ok")
        {
            Message::Binary(bytes) => return bytes.to_vec(),
            Message::Text(_) | Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
}

/// 1. Single-side consent (guest-only OR host-only) never opens UDP, never sends candidates, and
///    keeps video flowing cleanly on the Relayed stream.
#[tokio::test]
async fn single_side_consent_never_opens_udp_and_stays_relayed() {
    // Sub-case A: Host default false (fail-closed), Guest allows.
    let mut host = Host::start().await;
    let minted = host.mint();
    host.waiting().await;
    let mut guest = NativeGuest::connect(&mut host, &minted).await;

    guest
        .send_media(&Media::P2pConsent(P2pConsent {
            allow: true,
            can_probe: true,
        }))
        .await;
    let mut saw_host_deny = false;
    host.screen.show([50, 60, 70]);
    let deadline = tokio::time::Instant::now() + QUIET;
    let mut saw_relayed_video = false;
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(Message::Binary(bytes)))) =
            tokio::time::timeout(Duration::from_millis(50), guest.socket.next()).await
        {
            match guest.page.take(&bytes).expect("take") {
                PageStep::Media(Media::P2pConsent(c)) => {
                    assert!(
                        !c.allow,
                        "host must reply allow=false when host consent is off"
                    );
                    saw_host_deny = true;
                }
                PageStep::Media(Media::P2pCandidates(_)) => {
                    panic!("host must NEVER send P2pCandidates with single-side consent");
                }
                PageStep::Media(Media::Video(v)) => {
                    saw_relayed_video = true;
                    guest.send_media(&Media::Shown(v.frame)).await;
                }
                _ => {}
            }
        }
    }
    assert!(saw_host_deny, "host replies with P2pConsent(allow=false)");
    assert!(saw_relayed_video, "video stays on relayed stream");
    assert!(!host.has_ended());
    drop(guest);
    host.service.stop();

    // Sub-case B: Host allows, Guest says allow=false.
    let mut host = Host::start().await;
    host.service.set_direct_p2p(true);
    let minted = host.mint();
    host.waiting().await;
    let mut guest = NativeGuest::connect(&mut host, &minted).await;

    guest
        .send_media(&Media::P2pConsent(P2pConsent {
            allow: false,
            can_probe: true,
        }))
        .await;
    let mut saw_host_allow = false;
    let mut saw_relayed_video = false;
    host.screen.show([80, 90, 100]);
    let deadline = tokio::time::Instant::now() + QUIET;
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(Message::Binary(bytes)))) =
            tokio::time::timeout(Duration::from_millis(50), guest.socket.next()).await
        {
            match guest.page.take(&bytes).expect("take") {
                PageStep::Media(Media::P2pConsent(c)) => {
                    assert!(c.allow, "host reports its allow=true");
                    saw_host_allow = true;
                }
                PageStep::Media(Media::P2pCandidates(_)) => {
                    panic!("host must NEVER send P2pCandidates when guest allow=false");
                }
                PageStep::Media(Media::Video(v)) => {
                    saw_relayed_video = true;
                    guest.send_media(&Media::Shown(v.frame)).await;
                }
                _ => {}
            }
        }
    }
    assert!(saw_host_allow);
    assert!(saw_relayed_video);
    assert!(!host.has_ended());
    drop(guest);
    host.service.stop();
}

/// 2. Bilateral consent probes the splice's demuxed UDP port, punches simultaneously, and upgrades
///    the session to Direct UDP datagram video.
#[tokio::test]
async fn bilateral_consent_punches_and_upgrades_to_direct_udp_datagram_video() {
    let mut host = Host::start().await;
    host.service.set_direct_p2p(true);
    let minted = host.mint();
    host.waiting().await;
    let mut guest = NativeGuest::connect(&mut host, &minted).await;

    let (_udp, _peer, _keys, frame_id) = guest.upgrade_to_direct_udp(&mut host, 0).await;
    assert!(frame_id >= 2, "received real video frame over direct UDP");
    assert!(!host.has_ended());

    drop(guest);
    let summary = tokio::time::timeout(WAIT, host.summaries.recv())
        .await
        .expect("summary in time")
        .expect("summary");
    assert_eq!(summary.dg_carrier, "udp");
    assert!(
        summary.to_string().contains(" dg_carrier=udp "),
        "{summary}"
    );
    host.service.stop();
}

/// 3. 1-click revoke from EITHER side (host toggle or guest consent=false) immediately tears down
///    the Direct UDP socket and reverts seamlessly to Relayed stream video with zero session drop.
#[tokio::test]
async fn one_click_revoke_from_either_side_reverts_to_relayed_without_dropping_session() {
    let mut host = Host::start().await;
    host.service.set_direct_p2p(true);
    let minted = host.mint();
    host.waiting().await;
    let mut guest = NativeGuest::connect(&mut host, &minted).await;

    // Upgrade #1: active Direct UDP datagram video.
    let (_udp1, _peer1, _keys1, udp_frame1) = guest.upgrade_to_direct_udp(&mut host, 0).await;
    assert!(udp_frame1 >= 2);

    // Host 1-click revoke.
    host.service.set_direct_p2p(false);
    let mut saw_host_revoke = false;
    let mut saw_switch_back = false;
    let mut relayed_frame_after_host_revoke = None;
    let deadline = tokio::time::Instant::now() + WAIT;
    let mut step = tokio::time::interval(Duration::from_millis(25));
    let mut c = 150u8;
    while !saw_host_revoke || !saw_switch_back || relayed_frame_after_host_revoke.is_none() {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                panic!(
                    "host revoke timed out: revoke={saw_host_revoke}, switch={saw_switch_back}, frame={relayed_frame_after_host_revoke:?}"
                );
            }
            _ = step.tick() => {
                host.manual.advance(Duration::from_millis(25));
                c = c.wrapping_add(1);
                host.screen.show([c, 10, 20]);
            }
            msg = guest.socket.next() => {
                if let Some(Ok(Message::Binary(bytes))) = msg {
                    match guest.page.take(&bytes).expect("take") {
                        PageStep::Media(Media::P2pConsent(consent)) if !consent.allow => {
                            saw_host_revoke = true;
                        }
                        PageStep::Datagram(LaneStep::Ended { reason: Fallback::Host, from: Some(_) }) => {
                            saw_switch_back = true;
                        }
                        PageStep::Media(Media::Video(video)) if saw_switch_back => {
                            relayed_frame_after_host_revoke = Some(video.frame);
                            guest.send_media(&Media::Shown(video.frame)).await;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    assert!(
        !host.has_ended(),
        "session must stay open across host revoke"
    );

    host.service.set_direct_p2p(true);
    let (_udp2, _peer2, _keys2, udp_frame2) = guest.upgrade_to_direct_udp(&mut host, 1).await;
    assert!(udp_frame2 > relayed_frame_after_host_revoke.unwrap());

    // Guest 1-click revoke.
    guest
        .send_media(&Media::P2pConsent(P2pConsent {
            allow: false,
            can_probe: true,
        }))
        .await;
    let mut saw_switch_back_guest = false;
    let mut relayed_frame_after_guest_revoke = None;
    let deadline = tokio::time::Instant::now() + WAIT;
    while !saw_switch_back_guest || relayed_frame_after_guest_revoke.is_none() {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                panic!(
                    "guest revoke timed out: switch={saw_switch_back_guest}, frame={relayed_frame_after_guest_revoke:?}"
                );
            }
            _ = step.tick() => {
                host.manual.advance(Duration::from_millis(25));
                c = c.wrapping_add(1);
                host.screen.show([10, c, 20]);
            }
            msg = guest.socket.next() => {
                if let Some(Ok(Message::Binary(bytes))) = msg {
                    match guest.page.take(&bytes).expect("take") {
                        PageStep::Datagram(LaneStep::Ended { reason: Fallback::Host, from: Some(_) }) => {
                            saw_switch_back_guest = true;
                        }
                        PageStep::Media(Media::Video(video)) if saw_switch_back_guest => {
                            relayed_frame_after_guest_revoke = Some(video.frame);
                            guest.send_media(&Media::Shown(video.frame)).await;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    assert!(
        !host.has_ended(),
        "session must stay open across guest revoke"
    );

    drop(guest);
    host.service.stop();
}

/// 4. An older peer (or browser guest) that never sends `P2pConsent` never receives Tag 26 or
///    Tag 27 even when host Direct P2P consent is enabled, and streams Relayed video cleanly.
#[tokio::test]
async fn older_peer_stays_relayed_cleanly_even_when_host_allows_direct_p2p() {
    let mut host = Host::start().await;
    host.service.set_direct_p2p(true);
    let minted = host.mint();
    host.waiting().await;
    let mut guest = NativeGuest::connect(&mut host, &minted).await;

    // Never send P2pConsent; verify several video frames arrive with zero Tag 26/27 frames.
    let mut videos = 0usize;
    let deadline = tokio::time::Instant::now() + QUIET;
    host.screen.show([200, 100, 50]);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(Message::Binary(bytes)))) =
            tokio::time::timeout(Duration::from_millis(50), guest.socket.next()).await
        {
            match guest.page.take(&bytes).expect("take") {
                PageStep::Media(Media::P2pConsent(_) | Media::P2pCandidates(_)) => {
                    panic!("older peer must NEVER receive Tag 26 or Tag 27");
                }
                PageStep::Media(Media::Video(v)) => {
                    videos += 1;
                    guest.send_media(&Media::Shown(v.frame)).await;
                    host.screen
                        .show([200, 100, (50 + videos as u8).wrapping_add(1)]);
                }
                _ => {}
            }
        }
    }
    assert!(videos >= 1, "older peer receives relayed video cleanly");
    assert!(!host.has_ended());

    drop(guest);
    host.service.stop();
}

/// 5. Pure-Rust RFC 5389 `probe_stun` round-trips against `carrier.rs`'s real live STUN responder
///    on the splice's UDP port (returning the socket's exact observed local address) and rejects
///    spoofed STUN replies arriving from a mismatched source socket.
#[tokio::test]
async fn probe_stun_round_trips_against_real_carrier_stun_responder() {
    use rdx_guest_link::p2p::probe_stun;

    let host = Host::start().await;
    let wt_addr = host
        .splice
        .webtransport_addr()
        .expect("WebTransport UDP port carrying live RFC 5389 STUN responder");

    let client = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bind udp client");
    let local_addr = client.local_addr().unwrap();
    let observed = probe_stun(&client, &wt_addr.to_string())
        .await
        .expect("probe_stun must parse carrier.rs STUN Binding Success Response");
    assert_eq!(observed, local_addr);

    // Negative control: spoofed valid STUN Binding Success from a DIFFERENT UDP port must be
    // ignored by `probe_stun` (source-address authentication).
    let blackhole = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let blackhole_addr = blackhole.local_addr().unwrap();
    let spoofer = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let victim = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let spoofer_task = tokio::spawn(async move {
        let mut req = [0u8; 64];
        if let Ok(Ok((n, from))) =
            tokio::time::timeout(Duration::from_millis(500), blackhole.recv_from(&mut req)).await
        {
            if n >= 20 {
                // Echo valid XOR-MAPPED-ADDRESS with matching txid, but from `spoofer` (wrong port!).
                let mut resp = [0u8; 32];
                resp[0..2].copy_from_slice(&[0x01, 0x01]);
                resp[2..4].copy_from_slice(&12u16.to_be_bytes());
                resp[4..8].copy_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
                resp[8..20].copy_from_slice(&req[8..20]);
                resp[20..22].copy_from_slice(&0x0020u16.to_be_bytes());
                resp[22..24].copy_from_slice(&8u16.to_be_bytes());
                resp[25] = 0x01;
                resp[26..28].copy_from_slice(&(from.port() ^ 0x2112).to_be_bytes());
                let ip = match from.ip() {
                    std::net::IpAddr::V4(v4) => v4.octets(),
                    std::net::IpAddr::V6(_) => unreachable!(),
                };
                let cookie = [0x21, 0x12, 0xa4, 0x42];
                for i in 0..4 {
                    resp[28 + i] = ip[i] ^ cookie[i];
                }
                let _ = spoofer.send_to(&resp, from).await;
            }
        }
    });
    assert_eq!(
        probe_stun(&victim, &blackhole_addr.to_string()).await,
        None,
        "spoofed STUN reply from wrong source address must be rejected"
    );
    let _ = spoofer_task.await;
    host.service.stop();
}
