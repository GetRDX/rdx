//! A guest link's host with its datagram lane, as a page meets it through a splice with a
//! WebTransport endpoint (§8-§10 and §14 of
//! `docs/superpowers/specs/2026-11-18-guest-datagram-lane-design.md`): the host's seat and lane,
//! the page's `PageSession` with its datagram attempt, and a real WebTransport client on quinn for
//! the page's carrier.
//!
//! It also holds the host's second dial on the direct route (§8 of
//! `docs/superpowers/specs/2026-11-23-guest-route-handout-design.md`): relays this file plays by
//! hand, one for the protected seat and one for the direct machine, handouts with real route
//! tickets, and real guests on either seat.
//!
//! The datagram rules and the direct route's waits run on the link's clock, which these tests move
//! by hand, so nothing here waits on wall-clock time to make a rule fire: the waits are bounds on
//! something that must come.

mod carrier_client;

use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc as std_mpsc, Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime},
};

use ed25519_dalek::{Signature, SigningKey, VerifyingKey};
use futures_util::{SinkExt, StreamExt};
use rdx_guest::{
    datagram::{Fallback, Refusal, Silence},
    Codec, Control, GuestAnswer, GuestLink, GuestRequest, LaneOutput, LaneStep, Media, PageSession,
    PageStep, Picture, Pointer, QualityRequest, Video, VideoCodec,
};
use rdx_guest_link::{
    bundle,
    lane::{LaneProof, Nonce, RelayText},
    route::{
        AcceptedKeys, Authority, HandoutAnswer, HandoutKey, RouteSide, RouteTicket, CLOCK_SKEW,
    },
    sign, Clock, DesktopFault, FrameWake, GuestService, Handouts, Latched, LinkEvent,
    LinkEventKind, LinkId, MintRequest, Minted, ServiceConfig, SessionEnd, SessionSummary,
    SharedDesktop, Splice, UsageKey, VideoFault, VideoFrame, VideoPoll, VideoRate, VideoSource,
    WebTransport,
};
use rdx_input::quality::Settings;
use serde_json::Value;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use tokio_tungstenite::{
    accept_hdr_async, connect_async,
    tungstenite::{
        handshake::server::{Callback, ErrorResponse, Request, Response},
        http::{HeaderMap, StatusCode},
        Message,
    },
    MaybeTlsStream, WebSocketStream,
};
use web_transport_quinn::Session;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Write = futures_util::stream::SplitSink<Socket, Message>;
type Read = futures_util::stream::SplitStream<Socket>;

/// The most a test waits for something that must come.
const WAIT: Duration = Duration::from_secs(10);
/// The most a page's whole test takes.
const PAGE_LIMIT: Duration = Duration::from_secs(60);
/// The most frames the storm test reads before it calls the storm missing.
const STORM_FRAMES: usize = 24;
const MAX: u32 = 1148;
const SIDE: u16 = 64;

/// The link's clock, moved by hand. Both halves start at the real time.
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
        let ms = u64::try_from(by.as_millis()).expect("a test step");
        self.offset_ms.fetch_add(ms, Ordering::SeqCst);
    }

    /// The page's clock in µs, on the same time line.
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

/// What the test's screen shows and how its encoder answers.
#[derive(Default)]
struct ScreenState {
    colour: [u8; 3],
    count: u64,
    /// Every frame is at least this long.
    frame_bytes: usize,
    /// The encoder makes no key frame, whatever it is asked.
    deltas_only: bool,
    /// Every rate the session asked of the encoder, in turn.
    rates: Vec<VideoRate>,
    wake: Option<FrameWake>,
    output_wake: Option<FrameWake>,
    pending: Option<VideoPoll>,
    /// Frames the source encoded: each carries its count after the colour, so a page can tell a
    /// delta whose predecessor it never got.
    encoded: u32,
    key_asks: u32,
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

    fn set(&self, change: impl FnOnce(&mut ScreenState)) {
        change(&mut self.0.lock().unwrap());
    }

    fn rates(&self) -> Vec<VideoRate> {
        self.0.lock().unwrap().rates.clone()
    }

    fn key_asks(&self) -> u32 {
        self.0.lock().unwrap().key_asks
    }
}

