//! A guest link opened through the facade, as the app's shells open one: against a real
//! guest-link host and its splice on 127.0.0.1, and against a host of the tests' own, made of
//! `rdx-guest`'s host side, which reads on the wire exactly what the guest sent and can send
//! what no real host would.

use std::{
    collections::VecDeque,
    ffi::c_void,
    net::SocketAddr,
    sync::{mpsc as std_mpsc, Arc, Condvar, Mutex},
    time::{Duration, Instant, SystemTime},
};

use ed25519_dalek::SigningKey;
use futures_util::{SinkExt, StreamExt};
use rdx_guest::{
    encode_jpeg, encode_offer, encode_sound, encode_video, host::Hello, judge, refusal_frame,
    Channel, Codec, Control, Deadline, GuestAnswer, GuestLink, HostHello, InFlight, LiveLink,
    Media, Now, Picture, Pointer, Psk, Sound, VideoCodec, OFFERS_SOUND,
};
use rdx_guest_link::{
    sign, DesktopFault, GuestService, LinkEvent, LinkEventKind, MintRequest, Minted, ServiceConfig,
    SharedDesktop, Splice, GUEST_CLOSE_REFUSED,
};
use rdx_viewer_core::audio_port::{rdx_viewer_audio_render, rdx_viewer_session_release_audio_port};
use rdx_viewer_core::facade::{
    check_guest_link, guest_error_sentence, AudioFailure, AudioOutputState, AudioState, GuestEnd,
    GuestError, GuestEvents, GuestPicture, GuestSession, GuestSoundEvents, GuestState,
    QualityAvailability, QualityError, QualityMode, QualitySettings, QualityStatus,
};
use rdx_viewer_core::frame_sink::{
    now_us, rdx_viewer_session_attach_frame_sink, rdx_viewer_session_detach_frame_sink,
    rdx_viewer_session_release_presenter_port, RdxFrame, RdxFrameReports, RdxFrameSink,
    RdxViewerSession, RDX_FRAME_CODEC_AV1, RDX_FRAME_CODEC_H264, RDX_FRAME_CODEC_HEVC,
    RDX_FRAME_KEY,
};
use rdx_words::guest as words;
use tokio::{
    net::{TcpListener, TcpSocket, TcpStream},
    sync::mpsc,
};
use tokio_tungstenite::{
    tungstenite::{
        handshake::server::{Callback, ErrorResponse, Request, Response},
        protocol::{frame::coding::CloseCode, CloseFrame},
        Message,
    },
    WebSocketStream,
};

const WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Told {
    State(GuestState),
    Picture(GuestPicture),
    Sound(AudioState),
}

/// Holds the shell's picture callback while closed, as a shell that is slow to draw does,
/// except for the pictures it was told to let through one by one.
#[derive(Clone, Default)]
struct Gate(Arc<(Mutex<Turnstile>, Condvar)>);

#[derive(Default)]
struct Turnstile {
    is_closed: bool,
    passes: usize,
}

impl Gate {
    fn close(&self) {
        self.0 .0.lock().unwrap().is_closed = true;
    }

    fn open(&self) {
        self.0 .0.lock().unwrap().is_closed = false;
        self.0 .1.notify_all();
    }

    /// Lets the picture being held, or the next one, through a closed gate.
    fn let_one_through(&self) {
        self.0 .0.lock().unwrap().passes += 1;
        self.0 .1.notify_all();
    }

    fn pass(&self) {
        let (turnstile, changed) = &*self.0;
        let mut turnstile = turnstile.lock().unwrap();
        while turnstile.is_closed && turnstile.passes == 0 {
            turnstile = changed.wait(turnstile).unwrap();
        }
        if turnstile.is_closed {
            turnstile.passes -= 1;
        }
    }
}

/// A shell: everything it is told, in order. A picture is reported as it arrives, before the
/// gate holds the callback.
struct Shell {
    told: mpsc::UnboundedSender<Told>,
    gate: Gate,
}

impl GuestEvents for Shell {
    fn on_guest_quality(&self, _status: rdx_viewer_core::facade::QualityStatus) {}

    fn on_guest_state(&self, state: GuestState) {
        let _ = self.told.send(Told::State(state));
    }

    fn on_guest_picture(&self, picture: GuestPicture) {
        let _ = self.told.send(Told::Picture(picture));
        self.gate.pass();
    }
}

/// A shell's sound: each state it is told, in the order the shell's other news is told.
struct Speaker(mpsc::UnboundedSender<Told>);

impl GuestSoundEvents for Speaker {
    fn on_guest_sound(&self, state: AudioState) {
        let _ = self.0.send(Told::Sound(state));
    }
}

struct Opened {
    session: Arc<GuestSession>,
    told: mpsc::UnboundedReceiver<Told>,
    sender: mpsc::UnboundedSender<Told>,
    gate: Gate,
}

impl Opened {
    fn new(link: String) -> Self {
        let (sender, told) = mpsc::unbounded_channel();
        let gate = Gate::default();
        let shell = Arc::new(Shell {
            told: sender.clone(),
            gate: gate.clone(),
        });
        let session = GuestSession::open(link, shell).expect("a session");
        Self {
            session,
            told,
            sender,
            gate,
        }
    }

    /// The shell plays the session's sound, and is told of it where it is told of the rest.
    fn listen(&self) {
        let speaker = Arc::new(Speaker(self.sender.clone()));
        self.session.listen(speaker);
    }

    async fn next(&mut self) -> Told {
        tokio::time::timeout(WAIT, self.told.recv())
            .await
            .expect("told in time")
            .expect("the session reports")
    }

    async fn picture(&mut self) -> GuestPicture {
        match self.next().await {
            Told::Picture(picture) => picture,
            other => panic!("told {other:?}, not a picture"),
        }
    }

    /// Connecting, then Connected with `input`.
    async fn connected(&mut self, input: bool) {
        assert_eq!(self.next().await, Told::State(GuestState::Connecting));
        assert_eq!(
            self.next().await,
            Told::State(GuestState::Connected { input })
        );
    }

    async fn ended(&mut self, end: GuestEnd) {
        let sentence = match end {
            GuestEnd::Disconnected => words::YOU_DISCONNECTED,
            _ => words::LINK_OPENS_NOTHING,
        }
        .to_owned();
        assert_eq!(
            self.next().await,
            Told::State(GuestState::Ended { end, sentence })
        );
    }
}

/// A picture of one colour, as RGBA.
fn solid(width: u16, height: u16, rgba: [u8; 4]) -> Vec<u8> {
    rgba.repeat(usize::from(width) * usize::from(height))
}

/// A JPEG whose headers say a `width` by `height` picture but whose scan is all ones, which
/// is no Huffman code: it passes the check on arrival and fails to decode.
fn undecodable_jpeg_of(width: u16, height: u16) -> Vec<u8> {
    let whole = jpeg_of(width, height);
    let scan = whole
        .windows(2)
        .position(|marker| marker == [0xFF, 0xDA])
        .expect("a scan");
    let header = usize::from(u16::from_be_bytes([whole[scan + 2], whole[scan + 3]]));
    let mut jpeg = whole[..scan + 2 + header].to_vec();
    jpeg.extend([0xFF, 0x00].repeat(64));
    jpeg.extend([0xFF, 0xD9]);
    jpeg
}

fn jpeg_of(width: u16, height: u16) -> Vec<u8> {
    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, 80)
        .encode(
            &solid(width, height, [90, 90, 90, 255]),
            width,
            height,
            jpeg_encoder::ColorType::Rgba,
        )
        .expect("a JPEG");
    out
}

fn jpeg_with_comments(width: u16, height: u16) -> Vec<u8> {
    let mut jpeg = jpeg_of(width, height);
    for _ in 0..24 {
        let mut comment = vec![0xff, 0xfe, 0x10, 0x02];
        comment.extend([b'x'; 4096]);
        jpeg.splice(2..2, comment);
    }
    jpeg
}

// A real guest-link host: its service, a stand-in screen and its splice.

#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    Point(Pointer, (u16, u16)),
    End,
}

/// A screen the test fills: each picture pushed is taken once, and its pointer and end are
/// reported.
struct Screen {
    pictures: Arc<Mutex<VecDeque<Picture>>>,
    seen: mpsc::UnboundedSender<Seen>,
}

impl SharedDesktop for Screen {
    fn begin(&mut self) -> Result<(), DesktopFault> {
        Ok(())
    }

    fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
        Ok(self.pictures.lock().unwrap().pop_front())
    }

    fn point(&mut self, pointer: Pointer, size: (u16, u16)) -> Result<(), DesktopFault> {
        let _ = self.seen.send(Seen::Point(pointer, size));
        Ok(())
    }

    fn end(&mut self) {
        let _ = self.seen.send(Seen::End);
    }
}

struct Host {
    splice: Splice,
    service: GuestService,
    events: mpsc::UnboundedReceiver<LinkEvent>,
    pictures: Arc<Mutex<VecDeque<Picture>>>,
    seen: mpsc::UnboundedReceiver<Seen>,
}

fn plan_key() -> SigningKey {
    SigningKey::from_bytes(&[0x11; 32])
}

impl Host {
    async fn start() -> Self {
        let splice = Splice::bind(SocketAddr::from(([127, 0, 0, 1], 0)), None)
            .await
            .expect("bind");
        let pictures = Arc::new(Mutex::new(VecDeque::new()));
        let (seen_sender, seen) = mpsc::unbounded_channel();
        let screen = Screen {
            pictures: Arc::clone(&pictures),
            seen: seen_sender,
        };
        let config = ServiceConfig {
            plan_key: plan_key().verifying_key(),
            clock: rdx_guest_link::system_clock(),
            owner_session: Arc::new(|| false),
            host_name: String::new(),
        };
        let (service, received) = GuestService::start(config, Box::new(screen)).expect("start");
        Self {
            splice,
            service,
            events: forward(received),
            pictures,
            seen,
        }
    }

    /// A link that lets its guest use the pointer, once the host waits for it at the splice.
    async fn mint(&mut self) -> Minted {
        let address = self.splice.local_addr();
        let plan = sign(
            SystemTime::now() + Duration::from_secs(7200),
            &[7; 16],
            &plan_key(),
        )
        .unwrap();
        let minted = self
            .service
            .mint(&MintRequest {
                splice: &format!("ws://{address}"),
                page: &format!("http://{address}"),
                plan: &plan,
                seconds: 3600,
                control: Control::Input,
                sound: false,
                mic: false,
                billing: None,
            })
            .expect("mint");
        loop {
            let event = tokio::time::timeout(WAIT, self.events.recv())
                .await
                .expect("an event in time")
                .expect("the host reports");
            if event.link == minted.id && event.kind == LinkEventKind::Waiting {
                return minted;
            }
        }
    }

    async fn next_seen(&mut self) -> Seen {
        tokio::time::timeout(WAIT, self.seen.recv())
            .await
            .expect("the screen was used in time")
            .expect("the screen reports")
    }
}

/// Hands a blocking receiver's items to async code.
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

/// The whole way a person takes: a link a host minted, read, opened through the host's own
/// splice, its picture decoded to BGRA, a click landing on the host's screen, and a button held
/// down coming up there once the guest disconnects.
#[tokio::test]
async fn a_link_a_host_minted_opens_through_its_splice_and_its_pointer_reaches_the_screen() {
    let mut host = Host::start().await;
    let minted = host.mint().await;
    let link = minted.url.to_string();
    let checked = check_guest_link(link.clone()).expect("a guest link");
    assert_eq!(checked.host, host.splice.local_addr().to_string());
    assert!(!checked.needs_confirmation);

    host.pictures.lock().unwrap().push_back(Picture {
        width: 64,
        height: 48,
        rgba: solid(64, 48, [200, 40, 10, 255]),
    });
    let mut opened = Opened::new(link);
    opened.connected(true).await;
    let picture = opened.picture().await;
    assert_eq!((picture.width, picture.height), (64, 48));
    assert_eq!(picture.bgra.len(), 64 * 48 * 4);
    let middle = (24 * 64 + 32) * 4;
    let pixel = &picture.bgra[middle..middle + 4];
    for (got, wanted) in pixel.iter().zip([10u8, 40, 200, 255]) {
        assert!(got.abs_diff(wanted) <= 12, "BGRA {pixel:?}");
    }
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));

    opened.session.pointer(10, 20, true);
    opened.session.pointer(30, 40, false);
    opened.session.pointer(1, 2, true);
    for pointer in [(10, 20, true), (30, 40, false), (1, 2, true)] {
        let (x, y, down) = pointer;
        assert_eq!(
            host.next_seen().await,
            Seen::Point(Pointer { x, y, down }, (64, 48))
        );
    }
    opened.session.disconnect();
    opened.ended(GuestEnd::Disconnected).await;
    let up = Pointer {
        x: 1,
        y: 2,
        down: false,
    };
    assert_eq!(host.next_seen().await, Seen::Point(up, (64, 48)));
    loop {
        match host.next_seen().await {
            Seen::End => break,
            Seen::Point(pointer, _) => assert_eq!(pointer, up),
        }
    }
}

// A host of the tests' own, made of `rdx-guest`'s host side, on a WebSocket on 127.0.0.1.

type Socket = WebSocketStream<TcpStream>;

struct OwnHost {
    listener: TcpListener,
    link: GuestLink,
}

/// Keeps the path and query a guest's WebSocket asked for, and answers it.
struct Asked<'a>(&'a mut String);

impl Callback for Asked<'_> {
    fn on_request(self, request: &Request, response: Response) -> Result<Response, ErrorResponse> {
        *self.0 = request.uri().to_string();
        Ok(response)
    }
}

/// Where [`OwnHost::drop_at`] drops a connection of the guest, all before the host answered.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DropAt {
    /// The TCP connection is accepted and dropped before its WebSocket opened, so the guest's
    /// dial fails.
    Upgrade,
    /// Message 1 is read, and the socket is dropped.
    Hello,
    /// Message 2 is sent and message 3 read, and the socket is dropped before any answer.
    Handshake,
}

/// A connection the own host let in.
struct Admitted {
    socket: Socket,
    channel: Channel,
    /// The frames sent and the frames the guest said it is done with, by a host's own rules.
    frames: InFlight,
}

impl OwnHost {
    async fn bind() -> Self {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind");
        let link = GuestLink::mint().expect("random source");
        Self { listener, link }
    }

    /// A host whose connections take at most `window` bytes it has not read, so that a guest's
    /// sends stop soon after it stops reading.
    fn bind_with_window(window: u32) -> Self {
        let socket = TcpSocket::new_v4().expect("a socket");
        socket.set_recv_buffer_size(window).expect("a window");
        socket
            .bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .expect("bind");
        let listener = socket.listen(1).expect("listen");
        let link = GuestLink::mint().expect("random source");
        Self { listener, link }
    }

    fn link_text(&self) -> String {
        let port = self.listener.local_addr().expect("address").port();
        let (id, fragment) = (self.link.id().text(), self.link.fragment());
        format!("http://127.0.0.1:{port}/g/{id}#{}", fragment.as_str())
    }

    /// The guest's TCP connection, before its WebSocket upgrade.
    async fn accept_tcp(&self) -> TcpStream {
        let (stream, _) = tokio::time::timeout(WAIT, self.listener.accept())
            .await
            .expect("the guest dialled in time")
            .expect("accept");
        stream
    }

    /// The guest's WebSocket, and the path and query it asked for.
    async fn accept(&self) -> (Socket, String) {
        let stream = self.accept_tcp().await;
        let mut asked = String::new();
        let socket = tokio_tungstenite::accept_hdr_async(stream, Asked(&mut asked))
            .await
            .expect("a WebSocket");
        (socket, asked)
    }

    /// The guest's message 1 read, answered with message 2 and message 3 read, as a host
    /// holding the link does: the channel the answer is sealed in.
    async fn open_channel(&self, socket: &mut Socket) -> Channel {
        let hello = Hello::read(&binary(socket).await).expect("message 1");
        let now = Now {
            mono: Instant::now(),
            wall: SystemTime::now(),
        };
        let deadline = Deadline::new(
            now.mono + Duration::from_secs(60),
            now.wall + Duration::from_secs(60),
        );
        let live = LiveLink::new(Psk::of(&self.link), Control::Input, deadline);
        let judgment = judge(Some(&live), now).expect("a held link");
        let host_hello = HostHello {
            instance: "ab".repeat(32).parse().expect("64 hex digits"),
            session: [1; 32],
        };
        let (answering, reply) = hello.answer(&judgment, &host_hello).expect("message 2");
        send(socket, reply).await;
        let (channel, request) = answering.confirm(&binary(socket).await).expect("message 3");
        assert!(
            request.input,
            "the guest asks for the pointer as the page does"
        );
        channel
    }