/// A desktop whose video source encodes a frame of a start code, a slice of the kind made and
/// the screen's colour, padded to `frame_bytes`.
struct Desktop {
    screen: Screen,
    summaries: std_mpsc::Sender<SessionSummary>,
    /// The count of the picture last given.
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
        let [red, green, blue] = screen.colour;
        Ok(is_new.then(|| Picture {
            width: SIDE,
            height: SIDE,
            rgba: [red, green, blue, 0xff].repeat(usize::from(SIDE) * usize::from(SIDE)),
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
            if key {
                screen.key_asks += 1;
            }
            let key = key && !screen.deltas_only;
            let mut annex_b = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
            annex_b.extend_from_slice(&screen.colour);
            screen.encoded += 1;
            annex_b.extend_from_slice(&screen.encoded.to_be_bytes());
            let length = annex_b.len().max(screen.frame_bytes);
            annex_b.resize(length, 0);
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

    fn set_rate(&mut self, rate: VideoRate) {
        self.screen.0.lock().unwrap().rates.push(rate);
    }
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

/// A bare plan, good for two hours.
fn plan() -> Vec<u8> {
    sign(
        SystemTime::now() + Duration::from_secs(7200),
        &[7; 16],
        &plan_key(),
    )
    .expect("sign")
}

/// A host on a splice with a rig's WebTransport endpoint.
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
        // Bind a matching UDP port so the host's direct QUIC lane (`https://127.0.0.1:<port>/h`)
        // reaches this splice's WebTransport endpoint symmetrically.
        let mut last_err = None;
        let mut bound = None;
        for _ in 0..8 {
            let probe = std::net::UdpSocket::bind(any).expect("probe udp");
            let wt_addr = probe.local_addr().expect("probe addr");
            drop(probe);
            let origin = format!("https://127.0.0.1:{}", wt_addr.port());
            let endpoint = WebTransport::self_signed_rig(wt_addr, &origin).expect("the endpoint");
            match Splice::bind_webtransport(any, None, endpoint).await {
                Ok(splice) => {
                    bound = Some(splice);
                    break;
                }
                Err(err) => last_err = Some(err),
            }
        }
        let splice = bound.unwrap_or_else(|| panic!("bind: {:?}", last_err));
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
        self.mint_at(&format!("ws://{}", self.splice.local_addr()), &plan())
    }

    /// A link on the splice at `splice`, minted with the plan file `plan`.
    fn mint_at(&self, splice: &str, plan: &[u8]) -> Minted {
        self.service
            .mint(&MintRequest {
                splice,
                page: "http://127.0.0.1:9",
                plan,
                seconds: 3600,
                control: Control::Input,
                sound: false,
                mic: false,
                billing: None,
            })
            .expect("mint")
    }

    /// The next event of the host's links that is not a dial.
    async fn next_event(&mut self) -> LinkEventKind {
        loop {
            let event = tokio::time::timeout(WAIT, self.events.recv())
                .await
                .expect("an event in time")
                .expect("the host reports");
            if !matches!(event.kind, LinkEventKind::Dialing) {
                return event.kind;
            }
        }
    }

    async fn waiting(&mut self) {
        loop {
            if self.next_event().await == LinkEventKind::Waiting {
                return;
            }
        }
    }

    /// Whether a session of the host ended among the events so far.
    fn has_ended(&mut self) -> bool {
        let mut has_ended = false;
        while let Ok(event) = self.events.try_recv() {
            has_ended |= matches!(event.kind, LinkEventKind::SessionEnded(_));
        }
        has_ended
    }

    async fn summary(&mut self) -> SessionSummary {
        tokio::time::timeout(WAIT, self.summaries.recv())
            .await
            .expect("a summary in time")
            .expect("the desktop reports")
    }
}

/// What the page heard next.
enum Heard {
    Step(PageStep),
    Text(Value),
    Datagram(Vec<u8>),
}

/// A guest link's page: its session, its seat and its carrier.
struct Page {
    session: PageSession,
    write: Write,
    read: Read,
    carrier: Option<Session>,
    manual: Arc<Manual>,
    /// The page's attempt count, kept across its stream connections as a page load keeps it.
    attempt: u8,
    /// While set, every datagram the carrier brings is lost.
    drops_all: bool,
    /// Video frames the page's attempt delivered, not yet looked at.
    ready: VecDeque<Video>,
    /// The encode count of the last video frame delivered, on either path.
    last_encoded: Option<u32>,
    /// The newest video frame that came on the stream.
    newest_stream_video: u32,
    /// The size the host answered the last HELLO with.
    size: u32,
    /// When the page's test has run too long.
    deadline: tokio::time::Instant,
}

async fn carrier_datagram(carrier: &Option<Session>) -> Option<Vec<u8>> {
    match carrier {
        Some(carrier) => carrier
            .read_datagram()
            .await
            .ok()
            .map(|bytes| bytes.to_vec()),
        None => std::future::pending().await,
    }
}

impl Page {
    /// Admits a page on `minted`'s link, chooses H.264, takes the first frame on the stream and
    /// says it was shown, and opens the carrier the splice hands it.
    async fn open(host: &mut Host, minted: &Minted, attempt: u8) -> Self {
        let (mut session, hello) = page_of(minted);
        let url = format!(
            "ws://{}/g/{}?side=guest",
            host.splice.local_addr(),
            minted.id.text()
        );
        let (socket, _) = connect_async(&url).await.expect("guest connect");
        let (mut write, mut read) = socket.split();
        write.send(Message::Binary(hello.into())).await.unwrap();
        let reply = binary(&mut read).await;
        let PageStep::Send(proof) = session.take(&reply).expect("message 2") else {
            panic!("message 2");
        };
        write.send(Message::Binary(proof.into())).await.unwrap();
        let answer = binary(&mut read).await;
        assert!(matches!(session.take(&answer), Ok(PageStep::Answer(_))));
        let mut page = Self {
            session,
            write,
            read,
            carrier: None,
            manual: Arc::clone(&host.manual),
            attempt,
            drops_all: false,
            ready: VecDeque::new(),
            last_encoded: None,
            newest_stream_video: 0,
            size: 0,
            deadline: tokio::time::Instant::now() + PAGE_LIMIT,
        };
        while !matches!(page.media().await, Media::Offer(_)) {}
        page.send(&Media::Choose(Codec::H264)).await;
        host.screen.show([0x10, 0x20, 0x30]);
        let first = page.stream_video().await;
        page.send(&Media::Shown(first.frame)).await;
        page.write
            .send(Message::Text(r#"{"v":1,"t":"carrier?"}"#.into()))
            .await
            .unwrap();
        let answer = loop {
            if let Heard::Text(answer) = page.next().await {
                break answer;
            }
        };
        assert_eq!(answer["t"], "carrier", "{answer}");
        page.carrier = Some(attach(host, &answer).await);
        page
    }

    /// The next thing the page heard, within WAIT and the page's deadline: a test that waits for
    /// a rule that never fires fails, even while datagrams keep coming.
    async fn next(&mut self) -> Heard {
        let until = (tokio::time::Instant::now() + WAIT).min(self.deadline);
        let heard = tokio::time::timeout_at(until, async {
            loop {
                tokio::select! {
                    message = self.read.next() => match message {
                        Some(Ok(Message::Binary(bytes))) => {
                            return Heard::Step(self.session.take(&bytes).expect("a host message opens"));
                        }
                        Some(Ok(Message::Text(text))) => {
                            return Heard::Text(serde_json::from_str(&text).expect("JSON"));
                        }
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                        other => panic!("the seat closed: {other:?}"),
                    },
                    datagram = carrier_datagram(&self.carrier) => match datagram {
                        Some(_) if self.drops_all => {}
                        Some(datagram) => return Heard::Datagram(datagram),
                        None => self.carrier = None,
                    },
                }
            }
        })
        .await
        .expect("the page heard something in time");
        if let Heard::Step(PageStep::Media(Media::Video(video))) = &heard {
            self.newest_stream_video = video.frame;
            self.delivered(video);
        }
        heard
    }

    async fn send(&mut self, media: &Media) {
        let sealed = self.session.seal(media).expect("seal");
        self.write
            .send(Message::Binary(sealed.into()))
            .await
            .unwrap();
    }

    async fn send_sealed(&mut self, sealed: Vec<u8>) {
        self.write
            .send(Message::Binary(sealed.into()))
            .await
            .unwrap();
    }

    /// The next media on the stream; datagrams meanwhile are taken.
    async fn media(&mut self) -> Media {
        loop {
            match self.next().await {
                Heard::Step(PageStep::Media(media)) => return media,
                Heard::Datagram(datagram) => {
                    self.take(datagram).await;
                }
                _ => {}
            }
        }
    }

    /// The next video frame on the stream; JPEG pictures meanwhile are said to be shown.
    async fn stream_video(&mut self) -> Video {
        loop {
            match self.media().await {
                Media::Video(video) => return video,
                Media::Jpeg(jpeg) => {
                    if let Some(frame) = jpeg.frame {
                        self.send(&Media::Shown(frame)).await;
                    }
                }
                _ => {}
            }
        }
    }

    /// A datagram through the page's attempt, its answers sent back on the carrier and its
    /// SILENT on the stream.
    async fn take(&mut self, mut datagram: Vec<u8>) -> LaneOutput {
        let output = self.session.datagram(&mut datagram, self.manual.us());
        self.answer(output).await
    }

    /// Sends what the page's attempt gave: its datagrams on the carrier, its SILENT on the
    /// stream; the frames it delivered wait in `ready`.
    async fn answer(&mut self, output: LaneOutput) -> LaneOutput {
        for video in &output.frames {
            self.delivered(video);
        }
        self.ready.extend(output.frames.iter().cloned());
        if let Some(carrier) = &self.carrier {
            for answer in &output.datagrams {
                let _ = carrier.send_datagram(answer.clone().into());
            }
        }
        if let Some(silent) = output.stream.clone() {
            self.send_sealed(silent).await;
        }
        output
    }

    /// A video frame the page got: a delta must follow the frame it was encoded after, or its
    /// picture is corrupt until a key frame, which frame numbers alone cannot show.
    fn delivered(&mut self, video: &Video) {
        let count = video.bytes[8..12].try_into().expect("an encode count");
        let encoded = u32::from_be_bytes(count);
        if !video.key {
            assert_eq!(
                self.last_encoded,
                Some(encoded - 1),
                "frame {} follows an encode the page never got",
                video.frame
            );
        }
        self.last_encoded = Some(encoded);
    }

    /// Asks Manual quality at full scale, so the picture keeps its size whatever the rate does: a
    /// source that makes no key frame fails at a new size, which turns the session to JPEG.
    async fn keep_the_size(&mut self) {
        let request = QualityRequest {
            serial: 1,
            settings: Settings::default(),
        };
        self.send(&Media::QualityRequest(request)).await;
    }

    /// Sends a HELLO and reads its ANSWER.
    async fn hello(&mut self) -> LaneStep {
        let size = self
            .carrier
            .as_ref()
            .map_or(MAX, |carrier| carrier.max_datagram_size() as u32);
        let hello = self
            .session
            .datagram_hello(self.attempt, size, MAX)
            .expect("a HELLO");
        self.attempt = self.attempt.wrapping_add(1);
        self.send_sealed(hello).await;
        let step = self.lane_step().await;
        self.size = self.session_size();
        step
    }

    fn session_size(&self) -> u32 {
        self.carrier.as_ref().map_or(MAX, |carrier| {
            (carrier.max_datagram_size() as u32).min(MAX) & !1
        })
    }

    /// The next of the host's lane messages; datagrams meanwhile are taken.
    async fn lane_step(&mut self) -> LaneStep {
        loop {
            match self.next().await {
                Heard::Step(PageStep::Datagram(step)) => return step,
                Heard::Datagram(datagram) => {
                    self.take(datagram).await;
                }
                _ => {}
            }
        }
    }

    /// Answers the probe's PINGs, moving the link's clock a PING's interval each, until the host
    /// switches video to datagrams: the SWITCH's frame.
    async fn probe(&mut self) -> u32 {
        for _ in 0..50 {
            self.manual.advance(Duration::from_millis(20));
            loop {
                match self.next().await {
                    Heard::Step(PageStep::Datagram(LaneStep::Switched { from })) => {
                        // The frames held for the switch are delivered from the next call.
                        let held = self.session.datagram_timer(self.manual.us());
                        self.answer(held).await;
                        return from;
                    }
                    Heard::Datagram(datagram) => {
                        self.take(datagram).await;
                        break;
                    }
                    _ => {}
                }
            }
        }
        panic!("the probe never passed");
    }

    /// The next video frame that came as datagrams, said to be shown.
    async fn datagram_video(&mut self) -> Video {
        loop {
            if let Some(video) = self.ready.pop_front() {
                self.send(&Media::Shown(video.frame)).await;
                return video;
            }
            match self.next().await {
                Heard::Datagram(datagram) => {
                    self.take(datagram).await;
                }
                Heard::Step(PageStep::Media(Media::Video(video))) => {
                    panic!("frame {} came on the stream", video.frame)
                }
                _ => {}
            }
        }
    }

    /// The SWITCH back to the stream, and the frame F' it names, which comes on the stream.
    async fn switched_back(&mut self) -> (Fallback, Video) {
        let (reason, from) = match self.lane_step().await {
            LaneStep::Ended {
                reason,
                from: Some(from),
            } => (reason, from),
            other => panic!("the host switches video back: {other:?}"),
        };
        (reason, self.back_on_stream(from).await)
    }

    /// F', the frame a SWITCH back named, as it comes on the stream: a key frame, said to be shown.
    async fn back_on_stream(&mut self, from: u32) -> Video {
        let video = self.stream_video().await;
        assert_eq!(video.frame, from, "the frame the SWITCH named");
        assert!(video.key, "F' is a key frame");
        self.send(&Media::Shown(video.frame)).await;
        video
    }
}

async fn binary(read: &mut Read) -> Vec<u8> {
    loop {
        match tokio::time::timeout(WAIT, read.next())
            .await
            .expect("in time")
        {
            Some(Ok(Message::Binary(bytes))) => return bytes.to_vec(),
            Some(Ok(Message::Text(_) | Message::Ping(_) | Message::Pong(_))) => {}
            other => panic!("the seat closed: {other:?}"),
        }
    }
}

fn unhex<const N: usize>(text: &str) -> [u8; N] {
    let bytes: Vec<u8> = (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
        .collect();
    bytes.try_into().unwrap()
}

/// The page's carrier, dialled as the `carrier` answer says.
async fn attach(host: &Host, answer: &Value) -> Session {
    let (endpoint, config) = carrier_client::client(unhex(answer["cert_sha256"].as_str().unwrap()));
    let address = host.splice.webtransport_addr().expect("an endpoint");
    let url = format!(
        "{}/{}",
        answer["url"].as_str().unwrap(),
        answer["token"].as_str().unwrap()
    );
    let url = url::Url::parse(&url).unwrap();
    tokio::time::timeout(WAIT, async move {
        let connection = endpoint.connect_with(config, address, "localhost").unwrap();
        let connection = connection.await.expect("QUIC");
        Session::connect(connection, url)
            .await
            .expect("WebTransport")
    })
    .await
    .expect("the carrier in time")
}

/// A page admitted on a fresh link whose stream stalled: a frame it never said was shown, the
/// link's clock moved past its ack deadline, and then a HELLO, which the host answers only after
/// the turn that saw the stall. `deltas_only` makes the source answer every key ask without one.
async fn stalled_and_answered(deltas_only: bool) -> (Host, Minted, Page) {
    let mut host = Host::start().await;
    let minted = host.mint();
    host.waiting().await;
    let mut page = Page::open(&mut host, &minted, 0).await;
    page.keep_the_size().await;
    host.screen.set(|screen| screen.deltas_only = deltas_only);
    host.screen.show([0x22, 0x22, 0x22]);
    page.stream_video().await;
    host.manual.advance(Duration::from_secs(2));
    assert_eq!(page.hello().await, LaneStep::Answered);
    (host, minted, page)
}

/// The probe's PONGs, a PING's interval at a time, enough for a pass; the video frames that came
/// on the stream meanwhile.
async fn answer_the_probe(page: &mut Page, screen: &Screen) -> usize {
    let before = screen.key_asks();
    let mut stream_videos = 0;
    for _ in 0..50 {
        if screen.key_asks() > before {
            return stream_videos;
        }
        page.manual.advance(Duration::from_millis(20));
        loop {
            match page.next().await {
                Heard::Datagram(datagram) => {
                    page.take(datagram).await;
                    break;
                }
                Heard::Step(PageStep::Media(Media::Video(_))) => stream_videos += 1,
                _ => {}
            }
        }
    }
    assert!(screen.key_asks() > before, "the probe never passed");
    stream_videos
}

/// Moves the link's clock `step` at a time until the attempt ends, and says how: the host's rule
/// fires on a turn after the clock passed it, which the page cannot see, so each step waits a
/// little for it before moving the clock again.
async fn ended_as_the_clock_moves(page: &mut Page, step: Duration) -> (Fallback, Option<u32>) {
    for _ in 0..40 {
        page.manual.advance(step);
        let heard = tokio::time::timeout(Duration::from_millis(200), page.next()).await;
        match heard {
            Ok(Heard::Step(PageStep::Datagram(LaneStep::Ended { reason, from }))) => {
                return (reason, from);
            }
            Ok(Heard::Datagram(datagram)) => {
                page.take(datagram).await;
            }
            Ok(_) | Err(_) => {}
        }
    }
    panic!("the attempt never ended");
}

/// A page admitted on a fresh link whose video went to datagrams: the host, the page and F.
async fn on_datagrams() -> (Host, Minted, Page, u32) {
    let mut host = Host::start().await;
    let minted = host.mint();
    host.waiting().await;
    let mut page = Page::open(&mut host, &minted, 0).await;
    assert_eq!(page.hello().await, LaneStep::Answered);
    let from = page.probe().await;
    (host, minted, page, from)
}

/// The probe passes on PONGs, the host switches video to datagrams from a key frame, F, and F and
/// what follows arrive as datagrams, an 800 KB repaint whole; the picture asked on datagrams leaves
/// room for its parity within the rate (§8.2).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn video_moves_to_datagrams_after_the_probe_and_arrives_as_datagrams() {
    let mut host = Host::start().await;
    let minted = host.mint();
    host.waiting().await;
    let mut page = Page::open(&mut host, &minted, 0).await;
    assert_eq!(page.hello().await, LaneStep::Answered);
    host.screen.set(|screen| screen.frame_bytes = 800_000);
    let from = page.probe().await;
    let first = page.datagram_video().await;
    assert_eq!((first.frame, first.key), (from, true));
    assert_eq!(first.bytes.len(), 800_000);
    assert_eq!(first.bytes[5..8], [0x10, 0x20, 0x30]);

    host.screen.set(|screen| screen.frame_bytes = 0);
    host.screen.show([0x40, 0x50, 0x60]);
    // F is a key frame, so its picture settles (SETTLE): until the host latches the new picture
    // it may encode F again as datagrams before the [0x40, 0x50, 0x60] frame arrives.
    let mut expected = from + 1;
    loop {
        let next = page.datagram_video().await;
        assert_eq!(next.frame, expected);
        if next.bytes[5..8] == [0x40, 0x50, 0x60] {
            break;
        }
        assert_eq!(
            next.bytes[5..8],
            [0x10, 0x20, 0x30],
            "frame {expected} is F settling before the new picture"
        );
        expected += 1;
    }
    let rates = host.screen.rates();
    let [.., stream, datagrams] = rates.as_slice() else {
        panic!("rates {rates:?}");
    };
    // The rule's starting step (r = 0.10, MIN_M = 2) plus per-shard framing, tail padding, and
    // baseline control wire leave the picture target strictly below the raw 1/(1+r) discount (§8.2).
    let naive_parity_only = u64::from(stream.bits_per_second) * 1000 / 1100;
    assert!(
        u64::from(datagrams.bits_per_second) < naive_parity_only
            && u64::from(datagrams.bits_per_second) > u64::from(stream.bits_per_second) / 2,
        "datagram picture budget should reserve parity, shard overhead, padding, and control wire \
         (stream={}, datagrams={}, naive_parity_only={naive_parity_only})",
        stream.bits_per_second,
        datagrams.bits_per_second
    );
}

/// No datagram from the page for a second falls video back to the stream with a fresh key frame,
/// and the session goes on: the next picture comes on the stream (§9.3).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn datagram_silence_falls_back_and_never_ends_the_session() {
    let (mut host, _minted, mut page, from) = on_datagrams().await;
    page.datagram_video().await;
    page.drops_all = true;
    // The second of silence counts from the page's last FEEDBACK as the host took it, which can be
    // after one move of the clock: the clock goes on moving until the host gives up on datagrams.
    let (reason, switch) = ended_as_the_clock_moves(&mut page, Duration::from_millis(300)).await;
    assert_eq!(reason, Fallback::Quiet);
    let back = page
        .back_on_stream(switch.expect("a SWITCH to the stream"))
        .await;
    assert!(back.frame > from);
    host.screen.show([0x70, 0x70, 0x70]);
    // F' is a key frame, so its picture settles (SETTLE): until the host latches the new picture
    // it may encode F' again, and those come on the stream too.
    let mut next = back.frame + 1;
    loop {
        let video = page.stream_video().await;
        assert_eq!(video.frame, next, "video goes on on the stream");
        if video.bytes[5..8] == [0x70, 0x70, 0x70] {
            break;
        }
        assert_eq!(
            video.bytes[5..8],
            back.bytes[5..8],
            "frame {next} is F' again"
        );
        page.send(&Media::Shown(video.frame)).await;
        next += 1;
    }
    assert!(!host.has_ended(), "the session goes on");
}

/// More than three RECOVER-driven key frames in two seconds fall back as a storm (§6.4).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recover_storm_falls_back_to_the_stream() {
    let (_host, _minted, mut page, _from) = on_datagrams().await;
    let mut frames = 0;
    let reason = 'storm: loop {
        frames += 1;
        assert!(
            frames <= STORM_FRAMES,
            "no storm after {STORM_FRAMES} failed frames"
        );
        let video = page.datagram_video().await;
        let output = page
            .session
            .datagram_decode_failed(video.frame, page.manual.us());
        let carrier = page.carrier.as_ref().expect("a carrier");
        for recover in output.datagrams {
            carrier.send_datagram(recover.into()).unwrap();
        }
        // The next RECOVER's key frame, or the SWITCH back.
        loop {
            match page.next().await {
                Heard::Step(PageStep::Datagram(LaneStep::Ended { reason, .. })) => {
                    break 'storm reason;
                }
                Heard::Datagram(datagram) => {
                    page.take(datagram).await;
                    if !page.ready.is_empty() {
                        break;
                    }
                }
                _ => {}
            }
        }
    };
    assert_eq!(reason, Fallback::Storm);
    let video = page.stream_video().await;
    assert!(video.key);
}

/// The page's carrier closing, told by its SILENT, falls back; the session goes on (§3.5, §9.3).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closed_carrier_falls_back_and_the_session_goes_on() {
    let (host, _minted, mut page, _from) = on_datagrams().await;
    page.datagram_video().await;
    if let Some(carrier) = page.carrier.take() {
        carrier.close(0, b"");
    }
    let silent = page
        .session
        .datagram_silent(Silence::Carrier)
        .expect("a SILENT");
    page.send_sealed(silent).await;
    let (reason, back) = page.switched_back().await;
    assert_eq!(reason, Fallback::Carrier);
    host.screen.show([0x01, 0x02, 0x03]);
    assert_eq!(page.stream_video().await.frame, back.frame + 1);
}

/// The stream's close ends the session, and the lane and the carrier with it; the summary counts
/// what the lane did (§14).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_stream_s_close_ends_both_and_the_summary_counts_the_lane() {
    let (mut host, _minted, mut page, _from) = on_datagrams().await;
    page.datagram_video().await;
    let carrier = page.carrier.take().expect("a carrier");
    let _ = page.write.close().await;
    loop {
        if let LinkEventKind::SessionEnded(end) = host.next_event().await {
            assert_eq!(end, SessionEnd::GuestLeft);
            break;
        }
    }
    tokio::time::timeout(WAIT, carrier.closed())
        .await
        .expect("the carrier closed with the pipe");
    let summary = host.summary().await;
    assert_eq!(summary.dg_carrier, "wt");
    assert_eq!(u32::from(summary.dg_size), page.size);
    assert_eq!(summary.dg_attempts, 1);
    assert_eq!(summary.dg_fallbacks, [0; 8]);
    assert!(summary.dg_bytes > summary.dg_parity_bytes && summary.dg_parity_bytes > 0);
    let line = summary.to_string();
    let carrier = format!(" dg_carrier=wt dg_size={} ", page.size);
    assert!(line.contains(&carrier), "{line}");
    assert!(line.contains(" dg_fallbacks=0/0/0/0/0/0/0/0 "), "{line}");
}