    /// The guest's message 1, read and answered as a host holding the link does.
    async fn admit(&self, answer: GuestAnswer) -> Admitted {
        let (mut socket, asked) = self.accept().await;
        assert_eq!(asked, format!("/g/{}?side=guest", self.link.id().text()));
        let mut channel = self.open_channel(&mut socket).await;
        send(&mut socket, channel.seal(&answer.bytes()).expect("sealed")).await;
        Admitted {
            socket,
            channel,
            frames: InFlight::default(),
        }
    }

    /// Takes the guest's next connection and drops it at `at`, before the host answered.
    async fn drop_at(&self, at: DropAt) {
        if at == DropAt::Upgrade {
            drop(self.accept_tcp().await);
            return;
        }
        let (mut socket, _) = self.accept().await;
        if at == DropAt::Hello {
            let _ = binary(&mut socket).await;
        } else {
            let _channel = self.open_channel(&mut socket).await;
        }
    }
}

impl Admitted {
    /// A frame numbered as a host numbers them: 1 first, one more each frame.
    async fn send_jpeg(&mut self, width: u16, height: u16, jpeg: &[u8]) {
        let frame = self.frames.next().expect("a number left");
        for message in encode_jpeg(width, height, frame, jpeg).expect("framed") {
            let sealed = self.channel.seal(&message).expect("sealed");
            send(&mut self.socket, sealed).await;
        }
        self.frames.sent();
    }

    /// An H.264 frame numbered in the same sequence, a key frame or not. Its bytes are no
    /// stream, only a NAL header and the frame's number: nothing in the core reads them, and a
    /// stand-in presenter is to be given them as they are.
    async fn send_video(&mut self, width: u16, height: u16, key: bool) -> SentVideo {
        self.send_video_in(VideoCodec::H264, width, height, key)
            .await
    }

    /// A video frame in `codec`, numbered and made as [`Self::send_video`]'s.
    async fn send_video_in(
        &mut self,
        codec: VideoCodec,
        width: u16,
        height: u16,
        key: bool,
    ) -> SentVideo {
        let number = self.frames.next().expect("a number left");
        let nal = if key { 0x65 } else { 0x41 };
        let annex_b = [&[0, 0, 0, 1, nal][..], &number.to_be_bytes()].concat();
        let framed = encode_video(width, height, number, key, codec, &annex_b);
        for message in framed.expect("framed") {
            let sealed = self.channel.seal(&message).expect("sealed");
            send(&mut self.socket, sealed).await;
        }
        self.frames.sent();
        let codec = match codec {
            VideoCodec::H264 => RDX_FRAME_CODEC_H264,
            VideoCodec::Hevc => RDX_FRAME_CODEC_HEVC,
            VideoCodec::Av1 => RDX_FRAME_CODEC_AV1,
        };
        SentVideo {
            number,
            key,
            codec,
            annex_b,
        }
    }

    /// A sound packet of `opus`, the `seq`th of the host's encoder, in one message.
    async fn send_sound(&mut self, seq: u32, opus: &[u8]) {
        self.send_sound_paused(seq, opus, false).await;
    }

    /// A sound packet as [`Self::send_sound`]'s, flagged PAUSE when `pause` says so.
    async fn send_sound_paused(&mut self, seq: u32, opus: &[u8], pause: bool) {
        let sound = Sound {
            seq,
            capture_us: u64::try_from(now_us()).expect("a clock past its epoch"),
            reset: false,
            pause,
            opus: opus.to_vec(),
        };
        let packet = encode_sound(&sound).expect("a sound packet");
        let sealed = self.channel.seal(&packet).expect("sealed");
        send(&mut self.socket, sealed).await;
    }

    /// The host's offer of `codecs`, sent before any frame as a host sends it.
    async fn offer(&mut self, codecs: u8) {
        let offer = encode_offer(codecs).expect("an offer");
        let sealed = self.channel.seal(&offer).expect("sealed");
        send(&mut self.socket, sealed).await;
    }

    /// The guest's next two messages, which it sends in either order.
    async fn next_two(&mut self) -> Vec<Media> {
        let first = self.next_media().await.expect("a first message");
        let second = self.next_media().await.expect("a second message");
        vec![first, second]
    }

    async fn next_non_receipt(&mut self) -> Option<Media> {
        loop {
            match self.next_media().await {
                Some(Media::ReceiveProgress(progress)) => {
                    assert!(progress.frame > 0 && progress.received > 0);
                }
                other => return other,
            }
        }
    }

    /// What the guest sends next, or None once its connection closed. A shown is taken as a
    /// host takes it, which refuses one for a frame not sent or not past the last.
    async fn next_media(&mut self) -> Option<Media> {
        loop {
            let message = tokio::time::timeout(WAIT, self.socket.next())
                .await
                .expect("the guest sent or closed in time");
            match message {
                Some(Ok(Message::Binary(sealed))) => {
                    let plain = self.channel.open(&sealed).expect("it opens");
                    let media = rdx_guest::decode(&plain).expect("it reads");
                    if let Media::Shown(frame) = media {
                        self.frames.shown(frame).expect("a shown a host takes");
                    }
                    return Some(media);
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(Message::Text(ref text)))
                    if text.as_str() == r#"{"v":1,"t":"carrier?"}"# =>
                {
                    continue
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return None,
                Some(Ok(other)) => panic!("the guest sent {other:?}"),
            }
        }
    }

    /// The guest's next pointer, or None once its connection closed.
    async fn next_pointer(&mut self) -> Option<Pointer> {
        loop {
            match self.next_media().await? {
                Media::Pointer(pointer) => return Some(pointer),
                Media::Shown(_) => continue,
                other => panic!("the guest sent {other:?}"),
            }
        }
    }
}

async fn binary(socket: &mut Socket) -> Vec<u8> {
    loop {
        match tokio::time::timeout(WAIT, socket.next()).await {
            Ok(Some(Ok(Message::Binary(bytes)))) => return bytes.to_vec(),
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
            other => panic!("not a binary message: {other:?}"),
        }
    }
}

async fn send(socket: &mut Socket, bytes: Vec<u8>) {
    socket
        .send(Message::Binary(bytes.into()))
        .await
        .expect("sent");
}

#[tokio::test]
async fn an_admitted_guest_recovers_with_fresh_media_and_no_held_input_replay() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let mut first = host.admit(GuestAnswer::Accepted { input: true }).await;
    opened.connected(true).await;
    first.send_jpeg(16, 8, &jpeg_of(16, 8)).await;
    assert_eq!(opened.picture().await.width, 16);
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));
    assert_eq!(first.next_media().await, Some(Media::Shown(1)));
    let settings = QualitySettings {
        mode: QualityMode::Manual,
        max_bitrate_kbps: 750,
        ..opened.session.quality().requested
    };
    opened.session.set_quality(settings).unwrap();
    opened.session.pointer(2, 3, true);
    assert_eq!(
        first.next_pointer().await,
        Some(Pointer {
            x: 2,
            y: 3,
            down: true
        })
    );
    drop(first);

    let mut second = host.admit(GuestAnswer::Accepted { input: true }).await;
    assert_eq!(opened.next().await, Told::State(GuestState::Reconnecting));
    opened.connected(true).await;
    assert_eq!(opened.session.quality().requested, settings);
    assert_eq!(opened.session.quality().target_bitrate_kbps, None);
    second.offer(rdx_guest::OFFERS_QUALITY).await;
    assert_eq!(second.next_media().await, Some(Media::Choose(Codec::Jpeg)));
    let Some(Media::QualityRequest(request)) = second.next_media().await else {
        panic!("the recovered host receives the retained manual request");
    };
    assert!(request.settings.manual);
    assert_eq!(request.settings.max_bitrate_kbps, 750);
    second.send_jpeg(24, 12, &jpeg_of(24, 12)).await;
    assert_eq!(opened.picture().await.width, 24);
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));
    assert_eq!(second.next_media().await, Some(Media::Shown(1)));
    opened.session.pointer(4, 5, true);
    opened.session.pointer(4, 5, false);
    opened.session.pointer(6, 7, true);
    assert_eq!(
        second.next_pointer().await,
        Some(Pointer {
            x: 6,
            y: 7,
            down: true
        })
    );
    opened.session.disconnect();
    assert_eq!(
        second.next_pointer().await,
        Some(Pointer {
            x: 6,
            y: 7,
            down: false
        })
    );
    assert_eq!(second.next_media().await, None);
    opened.ended(GuestEnd::Disconnected).await;
}

#[tokio::test]
async fn guest_quality_negotiates_automatic_and_applies_coalesced_manual_overrides() {
    struct QualityShell {
        states: mpsc::UnboundedSender<GuestState>,
        quality: mpsc::UnboundedSender<QualityStatus>,
        session: Mutex<Option<std::sync::Weak<GuestSession>>>,
    }
    impl GuestEvents for QualityShell {
        fn on_guest_state(&self, state: GuestState) {
            let _ = self.states.send(state);
        }
        fn on_guest_picture(&self, _: GuestPicture) {}
        fn on_guest_quality(&self, status: QualityStatus) {
            let session = self
                .session
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|session| session.upgrade());
            if let Some(session) = session {
                let _ = session.quality();
            }
            let _ = self.quality.send(status);
        }
    }
    async fn reported(
        updates: &mut mpsc::UnboundedReceiver<QualityStatus>,
        accepts: impl Fn(QualityStatus) -> bool,
    ) -> QualityStatus {
        tokio::time::timeout(WAIT, async {
            loop {
                let status = updates.recv().await.expect("quality callback");
                if accepts(status) {
                    return status;
                }
            }
        })
        .await
        .expect("quality reported in time")
    }

    for supported in [false, true] {
        let host = OwnHost::bind().await;
        let (states, mut state_updates) = mpsc::unbounded_channel();
        let (quality, mut updates) = mpsc::unbounded_channel();
        let shell = Arc::new(QualityShell {
            states,
            quality,
            session: Mutex::new(None),
        });
        let session = GuestSession::open(host.link_text(), shell.clone()).unwrap();
        *shell.session.lock().unwrap() = Some(Arc::downgrade(&session));
        assert_eq!(session.quality().availability, QualityAvailability::Unknown);
        assert_eq!(session.quality().requested.mode, QualityMode::Auto);
        assert!(session.quality().requested.reduce_audio);
        assert_eq!(session.quality().target_bitrate_kbps, None);
        let mut connected = host.admit(GuestAnswer::Accepted { input: true }).await;
        assert_eq!(state_updates.recv().await, Some(GuestState::Connecting));
        assert_eq!(
            state_updates.recv().await,
            Some(GuestState::Connected { input: true })
        );
        session.pointer(2, 3, false);
        assert!(
            matches!(connected.next_media().await, Some(Media::Pointer(_))),
            "no quality request before offer"
        );
        connected
            .offer(
                Codec::H264.bit()
                    | if supported {
                        rdx_guest::OFFERS_QUALITY
                    } else {
                        0
                    },
            )
            .await;
        assert_eq!(
            connected.next_media().await,
            Some(Media::Choose(Codec::Jpeg))
        );
        if supported {
            let Some(Media::QualityRequest(automatic)) = connected.next_media().await else {
                panic!("automatic request");
            };
            assert!(!automatic.settings.manual);
            assert!(automatic.settings.reduce_audio);
            assert!(session.quality().pending);
            let invalid = QualitySettings {
                max_fps: 1,
                ..session.quality().requested
            };
            assert_eq!(session.set_quality(invalid), Err(QualityError::Invalid));
            let mut settings =
                QualitySettings::preset(rdx_viewer_core::facade::QualityPreset::LowBandwidth);
            session.set_quality(settings).unwrap();
            settings.max_fps = 60;
            session.set_quality(settings).unwrap();
            settings.max_fps = 30;
            session.set_quality(settings).unwrap();
            let Some(Media::QualityRequest(manual)) = connected.next_media().await else {
                panic!("manual request");
            };
            assert_eq!(manual.settings, settings.shared());
            assert_ne!(manual.serial, automatic.serial);
            let applied = rdx_guest::QualityState {
                serial: automatic.serial,
                native_width: 3840,
                native_height: 2160,
                width: 1920,
                height: 1080,
                fps: 30,
                bitrate_kbps: 4000,
                audio: rdx_guest::QualityAudio::Unavailable,
            };
            for serial in [automatic.serial, manual.serial] {
                let state = rdx_guest::QualityState { serial, ..applied };
                let bytes = rdx_guest::encode_quality_state(state).unwrap();
                let sealed = connected.channel.seal(&bytes).unwrap();
                send(&mut connected.socket, sealed).await;
            }
            let current = reported(&mut updates, |status| {
                status.target_bitrate_kbps == Some(4000)
            })
            .await;
            assert!(!current.pending);
            assert_eq!(current.requested, settings);
            assert_eq!(
                (current.native_width, current.native_height),
                (Some(3840), Some(2160))
            );
            assert_eq!(
                (current.capture_width, current.capture_height),
                (Some(1920), Some(1080))
            );
            assert_eq!(current.fps_cap, Some(30));
            assert_eq!(current.sound_point, None);
            assert_eq!(current.max_qp, None);
            assert_eq!(current.condition, None);
            assert_eq!(current.last_reason, None);
            assert_eq!(current.ceiling_kbps, None);
            let changed = rdx_guest::QualityState {
                serial: manual.serial,
                fps: 15,
                bitrate_kbps: 2000,
                ..applied
            };
            let sealed = connected
                .channel
                .seal(&rdx_guest::encode_quality_state(changed).unwrap())
                .unwrap();
            send(&mut connected.socket, sealed).await;
            let changed = reported(&mut updates, |status| {
                status.target_bitrate_kbps == Some(2000)
            })
            .await;
            assert_eq!(changed.fps_cap, Some(15));
            assert_eq!(changed.requested, settings);
            assert!(!changed.pending);
        } else {
            let current = reported(&mut updates, |status| {
                status.availability == QualityAvailability::HostUnsupported
            })
            .await;
            assert!(!current.pending);
            session
                .set_quality(QualitySettings::preset(
                    rdx_viewer_core::facade::QualityPreset::LowBandwidth,
                ))
                .unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(350), connected.next_media())
                    .await
                    .is_err()
            );
        }
        let requested = session.quality().requested;
        session.disconnect();
        tokio::time::timeout(WAIT, async {
            while !matches!(
                state_updates.recv().await.expect("state callback"),
                GuestState::Ended { .. }
            ) {}
        })
        .await
        .expect("the session ends");
        assert_eq!(session.quality().availability, QualityAvailability::Unknown);
        let ended = reported(&mut updates, |status| {
            status.availability == QualityAvailability::Unknown
        })
        .await;
        assert_eq!(ended.requested, requested);
        assert_eq!((ended.native_width, ended.native_height), (None, None));
        assert_eq!((ended.capture_width, ended.capture_height), (None, None));
        assert_eq!(ended.fps_cap, None);
        assert_eq!(ended.target_bitrate_kbps, None);
        assert!(!ended.pending);
        assert_eq!(
            session.set_quality(ended.requested),
            Err(QualityError::Unavailable)
        );
        assert_eq!(connected.next_media().await, None);
    }
}

#[tokio::test]
async fn moves_are_coalesced_and_a_held_button_is_let_go_before_the_guest_leaves() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let mut admitted = host.admit(GuestAnswer::Accepted { input: true }).await;
    opened.connected(true).await;
    // A slow run only lengthens the time and so allows more moves: the bound never tightens.
    let spaced = Instant::now();
    for x in 0..50 {
        opened.session.pointer(x, 0, false);
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let most_spaced = spaced.elapsed().as_millis() / 16 + 3;
    let burst = Instant::now();
    for x in 0..300 {
        opened.session.pointer(x, 1, false);
    }
    opened.session.pointer(5, 5, true);
    for x in 0..300 {
        opened.session.pointer(x, 2, true);
    }
    let most_burst = burst.elapsed().as_millis() / 16 * 2 + 6;
    opened.session.disconnect();

    let mut sent = Vec::new();
    while let Some(pointer) = admitted.next_pointer().await {
        sent.push(pointer);
    }
    opened.ended(GuestEnd::Disconnected).await;
    let spaced_sent = sent.iter().filter(|pointer| pointer.y == 0).count();
    assert!(
        (1..=most_spaced as usize).contains(&spaced_sent),
        "{spaced_sent} moves for 50 over {most_spaced} intervals"
    );
    let burst_sent = sent.len() - spaced_sent;
    assert!(
        burst_sent <= most_burst as usize,
        "{burst_sent} pointers for 601 calls, at most {most_burst}"
    );
    let press = sent
        .iter()
        .position(|pointer| pointer.down)
        .expect("a press");
    assert_eq!(
        sent[press],
        Pointer {
            x: 5,
            y: 5,
            down: true
        }
    );
    assert!(sent[..press].iter().all(|pointer| pointer.y <= 1));
    let (last, held) = sent[press..].split_last().expect("a release");
    assert!(held.iter().all(|pointer| pointer.down), "{sent:?}");
    let before = held.last().expect("the press at least");
    assert_eq!(
        *last,
        Pointer {
            down: false,
            ..*before
        }
    );
}

async fn fill_guest_output(session: &GuestSession) {
    for round in 0..2 {
        for x in 0..50_000 {
            session.pointer(x, round, true);
            session.pointer(x, round, false);
        }
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
}

#[tokio::test]
async fn a_blocked_guest_writer_receives_and_preserves_control_order_after_recovery() {
    for host_closes in [true, false] {
        let host = OwnHost::bind_with_window(8 * 1024);
        let mut opened = Opened::new(host.link_text());
        let mut admitted = host.admit(GuestAnswer::Accepted { input: true }).await;
        opened.connected(true).await;
        admitted.offer(rdx_guest::OFFERS_RECEIVE_PROGRESS).await;
        let start = admitted.next_two().await;
        assert!(start.contains(&Media::Choose(Codec::Jpeg)));
        assert!(start.contains(&Media::ReceiveProgressEnabled));
        admitted.send_jpeg(16, 8, &jpeg_of(16, 8)).await;
        assert_eq!(opened.picture().await.width, 16);
        assert_eq!(opened.next().await, Told::State(GuestState::Showing));
        assert_eq!(admitted.next_non_receipt().await, Some(Media::Shown(1)));

        fill_guest_output(&opened.session).await;
        admitted
            .send_jpeg(24, 12, &jpeg_with_comments(24, 12))
            .await;
        let picture = tokio::time::timeout(Duration::from_secs(1), opened.picture()).await;
        if picture.is_err() {
            opened.session.disconnect();
            opened.ended(GuestEnd::Disconnected).await;
        }
        assert_eq!(
            picture
                .expect("incoming picture progresses while the host does not read")
                .width,
            24
        );
        if host_closes {
            admitted.socket.send(Message::Close(None)).await.unwrap();
            let state = tokio::time::timeout(Duration::from_secs(1), opened.next())
                .await
                .expect("host close is observed while outgoing input is blocked");
            assert_eq!(state, Told::State(GuestState::Reconnecting));
            let mut replacement = host.admit(GuestAnswer::Accepted { input: true }).await;
            opened.connected(true).await;
            replacement.send_jpeg(40, 20, &jpeg_of(40, 20)).await;
            assert_eq!(opened.picture().await.width, 40);
            assert_eq!(opened.next().await, Told::State(GuestState::Showing));
            assert_eq!(replacement.next_media().await, Some(Media::Shown(1)));
            let fresh = Pointer {
                x: 29,
                y: 31,
                down: false,
            };
            opened.session.pointer(fresh.x, fresh.y, fresh.down);
            assert_eq!(
                replacement.next_pointer().await,
                Some(fresh),
                "old queued clicks are discarded"
            );
            opened.session.disconnect();
            assert_eq!(replacement.next_media().await, None);
            opened.ended(GuestEnd::Disconnected).await;
            continue;
        }
        admitted.send_jpeg(32, 16, &jpeg_of(32, 16)).await;
        assert_eq!(opened.picture().await.width, 32);
        let mut expected = (0..2).flat_map(|round| {
            (0..50_000).flat_map(move |x| [true, false].map(|down| Pointer { x, y: round, down }))
        });
        let mut next = expected.next();
        let mut shown = 1;
        while next.is_some() || shown < 3 {
            match admitted.next_non_receipt().await {
                Some(Media::Shown(frame)) => {
                    assert!(
                        shown < frame && frame <= 3,
                        "cumulative acknowledgements progress from {shown} through 3, got {frame}"
                    );
                    shown = frame;
                }
                Some(Media::Pointer(pointer)) => {
                    assert_eq!(Some(pointer), next, "ordered button transitions survive");
                    next = expected.next();
                }
                other => panic!("recovering control traffic, got {other:?}"),
            }
        }
        admitted.send_jpeg(40, 20, &jpeg_of(40, 20)).await;
        assert_eq!(opened.picture().await.width, 40);
        assert_eq!(admitted.next_non_receipt().await, Some(Media::Shown(4)));
        opened.session.disconnect();
        assert_eq!(admitted.next_non_receipt().await, None);
        opened.ended(GuestEnd::Disconnected).await;
    }
}

/// A guest that leaves while a host has stopped reading it, a press on its way, ends within
/// the two seconds a goodbye has (`GOODBYE_WITHIN`), whether the host never reads again or
/// takes a little just before the two seconds are out and stops again.
#[tokio::test]
async fn a_guest_leaving_a_host_that_stopped_reading_ends_within_two_seconds() {
    const GOODBYE: Duration = Duration::from_secs(2);
    const MARGIN: Duration = Duration::from_secs(1);
    for reads_late in [false, true] {
        let host = OwnHost::bind_with_window(8 * 1024);
        let mut opened = Opened::new(host.link_text());
        let mut admitted = host.admit(GuestAnswer::Accepted { input: true }).await;
        opened.connected(true).await;
        fill_guest_output(&opened.session).await;
        let left = Instant::now();
        opened.session.disconnect();
        let host_side = async {
            if reads_late {
                tokio::time::sleep(GOODBYE - Duration::from_millis(100)).await;
                for _ in 0..1_000 {
                    admitted.socket.next().await;
                }
            }
            std::future::pending::<()>().await;
        };
        tokio::select! {
            () = opened.ended(GuestEnd::Disconnected) => {}
            () = host_side => unreachable!(),
        }
        let took = left.elapsed();
        assert!(
            took <= GOODBYE + MARGIN,
            "ended {took:?} after leaving, host reads late: {reads_late}"
        );
    }
}

/// A shell that is still drawing is given the newest picture next: the pictures that came
/// while it drew and were replaced by a newer one are never given, and the guest says them
/// shown with the one it was drawing. The shell holds the newest one too, so that nothing
/// later can be said shown in the same breath: a guest may say only its highest number, which
/// covers those below it.
#[tokio::test]
async fn the_newest_picture_is_given_next_and_the_ones_it_replaced_never() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    opened.gate.close();
    let mut admitted = host.admit(GuestAnswer::Accepted { input: true }).await;
    opened.connected(true).await;
    admitted.send_jpeg(9, 8, &jpeg_of(9, 8)).await;
    assert_eq!(opened.picture().await.width, 9);
    for width in 10..=13 {
        admitted.send_jpeg(width, 8, &jpeg_of(width, 8)).await;
    }
    // The guest answers a ping only once it has read everything sent before it.
    admitted
        .socket
        .send(Message::Ping(Vec::new().into()))
        .await
        .expect("sent");
    loop {
        match tokio::time::timeout(WAIT, admitted.socket.next()).await {
            Ok(Some(Ok(Message::Pong(_)))) => break,
            Ok(Some(Ok(_))) => continue,
            other => panic!("no pong: {other:?}"),
        }
    }
    opened.gate.let_one_through();
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));
    assert_eq!(opened.picture().await.width, 13);
    assert_eq!(admitted.next_media().await, Some(Media::Shown(4)));
    opened.gate.open();
    assert_eq!(admitted.next_media().await, Some(Media::Shown(5)));
    opened.session.disconnect();
    opened.ended(GuestEnd::Disconnected).await;
}

/// A host keeps at most three frames its guest has not said it is done with (`WINDOW` in
/// `rdx-guest-link`'s `share.rs`) and sends the next only once the guest says so, so a guest
/// that says nothing is sent three pictures and no more. This one says each, rising, once the
/// picture was given, skipped or replaced, and the host goes on to the last.
#[tokio::test]
async fn a_host_that_keeps_three_frames_unshown_goes_on_as_the_guest_says_them_shown() {
    const WINDOW: u32 = 3;
    const FRAMES: u16 = 8;
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    let mut sent = 0;
    while sent < FRAMES {
        if admitted.frames.unshown() < WINDOW {
            let width = 9 + sent;
            admitted.send_jpeg(width, 8, &jpeg_of(width, 8)).await;
            sent += 1;
            continue;
        }
        match admitted.next_media().await {
            Some(Media::Shown(_)) => {}
            other => panic!("waited for a shown, the guest sent {other:?}"),
        }
    }
    while admitted.frames.unshown() > 0 {
        match admitted.next_media().await {
            Some(Media::Shown(_)) => {}
            other => panic!("waited for a shown, the guest sent {other:?}"),
        }
    }
    let last = 9 + FRAMES - 1;
    loop {
        match opened.next().await {
            Told::Picture(picture) if picture.width == last => break,
            Told::Picture(_) | Told::State(GuestState::Showing) => continue,
            other => panic!("told {other:?}"),
        }
    }
    opened.session.disconnect();
    opened.ended(GuestEnd::Disconnected).await;
}

/// A picture that fails to decode is skipped, as the page skips one the browser cannot
/// decode, and said shown all the same, so a host waiting on it goes on.
#[tokio::test]
async fn a_picture_that_does_not_decode_is_skipped_and_said_shown() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    admitted.send_jpeg(16, 8, &undecodable_jpeg_of(16, 8)).await;
    assert_eq!(admitted.next_media().await, Some(Media::Shown(1)));
    admitted.send_jpeg(17, 8, &jpeg_of(17, 8)).await;
    assert_eq!(opened.picture().await.width, 17);
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));
    assert_eq!(admitted.next_media().await, Some(Media::Shown(2)));
    opened.session.disconnect();
    opened.ended(GuestEnd::Disconnected).await;
}

/// A guest chooses H.264 only from a host that offered it and with a presenter that says it
/// decodes H.264; otherwise it chooses JPEG, as the page does in a browser that cannot decode
/// H.264, or chooses nothing where nothing was offered, and is drawn in JPEG. A video frame to a
/// guest that never chose H.264 ends the session as damaged, as the page reads one it did not
/// choose, and nothing reaches a presenter.
#[tokio::test]
async fn a_guest_that_cannot_present_h264_stays_on_jpeg_and_is_damaged_by_a_video_frame() {
    for (name, decoders, offer, choice) in [
        ("no presenter", None, true, Some(Codec::Jpeg)),
        ("a presenter of no H.264", Some(0), true, Some(Codec::Jpeg)),
        ("no offer", Some(H264), false, None),
    ] {
        let host = OwnHost::bind().await;
        let mut opened = Opened::new(host.link_text());
        let mut presenter = decoders.map(|decoders| StandIn::attach(&opened.session, decoders));
        let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
        opened.connected(false).await;
        if offer {
            admitted.offer(Codec::H264.bit()).await;
        }
        if let Some(codec) = choice {
            let chosen = admitted.next_media().await;
            assert_eq!(chosen, Some(Media::Choose(codec)), "{name}");
        }
        admitted.send_jpeg(16, 8, &jpeg_of(16, 8)).await;
        assert_eq!(opened.picture().await.width, 16, "{name}");
        assert_eq!(opened.next().await, Told::State(GuestState::Showing));
        assert_eq!(admitted.next_media().await, Some(Media::Shown(1)), "{name}");
        admitted.send_video(16, 8, true).await;
        opened.ended(GuestEnd::Damaged).await;
        if let Some(presenter) = presenter.as_mut() {
            assert_eq!(presenter.calls.try_recv().ok(), None, "{name}");
        }
    }
}

/// A guest whose presenter decodes H.264 chooses it when its host offers it, and each video
/// frame reaches that presenter through the C frame interface with its number, its key flag
/// and its bytes, the attempt begun before the first. A frame is said shown once the presenter
/// presented it or a later one, or decoded a later one, and never while it may still be shown;
/// the first frame presented is the session's first picture.
#[tokio::test]
async fn a_guest_that_presents_h264_chooses_it_and_says_frames_shown_once_presented() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let mut presenter = StandIn::attach(&opened.session, H264);
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    admitted.offer(Codec::H264.bit()).await;
    assert_eq!(
        admitted.next_media().await,
        Some(Media::Choose(Codec::H264))
    );
    let key = admitted.send_video(16, 8, true).await;
    let delta = admitted.send_video(16, 8, false).await;
    assert_eq!(presenter.next().await, SinkCall::Began);
    assert_eq!(presenter.next().await, key.at_the_presenter());
    assert_eq!(presenter.next().await, delta.at_the_presenter());
    presenter.decoded(delta.number, false);
    assert_eq!(
        admitted.next_media().await,
        Some(Media::Shown(delta.number))
    );
    presenter.presented(delta.number);
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));
    opened.session.disconnect();
    opened.ended(GuestEnd::Disconnected).await;
}

/// A host sends JPEG at any time, also to a guest that chose H.264 (before it read the choice,
/// or once its encoder gave up). The picture is given to the shell and the presenter's attempt
/// ends, so that its layer does not cover the picture; video after it starts over at a key
/// frame, which the guest asks for with a choice of H.264, and a frame before that key frame is
/// never given to the presenter and is said shown.
#[tokio::test]
async fn jpeg_to_a_guest_on_h264_is_drawn_and_the_video_after_it_starts_at_a_key_frame() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let mut presenter = StandIn::attach(&opened.session, H264);
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    admitted.offer(Codec::H264.bit()).await;
    assert_eq!(
        admitted.next_media().await,
        Some(Media::Choose(Codec::H264))
    );
    let first = admitted.send_video(16, 8, true).await;
    assert_eq!(presenter.next().await, SinkCall::Began);
    assert_eq!(presenter.next().await, first.at_the_presenter());
    presenter.presented(first.number);
    assert_eq!(admitted.next_media().await, Some(Media::Shown(1)));
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));

    admitted.send_jpeg(18, 8, &jpeg_of(18, 8)).await;
    assert_eq!(presenter.next().await, SinkCall::Ended);
    assert_eq!(opened.picture().await.width, 18);
    assert_eq!(
        admitted.next_media().await,
        Some(Media::Choose(Codec::H264))
    );
    assert_eq!(admitted.next_media().await, Some(Media::Shown(2)));
    admitted.send_video(16, 8, false).await;
    assert_eq!(admitted.next_media().await, Some(Media::Shown(3)));
    let key = admitted.send_video(16, 8, true).await;
    assert_eq!(presenter.next().await, SinkCall::Began);
    assert_eq!(presenter.next().await, key.at_the_presenter());
    presenter.presented(key.number);
    assert_eq!(admitted.next_media().await, Some(Media::Shown(4)));
    opened.session.disconnect();
    opened.ended(GuestEnd::Disconnected).await;
}

/// A presenter that fails (a decode error, a stream it asks a key frame for, a decode that
/// stalls) is done with every frame it held, which are said shown, and the guest chooses H.264
/// again for a key frame, dropping the frames before it, as the page does; that key frame
/// begins a new attempt, which starts the presenter's own watch over its decodes again. The
/// third failure in a session chooses JPEG instead: the presenter's attempt ends, video still
/// on its way is said shown without reaching the presenter, and JPEG is drawn.
#[tokio::test]
async fn a_presenter_that_fails_is_sent_a_key_frame_and_its_third_failure_chooses_jpeg() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let mut presenter = StandIn::attach(&opened.session, H264);
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    admitted.offer(Codec::H264.bit()).await;
    assert_eq!(
        admitted.next_media().await,
        Some(Media::Choose(Codec::H264))
    );
    let first = admitted.send_video(16, 8, true).await;
    assert_eq!(presenter.next().await, SinkCall::Began);
    assert_eq!(presenter.next().await, first.at_the_presenter());
    presenter.decode_failed(first.number);
    let answer = admitted.next_two().await;
    assert!(answer.contains(&Media::Choose(Codec::H264)), "{answer:?}");
    assert!(answer.contains(&Media::Shown(1)), "{answer:?}");

    admitted.send_video(16, 8, false).await;
    assert_eq!(admitted.next_media().await, Some(Media::Shown(2)));
    let second = admitted.send_video(16, 8, true).await;
    assert_eq!(presenter.next().await, SinkCall::Ended);
    assert_eq!(presenter.next().await, SinkCall::Began);
    assert_eq!(presenter.next().await, second.at_the_presenter());
    presenter.request_key_frame(second.number);
    let answer = admitted.next_two().await;
    assert!(answer.contains(&Media::Choose(Codec::H264)), "{answer:?}");
    assert!(answer.contains(&Media::Shown(3)), "{answer:?}");

    let third = admitted.send_video(16, 8, true).await;
    assert_eq!(presenter.next().await, SinkCall::Ended);
    assert_eq!(presenter.next().await, SinkCall::Began);
    assert_eq!(presenter.next().await, third.at_the_presenter());
    presenter.decode_stalled();
    let answer = admitted.next_two().await;
    assert!(answer.contains(&Media::Choose(Codec::Jpeg)), "{answer:?}");
    assert!(answer.contains(&Media::Shown(4)), "{answer:?}");
    assert_eq!(presenter.next().await, SinkCall::Ended);

    admitted.send_video(16, 8, true).await;
    assert_eq!(admitted.next_media().await, Some(Media::Shown(5)));
    admitted.send_jpeg(16, 8, &jpeg_of(16, 8)).await;
    assert_eq!(opened.picture().await.width, 16);
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));
    assert_eq!(admitted.next_media().await, Some(Media::Shown(6)));
    opened.session.disconnect();
    opened.ended(GuestEnd::Disconnected).await;
    assert_eq!(presenter.calls.try_recv().ok(), None);
}