/// The link's record counts each fallback across a reconnect: a HELLO sooner than its wait is
/// refused `early`, one after it is answered, and after the third fallback the host backs off
/// periodically (120 s) instead of permanently disabling datagrams (§9.4).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_record_keeps_its_fallbacks_and_waits_across_a_reconnect_and_recovers_after_backoff() {
    let mut host = Host::start().await;
    let minted = host.mint();
    host.waiting().await;
    let mut page = Page::open(&mut host, &minted, 0).await;
    assert_eq!(page.hello().await, LaneStep::Answered);
    let probe_fails = |page: &mut Page| page.manual.advance(Duration::from_millis(3_000));
    probe_fails(&mut page);
    assert_eq!(
        page.lane_step().await,
        LaneStep::Ended {
            reason: Fallback::Probe,
            from: None
        }
    );
    let attempt = page.attempt;
    let _ = page.write.close().await;
    host.waiting().await;

    let mut page = Page::open(&mut host, &minted, attempt).await;
    assert_eq!(page.hello().await, LaneStep::Refused(Refusal::Early));
    host.manual.advance(Duration::from_millis(9_100));
    assert_eq!(page.hello().await, LaneStep::Answered);
    probe_fails(&mut page);
    assert!(matches!(page.lane_step().await, LaneStep::Ended { .. }));
    assert_eq!(page.hello().await, LaneStep::Refused(Refusal::Early));
    host.manual.advance(Duration::from_millis(59_100));
    assert_eq!(page.hello().await, LaneStep::Answered);
    probe_fails(&mut page);
    assert!(matches!(page.lane_step().await, LaneStep::Ended { .. }));
    host.manual.advance(Duration::from_millis(60_000));
    assert_eq!(page.hello().await, LaneStep::Refused(Refusal::Early));
    host.manual.advance(Duration::from_millis(60_000));
    assert_eq!(page.hello().await, LaneStep::Answered);
}

/// A guest link's seat says, with exactly one `x-rdx-lane: 1`, that it reads the relay's text
/// messages and can take a lane (§10.1), and with exactly one `x-rdx-route: 1` that it reads
/// handouts and can open a second seat (route spec §8.1).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guest_link_s_seat_says_it_can_take_a_lane_and_a_handout() {
    let relay = Relay::bind().await;
    let mut host = Host::start().await;
    host.mint_at(&relay.splice(), &plan());
    let (asked, _seat) = relay.seat().await;
    assert_eq!(asked.one("x-rdx-lane"), "1");
    assert_eq!(asked.one("x-rdx-route"), "1");
    let _ = host.next_event().await;
}

/// The pass's key ask gets past a stalled stream: the key frame F goes as datagrams, which the
/// stream's ledger does not carry (§9.2).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pass_switches_video_to_datagrams_past_a_stalled_stream() {
    let (_host, _minted, mut page) = stalled_and_answered(false).await;
    let from = page.probe().await;
    let first = page.datagram_video().await;
    assert_eq!((first.frame, first.key), (from, true));
}

/// A pass whose source answers the key ask with frames that are not key frames: those go on the
/// stream, so they wait for its room and none passes a stalled stream; KEY_WAIT then ends the
/// attempt with OVER `host`, which counts no fallback, so the next HELLO is answered at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pass_with_no_key_frame_waits_for_the_stream_and_counts_no_fallback() {
    let (host, _minted, mut page) = stalled_and_answered(true).await;
    let mut stream_videos = answer_the_probe(&mut page, &host.screen).await;
    page.manual.advance(Duration::from_millis(1_100));
    let ended = loop {
        match page.next().await {
            Heard::Step(PageStep::Datagram(LaneStep::Ended { reason, from })) => {
                break (reason, from);
            }
            Heard::Step(PageStep::Media(Media::Video(_))) => stream_videos += 1,
            Heard::Datagram(datagram) => {
                page.take(datagram).await;
            }
            _ => {}
        }
    };
    assert_eq!(ended, (Fallback::Host, None));
    assert_eq!(stream_videos, 0, "no frame passed the stalled stream");
    // The stream's room comes back; the deltas the pass dropped left nothing for the next one to
    // refer to, so the picture goes as JPEG until a key frame.
    let newest = page.newest_stream_video;
    page.send(&Media::Shown(newest)).await;
    loop {
        if let Media::Jpeg(_) = page.media().await {
            break;
        }
    }
    assert_eq!(page.hello().await, LaneStep::Answered);
}