#[tokio::test]
async fn a_presenter_that_goes_quiet_is_given_up_on_after_the_pages_wait() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let mut presenter = StandIn::attach(&opened.session, H264);
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    admitted.offer(Codec::H264.bit()).await;
    assert_eq!(
        admitted.next_media().await,
        Some(Media::Choose(Codec::H264))
    );
    let first = admitted.send_video(16, 8, true).await;
    assert_eq!(presenter.next().await, SinkCall::Began);
    assert_eq!(presenter.next().await, first.at_the_presenter());
    let answer = admitted.next_two().await;
    assert!(answer.contains(&Media::Choose(Codec::H264)), "{answer:?}");
    assert!(answer.contains(&Media::Shown(first.number)), "{answer:?}");

    assert!(
        tokio::time::timeout(Duration::from_millis(2200), admitted.next_media())
            .await
            .is_err(),
        "waiting for network bytes cannot consume another codec failure"
    );
    admitted.send_video(16, 8, false).await;
    assert_eq!(admitted.next_media().await, Some(Media::Shown(2)));
    admitted.send_video(16, 8, true).await;
    assert_eq!(presenter.next().await, SinkCall::Ended);
    assert_eq!(presenter.next().await, SinkCall::Began);
    let SinkCall::Frame { .. } = presenter.next().await else {
        panic!("replacement key reaches same codec");
    };
    opened.session.disconnect();
    opened.ended(GuestEnd::Disconnected).await;
}

/// A failure the presenter reports of a frame it is already done with asks for nothing: the
/// frames after it still go to the presenter, and the host is told no new choice.
#[tokio::test]
async fn a_failure_reported_of_a_frame_no_longer_held_is_ignored() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let mut presenter = StandIn::attach(&opened.session, H264);
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    admitted.offer(Codec::H264.bit()).await;
    assert_eq!(
        admitted.next_media().await,
        Some(Media::Choose(Codec::H264))
    );
    let key = admitted.send_video(16, 8, true).await;
    assert_eq!(presenter.next().await, SinkCall::Began);
    assert_eq!(presenter.next().await, key.at_the_presenter());
    presenter.presented(key.number);
    assert_eq!(admitted.next_media().await, Some(Media::Shown(key.number)));
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));
    presenter.decode_failed(key.number);
    presenter.request_key_frame(key.number);
    let delta = admitted.send_video(16, 8, false).await;
    assert_eq!(presenter.next().await, delta.at_the_presenter());
    presenter.presented(delta.number);
    assert_eq!(
        admitted.next_media().await,
        Some(Media::Shown(delta.number))
    );
    opened.session.disconnect();
    opened.ended(GuestEnd::Disconnected).await;
}

/// A JPEG picture is drawn unless a newer picture was drawn, as the page's ledger says: one
/// older than a video frame only given to the presenter is drawn, and one older than a video
/// frame the presenter presented is not.
#[tokio::test]
async fn a_jpeg_picture_older_than_a_presented_video_frame_is_not_drawn() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let mut presenter = StandIn::attach(&opened.session, H264);
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    admitted.offer(Codec::H264.bit()).await;
    assert_eq!(
        admitted.next_media().await,
        Some(Media::Choose(Codec::H264))
    );
    opened.gate.close();
    admitted.send_jpeg(16, 8, &jpeg_of(16, 8)).await;
    assert_eq!(opened.picture().await.width, 16);
    admitted.send_jpeg(18, 8, &jpeg_of(18, 8)).await;
    let given = admitted.send_video(16, 8, true).await;
    assert_eq!(presenter.next().await, SinkCall::Began);
    assert_eq!(presenter.next().await, given.at_the_presenter());
    opened.gate.let_one_through();
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));
    assert_eq!(opened.picture().await.width, 18);

    admitted.send_jpeg(20, 8, &jpeg_of(20, 8)).await;
    assert_eq!(presenter.next().await, SinkCall::Ended);
    let presented = admitted.send_video(16, 8, true).await;
    assert_eq!(presenter.next().await, SinkCall::Began);
    assert_eq!(presenter.next().await, presented.at_the_presenter());
    presenter.presented(presented.number);
    opened.gate.open();
    // Every frame is done once the older picture was passed over.
    loop {
        if admitted.next_media().await == Some(Media::Shown(presented.number)) {
            break;
        }
    }
    opened.session.disconnect();
    opened.ended(GuestEnd::Disconnected).await;
}

/// A host keeps at most three frames its guest has not said it is done with, so one that sends
/// far more is damaged: the guest holds no more than 16 frames waiting for its presenter.
#[tokio::test]
async fn a_host_far_past_its_window_of_unshown_frames_is_damaged() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let _presenter = StandIn::attach(&opened.session, H264);
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    admitted.offer(Codec::H264.bit()).await;
    assert_eq!(
        admitted.next_media().await,
        Some(Media::Choose(Codec::H264))
    );
    for _ in 0..17 {
        admitted.send_video(16, 8, true).await;
    }
    opened.ended(GuestEnd::Damaged).await;
}

/// The offers of a host that encodes both video codecs, and of one that encodes one.
const BOTH: u8 = Codec::H264.bit() | Codec::Hevc.bit();
const H264_ONLY: u8 = Codec::H264.bit();
const HEVC_ONLY: u8 = Codec::Hevc.bit();

/// A guest chooses as a Direct session's host does (`rdx_guest::choose_codec`): HEVC, then
/// H.264, then JPEG, of what its host offered and its presenter says it decodes.
#[tokio::test]
async fn a_guest_chooses_hevc_then_h264_then_jpeg_of_what_its_host_offers_and_its_presenter_decodes(
) {
    for attach_late in [false, true] {
        for (name, offer, decoders, choice) in [
            ("both on both sides", BOTH, H264 | HEVC, Codec::Hevc),
            ("no HEVC decoder", BOTH, H264, Codec::H264),
            ("no HEVC offered", H264_ONLY, H264 | HEVC, Codec::H264),
            ("HEVC decoder alone", BOTH, HEVC, Codec::Hevc),
            ("nothing in common", HEVC_ONLY, H264, Codec::Jpeg),
        ] {
            let host = OwnHost::bind().await;
            let mut opened = Opened::new(host.link_text());
            let mut presenter = (!attach_late).then(|| StandIn::attach(&opened.session, decoders));
            let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
            opened.connected(false).await;
            admitted.offer(offer).await;
            if attach_late {
                assert_eq!(
                    admitted.next_media().await,
                    Some(Media::Choose(Codec::Jpeg))
                );
                presenter = Some(StandIn::attach(&opened.session, decoders));
            }
            let chosen = admitted.next_media().await;
            assert_eq!(
                chosen,
                Some(Media::Choose(choice)),
                "{name}, late attachment: {attach_late}"
            );
            opened.session.disconnect();
            opened.ended(GuestEnd::Disconnected).await;
            drop(presenter);
        }
    }
}

#[tokio::test]
async fn a_late_presenter_receives_video_and_reattachment_preserves_failure_limits() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    admitted.offer(H264_ONLY).await;
    assert_eq!(
        admitted.next_media().await,
        Some(Media::Choose(Codec::Jpeg))
    );
    let mut presenter = StandIn::attach(&opened.session, H264 | HEVC);
    assert_eq!(
        admitted.next_media().await,
        Some(Media::Choose(Codec::H264))
    );

    let held = admitted.send_video(16, 8, true).await;
    assert_eq!(presenter.next().await, SinkCall::Began);
    assert_eq!(presenter.next().await, held.at_the_presenter());
    drop(presenter);
    assert_eq!(admitted.next_media().await, Some(Media::Shown(held.number)));
    presenter = StandIn::attach(&opened.session, H264);
    assert_eq!(
        admitted.next_media().await,
        Some(Media::Choose(Codec::H264))
    );

    for (attempt, choice) in [Codec::H264, Codec::H264, Codec::Jpeg]
        .into_iter()
        .enumerate()
    {
        let key = admitted.send_video(16, 8, true).await;
        assert_eq!(presenter.next().await, SinkCall::Began);
        assert_eq!(presenter.next().await, key.at_the_presenter());
        presenter.decode_failed(key.number);
        let answer = admitted.next_two().await;
        assert!(answer.contains(&Media::Choose(choice)), "{answer:?}");
        assert!(answer.contains(&Media::Shown(key.number)), "{answer:?}");
        if attempt == 2 {
            assert_eq!(presenter.next().await, SinkCall::Ended);
        }
        drop(presenter);
        presenter = StandIn::attach(&opened.session, H264 | HEVC);
        assert_eq!(admitted.next_media().await, Some(Media::Choose(choice)));
    }
    admitted.send_jpeg(16, 8, &jpeg_of(16, 8)).await;
    assert_eq!(opened.picture().await.width, 16);
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));
    opened.session.disconnect();
    opened.ended(GuestEnd::Disconnected).await;
    assert_eq!(presenter.calls.try_recv().ok(), None);
}

/// A guest on HEVC gives its presenter each HEVC frame tagged HEVC through the C frame
/// interface, the attempt begun before the first, and says each shown once presented, as it
/// does H.264's.
#[tokio::test]
async fn a_guest_on_hevc_gives_its_presenter_frames_tagged_hevc() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let mut presenter = StandIn::attach(&opened.session, H264 | HEVC);
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    admitted.offer(BOTH).await;
    assert_eq!(
        admitted.next_media().await,
        Some(Media::Choose(Codec::Hevc))
    );
    let key = admitted.send_video_in(VideoCodec::Hevc, 16, 8, true).await;
    let delta = admitted.send_video_in(VideoCodec::Hevc, 16, 8, false).await;
    assert_eq!(presenter.next().await, SinkCall::Began);
    assert_eq!(presenter.next().await, key.at_the_presenter());
    assert_eq!(presenter.next().await, delta.at_the_presenter());
    presenter.presented(delta.number);
    while admitted.next_media().await != Some(Media::Shown(delta.number)) {}
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));
    opened.session.disconnect();
    opened.ended(GuestEnd::Disconnected).await;
}

/// A presenter that fails three times in HEVC is given H.264 next, where the host offered it and
/// the presenter decodes it, and three failures in H.264 give JPEG, as the page goes from codec
/// to codec: each failure asks for a key frame in the codec in use, an HEVC key frame still on
/// its way once H.264 was chosen is said shown without reaching the presenter, and H.264's first
/// key frame begins a new attempt tagged H.264.
#[tokio::test]
async fn three_failures_in_hevc_choose_h264_and_three_in_h264_choose_jpeg() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let mut presenter = StandIn::attach(&opened.session, H264 | HEVC);
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    admitted.offer(BOTH).await;
    assert_eq!(
        admitted.next_media().await,
        Some(Media::Choose(Codec::Hevc))
    );
    let mut is_first = true;
    for (codec, asks) in [
        (VideoCodec::Hevc, [Codec::Hevc, Codec::Hevc, Codec::H264]),
        (VideoCodec::H264, [Codec::H264, Codec::H264, Codec::Jpeg]),
    ] {
        for asked in asks {
            let key = admitted.send_video_in(codec, 16, 8, true).await;
            if !std::mem::take(&mut is_first) {
                assert_eq!(presenter.next().await, SinkCall::Ended);
            }
            assert_eq!(presenter.next().await, SinkCall::Began);
            assert_eq!(presenter.next().await, key.at_the_presenter());
            presenter.decode_failed(key.number);
            let answer = admitted.next_two().await;
            assert!(answer.contains(&Media::Choose(asked)), "{answer:?}");
            assert!(answer.contains(&Media::Shown(key.number)), "{answer:?}");
        }
        if codec == VideoCodec::Hevc {
            // A key frame the host was asked for before it read the choice of H.264.
            let late = admitted.send_video_in(VideoCodec::Hevc, 16, 8, true).await;
            assert_eq!(admitted.next_media().await, Some(Media::Shown(late.number)));
        }
    }
    assert_eq!(presenter.next().await, SinkCall::Ended);
    admitted.send_jpeg(16, 8, &jpeg_of(16, 8)).await;
    assert_eq!(opened.picture().await.width, 16);
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));
    opened.session.disconnect();
    opened.ended(GuestEnd::Disconnected).await;
    assert_eq!(presenter.calls.try_recv().ok(), None);
}

/// A presenter that decodes HEVC alone has nothing to fall back to in video: three failures in
/// HEVC choose JPEG, and the attempt ends.
#[tokio::test]
async fn three_failures_of_a_presenter_of_hevc_alone_choose_jpeg() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let mut presenter = StandIn::attach(&opened.session, HEVC);
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    admitted.offer(BOTH).await;
    assert_eq!(
        admitted.next_media().await,
        Some(Media::Choose(Codec::Hevc))
    );
    for (attempt, asked) in [Codec::Hevc, Codec::Hevc, Codec::Jpeg]
        .into_iter()
        .enumerate()
    {
        let key = admitted.send_video_in(VideoCodec::Hevc, 16, 8, true).await;
        if attempt > 0 {
            assert_eq!(presenter.next().await, SinkCall::Ended);
        }
        assert_eq!(presenter.next().await, SinkCall::Began);
        assert_eq!(presenter.next().await, key.at_the_presenter());
        presenter.decode_failed(key.number);
        let answer = admitted.next_two().await;
        assert!(answer.contains(&Media::Choose(asked)), "{answer:?}");
        assert!(answer.contains(&Media::Shown(key.number)), "{answer:?}");
    }
    assert_eq!(presenter.next().await, SinkCall::Ended);
    opened.session.disconnect();
    opened.ended(GuestEnd::Disconnected).await;
}

/// A JPEG picture to a guest on HEVC ends the presenter's attempt, is drawn, and asks for a key
/// frame with a choice of HEVC, the codec in use, which then begins the next attempt.
#[tokio::test]
async fn jpeg_to_a_guest_on_hevc_asks_for_an_hevc_key_frame() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let mut presenter = StandIn::attach(&opened.session, H264 | HEVC);
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    admitted.offer(BOTH).await;
    assert_eq!(
        admitted.next_media().await,
        Some(Media::Choose(Codec::Hevc))
    );
    let first = admitted.send_video_in(VideoCodec::Hevc, 16, 8, true).await;
    assert_eq!(presenter.next().await, SinkCall::Began);
    assert_eq!(presenter.next().await, first.at_the_presenter());
    presenter.presented(first.number);
    assert_eq!(
        admitted.next_media().await,
        Some(Media::Shown(first.number))
    );
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));

    admitted.send_jpeg(18, 8, &jpeg_of(18, 8)).await;
    assert_eq!(presenter.next().await, SinkCall::Ended);
    assert_eq!(opened.picture().await.width, 18);
    assert_eq!(
        admitted.next_media().await,
        Some(Media::Choose(Codec::Hevc))
    );
    assert_eq!(admitted.next_media().await, Some(Media::Shown(2)));
    let key = admitted.send_video_in(VideoCodec::Hevc, 16, 8, true).await;
    assert_eq!(presenter.next().await, SinkCall::Began);
    assert_eq!(presenter.next().await, key.at_the_presenter());
    opened.session.disconnect();
    opened.ended(GuestEnd::Disconnected).await;
}

/// Whether the shell is to play sound, as a test asks it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SoundAsked {
    BeforeTheOffer,
    AfterTheOffer,
    Never,
}