/// A source that never gives a key frame again: leaving datagrams, past KEY_WAIT the host asks
/// JPEG and the first JPEG is F'; after it every video frame is dropped and the frame due goes as
/// JPEG, so the picture goes on as JPEG pictures and never freezes at F' (§9.2).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_source_with_no_key_frame_after_leaving_keeps_sending_jpeg_pictures() {
    let host = Host::start().await;
    let mut host = host;
    let minted = host.mint();
    host.waiting().await;
    let mut page = Page::open(&mut host, &minted, 0).await;
    page.keep_the_size().await;
    assert_eq!(page.hello().await, LaneStep::Answered);
    page.probe().await;
    page.datagram_video().await;
    host.screen.set(|screen| screen.deltas_only = true);
    page.drops_all = true;
    let (reason, back) = ended_as_the_clock_moves(&mut page, Duration::from_millis(300)).await;
    assert_eq!(reason, Fallback::Quiet);
    let back = back.expect("a SWITCH to the stream");
    let mut jpegs = Vec::new();
    while jpegs.len() < 3 {
        match page.media().await {
            Media::Jpeg(jpeg) => {
                let frame = jpeg.frame.expect("a numbered frame");
                page.send(&Media::Shown(frame)).await;
                jpegs.push(frame);
            }
            Media::Video(video) => panic!("frame {} is video with no key frame", video.frame),
            _ => {}
        }
    }
    assert_eq!(jpegs[0], back, "F' is the first JPEG");
    assert!(jpegs.windows(2).all(|pair| pair[1] > pair[0]), "{jpegs:?}");
    // A key frame ends the JPEG run: video goes on from it as deltas, with no key owed and no
    // JPEG asked after it.
    host.screen.set(|screen| screen.deltas_only = false);
    loop {
        match page.media().await {
            Media::Video(video) if video.key => {
                page.send(&Media::Shown(video.frame)).await;
                break;
            }
            Media::Jpeg(jpeg) => {
                let frame = jpeg.frame.expect("a numbered frame");
                page.send(&Media::Shown(frame)).await;
            }
            _ => {}
        }
    }
    for step in 1u8..=3 {
        host.screen.show([step, step, step]);
        match page.media().await {
            Media::Video(video) => {
                assert!(
                    !video.key,
                    "frame {} is a key frame none asked",
                    video.frame
                );
                page.send(&Media::Shown(video.frame)).await;
            }
            Media::Jpeg(jpeg) => panic!("JPEG frame {:?} after a key frame", jpeg.frame),
            _ => {}
        }
    }
}

/// A RECOVER for a lost key frame asks the next key frame with the quality cap raised to
/// CONSTRAINED_MAX_QP (44), above a Manual quality's 28 (§6.4).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recover_of_a_lost_key_frame_asks_with_the_constrained_quality_cap() {
    let mut host = Host::start().await;
    let minted = host.mint();
    host.waiting().await;
    let mut page = Page::open(&mut host, &minted, 0).await;
    let settings = Settings {
        manual: true,
        priority: 4,
        ..Settings::default()
    };
    page.send(&Media::QualityRequest(QualityRequest {
        serial: 1,
        settings,
    }))
    .await;
    assert_eq!(page.hello().await, LaneStep::Answered);
    let from = page.probe().await;
    let first = page.datagram_video().await;
    assert_eq!((first.frame, first.key), (from, true));
    let output = page.session.datagram_decode_failed(from, page.manual.us());
    let carrier = page.carrier.as_ref().expect("a carrier");
    for recover in output.datagrams {
        carrier.send_datagram(recover.into()).unwrap();
    }
    while !page.datagram_video().await.key {}
    let caps: Vec<u8> = host.screen.rates().iter().map(|rate| rate.max_qp).collect();
    let manual = caps
        .iter()
        .position(|cap| *cap == 28)
        .expect("the Manual cap was asked");
    assert!(caps[manual..].contains(&44), "{caps:?}");
}

/// A guest link's seat reads past text it does not know, text that is not JSON and text larger
/// than any relay message, before message 1 and between handshake messages, and admits the page
/// all the same (§10.1).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_seat_reads_past_unknown_and_oversized_text() {
    let relay = Relay::bind().await;
    let host = Host::start().await;
    let minted = host.mint_at(&relay.splice(), &plan());
    let (_, mut seat) = relay.seat().await;
    let junk = [
        r#"{"v":1,"t":"no-such-message"}"#.to_owned(),
        "not json".to_owned(),
        // Past the relay's largest text (MAX_TEXT, 1024 bytes); the socket's own limit on any
        // message is far larger.
        "x".repeat(1025),
    ];
    for text in &junk {
        seat.send(Message::Text(text.as_str().into()))
            .await
            .unwrap();
    }
    let (mut page, hello) = page_of(&minted);
    seat.send(Message::Binary(hello.into())).await.unwrap();
    let reply = seat_binary(&mut seat).await;
    let PageStep::Send(proof) = page.take(&reply).expect("message 2") else {
        panic!("message 2");
    };
    for text in &junk {
        seat.send(Message::Text(text.as_str().into()))
            .await
            .unwrap();
    }
    seat.send(Message::Binary(proof.into())).await.unwrap();
    let answer = seat_binary(&mut seat).await;
    assert!(matches!(page.take(&answer), Ok(PageStep::Answer(_))));
}

/// The next binary message the host sends on a seat this test accepted.
async fn seat_binary<S: AsyncRead + AsyncWrite + Unpin>(seat: &mut WebSocketStream<S>) -> Vec<u8> {
    loop {
        match tokio::time::timeout(WAIT, seat.next())
            .await
            .expect("in time")
        {
            Some(Ok(Message::Binary(bytes))) => return bytes.to_vec(),
            Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Text(_))) => {}
            other => panic!("the seat closed: {other:?}"),
        }
    }
}

/// A page's session for `minted`'s link, and its message 1.
fn page_of(minted: &Minted) -> (PageSession, Vec<u8>) {
    let (path, fragment) = minted.url.split_once('#').expect("a fragment");
    let id = path.rsplit('/').next().expect("an id");
    let link = GuestLink::parse(id.as_bytes(), fragment.as_bytes()).expect("a link");
    PageSession::start(
        link.id().text().as_bytes(),
        link.fragment().as_bytes(),
        GuestRequest::new(false),
    )
    .expect("link")
}

// The host's second dial on the direct route (§8 of
// `docs/superpowers/specs/2026-11-23-guest-route-handout-design.md`).

/// The seed of every handout key here. The host verifies no ticket's signature, so any key does.
const HANDOUT_SEED: [u8; 32] = [0x5a; 32];

type Seat = WebSocketStream<TcpStream>;

/// A relay this test plays by hand on a port of its own, for the protected seat or as the direct
/// machine: it takes each dial's upgrade and keeps what it asked.
struct Relay {
    listener: TcpListener,
}

/// Keeps what a dial's upgrade asked, and takes the upgrade or refuses it.
struct Asked<'a> {
    upgrade: &'a mut Option<Upgrade>,
    refuses: bool,
}

impl Callback for Asked<'_> {
    fn on_request(self, request: &Request, response: Response) -> Result<Response, ErrorResponse> {
        *self.upgrade = Some(Upgrade::of(request));
        if !self.refuses {
            return Ok(response);
        }
        let mut refusal = ErrorResponse::new(None);
        *refusal.status_mut() = StatusCode::FORBIDDEN;
        Err(refusal)
    }
}

/// What one dial's upgrade asked: its path with the query, and its headers.
struct Upgrade {
    target: String,
    headers: HeaderMap,
}

impl Upgrade {
    fn of(request: &Request) -> Self {
        Self {
            target: request
                .uri()
                .path_and_query()
                .map_or_else(String::new, ToString::to_string),
            headers: request.headers().clone(),
        }
    }

    /// The one value of header `name`: none or several fail the test.
    fn one(&self, name: &str) -> &str {
        let values: Vec<_> = self.headers.get_all(name).iter().collect();
        assert_eq!(values.len(), 1, "one {name} in {:?}", self.headers);
        values[0].to_str().expect("text")
    }

    /// The names of the RDX headers it carried.
    fn rdx_headers(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self
            .headers
            .keys()
            .map(|name| name.as_str())
            .filter(|name| name.starts_with("x-rdx-"))
            .collect();
        names.sort_unstable();
        names
    }

    /// The relay claim it carried, verified for `link`: its key and its generation.
    fn claim(&self, link: LinkId) -> ([u8; 32], u64) {
        let text = self.one("x-rdx-relay-claim");
        let parts: Vec<&str> = text.split('.').collect();
        let ["1", key, generation, signature] = parts[..] else {
            panic!("a claim: {text}");
        };
        let key: [u8; 32] = unhex(key);
        let generation: u64 = generation.parse().expect("a generation");
        let mut message = b"RDX-RELAY-CLAIM\x01".to_vec();
        message.extend_from_slice(&link.as_bytes());
        message.extend_from_slice(&key);
        message.extend_from_slice(&generation.to_be_bytes());
        VerifyingKey::from_bytes(&key)
            .expect("a key")
            .verify_strict(&message, &Signature::from_bytes(&unhex(signature)))
            .expect("the claim verifies for the link");
        (key, generation)
    }
}

impl Relay {
    async fn bind() -> Self {
        Self {
            listener: TcpListener::bind("127.0.0.1:0").await.unwrap(),
        }
    }

    /// `127.0.0.1:<port>`, as a handout names it.
    fn authority(&self) -> String {
        self.listener.local_addr().unwrap().to_string()
    }

    fn splice(&self) -> String {
        format!("ws://{}", self.authority())
    }

    async fn dialled(&self) -> TcpStream {
        tokio::time::timeout(WAIT, self.listener.accept())
            .await
            .expect("a dial in time")
            .unwrap()
            .0
    }

    /// The next dial's seat, its upgrade taken.
    async fn seat(&self) -> (Upgrade, Seat) {
        let stream = self.dialled().await;
        let mut asked = None;
        let answer = Asked {
            upgrade: &mut asked,
            refuses: false,
        };
        let seat = accept_hdr_async(stream, answer)
            .await
            .expect("the seat's upgrade");
        (asked.expect("an upgrade"), seat)
    }

    /// The next dial's upgrade, refused.
    async fn refuse(&self) -> Upgrade {
        let stream = self.dialled().await;
        let mut asked = None;
        let answer = Asked {
            upgrade: &mut asked,
            refuses: true,
        };
        let refused = accept_hdr_async(stream, answer).await;
        assert!(refused.is_err(), "the upgrade was refused");
        asked.expect("an upgrade")
    }

    /// The next dial, its upgrade read and never answered, so the host's seat waits on it: as the
    /// system's socket, which [`is_closed`] asks without waiting.
    async fn unanswered(&self) -> std::net::TcpStream {
        use tokio::io::AsyncReadExt;
        let mut stream = self.dialled().await;
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).await.expect("the request");
            head.push(byte[0]);
        }
        stream.into_std().expect("the socket")
    }
}

/// Whether the host has closed `socket`: its end or a reset is already there to read.
fn is_closed(socket: &std::net::TcpStream) -> bool {
    match socket.peek(&mut [0u8; 1]) {
        Ok(read) => read == 0,
        Err(error) => error.kind() != std::io::ErrorKind::WouldBlock,
    }
}

/// Waits for the host to close `seat`: an end, an error or a close frame.
async fn closed(seat: &mut Seat) {
    loop {
        match tokio::time::timeout(WAIT, seat.next())
            .await
            .expect("the seat closes in time")
        {
            None | Some(Err(_) | Ok(Message::Close(_))) => return,
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(other)) => panic!("the host said {other:?}"),
        }
    }
}

async fn send_text(seat: &mut Seat, text: &str) {
    seat.send(Message::Text(text.into())).await.unwrap();
}

/// The guest of `minted`'s link on a seat this test holds: messages 1 to 3, and the host's answer.
async fn guest_on<S: AsyncRead + AsyncWrite + Unpin>(
    seat: &mut WebSocketStream<S>,
    minted: &Minted,
) -> GuestAnswer {
    let (mut page, hello) = page_of(minted);
    seat.send(Message::Binary(hello.into())).await.unwrap();
    let reply = seat_binary(seat).await;
    let PageStep::Send(proof) = page.take(&reply).expect("message 2") else {
        panic!("message 2");
    };
    seat.send(Message::Binary(proof.into())).await.unwrap();
    answer_of(&mut page, seat).await
}

async fn answer_of<S: AsyncRead + AsyncWrite + Unpin>(
    page: &mut PageSession,
    seat: &mut WebSocketStream<S>,
) -> GuestAnswer {
    let answer = seat_binary(seat).await;
    let Ok(PageStep::Answer(answer)) = page.take(&answer) else {
        panic!("the host's answer");
    };
    answer
}

fn is_accepted(answer: GuestAnswer) -> bool {
    matches!(answer, GuestAnswer::Accepted { .. })
}

/// The two tickets of handout `serial` of `link`, bound to the claim key `claim`.
fn tickets(link: LinkId, claim: [u8; 32], serial: u8) -> rdx_guest_link::route::Handout {
    let issued = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    HandoutKey::from_seed(HANDOUT_SEED).mint(
        link,
        [serial; 16],
        claim,
        u64::try_from(issued).unwrap(),
    )
}

/// The protected relay's message handing out `ticket` at `authority`.
fn handout(authority: &str, ticket: RouteTicket) -> String {
    RelayText::Handout {
        authority: Authority::parse(authority).expect("an authority"),
        ticket,
    }
    .text()
}

/// A host whose link sits at a protected relay this test plays, beside a direct machine it plays
/// too: the link, its seat at the protected relay, and the claim key and generation that seat
/// carried, which the protected relay pins and binds a handout's tickets to.
struct Route {
    host: Host,
    protected: Relay,
    direct: Relay,
    minted: Minted,
    seat: Seat,
    claim: [u8; 32],
    generation: u64,
}

impl Route {
    async fn start() -> Self {
        Self::with_plan(&plan()).await
    }

    async fn with_plan(plan: &[u8]) -> Self {
        let protected = Relay::bind().await;
        let direct = Relay::bind().await;
        let host = Host::start().await;
        let minted = host.mint_at(&protected.splice(), plan);
        let (asked, seat) = protected.seat().await;
        let (claim, generation) = asked.claim(minted.id);
        Self {
            host,
            protected,
            direct,
            minted,
            seat,
            claim,
            generation,
        }
    }

    /// The host ticket of handout `serial` of this link.
    fn ticket(&self, serial: u8) -> RouteTicket {
        tickets(self.minted.id, self.claim, serial).host
    }

    /// Hands the protected seat handout `serial` for the direct machine; its ticket's text.
    async fn hand_out(&mut self, serial: u8) -> String {
        let ticket = self.ticket(serial);
        let text = ticket.text();
        send_text(&mut self.seat, &handout(&self.direct.authority(), ticket)).await;
        text
    }
}

/// A handout before message 1 dials the direct machine at once, at `/g/<id>?side=host` of its
/// authority, with a fresh claim of the link's key at a later generation than the protected seat's
/// (the key the ticket binds), the handout's ticket, the link's usage ticket and `x-rdx-lane: 1`,
/// and no other RDX header: no `x-rdx-route`, which only the protected seat says (§8.1, §8.3).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handout_dials_the_direct_machine_with_a_fresh_claim_and_both_tickets() {
    let usage = [0x42; 32];
    let mut route = Route::with_plan(&bundle(&plan(), &usage)).await;
    let ticket = route.hand_out(1).await;
    let (asked, _direct) = route.direct.seat().await;
    let id = route.minted.id;
    assert_eq!(asked.target, format!("/g/{}?side=host", id.text()));
    let (key, generation) = asked.claim(id);
    assert_eq!(key, route.claim);
    assert!(generation > route.generation, "{generation}");
    assert_eq!(asked.one("x-rdx-route-ticket"), ticket);
    let usage_ticket = UsageKey::from_seed(&usage).ticket(id);
    assert_eq!(asked.one("x-rdx-ticket"), usage_ticket.as_str());
    assert_eq!(asked.one("x-rdx-lane"), "1");
    assert_eq!(
        asked.rdx_headers(),
        [
            "x-rdx-lane",
            "x-rdx-relay-claim",
            "x-rdx-route-ticket",
            "x-rdx-ticket"
        ]
    );
}

/// Message 1 on the direct seat wins: its guest is admitted there, the host closes its protected
/// seat, and the session's line says it ran unproxied (§8.4, §8.7).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn message_1_on_the_direct_seat_wins_and_the_protected_seat_closes() {
    let mut route = Route::start().await;
    route.hand_out(1).await;
    let (_, mut direct) = route.direct.seat().await;
    assert!(is_accepted(guest_on(&mut direct, &route.minted).await));
    closed(&mut route.seat).await;
    let _ = direct.close(None).await;
    let line = route.host.summary().await.to_string();
    assert!(line.ends_with(" route=unproxied"), "{line}");
}