/// A guest whose shell plays sound says once that it listens (tag 12, at most once a session)
/// when its host offers sound: whether the shell said so before the offer or after it, and
/// however often. A guest whose shell plays none, or whose host offers none, never listens, so
/// its host sends no sound.
#[tokio::test]
async fn a_guest_listens_once_when_its_host_offers_sound_and_its_shell_plays_it() {
    let sound_and_h264 = OFFERS_SOUND | Codec::H264.bit();
    for (name, asked, offer, listens) in [
        (
            "asked before the offer",
            SoundAsked::BeforeTheOffer,
            sound_and_h264,
            1,
        ),
        (
            "asked after the offer",
            SoundAsked::AfterTheOffer,
            sound_and_h264,
            1,
        ),
        ("never asked", SoundAsked::Never, sound_and_h264, 0),
        (
            "no sound offered",
            SoundAsked::BeforeTheOffer,
            Codec::H264.bit(),
            0,
        ),
    ] {
        let host = OwnHost::bind().await;
        let opened = Opened::new(host.link_text());
        let (speaker, _states) = mpsc::unbounded_channel();
        let ask = || {
            for _ in 0..2 {
                opened.session.listen(Arc::new(Speaker(speaker.clone())));
            }
        };
        if asked == SoundAsked::BeforeTheOffer {
            ask();
        }
        let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
        admitted.offer(offer).await;
        let mut said = vec![admitted.next_media().await.expect("a choice")];
        assert_eq!(said[0], Media::Choose(Codec::Jpeg), "{name}");
        if asked == SoundAsked::AfterTheOffer {
            ask();
        }
        admitted.send_jpeg(16, 8, &jpeg_of(16, 8)).await;
        while said.last() != Some(&Media::Shown(1)) {
            said.push(admitted.next_media().await.expect("the guest goes on"));
        }
        opened.session.disconnect();
        while let Some(media) = admitted.next_media().await {
            said.push(media);
        }
        let listened = said.iter().filter(|media| **media == Media::Listen).count();
        assert_eq!(listened, listens, "{name}: {said:?}");
    }
}

/// One 10 ms block of a 440 Hz tone, the `index`th, as interleaved stereo PCM16.
fn tone(index: usize) -> [i16; rdx_direct_audio::FRAME_SAMPLES] {
    let mut block = [0; rdx_direct_audio::FRAME_SAMPLES];
    for (at, pair) in block.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let t = (index * rdx_direct_audio::FRAME_LEN + at) as f32 / 48_000.0;
        let sample = ((t * 440.0 * std::f32::consts::TAU).sin() * 8_000.0) as i16;
        *pair = [sample, sample];
    }
    block
}

/// Renders 10 ms from the audio port `port` at the core's clock, as the shell's device does.
fn render(port: u64) -> Vec<f32> {
    let mut out = vec![0.0_f32; rdx_direct_audio::FRAME_SAMPLES];
    let frames = rdx_direct_audio::FRAME_LEN as u32;
    let session = port as usize as *mut RdxViewerSession;
    // SAFETY: a port of the session's that is released only after the last render, and a
    // buffer of `frames` pairs.
    let rendered = unsafe { rdx_viewer_audio_render(session, out.as_mut_ptr(), frames, now_us()) };
    assert_eq!(rendered, frames);
    out
}

fn release_audio_port(port: u64) -> i32 {
    rdx_viewer_session_release_audio_port(port as usize as *mut RdxViewerSession)
}

/// The host's Opus packets reach the shell's output through the guest's audio port, in the
/// Direct audio buffer an owner's session plays through: the shell is told the sound has no
/// output until it starts one, then that it is idle, and once packets come that it plays, and
/// the port's render then plays the host's sound. An output the shell started before the host
/// offered sound is played from as soon as the guest listens. The sound is unavailable again
/// before the session's end is told. The buffer plays on the device's timeline and the core's
/// own clock, so this runs at their pace.
#[tokio::test]
async fn a_guests_sound_reaches_the_shells_output_through_its_audio_port() {
    for is_started_first in [false, true] {
        sound_reaches_the_shells_output(is_started_first).await;
    }
}

async fn sound_reaches_the_shells_output(is_started_first: bool) {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    opened.listen();
    let port = opened.session.audio_port();
    assert_ne!(port, 0, "a guest session makes an audio port");
    if is_started_first {
        opened.session.audio_output(AudioOutputState::Started);
    }
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    admitted.offer(OFFERS_SOUND).await;
    let said = admitted.next_two().await;
    assert_eq!(said, [Media::Choose(Codec::Jpeg), Media::Listen]);
    if !is_started_first {
        assert_eq!(opened.next().await, Told::Sound(AudioState::NoOutput));
        opened.session.audio_output(AudioOutputState::Started);
    }
    let idle = opened.next().await;
    assert_eq!(
        idle,
        Told::Sound(AudioState::Idle),
        "started first: {is_started_first}"
    );

    let mut encoder = rdx_direct_audio::Encoder::new().expect("an encoder");
    let host_sends = async {
        for seq in 0..=u32::MAX {
            let mut opus = [0; rdx_direct_audio::body::PRIMARY_MAX_LEN];
            let len = encoder
                .encode(&tone(seq as usize), &mut opus)
                .expect("encoded");
            admitted.send_sound(seq, &opus[..len]).await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let plays = async {
        assert_eq!(opened.next().await, Told::Sound(AudioState::Playing));
        while !render(port).iter().any(|sample| sample.abs() > 0.05) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        () = host_sends => unreachable!(),
        played = tokio::time::timeout(WAIT, plays) => played.expect("the host's sound played"),
    }
    opened.session.disconnect();
    assert_eq!(opened.next().await, Told::Sound(AudioState::Unavailable));
    opened.ended(GuestEnd::Disconnected).await;
    assert_eq!(release_audio_port(port), 0);
}

/// A packet of more Opus than the buffer's 400-byte frame, which the wire allows up to 1275, is
/// not decoded but is heard all the same: it says sound is arriving, its PAUSE says it stopped,
/// and it counts as a frame the decoder refused, so a host that sends only those fails the sound
/// as ten refused frames in a second do.
#[tokio::test]
async fn a_sound_packet_larger_than_the_buffers_frame_is_heard_and_counted_as_refused() {
    let large = vec![0x08; rdx_direct_audio::body::PRIMARY_MAX_LEN + 1];
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    opened.listen();
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    admitted.offer(OFFERS_SOUND).await;
    assert_eq!(
        admitted.next_two().await,
        [Media::Choose(Codec::Jpeg), Media::Listen]
    );
    assert_eq!(opened.next().await, Told::Sound(AudioState::NoOutput));
    let port = opened.session.audio_port();
    opened.session.audio_output(AudioOutputState::Started);
    assert_eq!(opened.next().await, Told::Sound(AudioState::Idle));

    admitted.send_sound(0, &large).await;
    assert_eq!(opened.next().await, Told::Sound(AudioState::Playing));
    admitted.send_sound_paused(1, &large, true).await;
    assert_eq!(opened.next().await, Told::Sound(AudioState::Idle));

    let mut seq = 2;
    let host_sends = async {
        loop {
            admitted.send_sound(seq, &large).await;
            seq += 1;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let failed = async {
        assert_eq!(opened.next().await, Told::Sound(AudioState::Playing));
        opened.next().await
    };
    let told = tokio::select! {
        () = host_sends => unreachable!(),
        told = tokio::time::timeout(WAIT, failed) => told.expect("the sound failed"),
    };
    let reason = AudioFailure::Decoder;
    assert_eq!(told, Told::Sound(AudioState::Failed { reason }));
    opened.session.disconnect();
    assert_eq!(opened.next().await, Told::Sound(AudioState::Unavailable));
    opened.ended(GuestEnd::Disconnected).await;
    assert_eq!(release_audio_port(port), 0);
}

/// A sound the decoder refuses stops the sound alone, as Direct audio's lane stops at ten
/// refused frames in a second: the shell is told the sound failed, and the session goes on,
/// sound still arriving, a video frame reaching the presenter and said shown once presented.
#[tokio::test]
async fn a_guests_sound_that_fails_stops_alone_and_its_video_goes_on() {
    // One Opus frame of 20 ms (configuration 1, SILK narrowband): the lane plays 10 ms frames
    // only, so its decoder refuses each.
    const REFUSED: [u8; 1] = [0x08];
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let mut presenter = StandIn::attach(&opened.session, H264);
    opened.listen();
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    admitted.offer(OFFERS_SOUND | Codec::H264.bit()).await;
    let said = admitted.next_two().await;
    assert_eq!(said, [Media::Choose(Codec::H264), Media::Listen]);
    assert_eq!(opened.next().await, Told::Sound(AudioState::NoOutput));
    let port = opened.session.audio_port();
    opened.session.audio_output(AudioOutputState::Started);
    assert_eq!(opened.next().await, Told::Sound(AudioState::Idle));

    let mut seq = 0;
    let failed = async {
        loop {
            match opened.next().await {
                Told::Sound(AudioState::Playing) => continue,
                Told::Sound(AudioState::Failed { reason }) => break reason,
                other => panic!("told {other:?}"),
            }
        }
    };
    let host_sends = async {
        loop {
            admitted.send_sound(seq, &REFUSED).await;
            seq += 1;
            render(port);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let reason = tokio::select! {
        () = host_sends => unreachable!(),
        reason = tokio::time::timeout(WAIT, failed) => reason.expect("the sound failed"),
    };
    assert_eq!(reason, AudioFailure::Decoder);

    admitted.send_sound(seq, &REFUSED).await;
    let key = admitted.send_video(16, 8, true).await;
    assert_eq!(presenter.next().await, SinkCall::Began);
    assert_eq!(presenter.next().await, key.at_the_presenter());
    presenter.presented(key.number);
    assert_eq!(admitted.next_media().await, Some(Media::Shown(key.number)));
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));
    opened.session.disconnect();
    assert_eq!(opened.next().await, Told::Sound(AudioState::Unavailable));
    opened.ended(GuestEnd::Disconnected).await;
    assert_eq!(release_audio_port(port), 0);
}

// A presenter of the tests' own behind the C frame interface, attached to a guest session's
// port as the app's shell attaches its presenter. It reports only what a test tells it to.

/// The bit of `rdx_frame_sink.decoders` that says a presenter decodes H.264.
const H264: u32 = 1 << (RDX_FRAME_CODEC_H264 - 1);

/// The bit of `rdx_frame_sink.decoders` that says a presenter decodes HEVC.
const HEVC: u32 = 1 << (RDX_FRAME_CODEC_HEVC - 1);

/// A video frame as the own host sent it.
struct SentVideo {
    number: u32,
    key: bool,
    /// Its codec as the C frame interface names it.
    codec: u32,
    annex_b: Vec<u8>,
}

impl SentVideo {
    /// The frame as a presenter is to be given it.
    fn at_the_presenter(&self) -> SinkCall {
        SinkCall::Frame {
            id: self.number,
            key: self.key,
            codec: self.codec,
            bytes: self.annex_b.clone(),
        }
    }
}

/// What the core asked of the stand-in presenter, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SinkCall {
    Began,
    Frame {
        id: u32,
        key: bool,
        codec: u32,
        bytes: Vec<u8>,
    },
    Ended,
}

struct SinkState {
    calls: mpsc::UnboundedSender<SinkCall>,
    /// Where the presenter reports, as the core handed it in `attached`.
    reports: Mutex<Option<RdxFrameReports>>,
}

/// # Safety
///
/// `sink` is the `SinkState` a [`StandIn`] attached, which lives until it is detached.
unsafe fn state_of<'a>(sink: *mut c_void) -> &'a SinkState {
    // SAFETY: by the contract above.
    unsafe { &*sink.cast_const().cast::<SinkState>() }
}

unsafe extern "C" fn sink_frame(sink: *mut c_void, frame: *const RdxFrame) {
    // SAFETY: the core's frame, valid during the call, with its bytes.
    let (frame, bytes) = unsafe {
        let frame = &*frame;
        (frame, std::slice::from_raw_parts(frame.data, frame.length))
    };
    let call = SinkCall::Frame {
        id: frame.frame_id,
        key: frame.flags & RDX_FRAME_KEY != 0,
        codec: u32::from(frame.codec),
        bytes: bytes.to_vec(),
    };
    // SAFETY: the stand-in's own sink.
    let _ = unsafe { state_of(sink) }.calls.send(call);
}

unsafe extern "C" fn sink_attached(sink: *mut c_void, reports: *const RdxFrameReports) {
    // SAFETY: the core's reports, a struct of plain values that stays valid until detach.
    let reports = unsafe { std::ptr::read(reports) };
    // SAFETY: the stand-in's own sink.
    *unsafe { state_of(sink) }.reports.lock().unwrap() = Some(reports);
}

unsafe extern "C" fn sink_began(sink: *mut c_void, _attempt: u32) {
    // SAFETY: the stand-in's own sink.
    let _ = unsafe { state_of(sink) }.calls.send(SinkCall::Began);
}

unsafe extern "C" fn sink_ended(sink: *mut c_void, _attempt: u32, _reason: u32) {
    // SAFETY: the stand-in's own sink.
    let _ = unsafe { state_of(sink) }.calls.send(SinkCall::Ended);
}

/// A presenter attached to a guest session's port that says it decodes `decoders`.
struct StandIn {
    state: Box<SinkState>,
    calls: mpsc::UnboundedReceiver<SinkCall>,
    handle: *mut RdxViewerSession,
}

impl StandIn {
    fn attach(session: &Arc<GuestSession>, decoders: u32) -> Self {
        let (sender, calls) = mpsc::unbounded_channel();
        let state = Box::new(SinkState {
            calls: sender,
            reports: Mutex::new(None),
        });
        let sink = RdxFrameSink {
            struct_size: size_of::<RdxFrameSink>() as u32,
            sink: std::ptr::from_ref(state.as_ref()).cast_mut().cast(),
            frame: Some(sink_frame),
            sample: None,
            attached: Some(sink_attached),
            attempt_began: Some(sink_began),
            attempt_presenting: None,
            attempt_ended: Some(sink_ended),
            set_filter: None,
            decoders,
        };
        let handle = Arc::clone(session).presenter_port() as usize as *mut RdxViewerSession;
        // SAFETY: the session's own port, and a sink whose state lives until it is detached.
        let refused = unsafe { rdx_viewer_session_attach_frame_sink(handle, &sink) };
        assert_eq!(refused, 0, "a guest session takes a presenter");
        Self {
            state,
            calls,
            handle,
        }
    }

    async fn next(&mut self) -> SinkCall {
        tokio::time::timeout(WAIT, self.calls.recv())
            .await
            .expect("the presenter was asked in time")
            .expect("the presenter is attached")
    }

    fn report(&self, report: impl FnOnce(&RdxFrameReports)) {
        let reports = self.state.reports.lock().unwrap();
        report(reports.as_ref().expect("the core handed its reports"));
    }

    fn decoded(&self, frame: u32, is_hidden: bool) {
        // SAFETY: the core's own report with its own context.
        self.report(|reports| unsafe {
            reports.decoded.unwrap()(
                reports.context,
                frame,
                now_us(),
                i32::from(is_hidden),
                16,
                8,
            );
        });
    }

    fn presented(&self, frame: u32) {
        // SAFETY: the core's own report with its own context.
        self.report(|reports| unsafe {
            reports.presented.unwrap()(reports.context, frame, now_us(), 0);
        });
    }

    fn decode_failed(&self, frame: u32) {
        // SAFETY: the core's own report with its own context.
        self.report(|reports| unsafe { reports.decode_failed.unwrap()(reports.context, frame) });
    }

    fn decode_stalled(&self) {
        // SAFETY: the core's own report with its own context.
        self.report(|reports| unsafe { reports.decode_stalled.unwrap()(reports.context) });
    }

    /// The presenter found a stream error in `frame` (RECOVER reason 5) and needs a key frame.
    fn request_key_frame(&self, frame: u32) {
        // SAFETY: the core's own report with its own context.
        self.report(|reports| unsafe {
            reports.request_keyframe.unwrap()(reports.context, frame, 5);
        });
    }
}

/// Detached, then its port released, as a shell shuts its presenter down.
impl Drop for StandIn {
    fn drop(&mut self) {
        // SAFETY: the stand-in's own port, detached once and released after.
        unsafe { rdx_viewer_session_detach_frame_sink(self.handle) };
        let _ = rdx_viewer_session_release_presenter_port(self.handle);
    }
}

#[tokio::test]
async fn recovered_media_ports_keep_old_presenter_reports_out_of_the_new_frame_sequence() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let mut old = StandIn::attach(&opened.session, H264 | HEVC);
    let mut first = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    first.offer(Codec::Hevc.bit() | Codec::H264.bit()).await;
    assert_eq!(first.next_media().await, Some(Media::Choose(Codec::Hevc)));
    let frame = first.send_video_in(VideoCodec::Hevc, 16, 8, true).await;
    assert_eq!(old.next().await, SinkCall::Began);
    assert_eq!(old.next().await, frame.at_the_presenter());
    old.presented(1);
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));
    assert_eq!(first.next_media().await, Some(Media::Shown(1)));
    drop(first);
    assert_eq!(opened.next().await, Told::State(GuestState::Reconnecting));
    assert_eq!(opened.next().await, Told::State(GuestState::Connecting));
    let mut new = StandIn::attach(&opened.session, H264 | HEVC);
    assert_ne!(old.handle, new.handle);
    let mut second = host.admit(GuestAnswer::Accepted { input: false }).await;
    assert_eq!(
        opened.next().await,
        Told::State(GuestState::Connected { input: false })
    );
    second.offer(Codec::Hevc.bit() | Codec::H264.bit()).await;
    assert_eq!(second.next_media().await, Some(Media::Choose(Codec::Hevc)));
    let frame = second.send_video_in(VideoCodec::Hevc, 16, 8, true).await;
    assert_eq!(new.next().await, SinkCall::Began);
    assert_eq!(new.next().await, frame.at_the_presenter());
    old.presented(1);
    old.decode_failed(1);
    old.decode_stalled();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), second.next_media())
            .await
            .is_err()
    );
    assert!(
        opened.told.try_recv().is_err(),
        "an old presenter cannot announce Showing"
    );
    new.presented(1);
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));
    assert_eq!(second.next_media().await, Some(Media::Shown(1)));
    drop(old);
    opened.session.disconnect();
    assert_eq!(second.next_media().await, None);
    opened.ended(GuestEnd::Disconnected).await;
}