/// Message 1 on the protected seat wins while a direct seat waits: the host closes the direct
/// seat, and the session's line says it ran proxied (§8.4, §8.7).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn message_1_on_the_protected_seat_wins_and_the_direct_seat_closes() {
    let mut route = Route::start().await;
    route.hand_out(1).await;
    let (_, mut direct) = route.direct.seat().await;
    assert!(is_accepted(guest_on(&mut route.seat, &route.minted).await));
    closed(&mut direct).await;
    let _ = route.seat.close(None).await;
    let line = route.host.summary().await.to_string();
    assert!(line.ends_with(" route=proxied"), "{line}");
}

/// A handout the host must not dial is ignored and never closes the seat: an authority or a ticket
/// out of form, a guest's ticket, another link's, and one bound to another claim key (§8.2). Every
/// direct dial spends a fresh claim, so the good handout sent after them dials with the claim right
/// after the protected seat's: none was dialled, even one a later handout replaced before it
/// connected. The seat still admits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handouts_out_of_form_or_for_another_link_or_seat_are_ignored() {
    let mut route = Route::start().await;
    let (id, claim, at) = (route.minted.id, route.claim, route.direct.authority());
    let good = route.ticket(1).text();
    let spelled_otherwise = at.replacen("127.0.0.1", "127.000.0.1", 1);
    let ignored = [
        format!(r#"{{"v":1,"t":"handout","authority":"{spelled_otherwise}","ticket":"{good}"}}"#),
        format!(
            r#"{{"v":1,"t":"handout","authority":"{at}","ticket":"{}"}}"#,
            &good[..good.len() - 1]
        ),
        handout(&at, tickets(id, claim, 2).guest),
        handout(&at, tickets(LinkId::from_bytes([0x99; 16]), claim, 3).host),
        handout(&at, tickets(id, [0x77; 32], 4).host),
    ];
    for text in &ignored {
        send_text(&mut route.seat, text).await;
    }
    let ticket = route.hand_out(5).await;
    let (asked, _direct) = route.direct.seat().await;
    assert_eq!(asked.one("x-rdx-route-ticket"), ticket);
    assert_eq!(asked.claim(id).1, route.generation + 1);
    assert!(is_accepted(guest_on(&mut route.seat, &route.minted).await));
}

/// A handout on the direct seat is ignored, before message 1 and kept for nothing after the
/// session: the host takes handouts only on its protected seat (§8.2). Every direct dial spends a
/// fresh claim, so the protected seat the session's end sends back carries the claim right after
/// the direct seat's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handout_on_the_direct_seat_is_ignored() {
    let mut route = Route::start().await;
    let other = Relay::bind().await;
    route.hand_out(1).await;
    let (asked, mut direct) = route.direct.seat().await;
    let (_, generation) = asked.claim(route.minted.id);
    send_text(&mut direct, &handout(&other.authority(), route.ticket(2))).await;
    assert!(is_accepted(guest_on(&mut direct, &route.minted).await));
    let _ = direct.close(None).await;
    let (asked, _seat) = route.protected.seat().await;
    assert_eq!(asked.claim(route.minted.id).1, generation + 1);
}

/// A newer handout closes the direct seat that has no guest yet before it dials its own, so the
/// host never holds two direct seats (§8.3, U1-11): the first seat's close is already there when
/// the second dial's upgrade has been read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newer_handout_closes_the_waiting_direct_seat_before_it_dials() {
    let mut route = Route::start().await;
    route.hand_out(1).await;
    let first = route.direct.unanswered().await;
    assert!(!is_closed(&first));
    let ticket = route.hand_out(2).await;
    let (asked, _second) = route.direct.seat().await;
    assert_eq!(asked.one("x-rdx-route-ticket"), ticket);
    assert!(
        is_closed(&first),
        "the first seat closed before the second dialled"
    );
}

/// A direct seat no guest came to is closed UNPAIRED_HOST_WAIT (45 s) after its handout, on the
/// link's clock; the protected seat goes on waiting and still admits (§8.4).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_seat_without_a_guest_closes_45_seconds_after_its_handout() {
    let mut route = Route::start().await;
    route.hand_out(1).await;
    let (_, mut direct) = route.direct.seat().await;
    route.host.manual.advance(Duration::from_secs(45));
    closed(&mut direct).await;
    assert!(is_accepted(guest_on(&mut route.seat, &route.minted).await));
}

/// Handouts read during a session are held, not dialled; once its pipe is dropped the newest is
/// dialled at once, and its guest is admitted there, so the screen was free (§8.6).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handouts_during_a_session_are_held_and_the_newest_is_dialled_when_it_ends() {
    let mut route = Route::start().await;
    assert!(is_accepted(guest_on(&mut route.seat, &route.minted).await));
    route.hand_out(1).await;
    let newest = route.hand_out(2).await;
    let _ = route.seat.close(None).await;
    let line = route.host.summary().await.to_string();
    assert!(line.ends_with(" route=proxied"), "{line}");
    let (asked, mut direct) = route.direct.seat().await;
    assert_eq!(asked.one("x-rdx-route-ticket"), newest);
    // Every direct dial spends a fresh claim: none was made during the session.
    assert_eq!(asked.claim(route.minted.id).1, route.generation + 1);
    assert!(is_accepted(guest_on(&mut direct, &route.minted).await));
    let _ = direct.close(None).await;
    let line = route.host.summary().await.to_string();
    assert!(line.ends_with(" route=unproxied"), "{line}");
}

/// A handout held HELD_HANDOUT_LIFE (25 s, the link's clock) when its session ends is dropped
/// unused (§8.6): every direct dial spends a fresh claim, so the protected seat the session's end
/// sends back carries the claim right after the first. Sent before message 3, the handout is read
/// before the host answers, so the clock moves after it was stamped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handout_held_25_seconds_is_dropped_unused() {
    let mut route = Route::start().await;
    let (mut page, hello) = page_of(&route.minted);
    route
        .seat
        .send(Message::Binary(hello.into()))
        .await
        .unwrap();
    let reply = seat_binary(&mut route.seat).await;
    let PageStep::Send(proof) = page.take(&reply).expect("message 2") else {
        panic!("message 2");
    };
    route.hand_out(1).await;
    route
        .seat
        .send(Message::Binary(proof.into()))
        .await
        .unwrap();
    assert!(is_accepted(answer_of(&mut page, &mut route.seat).await));
    route.host.manual.advance(Duration::from_secs(25));
    let _ = route.seat.close(None).await;
    let (asked, _seat) = route.protected.seat().await;
    assert_eq!(asked.claim(route.minted.id).1, route.generation + 1);
}

/// A handout read during a handshake that admits nobody is carried to the link's next dial and
/// dialled at once, as one held during a session is (decision D2).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handout_read_in_a_handshake_that_admits_nobody_is_dialled_after_it() {
    let mut route = Route::start().await;
    let (_, hello) = page_of(&route.minted);
    route
        .seat
        .send(Message::Binary(hello.into()))
        .await
        .unwrap();
    seat_binary(&mut route.seat).await;
    let ticket = route.hand_out(1).await;
    route
        .seat
        .send(Message::Binary(vec![0; 64].into()))
        .await
        .unwrap();
    let (asked, _) = route.direct.seat().await;
    assert_eq!(asked.one("x-rdx-route-ticket"), ticket);
}

/// A direct dial that fails, to nothing listening or on an upgrade refused, says nothing: no event
/// comes of it, it is never dialled again, and the protected seat still admits (§8.3). Every
/// direct dial spends a fresh claim, so the protected seat the session's end sends back carries
/// the claim right after the two that failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_direct_dial_says_nothing_and_is_never_dialled_again() {
    let mut route = Route::start().await;
    let nothing = Relay::bind().await.authority();
    let unanswered = handout(&nothing, route.ticket(1));
    send_text(&mut route.seat, &unanswered).await;
    let refused = route.hand_out(2).await;
    assert_eq!(
        route.direct.refuse().await.one("x-rdx-route-ticket"),
        refused
    );
    assert!(is_accepted(guest_on(&mut route.seat, &route.minted).await));
    let _ = route.seat.close(None).await;
    assert_eq!(route.host.next_event().await, LinkEventKind::Waiting);
    assert!(matches!(
        route.host.next_event().await,
        LinkEventKind::Admitted { .. }
    ));
    assert_eq!(
        route.host.next_event().await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
    let (asked, _seat) = route.protected.seat().await;
    assert_eq!(asked.claim(route.minted.id).1, route.generation + 3);
}

/// A direct session's lane dials `side=lane` at the direct machine, with a proof signed for the
/// generation of the direct seat's own claim (§8.5).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_session_s_lane_dials_the_direct_machine_with_its_seat_s_generation() {
    let mut route = Route::start().await;
    let id = route.minted.id;
    route.hand_out(1).await;
    let (asked, mut direct) = route.direct.seat().await;
    let (key, generation) = asked.claim(id);
    let nonce = Nonce::random().expect("random");
    let offer = RelayText::LaneOffer {
        nonce: nonce.clone(),
        max: 1148,
        quic: None,
    };
    send_text(&mut direct, &offer.text()).await;
    assert!(is_accepted(guest_on(&mut direct, &route.minted).await));
    let (lane, _lane) = route.direct.seat().await;
    assert_eq!(lane.target, format!("/g/{}?side=lane", id.text()));
    let proof = LaneProof::parse(lane.one("x-rdx-lane-proof")).expect("a proof");
    assert_eq!(proof.generation(), generation);
    assert!(proof.verify(id, &key, &nonce));
}

/// After a direct seat lost to the protected one, the lane's proof is signed for the protected
/// seat's own generation, not the later one the direct claim took (§8.5).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_a_direct_seat_lost_the_lane_proof_carries_the_protected_seat_s_generation() {
    let mut route = Route::start().await;
    let id = route.minted.id;
    let nonce = Nonce::random().expect("random");
    let offer = RelayText::LaneOffer {
        nonce: nonce.clone(),
        max: 1148,
        quic: None,
    };
    send_text(&mut route.seat, &offer.text()).await;
    route.hand_out(1).await;
    let (asked, _direct) = route.direct.seat().await;
    assert!(asked.claim(id).1 > route.generation);
    assert!(is_accepted(guest_on(&mut route.seat, &route.minted).await));
    let (lane, _lane) = route.protected.seat().await;
    assert_eq!(lane.target, format!("/g/{}?side=lane", id.text()));
    let proof = LaneProof::parse(lane.one("x-rdx-lane-proof")).expect("a proof");
    assert_eq!(proof.generation(), route.generation);
    assert!(proof.verify(id, &route.claim, &nonce));
}

// The real host against the real relays: a protected relay that hands out the direct route and the
// direct machine it names, both U2's `Splice` roles on ephemeral ports (§1 of the route spec).

/// A direct machine accepting the handout key's public half, and a protected relay that signs
/// with the key and names that machine's address as its authority.
struct Machines {
    protected: Splice,
    /// Held so that it goes on serving.
    _direct: Splice,
    /// The first moment the direct machine takes a ticket the protected relay mints.
    ready: tokio::time::Instant,
}

impl Machines {
    async fn start() -> Self {
        let any = SocketAddr::from(([127, 0, 0, 1], 0));
        let public = HandoutKey::from_seed(HANDOUT_SEED).public();
        let public: String = public.iter().map(|byte| format!("{byte:02x}")).collect();
        let accepted = AcceptedKeys::parse(&[&public]).expect("the key");
        let direct = Splice::bind_unproxied(any, accepted)
            .await
            .expect("the direct machine");
        let bound = tokio::time::Instant::now();
        let authority = Authority::parse(&direct.local_addr().to_string()).expect("an authority");
        let handouts = Handouts {
            key: HandoutKey::from_seed(HANDOUT_SEED),
            authority,
            is_rig: false,
        };
        let protected = Splice::bind_handouts(any, None, handouts)
            .await
            .expect("the protected relay");
        Self {
            protected,
            _direct: direct,
            ready: bound + CLOCK_SKEW + Duration::from_millis(1),
        }
    }

    /// The splice a link minted for the protected relay names.
    fn protected_url(&self) -> String {
        format!("ws://{}", self.protected.local_addr())
    }

    /// A page's `POST /g/<id>?side=handout`, as its `fetch` sends it, and the relay's answer.
    /// The protected relay stamps tickets on its own wall clock, which no test moves, and a direct
    /// machine refuses a ticket issued within CLOCK_SKEW of its start (§3.2 check 5c): the ask
    /// waits out the rest of that skew, once, as U2's own whole-route test does.
    async fn handout_for(&self, id: LinkId) -> HandoutAnswer {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        tokio::time::sleep_until(self.ready).await;
        let mut stream = TcpStream::connect(self.protected.local_addr())
            .await
            .unwrap();
        let head = format!(
            "POST /g/{}?side=handout HTTP/1.1\r\nHost: relay.example\r\nx-rdx-route: 1\r\ncontent-length: 0\r\n\r\n",
            id.text()
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        let mut bytes = Vec::new();
        tokio::time::timeout(WAIT, stream.read_to_end(&mut bytes))
            .await
            .expect("an answer in time")
            .unwrap();
        let text = String::from_utf8(bytes).expect("text");
        let (head, body) = text.split_once("\r\n\r\n").expect("a head and a body");
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        HandoutAnswer::parse(body).unwrap_or_else(|| panic!("an answer: {body}"))
    }

    /// A guest on the protected relay: its seat for `minted`'s link.
    async fn protected_guest(&self, minted: &Minted) -> Socket {
        let url = format!("{}/g/{}?side=guest", self.protected_url(), minted.id.text());
        connect_async(url).await.expect("the protected seat").0
    }

    /// The page's dial of the direct machine at `authority`: the guest's ticket as its first
    /// message and message 1 at once, then the handshake.
    async fn direct_guest(
        &self,
        authority: &Authority,
        minted: &Minted,
        ticket: &RouteTicket,
    ) -> (Socket, GuestAnswer) {
        let url = format!(
            "ws://{}/g/{}?side=guest",
            authority.as_str(),
            minted.id.text()
        );
        let (mut seat, _) = connect_async(url).await.expect("the direct seat");
        seat.send(Message::Binary(ticket.bytes().to_vec().into()))
            .await
            .unwrap();
        let answer = guest_on(&mut seat, minted).await;
        (seat, answer)
    }
}

/// Waits for an event that says a guest was let in.
async fn admitted(host: &mut Host) {
    while !matches!(host.next_event().await, LinkEventKind::Admitted { .. }) {}
}

/// The real host waits at a real protected relay; a page's ask returns a guest ticket, and the
/// page's dial of the real direct machine with it, with message 1 at once, is admitted there.
/// This is what the hand-played relays of the tests above cannot show: that the host's headers,
/// the ticket's text, its claim-key binding and the direct machine's slot rule agree.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_real_protected_relay_s_handout_takes_the_host_to_a_real_direct_machine() {
    let machines = Machines::start().await;
    let mut host = Host::start().await;
    let minted = host.mint_at(&machines.protected_url(), &plan());
    host.waiting().await;
    let HandoutAnswer::Handout { authority, ticket } = machines.handout_for(minted.id).await else {
        panic!("a capable host is seated, so the relay hands out");
    };
    assert_eq!(ticket.side(), RouteSide::Guest);
    let (mut seat, answer) = machines.direct_guest(&authority, &minted, &ticket).await;
    assert!(is_accepted(answer));
    admitted(&mut host).await;
    let _ = seat.close(None).await;
    let line = host.summary().await.to_string();
    assert!(line.ends_with(" route=unproxied"), "{line}");
}

/// A handout asked during a protected session reaches the host's held slot; once the page closes
/// its protected socket and the session ends, the host dials the real direct machine, and the
/// page's dial with the ticket is admitted there, so the screen was free (spec R2, §8.6, §9.7).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handout_asked_during_a_protected_session_moves_the_next_session_to_the_direct_machine() {
    let machines = Machines::start().await;
    let mut host = Host::start().await;
    let minted = host.mint_at(&machines.protected_url(), &plan());
    host.waiting().await;
    let mut protected = machines.protected_guest(&minted).await;
    assert!(is_accepted(guest_on(&mut protected, &minted).await));
    admitted(&mut host).await;
    let HandoutAnswer::Handout { authority, ticket } = machines.handout_for(minted.id).await else {
        panic!("a capable host is seated, so the relay hands out during a session too");
    };
    let _ = protected.close(None).await;
    let line = host.summary().await.to_string();
    assert!(line.ends_with(" route=proxied"), "{line}");
    let (mut seat, answer) = machines.direct_guest(&authority, &minted, &ticket).await;
    assert!(is_accepted(answer));
    let _ = seat.close(None).await;
    let line = host.summary().await.to_string();
    assert!(line.ends_with(" route=unproxied"), "{line}");
}