#[tokio::test]
async fn recovery_preserves_mute_and_listening_but_old_audio_ports_stay_silent() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    opened.listen();
    opened.session.set_muted(true);
    opened.session.audio_output(AudioOutputState::Started);
    let old = opened.session.audio_port();
    let mut first = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    first.offer(OFFERS_SOUND).await;
    assert_eq!(
        first.next_two().await,
        [Media::Choose(Codec::Jpeg), Media::Listen]
    );
    assert_eq!(opened.next().await, Told::Sound(AudioState::Idle));
    drop(first);
    assert_eq!(opened.next().await, Told::Sound(AudioState::Unavailable));
    assert_eq!(opened.next().await, Told::State(GuestState::Reconnecting));
    assert_eq!(opened.next().await, Told::State(GuestState::Connecting));
    let new = opened.session.audio_port();
    assert_ne!(old, new);
    let mut second = host.admit(GuestAnswer::Accepted { input: false }).await;
    assert_eq!(
        opened.next().await,
        Told::State(GuestState::Connected { input: false })
    );
    second.offer(OFFERS_SOUND).await;
    assert_eq!(
        second.next_two().await,
        [Media::Choose(Codec::Jpeg), Media::Listen]
    );
    assert_eq!(opened.next().await, Told::Sound(AudioState::NoOutput));
    opened.session.audio_output(AudioOutputState::Started);
    assert_eq!(opened.next().await, Told::Sound(AudioState::Idle));
    second.send_jpeg(16, 8, &jpeg_of(16, 8)).await;
    let _ = opened.picture().await;
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));
    assert_eq!(second.next_media().await, Some(Media::Shown(1)));
    let mut encoder = rdx_direct_audio::Encoder::new().unwrap();
    let host_sends = async {
        for seq in 0..u32::MAX {
            let mut opus = [0; rdx_direct_audio::body::PRIMARY_MAX_LEN];
            let len = encoder.encode(&tone(seq as usize), &mut opus).unwrap();
            second.send_sound(seq, &opus[..len]).await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let plays = async {
        assert_eq!(opened.next().await, Told::Sound(AudioState::Playing));
        for _ in 0..12 {
            assert!(
                render(new).iter().all(|sample| *sample == 0.0),
                "mute survives recovery"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        opened.session.set_muted(false);
        while !render(new).iter().any(|sample| sample.abs() > 0.05) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(render(old).iter().all(|sample| *sample == 0.0));
    };
    tokio::select! {
        () = host_sends => unreachable!(),
        result = tokio::time::timeout(WAIT, plays) => result.expect("new audio plays after unmuting"),
    }
    opened.session.disconnect();
    assert_eq!(opened.next().await, Told::Sound(AudioState::Unavailable));
    opened.ended(GuestEnd::Disconnected).await;
    assert_eq!(release_audio_port(old), 0);
    assert_eq!(release_audio_port(new), 0);
}

/// A shown is a guest's word: a host that sends one is damaged, as the page reads it.
#[tokio::test]
async fn a_shown_from_the_host_ends_the_session_as_damaged() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    let shown = rdx_guest::encode(&Media::Shown(1)).expect("framed");
    let sealed = admitted.channel.seal(&shown).expect("sealed");
    send(&mut admitted.socket, sealed).await;
    opened.ended(GuestEnd::Damaged).await;
}

/// A frame whose JPEG is not the size its header says, is larger than a page draws, or is no
/// JPEG at all ends the session as damaged, and nothing of it is shown.
#[tokio::test]
async fn a_picture_that_is_not_what_its_frame_says_ends_the_session_unshown() {
    for (name, width, height, jpeg) in [
        ("wider than its frame", 17, 16, jpeg_of(16, 16)),
        ("past 4096 on a side", 4097, 1, jpeg_of(4097, 1)),
        ("not a JPEG", 16, 16, b"not a JPEG at all".to_vec()),
    ] {
        let host = OwnHost::bind().await;
        let mut opened = Opened::new(host.link_text());
        let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
        opened.connected(false).await;
        admitted.send_jpeg(width, height, &jpeg).await;
        assert_eq!(
            opened.next().await,
            Told::State(GuestState::Ended {
                end: GuestEnd::Damaged,
                sentence: words::LINK_OPENS_NOTHING.to_owned(),
            }),
            "{name}"
        );
    }
}

/// However the host does not let the guest in, or lets it go, the guest is told the one
/// sentence the page says, and the end says which it was.
#[tokio::test]
async fn a_host_that_refuses_or_is_busy_ends_the_session_with_the_one_sentence() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let (mut socket, _) = host.accept().await;
    let _ = binary(&mut socket).await;
    send(&mut socket, refusal_frame().to_vec()).await;
    assert_eq!(opened.next().await, Told::State(GuestState::Connecting));
    opened.ended(GuestEnd::Refused).await;

    for (answer, end) in [
        (GuestAnswer::Busy, GuestEnd::Busy),
        (GuestAnswer::Unavailable, GuestEnd::Unavailable),
    ] {
        let host = OwnHost::bind().await;
        let mut opened = Opened::new(host.link_text());
        let _admitted = host.admit(answer).await;
        assert_eq!(opened.next().await, Told::State(GuestState::Connecting));
        opened.ended(end).await;
    }
}

#[tokio::test]
async fn useful_pictures_replenish_recovery_but_consecutive_empty_attempts_are_bounded() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    for attempt in 0..6 {
        let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
        opened.connected(false).await;
        if attempt < 4 {
            admitted.send_jpeg(16, 8, &jpeg_of(16, 8)).await;
            assert_eq!(opened.picture().await.width, 16);
            assert_eq!(opened.next().await, Told::State(GuestState::Showing));
            assert_eq!(admitted.next_media().await, Some(Media::Shown(1)));
        }
        drop(admitted);
        if attempt < 5 {
            assert_eq!(opened.next().await, Told::State(GuestState::Reconnecting));
        } else {
            opened.ended(GuestEnd::Closed).await;
        }
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(100), host.listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_replacement_keeps_authenticated_frame_progress_past_the_old_deadline() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    drop(admitted);
    assert_eq!(opened.next().await, Told::State(GuestState::Reconnecting));
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    let jpeg = jpeg_with_comments(16, 8);
    let framed = encode_jpeg(16, 8, 1, &jpeg).unwrap();
    let interval = Duration::from_secs(18) / (framed.len() - 1) as u32;
    for (index, plain) in framed.into_iter().enumerate() {
        if index != 0 {
            tokio::time::sleep(interval).await;
        }
        let sealed = admitted.channel.seal(&plain).unwrap();
        send(&mut admitted.socket, sealed).await;
    }
    admitted.frames.sent();
    assert_eq!(opened.picture().await.width, 16);
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));
    assert_eq!(admitted.next_media().await, Some(Media::Shown(1)));
    let partial = encode_jpeg(16, 8, 2, &jpeg).unwrap();
    for plain in partial.into_iter().take(2) {
        let sealed = admitted.channel.seal(&plain).unwrap();
        send(&mut admitted.socket, sealed).await;
    }
    let state = tokio::time::timeout(Duration::from_secs(8), opened.told.recv())
        .await
        .expect("a stopped incomplete frame has an idle deadline")
        .unwrap();
    assert_eq!(state, Told::State(GuestState::Reconnecting));
    opened.session.disconnect();
    opened.ended(GuestEnd::Disconnected).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(350), host.listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn recovery_handshakes_cannot_wait_forever_for_an_absent_host() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    let began = Instant::now();
    drop(admitted);
    assert_eq!(opened.next().await, Told::State(GuestState::Reconnecting));
    for attempt in 0..2 {
        assert_eq!(opened.next().await, Told::State(GuestState::Connecting));
        let (_socket, _) = host.accept().await;
        let state = tokio::time::timeout(Duration::from_secs(33), opened.told.recv())
            .await
            .expect("authentication has a bounded deadline")
            .unwrap();
        if attempt == 0 {
            assert_eq!(state, Told::State(GuestState::Reconnecting));
        } else {
            assert_eq!(
                state,
                Told::State(GuestState::Ended {
                    end: GuestEnd::Unreachable,
                    sentence: words::LINK_OPENS_NOTHING.to_owned(),
                })
            );
        }
    }
    assert!(began.elapsed() < Duration::from_secs(65));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), host.listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_fresh_admission_refusal_ends_recovery_without_another_attempt() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let admitted = host.admit(GuestAnswer::Accepted { input: true }).await;
    opened.connected(true).await;
    drop(admitted);
    assert_eq!(opened.next().await, Told::State(GuestState::Reconnecting));
    assert_eq!(opened.next().await, Told::State(GuestState::Connecting));
    let (mut socket, _) = host.accept().await;
    let _ = binary(&mut socket).await;
    send(&mut socket, refusal_frame().to_vec()).await;
    opened.ended(GuestEnd::Refused).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), host.listener.accept())
            .await
            .is_err()
    );
}

/// A first connection that drops before the host answered is tried again and shows it, and
/// once a try is let in, goes on as a first connection does.
#[tokio::test]
async fn a_first_connection_that_drops_before_the_answer_is_tried_again_and_shows() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    host.drop_at(DropAt::Hello).await;
    assert_eq!(opened.next().await, Told::State(GuestState::Connecting));
    assert_eq!(opened.next().await, Told::State(GuestState::Reconnecting));
    let mut admitted = host.admit(GuestAnswer::Accepted { input: true }).await;
    opened.connected(true).await;
    admitted.send_jpeg(16, 8, &jpeg_of(16, 8)).await;
    assert_eq!(opened.picture().await.width, 16);
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));
}

/// A first connection that never gets an answer, whether its dial fails, its hello is not
/// answered or its handshake is cut, is tried twice more and then ends, and nothing dials
/// again: a close without the relay's refusal code may still come from a billing ask that
/// failed, and each try costs one, so the tries before admission are bounded.
#[tokio::test]
async fn a_first_connection_that_keeps_dropping_is_tried_twice_more_then_ends() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    for at in [DropAt::Upgrade, DropAt::Hello, DropAt::Handshake] {
        host.drop_at(at).await;
    }
    for _ in 0..2 {
        assert_eq!(opened.next().await, Told::State(GuestState::Connecting));
        assert_eq!(opened.next().await, Told::State(GuestState::Reconnecting));
    }
    assert_eq!(opened.next().await, Told::State(GuestState::Connecting));
    opened.ended(GuestEnd::Unreachable).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(1500), host.listener.accept())
            .await
            .is_err()
    );
}

/// A close the relay sends the guest, with `code`, as its splice does before it drops the
/// connection.
async fn close_with(socket: &mut Socket, code: CloseCode) {
    let frame = CloseFrame {
        code,
        reason: "".into(),
    };
    socket
        .send(Message::Close(Some(frame)))
        .await
        .expect("the close is sent");
}

/// A guest the relay closes as refused by billing before the host answered ends at the
/// link's sentence at once: dialling again would cost a billing ask a dead link cannot pay.
#[tokio::test]
async fn a_first_connection_the_relay_closes_as_refused_ends_without_another_dial() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let (mut socket, _) = host.accept().await;
    let _ = binary(&mut socket).await;
    close_with(&mut socket, CloseCode::from(GUEST_CLOSE_REFUSED)).await;
    assert_eq!(opened.next().await, Told::State(GuestState::Connecting));
    opened.ended(GuestEnd::Refused).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(1500), host.listener.accept())
            .await
            .is_err()
    );
}

/// The relay ends an admitted session's guest as refused when its link's billing ends: the
/// session ends at the link's sentence with no reconnecting, and nothing dials again.
#[tokio::test]
async fn an_admitted_session_the_relay_closes_as_refused_ends_without_reconnecting() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let mut admitted = host.admit(GuestAnswer::Accepted { input: true }).await;
    opened.connected(true).await;
    admitted.send_jpeg(16, 8, &jpeg_of(16, 8)).await;
    assert_eq!(opened.picture().await.width, 16);
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));
    close_with(&mut admitted.socket, CloseCode::from(GUEST_CLOSE_REFUSED)).await;
    opened.ended(GuestEnd::Refused).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(1500), host.listener.accept())
            .await
            .is_err()
    );
}

/// Only the relay's refusal code is final: a first connection closed with another code is
/// tried again as a close with none is.
#[tokio::test]
async fn a_first_connection_closed_with_another_code_is_tried_again() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let (mut socket, _) = host.accept().await;
    let _ = binary(&mut socket).await;
    close_with(&mut socket, CloseCode::Normal).await;
    assert_eq!(opened.next().await, Told::State(GuestState::Connecting));
    assert_eq!(opened.next().await, Told::State(GuestState::Reconnecting));
    let _admitted = host.admit(GuestAnswer::Accepted { input: true }).await;
    opened.connected(true).await;
}

/// A hello the host keeps unanswered for the whole wait ends the session at the link's
/// sentence, as a link that is over leaves its guest waiting at the relay, and dials no more.
async fn ends_unanswered(host: &OwnHost, opened: &mut Opened) {
    let (mut socket, _) = host.accept().await;
    let _ = binary(&mut socket).await;
    assert_eq!(opened.next().await, Told::State(GuestState::Connecting));
    let told = tokio::time::timeout(Duration::from_secs(33), opened.told.recv())
        .await
        .expect("authentication has a bounded deadline")
        .expect("the session reports");
    assert_eq!(
        told,
        Told::State(GuestState::Ended {
            end: GuestEnd::Refused,
            sentence: words::LINK_OPENS_NOTHING.to_owned(),
        })
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(1500), host.listener.accept())
            .await
            .is_err()
    );
}

/// A first hello left unanswered ends the session and dials no more.
#[tokio::test]
async fn a_first_hello_left_unanswered_ends_without_another_dial() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    ends_unanswered(&host, &mut opened).await;
}

/// A retry of a first connection is held to the same wait: its hello left unanswered ends the
/// session and dials no more.
#[tokio::test]
async fn a_retried_first_connection_left_unanswered_ends_without_another_dial() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    host.drop_at(DropAt::Hello).await;
    assert_eq!(opened.next().await, Told::State(GuestState::Connecting));
    assert_eq!(opened.next().await, Told::State(GuestState::Reconnecting));
    ends_unanswered(&host, &mut opened).await;
}

/// A link is read before it is opened: where it goes and whether the person is asked, in the
/// core's words, with its secret in no answer; anything else is refused before anything is
/// sent.
#[test]
fn a_link_is_read_before_it_opens_and_its_secret_is_in_no_answer() {
    let link = GuestLink::mint().expect("random source");
    let (id, fragment) = (link.id().text(), link.fragment());
    let text = format!(
        "https://Relay.Example.Test:8443/g/{id}#{}",
        fragment.as_str()
    );
    let checked = check_guest_link(text.clone()).expect("a guest link");
    assert_eq!(checked.host, "relay.example.test:8443");
    assert!(checked.needs_confirmation);
    assert_eq!(checked.question, "Connect to relay.example.test:8443?");
    assert_eq!(checked.connect_title, words::CONNECT);
    assert_eq!(checked.cancel_title, rdx_words::app::CANCEL);
    assert!(!format!("{checked:?}").contains(fragment.as_str()));

    let not_a_link = format!(
        "https://relay.example.test/g/{id}?side=guest#{}",
        fragment.as_str()
    );
    assert_eq!(
        check_guest_link(not_a_link.clone()),
        Err(GuestError::NotAGuestLink)
    );
    let (shell, _told) = mpsc::unbounded_channel();
    let shell = Arc::new(Shell {
        told: shell,
        gate: Gate::default(),
    });
    assert!(matches!(
        GuestSession::open(not_a_link, shell),
        Err(GuestError::NotAGuestLink)
    ));
    assert_eq!(
        guest_error_sentence(GuestError::NotAGuestLink),
        words::NOT_A_GUEST_LINK
    );
}

/// A `wss` splice whose certificate no trust store holds is never reached: the guest refuses it
/// in the TLS handshake on each of its three dials (a first connection that is never let in is
/// tried twice more), sends nothing over it, and ends as unreachable.
#[tokio::test]
async fn a_wss_splice_the_system_does_not_trust_is_never_reached() {
    let (port, mut reports) = untrusted_splice().await;
    let link = GuestLink::mint().expect("random source");
    let (id, fragment) = (link.id().text(), link.fragment());
    let text = format!("https://localhost:{port}/g/{id}#{}", fragment.as_str());
    let mut opened = Opened::new(text);
    for _ in 0..2 {
        assert_eq!(opened.next().await, Told::State(GuestState::Connecting));
        assert_eq!(opened.next().await, Told::State(GuestState::Reconnecting));
    }
    assert_eq!(opened.next().await, Told::State(GuestState::Connecting));
    opened.ended(GuestEnd::Unreachable).await;
    for _ in 0..3 {
        let served = tokio::time::timeout(WAIT, reports.recv())
            .await
            .expect("the guest dialled")
            .expect("the splice reports");
        assert!(
            matches!(served, Err(rustls::Error::AlertReceived(alert)) if is_certificate_alert(alert)),
            "{served:?}"
        );
    }
}

fn is_certificate_alert(alert: rustls::AlertDescription) -> bool {
    use rustls::AlertDescription::*;
    matches!(
        alert,
        BadCertificate | UnsupportedCertificate | CertificateUnknown | UnknownCA
    )
}

/// A `wss` splice that serves TLS 1.3 with [`self_signed`] and then a WebSocket, so a guest
/// that trusted the certificate would reach it. Each connection's TLS result is reported.
async fn untrusted_splice() -> (u16, mpsc::UnboundedReceiver<Result<(), rustls::Error>>) {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    let (certificate, pkcs8) = self_signed();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .expect("TLS 1.3")
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from(certificate)],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8)),
    )
    .expect("a certificate and its key");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bind");
    let port = listener.local_addr().expect("address").port();
    let (report, reports) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let served = match acceptor.accept(stream).await {
                Ok(tls) => {
                    let _ = report.send(Ok(()));
                    if let Ok(mut socket) = tokio_tungstenite::accept_async(tls).await {
                        while socket.next().await.is_some() {}
                    }
                    continue;
                }
                Err(error) => error
                    .get_ref()
                    .and_then(|inner| inner.downcast_ref::<rustls::Error>())
                    .cloned()
                    .unwrap_or(rustls::Error::General(error.to_string())),
            };
            let _ = report.send(Err(served));
        }
    });
    (port, reports)
}

fn der(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    match content.len() {
        short @ 0..=0x7f => out.push(short as u8),
        long @ 0x80..=0xff => out.extend_from_slice(&[0x81, long as u8]),
        long => {
            let long = u16::try_from(long).expect("a short element");
            out.push(0x82);
            out.extend_from_slice(&long.to_be_bytes());
        }
    }
    out.extend_from_slice(content);
    out
}

/// A self-signed ECDSA P-256 certificate for `localhost`, made here from a key drawn at test
/// time so no key is checked in, and its key as PKCS#8. Nothing any trust store holds signed
/// it. P-256 rather than Ed25519, because Windows' certificate chain engine cannot judge an
/// Ed25519 certificate at all, and a guest refusing one would not show that it refuses an
/// untrusted issuer.
fn self_signed() -> (Vec<u8>, Vec<u8>) {
    use ring::{
        rand::SystemRandom,
        signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING},
    };
    let random = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &random)
        .expect("random source");
    let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &random)
        .expect("a key it made");
    let ecdsa_with_sha256 = der(
        0x30,
        &der(0x06, &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02]),
    );
    let name = der(
        0x30,
        &der(
            0x31,
            &der(
                0x30,
                &[
                    der(0x06, &[0x55, 0x04, 0x03]),
                    der(0x0c, b"guest session test"),
                ]
                .concat(),
            ),
        ),
    );
    let validity = der(
        0x30,
        &[der(0x17, b"250101000000Z"), der(0x18, b"99991231235959Z")].concat(),
    );
    let p256 = der(
        0x30,
        &[
            der(0x06, &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]),
            der(0x06, &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]),
        ]
        .concat(),
    );
    let public = [&[0][..], key.public_key().as_ref()].concat();
    let spki = der(0x30, &[p256, der(0x03, &public)].concat());
    let san = der(0x30, &der(0x82, b"localhost"));
    let extension = der(
        0x30,
        &[der(0x06, &[0x55, 0x1d, 0x11]), der(0x04, &san)].concat(),
    );
    let tbs = der(
        0x30,
        &[
            der(0xa0, &der(0x02, &[2])),
            der(0x02, &[1]),
            ecdsa_with_sha256.clone(),
            name.clone(),
            validity,
            name,
            spki,
            der(0xa3, &der(0x30, &extension)),
        ]
        .concat(),
    );
    let signed = key.sign(&random, &tbs).expect("a signature");
    let signature = [&[0][..], signed.as_ref()].concat();
    let certificate = der(
        0x30,
        &[tbs, ecdsa_with_sha256, der(0x03, &signature)].concat(),
    );
    (certificate, pkcs8.as_ref().to_vec())
}

/// Stands up a real loopback QUIC/WebTransport server (`quinn` + `web_transport_quinn`) using
/// [`self_signed`] and returns `(endpoint, port, sha256_hex)`.
fn bind_wt_carrier_server() -> (quinn::Endpoint, u16, String) {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    let (certificate, pkcs8) = self_signed();
    let digest = ring::digest::digest(&ring::digest::SHA256, &certificate);
    let cert_hex: String = digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .expect("TLS 1.3")
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from(certificate)],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8)),
    )
    .expect("a certificate and its key");
    tls.alpn_protocols = vec![web_transport_quinn::ALPN.as_bytes().to_vec()];
    let quic_tls = quinn::crypto::rustls::QuicServerConfig::try_from(tls).expect("quic tls");
    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(quic_tls));
    let mut transport = quinn::TransportConfig::default();
    transport
        .initial_mtu(1200)
        .min_mtu(1200)
        .mtu_discovery_config(None)
        .datagram_send_buffer_size(1 << 20)
        .datagram_receive_buffer_size(Some(128 * 1024));
    server_config.transport_config(Arc::new(transport));
    let mut endpoint_config = quinn::EndpointConfig::default();
    endpoint_config.max_udp_payload_size(1200).expect("mtu");
    let socket =
        std::net::UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind udp");
    let port = socket.local_addr().expect("udp addr").port();
    let endpoint = quinn::Endpoint::new(
        endpoint_config,
        Some(server_config),
        socket,
        Arc::new(quinn::TokioRuntime),
    )
    .expect("quinn server endpoint");
    (endpoint, port, cert_hex)
}

/// End-to-end native viewer relayed QUIC/WebTransport datagram lane through `GuestSession`:
/// asks `carrier?`, dials `/l/<token>` over real QUIC/WebTransport with loopback `cert_sha256`
/// pinning, completes `DATAGRAM_HELLO` + PING/PONG + `SWITCH(Datagrams)`, delivers encrypted H.264
/// frames into the presenter, routes `decode_failed` into datagram `RECOVER` (not stream `Choose`),
/// and closes the WebTransport session cleanly on disconnect.
#[tokio::test]
async fn guest_session_upgrades_to_relayed_webtransport_datagrams_and_recovers_on_decode_failure() {
    use rdx_guest::{
        datagram::{
            FramePrefix, FromPage, Grounds, HostEvent, HostLane, Verdict, CARRIER_WEBTRANSPORT,
        },
        decode_message, GuestMessage,
    };

    const TEST_TOKEN: &str = "gIGCg4SFhoeIiYqLjI2Oj5CRkpOUlZaXmJmam5ydnp8";

    let (wt_endpoint, wt_port, cert_hex) = bind_wt_carrier_server();
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let mut presenter = StandIn::attach(&opened.session, H264);
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    admitted.offer(Codec::H264.bit()).await;

    // Receive both Media::Choose(H264) and the relay carrier ask `{"v":1,"t":"carrier?"}`.
    let mut saw_choose = false;
    let mut saw_ask = false;
    while !saw_choose || !saw_ask {
        let msg = tokio::time::timeout(WAIT, admitted.socket.next())
            .await
            .expect("choose and carrier? in time")
            .expect("socket open")
            .expect("ws frame");
        match msg {
            Message::Binary(sealed) => {
                let plain = admitted.channel.open(&sealed).expect("open");
                assert_eq!(
                    rdx_guest::decode(&plain).expect("decode"),
                    Media::Choose(Codec::H264)
                );
                saw_choose = true;
            }
            Message::Text(text) => {
                assert_eq!(text.as_str(), r#"{"v":1,"t":"carrier?"}"#);
                saw_ask = true;
            }
            Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("unexpected frame before carrier offer: {other:?}"),
        }
    }

    // Answer `carrier?` with a real loopback WebTransport offer.
    let offer = format!(
        r#"{{"v":1,"t":"carrier","carrier":"wt","url":"https://127.0.0.1:{wt_port}/l","token":"{TEST_TOKEN}","max":1148,"cert_sha256":"{cert_hex}"}}"#
    );
    admitted
        .socket
        .send(Message::Text(offer.into()))
        .await
        .expect("send carrier offer");

    // Accept the native viewer's real QUIC/WebTransport connection on `/l/<token>`.
    let incoming = tokio::time::timeout(WAIT, wt_endpoint.accept())
        .await
        .expect("quic connect in time")
        .expect("server accepting");
    let conn = tokio::time::timeout(WAIT, incoming)
        .await
        .expect("quic handshake in time")
        .expect("quic established");
    let request = tokio::time::timeout(WAIT, web_transport_quinn::Request::accept(conn))
        .await
        .expect("wt connect in time")
        .expect("wt request");
    assert_eq!(request.url.path(), format!("/l/{TEST_TOKEN}"));
    let wt_session = tokio::time::timeout(WAIT, request.ok())
        .await
        .expect("wt accept in time")
        .expect("wt session");

    // Read the viewer's sealed DATAGRAM_HELLO(CARRIER_WEBTRANSPORT) and answer it via HostLane.
    let hello = loop {
        let msg = tokio::time::timeout(WAIT, admitted.socket.next())
            .await
            .expect("datagram hello in time")
            .expect("socket open")
            .expect("ws frame");
        match msg {
            Message::Binary(sealed) => {
                let plain = admitted.channel.open(&sealed).expect("open");
                match decode_message(&plain).expect("decode message") {
                    GuestMessage::Datagram(FromPage::Hello(hello)) => break hello,
                    other => panic!("expected DATAGRAM_HELLO, got {other:?}"),
                }
            }
            Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("unexpected ws message: {other:?}"),
        }
    };
    assert_eq!(hello.carrier, CARRIER_WEBTRANSPORT);

    let mut host_lane = HostLane::default();
    let mut host_now_us = 1_000u64;
    let answered = host_lane
        .hello(
            hello,
            host_now_us,
            Grounds {
                is_off: false,
                is_early: false,
                lane_max: Some(1148),
                is_video: true,
                binding: admitted.channel.binding(),
            },
        )
        .expect("host accepts hello");
    assert_eq!(answered.refusal, None);
    let sealed_answer = admitted
        .channel
        .seal(&answered.message)
        .expect("seal answer");
    send(&mut admitted.socket, sealed_answer).await;

    // Drive PING/PONG probes over WebTransport datagrams until HostAttempt passes the probe.
    loop {
        if let Some(ping) = host_lane.attempt().unwrap().next_ping(host_now_us) {
            wt_session
                .send_datagram(bytes::Bytes::from(ping))
                .expect("send ping");
        }
        let mut dg = tokio::time::timeout(WAIT, wt_session.read_datagram())
            .await
            .expect("pong in time")
            .expect("wt datagram")
            .to_vec();
        host_now_us += 15_000;
        let _ = host_lane.attempt().unwrap().take(&mut dg, host_now_us);
        if matches!(
            host_lane.attempt().unwrap().poll(host_now_us, Some(50_000)),
            Some(Verdict::Pass)
        ) {
            break;
        }
        host_now_us += 100_000;
    }

    // Send SWITCH(Datagrams) for frame 1 and deliver frame 1 over real WebTransport datagrams.
    let frame1 = admitted.frames.next().expect("frame 1");
    let switch_plain = host_lane
        .attempt()
        .unwrap()
        .switch_to_datagrams(frame1, host_now_us)
        .expect("switch to datagrams");
    send(
        &mut admitted.socket,
        admitted.channel.seal(&switch_plain).expect("seal switch"),
    )
    .await;

    let au1 = [&[0u8, 0, 0, 1, 0x65][..], &frame1.to_be_bytes()].concat();
    let mut shards1 = host_lane
        .attempt()
        .unwrap()
        .frame(
            frame1,
            FramePrefix {
                codec: VideoCodec::H264,
                key: true,
                width: 16,
                height: 8,
                capture_us: 0,
            },
            &au1,
            host_now_us,
        )
        .expect("frame 1 shards");
    for dg in host_lane
        .attempt()
        .unwrap()
        .seal_burst(&mut shards1, host_now_us)
    {
        wt_session
            .send_datagram(bytes::Bytes::from(dg))
            .expect("send frame 1 shard");
    }
    admitted.frames.sent();

    assert_eq!(presenter.next().await, SinkCall::Began);
    assert_eq!(
        presenter.next().await,
        SinkCall::Frame {
            id: frame1,
            key: true,
            codec: RDX_FRAME_CODEC_H264,
            bytes: au1,
        }
    );
    presenter.presented(frame1);
    assert_eq!(admitted.next_media().await, Some(Media::Shown(frame1)));
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));

    // Deliver delta frame 2 over WebTransport datagrams, then simulate presenter decode failure.
    let frame2 = admitted.frames.next().expect("frame 2");
    host_now_us += 20_000;
    let au2 = [&[0u8, 0, 0, 1, 0x41][..], &frame2.to_be_bytes()].concat();
    let mut shards2 = host_lane
        .attempt()
        .unwrap()
        .frame(
            frame2,
            FramePrefix {
                codec: VideoCodec::H264,
                key: false,
                width: 16,
                height: 8,
                capture_us: 0,
            },
            &au2,
            host_now_us,
        )
        .expect("frame 2 shards");
    for dg in host_lane
        .attempt()
        .unwrap()
        .seal_burst(&mut shards2, host_now_us)
    {
        wt_session
            .send_datagram(bytes::Bytes::from(dg))
            .expect("send frame 2 shard");
    }
    admitted.frames.sent();
    assert_eq!(
        presenter.next().await,
        SinkCall::Frame {
            id: frame2,
            key: false,
            codec: RDX_FRAME_CODEC_H264,
            bytes: au2,
        }
    );

    // Report decode_failed on frame 2: viewer MUST send RECOVER over WebTransport datagrams,
    // NOT Media::Choose on the WebSocket stream!
    presenter.decode_failed(frame2);
    let saw_recover = loop {
        let mut dg = tokio::time::timeout(WAIT, wt_session.read_datagram())
            .await
            .expect("recover datagram in time")
            .expect("wt datagram")
            .to_vec();
        host_now_us += 10_000;
        if let HostEvent::Recover { ask: Some(_), .. } =
            host_lane.attempt().unwrap().take(&mut dg, host_now_us)
        {
            break true;
        }
    };
    assert!(saw_recover);
    assert_eq!(admitted.next_media().await, Some(Media::Shown(frame2)));

    // Send recovery keyframe 3 over WebTransport datagrams and confirm presenter receives it.
    let frame3 = admitted.frames.next().expect("frame 3");
    host_now_us += 20_000;
    let au3 = [&[0u8, 0, 0, 1, 0x65][..], &frame3.to_be_bytes()].concat();
    let mut shards3 = host_lane
        .attempt()
        .unwrap()
        .frame(
            frame3,
            FramePrefix {
                codec: VideoCodec::H264,
                key: true,
                width: 16,
                height: 8,
                capture_us: 0,
            },
            &au3,
            host_now_us,
        )
        .expect("frame 3 shards");
    for dg in host_lane
        .attempt()
        .unwrap()
        .seal_burst(&mut shards3, host_now_us)
    {
        wt_session
            .send_datagram(bytes::Bytes::from(dg))
            .expect("send frame 3 shard");
    }
    admitted.frames.sent();
    assert_eq!(presenter.next().await, SinkCall::Ended);
    assert_eq!(presenter.next().await, SinkCall::Began);
    assert_eq!(
        presenter.next().await,
        SinkCall::Frame {
            id: frame3,
            key: true,
            codec: RDX_FRAME_CODEC_H264,
            bytes: au3,
        }
    );

    // Disconnect cleanly: session ends and the WebTransport carrier closes without leaking.
    // Drain any in-flight trailing feedback datagram queued ahead of CONNECTION_CLOSE.
    opened.session.disconnect();
    opened.ended(GuestEnd::Disconnected).await;
    tokio::time::timeout(WAIT, async {
        while wt_session.read_datagram().await.is_ok() {}
    })
    .await
    .expect("wt session closes promptly on disconnect");
    wt_endpoint.close(0u32.into(), b"");
}

/// When the relay answers `no-carrier`, the native viewer stays on the WebSocket stream,
/// continues delivering H.264 video frames, and does not ask `carrier?` again.
#[tokio::test]
async fn guest_session_stays_on_stream_after_no_carrier_reply() {
    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let mut presenter = StandIn::attach(&opened.session, H264);
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    admitted.offer(Codec::H264.bit()).await;

    let mut saw_choose = false;
    let mut saw_ask = false;
    while !saw_choose || !saw_ask {
        let msg = tokio::time::timeout(WAIT, admitted.socket.next())
            .await
            .expect("choose and carrier? in time")
            .expect("socket open")
            .expect("ws frame");
        match msg {
            Message::Binary(sealed) => {
                let plain = admitted.channel.open(&sealed).expect("open");
                assert_eq!(
                    rdx_guest::decode(&plain).expect("decode"),
                    Media::Choose(Codec::H264)
                );
                saw_choose = true;
            }
            Message::Text(text) => {
                assert_eq!(text.as_str(), r#"{"v":1,"t":"carrier?"}"#);
                saw_ask = true;
            }
            Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("unexpected frame: {other:?}"),
        }
    }

    admitted
        .socket
        .send(Message::Text(r#"{"v":1,"t":"no-carrier"}"#.into()))
        .await
        .expect("send no-carrier");

    let key = admitted.send_video(16, 8, true).await;
    assert_eq!(presenter.next().await, SinkCall::Began);
    assert_eq!(presenter.next().await, key.at_the_presenter());
    presenter.presented(key.number);
    // Strict read: no second `carrier?` text message is emitted after `no-carrier`.
    let shown = tokio::time::timeout(WAIT, admitted.socket.next())
        .await
        .expect("shown in time")
        .expect("socket open")
        .expect("ws frame");
    let Message::Binary(sealed) = shown else {
        panic!("expected binary Shown after no-carrier, got {shown:?}");
    };
    let plain = admitted.channel.open(&sealed).expect("open");
    assert_eq!(
        rdx_guest::decode(&plain).expect("decode"),
        Media::Shown(key.number)
    );
    assert_eq!(opened.next().await, Told::State(GuestState::Showing));
    opened.session.disconnect();
    opened.ended(GuestEnd::Disconnected).await;
}

/// Guest microphone contract:
/// 1. Starts strictly OFF after `OFFERS_EXT_MICROPHONE` (`is_mic_active() == false`).
/// 2. Enabling mic sends `Media::MicRequest(Active)` and stays `Starting` until host confirms
///    `Media::MicState(Active)` (Skydive `⌃Space` race guard).
/// 3. Captured 48 kHz mono PCM pushed through `rdx_viewer_audio_capture(mic_port_handle)` is
///    encoded as Opus mono and delivered as `Media::MicAudio` decodable by `MicDecoder`.
/// 4. Disabling mic flushes 3× `pause: true` frames and sends `Media::MicRequest(Off)`.
/// 5. Receiving `Media::MicState` when `OFFERS_EXT_MICROPHONE` was NOT offered ends fail-closed.
#[tokio::test]
async fn guest_session_microphone_lifecycle_stream_delivery_and_unoffered_refusal() {
    use rdx_direct_audio::{MicDecoder, MIC_FRAME_SAMPLES};
    use rdx_guest::{
        encode_mic_state, encode_offer_ext, MicHostState, MicRequestState, MicState, MicStateFlags,
        OFFERS_EXT_MICROPHONE,
    };
    use rdx_viewer_core::facade::{MicEvents, MicUiState};
    use rdx_viewer_core::mic_port::{
        rdx_viewer_audio_capture, rdx_viewer_session_release_audio_input_port,
    };

    struct MicWatcher(std::sync::Mutex<Vec<MicUiState>>);
    impl MicEvents for MicWatcher {
        fn on_mic_state(&self, state: MicUiState) {
            self.0.lock().unwrap().push(state);
        }
    }

    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let watcher = Arc::new(MicWatcher(std::sync::Mutex::new(Vec::new())));
    opened.session.watch_mic(watcher.clone());
    let mut admitted = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;

    // Host sends Offer followed by OfferExt advertising microphone support (protocol order:
    // Offer first, then OfferExt once before frame 1).
    admitted.offer(Codec::H264.bit()).await;
    assert_eq!(
        admitted.next_media().await,
        Some(Media::Choose(Codec::Jpeg))
    );
    let offer_ext = encode_offer_ext(OFFERS_EXT_MICROPHONE).expect("offer_ext");
    send(
        &mut admitted.socket,
        admitted.channel.seal(&offer_ext).expect("seal"),
    )
    .await;

    // Wait until GuestSession registers the offer and transitions Unavailable -> Off.
    let until = Instant::now() + WAIT;
    while opened.session.mic_state() != MicUiState::Off {
        assert!(
            Instant::now() < until,
            "timed out waiting for MicUiState::Off"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(!opened.session.is_mic_active());

    // Viewer requests mic activation; remains Starting until host sends MicState::Active.
    opened.session.set_mic_aec_active(true);
    opened.session.set_mic_enabled(true);
    let req = admitted.next_media().await.expect("MicRequest");
    match req {
        Media::MicRequest(r) => {
            assert_eq!(r.state, MicRequestState::Active);
            assert!(r.flags.viewer_aec_active);
        }
        other => panic!("expected Media::MicRequest, got {other:?}"),
    }
    assert_eq!(opened.session.mic_state(), MicUiState::Starting);
    assert!(!opened.session.is_mic_active());

    // Host confirms Active.
    let active = encode_mic_state(MicState {
        state: MicHostState::Active,
        flags: MicStateFlags {
            accepts_10ms: false,
        },
    });
    send(
        &mut admitted.socket,
        admitted.channel.seal(&active).expect("seal"),
    )
    .await;
    let until = Instant::now() + WAIT;
    while !opened.session.is_mic_active() {
        assert!(
            Instant::now() < until,
            "timed out waiting for MicUiState::Active"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Push 48 kHz mono 440 Hz tone through the C capture ABI.
    let port = opened.session.clone().mic_port_handle();
    assert_ne!(port, 0);
    let port_ptr = port as usize as *mut RdxViewerSession;
    let mut cursor = 0u64;
    for _ in 0..6 {
        let mut pcm = [0.0f32; MIC_FRAME_SAMPLES];
        for (i, sample) in pcm.iter_mut().enumerate() {
            let t = (cursor + i as u64) as f32 / 48_000.0;
            *sample = 0.5 * (std::f32::consts::TAU * 440.0 * t).sin();
        }
        cursor += MIC_FRAME_SAMPLES as u64;
        // SAFETY: retained port pointer and valid `MIC_FRAME_SAMPLES` slice.
        let pushed = unsafe {
            rdx_viewer_audio_capture(port_ptr, pcm.as_ptr(), MIC_FRAME_SAMPLES as u32, now_us())
        };
        assert_eq!(pushed, MIC_FRAME_SAMPLES as u32);
    }

    // Receive and decode at least 3 non-pause MicAudio packets on the host.
    let mut decoder = MicDecoder::new().expect("decoder");
    let mut decoded_peak = 0.0f32;
    let mut out = [0.0f32; MIC_FRAME_SAMPLES];
    let mut received_audio = 0usize;
    while received_audio < 3 {
        match admitted.next_media().await.expect("MicAudio") {
            Media::MicAudio(pkt) => {
                if !pkt.pause && !pkt.opus.is_empty() {
                    decoder
                        .decode_20ms(Some(&pkt.opus), &mut out)
                        .expect("valid opus");
                    for &s in &out {
                        decoded_peak = decoded_peak.max(s.abs());
                    }
                    received_audio += 1;
                }
            }
            other => panic!("unexpected guest media while streaming mic: {other:?}"),
        }
    }
    assert!(
        decoded_peak > 0.1,
        "expected decoded 440 Hz tone, peak={decoded_peak}"
    );

    // Mute: expect 3x pause frames and MicRequest(Off).
    opened.session.set_mic_enabled(false);
    let mut pauses = 0usize;
    let mut saw_off = false;
    while pauses < 3 || !saw_off {
        match admitted.next_media().await.expect("mute flush") {
            Media::MicAudio(pkt) => {
                if pkt.pause {
                    pauses += 1;
                }
            }
            Media::MicRequest(r) if r.state == MicRequestState::Off => {
                saw_off = true;
            }
            other => panic!("unexpected media during mute: {other:?}"),
        }
    }
    assert_eq!(rdx_viewer_session_release_audio_input_port(port_ptr), 0);
    assert!(watcher.0.lock().unwrap().contains(&MicUiState::Active));
    opened.session.disconnect();
    opened.ended(GuestEnd::Disconnected).await;

    // Case B: unoffered MicState ends the session fail-closed.
    let host2 = OwnHost::bind().await;
    let mut opened2 = Opened::new(host2.link_text());
    let mut admitted2 = host2.admit(GuestAnswer::Accepted { input: false }).await;
    opened2.connected(false).await;
    let unoffered = encode_mic_state(MicState {
        state: MicHostState::Ready,
        flags: MicStateFlags {
            accepts_10ms: false,
        },
    });
    send(
        &mut admitted2.socket,
        admitted2.channel.seal(&unoffered).expect("seal"),
    )
    .await;
    assert!(
        matches!(opened2.next().await, Told::State(GuestState::Ended { .. })),
        "unoffered MicState must fail closed"
    );
}

/// Guest reconnect microphone contract:
/// 1. When a guest connection drops while mic is active, the reconnected attempt preserves
///    `MicUiState::TurnedOffReconnect` across `OfferExt(OFFERS_EXT_MICROPHONE)` and never
///    auto-sends `Media::MicRequest(Active)`.
/// 2. Ending the guest session while `Reconnecting` with `TurnedOffReconnect` notifies
///    `MicEvents` watchers with `MicUiState::Unavailable` (parity with Direct v2 `MicLane::finish`).
///
/// Regressions caught:
/// - `Prepared::new` calling `force_off` on a fresh `GuestMic` (`was_on == false`), silently
///   dropping `TurnedOffReconnect` to `Off` once `OfferExt` arrives.
/// - `Phase::Ended` leaving watchers stuck on `TurnedOffReconnect` instead of `Unavailable`.
#[tokio::test]
async fn guest_reconnect_preserves_turned_off_reconnect_across_offer_ext_and_ends_unavailable() {
    use rdx_guest::{
        encode_mic_state, encode_offer_ext, MicHostState, MicRequestState, MicState, MicStateFlags,
        OFFERS_EXT_MICROPHONE,
    };
    use rdx_viewer_core::facade::{MicEvents, MicUiState};

    struct MicWatcher(std::sync::Mutex<Vec<MicUiState>>);
    impl MicEvents for MicWatcher {
        fn on_mic_state(&self, state: MicUiState) {
            self.0.lock().unwrap().push(state);
        }
    }

    let host = OwnHost::bind().await;
    let mut opened = Opened::new(host.link_text());
    let watcher = Arc::new(MicWatcher(std::sync::Mutex::new(Vec::new())));
    opened.session.watch_mic(watcher.clone());

    let mut first = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    first.offer(Codec::H264.bit()).await;
    assert_eq!(first.next_media().await, Some(Media::Choose(Codec::Jpeg)));
    let offer_ext = encode_offer_ext(OFFERS_EXT_MICROPHONE).expect("offer_ext");
    send(
        &mut first.socket,
        first.channel.seal(&offer_ext).expect("seal"),
    )
    .await;

    let until = Instant::now() + WAIT;
    while opened.session.mic_state() != MicUiState::Off {
        assert!(Instant::now() < until, "timed out waiting for Off");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    opened.session.set_mic_enabled(true);
    let req = first.next_media().await.expect("MicRequest");
    assert!(matches!(
        req,
        Media::MicRequest(r) if r.state == MicRequestState::Active
    ));
    let active = encode_mic_state(MicState {
        state: MicHostState::Active,
        flags: MicStateFlags {
            accepts_10ms: false,
        },
    });
    send(
        &mut first.socket,
        first.channel.seal(&active).expect("seal"),
    )
    .await;
    let until = Instant::now() + WAIT;
    while !opened.session.is_mic_active() {
        assert!(Instant::now() < until, "timed out waiting for Active");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Drop the first attempt while mic is active so guest enters Reconnecting and reconnects.
    drop(first);
    assert_eq!(opened.next().await, Told::State(GuestState::Reconnecting));
    assert_eq!(opened.session.mic_state(), MicUiState::TurnedOffReconnect);

    let mut second = host.admit(GuestAnswer::Accepted { input: false }).await;
    opened.connected(false).await;
    second.offer(Codec::H264.bit()).await;
    assert_eq!(second.next_media().await, Some(Media::Choose(Codec::Jpeg)));
    watcher.0.lock().unwrap().clear();
    send(
        &mut second.socket,
        second.channel.seal(&offer_ext).expect("seal"),
    )
    .await;

    // Wait for OfferExt to be processed on the reconnected attempt: must publish
    // TurnedOffReconnect (NOT Off!) and send no MicRequest::Active.
    let until = Instant::now() + WAIT;
    while watcher.0.lock().unwrap().is_empty() {
        assert!(
            Instant::now() < until,
            "timed out waiting for mic state after OfferExt on reconnect"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        opened.session.mic_state(),
        MicUiState::TurnedOffReconnect,
        "reconnected attempt must preserve TurnedOffReconnect across OfferExt"
    );
    assert_eq!(
        watcher.0.lock().unwrap().last().copied(),
        Some(MicUiState::TurnedOffReconnect)
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(80), second.next_media())
            .await
            .is_err(),
        "reconnected guest must never auto-send MicRequest"
    );

    // Re-enable mic, drop again to enter Reconnecting with TurnedOffReconnect, then disconnect
    // during Reconnecting and verify watchers receive Unavailable on Phase::Ended.
    opened.session.set_mic_enabled(true);
    let req2 = second.next_media().await.expect("second MicRequest");
    assert!(matches!(
        req2,
        Media::MicRequest(r) if r.state == MicRequestState::Active
    ));
    send(
        &mut second.socket,
        second.channel.seal(&active).expect("seal"),
    )
    .await;
    let until = Instant::now() + WAIT;
    while !opened.session.is_mic_active() {
        assert!(
            Instant::now() < until,
            "timed out waiting for second Active"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    watcher.0.lock().unwrap().clear();
    drop(second);
    assert_eq!(opened.next().await, Told::State(GuestState::Reconnecting));
    assert_eq!(opened.session.mic_state(), MicUiState::TurnedOffReconnect);

    opened.session.disconnect();
    opened.ended(GuestEnd::Disconnected).await;
    assert_eq!(opened.session.mic_state(), MicUiState::Unavailable);
    assert_eq!(
        watcher.0.lock().unwrap().last().copied(),
        Some(MicUiState::Unavailable),
        "ending a guest session from Reconnecting must notify mic watchers with Unavailable"
    );
}
