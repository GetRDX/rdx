//! A host's Web Connect standby (`docs/web-connect.md`) end to end, as a browser meets it: through
//! the splice's `/w/` path, the grant, the `Noise_KKpsk2` handshake and the session.

use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc as std_mpsc, Arc, Mutex,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ed25519_dalek::{Signer, SigningKey};
use futures_util::{SinkExt, StreamExt};
use rdx_guest::{
    accept, encode, guest::Dial, register_web_password, web_keypair, Channel, FrameReader,
    FrameStep, GuestAnswer, GuestRequest, HandshakeError, Key, Media, PagePasswordLogin, WebKeys,
    WebPasswordError, WebPasswordFile, NO_PASSWORD, OFFERS_KEYS, OFFERS_QUALITY,
    OFFERS_RECEIVE_PROGRESS,
};
use rdx_guest_link::{
    system_clock, DesktopFault, GrantRefusal, GuestService, Picture, Pointer, ServiceConfig,
    SessionEnd, SharedDesktop, SoundFeed, Splice, WebConfig, WebEvent, WebHandle, WebPasswordState,
    WebPasswords, WebRefusal, WebTry,
};
use rdx_input::{KeyTransition, PhysicalKey};
use tokio::{
    io::AsyncReadExt,
    net::{TcpListener, TcpStream},
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};
use zeroize::Zeroizing;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const WAIT: Duration = Duration::from_secs(5);
const HOLDER: [u8; 16] = [0x11; 16];
const HOST: [u8; 16] = [0x22; 16];
const HOST_TEXT: &str = "22222222-2222-2222-2222-222222222222";

fn signer() -> SigningKey {
    SigningKey::from_bytes(&[7; 32])
}

fn channel() -> u8 {
    if rdx_protocol::CHANNEL == "development" {
        1
    } else {
        2
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs()
}

fn signed(mut body: Vec<u8>) -> Vec<u8> {
    let signature = signer().sign(&body);
    body.extend_from_slice(&signature.to_bytes());
    body
}

fn seat() -> String {
    let mut body = b"RDX-WEB-SEAT/1\0\0".to_vec();
    body.push(channel());
    body.extend_from_slice(&HOLDER);
    body.extend_from_slice(&HOST);
    body.extend_from_slice(&(unix_now() + 600).to_be_bytes());
    URL_SAFE_NO_PAD.encode(signed(body))
}

fn grant(host_key: &[u8; 32], browser_key: &[u8; 32], id: u8) -> Vec<u8> {
    let mut body = b"RDX-WEB-GRANT/1\0".to_vec();
    body.push(channel());
    body.push(1);
    body.extend_from_slice(&HOLDER);
    body.extend_from_slice(&HOST);
    body.extend_from_slice(host_key);
    body.extend_from_slice(browser_key);
    body.extend_from_slice(&[id; 16]);
    body.extend_from_slice(&(unix_now() + 60).to_be_bytes());
    body.extend_from_slice(&3600u32.to_be_bytes());
    signed(body)
}

/// A desktop with one picture that takes any pointer.
struct Still;

impl SharedDesktop for Still {
    fn begin(&mut self) -> Result<(), DesktopFault> {
        Ok(())
    }

    fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
        Ok(Some(Picture {
            width: 16,
            height: 16,
            rgba: vec![0x80; 16 * 16 * 4],
        }))
    }

    fn point(&mut self, _: Pointer, _: (u16, u16)) -> Result<(), DesktopFault> {
        Ok(())
    }

    fn end(&mut self) {}
}

/// What a keyboard desktop was handed, in turn.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Typed {
    Key(u16, KeyTransition),
    Point(Pointer),
    End,
}

/// [`Still`]'s screen, on a desktop that applies keys or does not, and that reports every key,
/// pointer and end it was handed.
struct Keyboard {
    applies: bool,
    typed: std_mpsc::Sender<Typed>,
    /// While set, a key is reported and then not returned from, as a desktop busy with a key is.
    held: Arc<AtomicBool>,
}

impl SharedDesktop for Keyboard {
    fn begin(&mut self) -> Result<(), DesktopFault> {
        Ok(())
    }

    fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
        Still.picture()
    }

    fn point(&mut self, pointer: Pointer, _: (u16, u16)) -> Result<(), DesktopFault> {
        let _ = self.typed.send(Typed::Point(pointer));
        Ok(())
    }

    fn end(&mut self) {
        let _ = self.typed.send(Typed::End);
    }

    fn applies_keys(&self) -> bool {
        self.applies
    }

    fn key(&mut self, key: PhysicalKey, transition: KeyTransition) -> Result<(), DesktopFault> {
        let _ = self.typed.send(Typed::Key(key.usage(), transition));
        while self.held.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }
}

struct Host {
    splice: Splice,
    service: GuestService,
    handle: Option<WebHandle>,
    events: std_mpsc::Receiver<WebEvent>,
    host_public: [u8; 32],
    host_private: Zeroizing<[u8; 32]>,
    enabled: Arc<AtomicBool>,
    sound: Arc<AtomicBool>,
    owner: Arc<AtomicBool>,
    passwords: Arc<dyn WebPasswords>,
}

/// A connection password as the host keeps it, and what was asked of its count.
#[derive(Default)]
struct Passwords {
    file: Option<(Vec<u8>, Vec<u8>)>,
    paused: bool,
    said: Mutex<Vec<&'static str>>,
}

impl Passwords {
    fn of(password: &[u8]) -> Self {
        let (setup, record) = register_web_password(password).unwrap().to_bytes();
        Self {
            file: Some((setup.to_vec(), record)),
            ..Self::default()
        }
    }

    fn said(&self) -> Vec<&'static str> {
        self.said.lock().unwrap().clone()
    }
}

impl WebPasswords for Passwords {
    fn current(&self) -> WebPasswordState {
        match &self.file {
            Some((setup, record)) => WebPasswordState::Set(Box::new(
                WebPasswordFile::from_bytes(setup, record).unwrap(),
            )),
            None => WebPasswordState::None,
        }
    }
    fn begin(&self, _: SystemTime) -> WebTry {
        if self.paused {
            self.said.lock().unwrap().push("paused");
            return WebTry::Paused;
        }
        self.said.lock().unwrap().push("counted");
        WebTry::Counted
    }
    fn failed(&self, _: SystemTime) {
        self.said.lock().unwrap().push("failed");
    }
    fn succeeded(&self) {
        self.said.lock().unwrap().push("succeeded");
    }
}

impl Host {
    async fn start() -> Self {
        Self::start_with(Arc::new(Passwords::default())).await
    }

    async fn start_with(passwords: Arc<dyn WebPasswords>) -> Self {
        Self::start_on(passwords, Box::new(Still)).await
    }

    async fn start_on(passwords: Arc<dyn WebPasswords>, desktop: Box<dyn SharedDesktop>) -> Self {
        let splice = Splice::bind_web(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            None,
            signer().verifying_key(),
        )
        .await
        .expect("bind");
        let owner = Arc::new(AtomicBool::new(false));
        let in_session = Arc::clone(&owner);
        let config = ServiceConfig {
            plan_key: SigningKey::from_bytes(&[9; 32]).verifying_key(),
            clock: system_clock(),
            owner_session: Arc::new(move || in_session.load(Ordering::SeqCst)),
            host_name: String::new(),
        };
        let (service, _links) = GuestService::start(config, desktop).expect("start");
        let (host_private, host_public) = web_keypair().expect("a key");
        let enabled = Arc::new(AtomicBool::new(true));
        let sound = Arc::new(AtomicBool::new(false));
        let (_, events) = std_mpsc::channel();
        let mut host = Self {
            splice,
            service,
            handle: None,
            events,
            host_public,
            host_private,
            enabled,
            sound,
            owner,
            passwords,
        };
        host.serve();
        host
    }

    /// Starts the standby again, under the same key.
    fn serve(&mut self) {
        self.serve_as(HOLDER);
    }

    /// Starts the standby again with `holder` as the account this computer is signed in to, its
    /// seat still naming `HOLDER`'s. The runner never does this (a new sign-in turns the standby
    /// off and clears its seat): it stands for a relay that pairs a grant for another account
    /// with this standby.
    fn serve_as(&mut self, holder: [u8; 16]) {
        let relay = format!("ws://{}", self.splice.local_addr());
        self.serve_at(relay, holder);
    }

    /// Starts the standby again, dialling `relay`.
    fn serve_at(&mut self, relay: String, holder: [u8; 16]) {
        let gate = Arc::clone(&self.enabled);
        let sound = Arc::clone(&self.sound);
        let web = WebConfig {
            relay,
            holder,
            host_id: HOST,
            host_private: self.host_private.clone(),
            grant_key: signer().verifying_key(),
            seat: Arc::new(|| Some(seat())),
            enabled: Arc::new(move || gate.load(Ordering::SeqCst)),
            sound: Arc::new(move || sound.load(Ordering::SeqCst)),
            password: Arc::clone(&self.passwords),
        };
        let (handle, events) = self.service.serve_web(web).expect("a standby");
        self.handle = Some(handle);
        self.events = events;
    }

    /// The next event, waited for off the runtime.
    async fn next(&self) -> Option<WebEvent> {
        let events = &self.events;
        tokio::task::block_in_place(|| events.recv_timeout(WAIT).ok())
    }

    async fn expect(&self, wanted: WebEvent) {
        loop {
            match self.next().await {
                Some(event) if event == wanted => return,
                Some(_) => {}
                None => panic!("no {wanted:?}"),
            }
        }
    }
}

struct Page {
    socket: Socket,
    private: Zeroizing<[u8; 32]>,
    grant: Vec<u8>,
}

async fn page(host: &Host, grant_for: impl FnOnce(&[u8; 32]) -> Vec<u8>) -> Page {
    let (private, public) = web_keypair().expect("a key");
    let grant = grant_for(&public);
    let url = format!("ws://{}/w/{HOST_TEXT}?side=guest", host.splice.local_addr());
    let (mut socket, _) = connect_async(url.into_client_request().unwrap())
        .await
        .expect("dial");
    socket
        .send(Message::Binary(grant.clone().into()))
        .await
        .expect("the grant");
    Page {
        socket,
        private,
        grant,
    }
}

async fn binary(socket: &mut Socket) -> Option<Vec<u8>> {
    loop {
        match tokio::time::timeout(WAIT, socket.next()).await {
            Ok(Some(Ok(Message::Binary(bytes)))) => return Some(bytes.to_vec()),
            Ok(Some(Ok(Message::Close(_)) | Err(_)) | None) | Err(_) => return None,
            Ok(Some(Ok(_))) => {}
        }
    }
}

/// The page's side of the handshake: what the host answered, or the error the page read.
async fn handshake(
    page: &mut Page,
    host_key: &[u8; 32],
    psk: &[u8; 32],
) -> Result<GuestAnswer, HandshakeError> {
    handshake_channel(page, host_key, psk)
        .await
        .map(|(answer, _)| answer)
}

/// The handshake, and the page's channel once the host answered.
async fn handshake_channel(
    page: &mut Page,
    host_key: &[u8; 32],
    psk: &[u8; 32],
) -> Result<(GuestAnswer, Channel), HandshakeError> {
    let keys = WebKeys {
        own_private: &page.private,
        peer_public: host_key,
        psk,
        grant: &page.grant,
    };
    let (dial, first) = Dial::start_web(keys)?;
    page.socket
        .send(Message::Binary(first.into()))
        .await
        .expect("message 1");
    let reply = binary(&mut page.socket)
        .await
        .ok_or(HandshakeError::Failed)?;
    let (mut channel, _, proof) = dial.finish(&reply, GuestRequest::new(true))?;
    page.socket
        .send(Message::Binary(proof.into()))
        .await
        .expect("message 3");
    let sealed = binary(&mut page.socket)
        .await
        .ok_or(HandshakeError::Failed)?;
    let answer = GuestAnswer::read(&channel.open(&sealed)?)?;
    Ok((answer, channel))
}

/// A session a page opened on a host whose desktop is a [`Keyboard`] that applies keys or does
/// not, the page's channel, the host's offer, and what the desktop is handed.
struct Typing {
    host: Host,
    page: Page,
    channel: Channel,
    reader: FrameReader,
    offer: u8,
    typed: std_mpsc::Receiver<Typed>,
    /// Set to keep the desktop inside the key it was handed last.
    held: Arc<AtomicBool>,
}

impl Typing {
    async fn open(applies: bool) -> Self {
        Self::open_with(applies, false).await
    }

    async fn open_with(applies: bool, held: bool) -> Self {
        let (sender, typed) = std_mpsc::channel();
        let held = Arc::new(AtomicBool::new(held));
        let keyboard = Keyboard {
            applies,
            typed: sender,
            held: Arc::clone(&held),
        };
        let host = Host::start_on(Arc::new(Passwords::default()), Box::new(keyboard)).await;
        host.expect(WebEvent::Waiting).await;
        let host_key = host.host_public;
        let mut page = page(&host, |browser| grant(&host_key, browser, 1)).await;
        let (answer, channel) = handshake_channel(&mut page, &host_key, &NO_PASSWORD)
            .await
            .expect("let in");
        assert_eq!(answer, GuestAnswer::Accepted { input: true });
        host.expect(WebEvent::Admitted).await;
        let mut typing = Self {
            host,
            page,
            channel,
            reader: FrameReader::default(),
            offer: 0,
            typed,
            held,
        };
        let Media::Offer(offer) = typing.media().await else {
            panic!("the host offers before any frame");
        };
        typing.offer = offer;
        typing
    }

    /// The next offer or whole frame the host sent.
    async fn media(&mut self) -> Media {
        loop {
            let sealed = binary(&mut self.page.socket).await.expect("a message");
            let plain = self.channel.open(&sealed).expect("it opens");
            if let FrameStep::Media(media) = accept(&mut self.reader, &plain).expect("it reads") {
                return media;
            }
        }
    }

    async fn send(&mut self, media: Media) {
        let sealed = self
            .channel
            .seal(&encode(&media).expect("a guest's message"));
        self.page
            .socket
            .send(Message::Binary(sealed.expect("it seals").into()))
            .await
            .expect("sent");
    }

    async fn key(&mut self, usage: u16, transition: KeyTransition) {
        let key = PhysicalKey::new(usage).expect("a usage RDXI carries");
        self.send(Media::Key(Key { key, transition })).await;
    }

    /// What the desktop is handed next.
    async fn next(&self) -> Typed {
        let typed = &self.typed;
        tokio::task::block_in_place(|| typed.recv_timeout(WAIT)).expect("the desktop was handed")
    }
}

const KEY_A: u16 = 0x04;
const KEY_B: u16 = 0x05;
const KEY_C: u16 = 0x06;
const SHIFT_LEFT: u16 = 0xe1;

/// A Web Connect seat sends `x-rdx-lane: 1` so a WebTransport-enabled relay offers it a QUIC
/// datagram lane.
#[tokio::test(flavor = "multi_thread")]
async fn a_web_connect_seat_says_it_can_take_a_lane() {
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut host = Host::start().await;
    drop(host.handle.take());
    host.expect(WebEvent::Stopped).await;
    host.serve_at(format!("ws://{}", relay.local_addr().unwrap()), HOLDER);
    let (mut stream, _) = tokio::time::timeout(WAIT, relay.accept())
        .await
        .expect("a dial in time")
        .unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).await.expect("the request");
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).expect("ASCII").to_ascii_lowercase();
    assert!(head.starts_with("get "), "{head}");
    assert!(head.contains("\r\nupgrade: websocket\r\n"), "{head}");
    assert!(head.contains("\r\nx-rdx-lane: 1\r\n"), "{head}");
}

/// On a splice with a WebTransport endpoint whose UDP port is unreachable (blackholed), a Web
/// Connect host captures the interleaved `lane-offer` during handshake without failing, attempts
/// QUIC without any WS lane fallback, and keeps the WebSocket media stream alive cleanly.
#[cfg(feature = "webtransport")]
#[tokio::test(flavor = "multi_thread")]
async fn web_connect_survives_interleaved_lane_offer_and_keeps_ws_intact_when_quic_fails() {
    use rdx_guest_link::WebTransport;

    let blackhole = std::net::UdpSocket::bind("127.0.0.1:0").expect("blackhole udp");
    let dead_port = blackhole.local_addr().unwrap().port();
    let any = SocketAddr::from(([127, 0, 0, 1], 0));
    let endpoint = WebTransport::self_signed_rig(any, &format!("https://127.0.0.1:{dead_port}"))
        .expect("endpoint");
    let splice = Splice::bind_web_webtransport(any, None, signer().verifying_key(), endpoint)
        .await
        .expect("bind");
    let config = ServiceConfig {
        plan_key: SigningKey::from_bytes(&[9; 32]).verifying_key(),
        clock: system_clock(),
        owner_session: Arc::new(|| false),
        host_name: String::new(),
    };
    let (service, _links) = GuestService::start(config, Box::new(Still)).expect("start");
    let (host_private, host_public) = web_keypair().expect("a key");
    let web = WebConfig {
        relay: format!("ws://{}", splice.local_addr()),
        holder: HOLDER,
        host_id: HOST,
        host_private,
        grant_key: signer().verifying_key(),
        seat: Arc::new(|| Some(seat())),
        enabled: Arc::new(|| true),
        sound: Arc::new(|| false),
        password: rdx_guest_link::no_password(),
    };
    let (_handle, events) = service.serve_web(web).expect("standby");
    let next_event = || tokio::task::block_in_place(|| events.recv_timeout(WAIT).ok());
    while next_event() != Some(WebEvent::Waiting) {}

    let (private, public) = web_keypair().expect("a key");
    let g = grant(&host_public, &public, 7);
    let url = format!("ws://{}/w/{HOST_TEXT}?side=guest", splice.local_addr());
    let (mut socket, _) = connect_async(url.into_client_request().unwrap())
        .await
        .expect("dial");
    socket
        .send(Message::Binary(g.clone().into()))
        .await
        .unwrap();
    let mut page = Page {
        socket,
        private,
        grant: g,
    };
    let (answer, mut channel) = handshake_channel(&mut page, &host_public, &NO_PASSWORD)
        .await
        .expect("handshake succeeds despite interleaved lane-offer");
    assert_eq!(answer, GuestAnswer::Accepted { input: true });
    while next_event() != Some(WebEvent::Admitted) {}

    // Media frames still arrive over the WS stream even though QUIC is blackholed.
    let mut reader = FrameReader::default();
    let mut saw_jpeg = false;
    for _ in 0..8 {
        let sealed = binary(&mut page.socket).await.expect("media frame");
        let plain = channel.open(&sealed).expect("open");
        if matches!(
            accept(&mut reader, &plain),
            Ok(FrameStep::Media(Media::Jpeg(_)))
        ) {
            saw_jpeg = true;
            break;
        }
    }
    assert!(saw_jpeg, "expected JPEG frame over intact WS stream");
    drop(service);
}

/// On a WebTransport-capable relay, the splice sends a `lane-offer` text frame on the host seat
/// right when pairing; `web_password::check` must consume that text frame via `recv_seat` rather
/// than failing the password exchange or burning a password try.
#[cfg(feature = "webtransport")]
#[tokio::test(flavor = "multi_thread")]
async fn web_connect_password_succeeds_with_webtransport_lane_offer() {
    use rdx_guest_link::WebTransport;

    let blackhole = std::net::UdpSocket::bind("127.0.0.1:0").expect("blackhole udp");
    let dead_port = blackhole.local_addr().unwrap().port();
    let any = SocketAddr::from(([127, 0, 0, 1], 0));
    let endpoint = WebTransport::self_signed_rig(any, &format!("https://127.0.0.1:{dead_port}"))
        .expect("endpoint");
    let splice = Splice::bind_web_webtransport(any, None, signer().verifying_key(), endpoint)
        .await
        .expect("bind");
    let config = ServiceConfig {
        plan_key: SigningKey::from_bytes(&[9; 32]).verifying_key(),
        clock: system_clock(),
        owner_session: Arc::new(|| false),
        host_name: String::new(),
    };
    let (service, _links) = GuestService::start(config, Box::new(Still)).expect("start");
    let (host_private, host_public) = web_keypair().expect("a key");
    let passwords = Arc::new(Passwords::of(b"correct horse"));
    let web = WebConfig {
        relay: format!("ws://{}", splice.local_addr()),
        holder: HOLDER,
        host_id: HOST,
        host_private,
        grant_key: signer().verifying_key(),
        seat: Arc::new(|| Some(seat())),
        enabled: Arc::new(|| true),
        sound: Arc::new(|| false),
        password: Arc::clone(&passwords) as Arc<dyn WebPasswords>,
    };
    let (_handle, events) = service.serve_web(web).expect("standby");
    let next_event = || tokio::task::block_in_place(|| events.recv_timeout(WAIT).ok());
    while next_event() != Some(WebEvent::Waiting) {}

    let (private, public) = web_keypair().expect("a key");
    let g = grant(&host_public, &public, 8);
    let url = format!("ws://{}/w/{HOST_TEXT}?side=guest", splice.local_addr());
    let (mut socket, _) = connect_async(url.into_client_request().unwrap())
        .await
        .expect("dial");
    socket
        .send(Message::Binary(g.clone().into()))
        .await
        .unwrap();
    let mut page = Page {
        socket,
        private,
        grant: g,
    };
    assert_eq!(
        with_password(&mut page, &host_public, b"correct horse", None, true).await,
        Ok(GuestAnswer::Accepted { input: true })
    );
    while next_event() != Some(WebEvent::Admitted) {}
    assert_eq!(passwords.said(), ["counted", "succeeded"]);
    drop(service);
}

/// Turning host audio sharing OFF while a Web Connect standby is already running must take effect
/// immediately for subsequent browser sessions without restarting the standby.
#[tokio::test(flavor = "multi_thread")]
async fn turning_sound_off_on_running_standby_stops_capturing_audio_for_next_session() {
    struct SoundAware {
        asked: Arc<AtomicUsize>,
    }
    impl SharedDesktop for SoundAware {
        fn begin(&mut self) -> Result<(), DesktopFault> {
            Ok(())
        }
        fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
            Still.picture()
        }
        fn point(&mut self, _: Pointer, _: (u16, u16)) -> Result<(), DesktopFault> {
            Ok(())
        }
        fn end(&mut self) {}
        fn sound(&mut self) -> Option<SoundFeed> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            None
        }
    }

    let asked = Arc::new(AtomicUsize::new(0));
    let host = Host::start_on(
        Arc::new(Passwords::default()),
        Box::new(SoundAware {
            asked: Arc::clone(&asked),
        }),
    )
    .await;
    host.sound.store(true, Ordering::SeqCst);
    host.expect(WebEvent::Waiting).await;

    let host_key = host.host_public;
    let mut first = page(&host, |browser| grant(&host_key, browser, 10)).await;
    assert_eq!(
        handshake(&mut first, &host_key, &NO_PASSWORD).await,
        Ok(GuestAnswer::Accepted { input: true })
    );
    host.expect(WebEvent::Admitted).await;
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    drop(first);
    host.expect(WebEvent::Waiting).await;

    // Disable audio sharing live without restarting the standby.
    host.sound.store(false, Ordering::SeqCst);
    let mut second = page(&host, |browser| grant(&host_key, browser, 11)).await;
    assert_eq!(
        handshake(&mut second, &host_key, &NO_PASSWORD).await,
        Ok(GuestAnswer::Accepted { input: true })
    );
    host.expect(WebEvent::Admitted).await;
    assert_eq!(
        asked.load(Ordering::SeqCst),
        1,
        "desktop::sound() must not be asked once host audio sharing is turned off"
    );
    drop(second);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_desktop_that_applies_keys_is_offered_them_and_lets_go_of_the_held_ones_at_the_end() {
    let mut typing = Typing::open(true).await;
    assert_eq!(
        typing.offer,
        OFFERS_QUALITY | OFFERS_RECEIVE_PROGRESS | OFFERS_KEYS
    );
    let sent = [
        (KEY_A, KeyTransition::Down),
        (KEY_A, KeyTransition::Up),
        (SHIFT_LEFT, KeyTransition::Down),
        (KEY_B, KeyTransition::Down),
        (KEY_B, KeyTransition::Repeat),
    ];
    for (usage, transition) in sent {
        typing.key(usage, transition).await;
    }
    for (usage, transition) in sent {
        assert_eq!(typing.next().await, Typed::Key(usage, transition));
    }
    // The pointer is taken once a picture was sent, to press a button the guest then holds.
    while !matches!(typing.media().await, Media::Jpeg(_)) {}
    let pressed = Pointer {
        x: 1,
        y: 2,
        down: true,
    };
    typing.send(Media::Pointer(pressed)).await;
    assert_eq!(typing.next().await, Typed::Point(pressed));
    // The session drops what it queued once it ended, so the guest leaves only once its keys
    // and its pointer were handed over.
    typing
        .page
        .socket
        .close(None)
        .await
        .expect("the guest leaves");
    let mut ended = Vec::new();
    loop {
        let next = typing.next().await;
        ended.push(next.clone());
        if next == Typed::End {
            break;
        }
    }
    assert_eq!(
        ended,
        [
            Typed::Point(Pointer {
                down: false,
                ..pressed
            }),
            Typed::Key(KEY_B, KeyTransition::Up),
            Typed::Key(SHIFT_LEFT, KeyTransition::Up),
            Typed::End,
        ]
    );
    typing
        .host
        .expect(WebEvent::SessionEnded(SessionEnd::GuestLeft))
        .await;
}

/// A desktop that does not apply keys is not offered them, and a key its guest sends anyway ends
/// the session as damaged before it reaches the desktop, as an older host ends it over a tag it
/// does not know: a page sends a key only after an offer of keys.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_to_a_desktop_that_does_not_apply_keys_ends_the_session_as_damaged() {
    let mut typing = Typing::open(false).await;
    assert_eq!(typing.offer, OFFERS_QUALITY | OFFERS_RECEIVE_PROGRESS);
    typing.key(KEY_A, KeyTransition::Down).await;
    typing
        .host
        .expect(WebEvent::SessionEnded(SessionEnd::Damaged))
        .await;
    assert_eq!(typing.next().await, Typed::End);
}

/// A key still queued when its session ended never reaches the desktop, as a pointer does not:
/// access taken away ends the session's effect. The keys the guest held come up, once.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_queued_by_a_session_that_has_ended_is_not_handed_to_the_desktop() {
    let mut typing = Typing::open_with(true, true).await;
    for usage in [KEY_A, KEY_B, KEY_C] {
        typing.key(usage, KeyTransition::Down).await;
    }
    // The desktop is inside the first key; the other two wait in its queue.
    assert_eq!(typing.next().await, Typed::Key(KEY_A, KeyTransition::Down));
    typing
        .page
        .socket
        .close(None)
        .await
        .expect("the guest leaves");
    typing
        .host
        .expect(WebEvent::SessionEnded(SessionEnd::GuestLeft))
        .await;
    typing.held.store(false, Ordering::SeqCst);
    assert_eq!(typing.next().await, Typed::Key(KEY_A, KeyTransition::Up));
    assert_eq!(typing.next().await, Typed::End);
}

/// A desktop whose queue is full holds the next key back and the session stops reading the
/// guest meanwhile, so every key arrives, in the order sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_desktop_queue_holds_keys_back_in_order_and_drops_none() {
    let mut typing = Typing::open_with(true, true).await;
    // More than the desktop and its queue and the one the session holds can take.
    let usages: Vec<u16> = (0x04..0x64).collect();
    for usage in &usages {
        typing.key(*usage, KeyTransition::Down).await;
    }
    assert_eq!(
        typing.next().await,
        Typed::Key(usages[0], KeyTransition::Down)
    );
    typing.held.store(false, Ordering::SeqCst);
    for usage in &usages[1..] {
        assert_eq!(typing.next().await, Typed::Key(*usage, KeyTransition::Down));
    }
}

/// How a page that tried a password ended before it was let in.
#[derive(Debug, PartialEq, Eq)]
enum Ended {
    /// The host's one-byte refusal.
    Frame(u8),
    Password(WebPasswordError),
    Handshake(HandshakeError),
    /// The host said nothing more.
    Silent,
}

/// A page with a connection password: message 1 under the grant's browser key (`own`, the
/// page's own key unless another is given), carrying the password's first message, the host's
/// answer, the last message, and the handshake under the exchange's key, unless `use_key` is
/// false.
async fn with_password(
    page: &mut Page,
    host_key: &[u8; 32],
    typed: &[u8],
    own: Option<&[u8; 32]>,
    use_key: bool,
) -> Result<GuestAnswer, Ended> {
    let (login, request) = PagePasswordLogin::start(typed).map_err(Ended::Password)?;
    let private = *own.unwrap_or(&page.private);
    let keys = WebKeys {
        own_private: &private,
        peer_public: host_key,
        psk: &NO_PASSWORD,
        grant: &page.grant,
    };
    let (mut dial, first) = Dial::start_web_with(keys, &request).map_err(Ended::Handshake)?;
    page.socket
        .send(Message::Binary(first.into()))
        .await
        .expect("message 1");
    let answer = binary(&mut page.socket).await.ok_or(Ended::Silent)?;
    if let [byte] = answer[..] {
        return Err(Ended::Frame(byte));
    }
    let (last, psk) = login
        .finish(&answer, &page.grant)
        .map_err(Ended::Password)?;
    page.socket
        .send(Message::Binary(last.into()))
        .await
        .expect("the last message");
    if use_key {
        dial.web_psk(&psk).map_err(Ended::Handshake)?;
    }
    let reply = binary(&mut page.socket).await.ok_or(Ended::Silent)?;
    if let [byte] = reply[..] {
        return Err(Ended::Frame(byte));
    }
    let (mut channel, _, proof) = dial
        .finish(&reply, GuestRequest::new(true))
        .map_err(Ended::Handshake)?;
    page.socket
        .send(Message::Binary(proof.into()))
        .await
        .expect("message 3");
    let sealed = binary(&mut page.socket).await.ok_or(Ended::Silent)?;
    let plain = channel.open(&sealed).map_err(Ended::Handshake)?;
    GuestAnswer::read(&plain).map_err(Ended::Handshake)
}

/// Message 1 without a password, and the host's answer to it, raw.
async fn first_answer(page: &mut Page, host_key: &[u8; 32]) -> Option<Vec<u8>> {
    let keys = WebKeys {
        own_private: &page.private,
        peer_public: host_key,
        psk: &NO_PASSWORD,
        grant: &page.grant,
    };
    let (_dial, first) = Dial::start_web(keys).expect("message 1");
    page.socket
        .send(Message::Binary(first.into()))
        .await
        .expect("message 1");
    binary(&mut page.socket).await
}

/// With a connection password, the page that knows it is let in, each exchange counted as a
/// try before the host answered it.
#[tokio::test(flavor = "multi_thread")]
async fn the_right_password_opens_a_session() {
    let passwords = Arc::new(Passwords::of(b"correct horse"));
    let host = Host::start_with(Arc::clone(&passwords) as Arc<dyn WebPasswords>).await;
    host.expect(WebEvent::Waiting).await;
    let host_key = host.host_public;
    let mut page = page(&host, |browser| grant(&host_key, browser, 1)).await;
    assert_eq!(
        with_password(&mut page, &host_key, b"correct horse", None, true).await,
        Ok(GuestAnswer::Accepted { input: true })
    );
    host.expect(WebEvent::Admitted).await;
    assert_eq!(passwords.said(), ["counted", "succeeded"]);
}

/// A wrong password, a page that sends none, and a page that knows the password but
/// handshakes without its key are each refused; only the exchanges the host answered count,
/// and the page that sent none is told to ask for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_or_missing_password_is_refused_and_counted_once_answered() {
    let passwords = Arc::new(Passwords::of(b"correct horse"));
    let host = Host::start_with(Arc::clone(&passwords) as Arc<dyn WebPasswords>).await;
    host.expect(WebEvent::Waiting).await;
    let host_key = host.host_public;

    let mut wrong = page(&host, |browser| grant(&host_key, browser, 1)).await;
    assert_eq!(
        with_password(&mut wrong, &host_key, b"correct horsf", None, true).await,
        Err(Ended::Password(WebPasswordError::Wrong))
    );
    drop(wrong);
    host.expect(WebEvent::Refused(WebRefusal::Password)).await;
    assert_eq!(passwords.said(), ["counted"]);
    host.expect(WebEvent::Waiting).await;

    let mut skipped = page(&host, |browser| grant(&host_key, browser, 2)).await;
    assert_eq!(first_answer(&mut skipped, &host_key).await, Some(vec![2]));
    drop(skipped);
    host.expect(WebEvent::Refused(WebRefusal::PasswordNeeded))
        .await;
    assert_eq!(passwords.said(), ["counted"]);
    host.expect(WebEvent::Waiting).await;

    let mut keyless = page(&host, |browser| grant(&host_key, browser, 3)).await;
    // The pre-shared key comes in at the handshake's second message, which this page cannot
    // read without it.
    assert!(matches!(
        with_password(&mut keyless, &host_key, b"correct horse", None, false).await,
        Err(Ended::Handshake(_))
    ));
    drop(keyless);
    host.expect(WebEvent::Refused(WebRefusal::Handshake)).await;
    assert_eq!(passwords.said(), ["counted", "counted", "succeeded"]);
}

/// Whoever holds a grant but not the browser key it names, as the relay that carries it does,
/// gets no answer to a password try and spends none of the computer's tries.
#[tokio::test(flavor = "multi_thread")]
async fn a_password_try_without_the_grant_s_browser_key_is_neither_answered_nor_counted() {
    let passwords = Arc::new(Passwords::of(b"correct horse"));
    let host = Host::start_with(Arc::clone(&passwords) as Arc<dyn WebPasswords>).await;
    host.expect(WebEvent::Waiting).await;
    let host_key = host.host_public;
    let (relay, _) = web_keypair().expect("a key");
    let mut page = page(&host, |browser| grant(&host_key, browser, 1)).await;
    assert_eq!(
        with_password(&mut page, &host_key, b"correct horse", Some(&relay), true).await,
        Err(Ended::Frame(0))
    );
    host.expect(WebEvent::Refused(WebRefusal::Handshake)).await;
    assert!(passwords.said().is_empty(), "{:?}", passwords.said());
}

/// A paused password answers no exchange and says so, and a password file that cannot be read
/// admits nobody.
#[tokio::test(flavor = "multi_thread")]
async fn a_paused_or_unreadable_password_admits_nobody() {
    let mut paused = Passwords::of(b"correct horse");
    paused.paused = true;
    let host = Host::start_with(Arc::new(paused)).await;
    host.expect(WebEvent::Waiting).await;
    let host_key = host.host_public;
    let mut page_one = page(&host, |browser| grant(&host_key, browser, 1)).await;
    assert_eq!(
        with_password(&mut page_one, &host_key, b"correct horse", None, true).await,
        Err(Ended::Frame(1))
    );
    host.expect(WebEvent::Refused(WebRefusal::PasswordPaused))
        .await;

    struct Unreadable;
    impl WebPasswords for Unreadable {
        fn current(&self) -> WebPasswordState {
            WebPasswordState::Unreadable
        }
        fn begin(&self, _: SystemTime) -> WebTry {
            WebTry::Counted
        }
        fn failed(&self, _: SystemTime) {}
        fn succeeded(&self) {}
    }
    let host = Host::start_with(Arc::new(Unreadable)).await;
    host.expect(WebEvent::Waiting).await;
    let host_key = host.host_public;
    let mut page_two = page(&host, |browser| grant(&host_key, browser, 1)).await;
    assert_eq!(
        with_password(&mut page_two, &host_key, b"correct horse", None, true).await,
        Err(Ended::Frame(0))
    );
    host.expect(WebEvent::Refused(WebRefusal::PasswordUnreadable))
        .await;
}

/// A browser with a grant for this computer and its key is let in with input, and stopping the
/// standby ends the session at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_grant_for_this_computer_opens_a_session_and_a_stop_ends_it() {
    let mut host = Host::start().await;
    host.expect(WebEvent::Waiting).await;
    let host_key = host.host_public;
    let mut page = page(&host, |browser| grant(&host_key, browser, 1)).await;
    assert_eq!(
        handshake(&mut page, &host_key, &NO_PASSWORD).await,
        Ok(GuestAnswer::Accepted { input: true })
    );
    host.expect(WebEvent::Admitted).await;
    drop(host.handle.take());
    host.expect(WebEvent::SessionEnded(SessionEnd::LinkOff))
        .await;
    host.expect(WebEvent::Stopped).await;
    // The page's socket closes with the session.
    while binary(&mut page.socket).await.is_some() {}
    drop(host.service);
}

/// A grant for another key of this computer, a grant used before, a grant that arrives while
/// "RDX Hosted" is off, and a grant for another account than the one this computer is signed in
/// to, which a relay pairs with its standby, are each refused with the one refusal, before any
/// offer, and the standby waits again. The account's refusal is what lets only this computer's
/// own account have its input reach, on an elevated Windows host, the windows that run as
/// administrator.
#[tokio::test(flavor = "multi_thread")]
async fn the_host_refuses_another_key_a_used_grant_and_a_grant_while_off() {
    let mut host = Host::start().await;
    host.expect(WebEvent::Waiting).await;
    let host_key = host.host_public;

    let mut stranger = page(&host, |browser| grant(&[0x99; 32], browser, 1)).await;
    assert_eq!(binary(&mut stranger.socket).await, Some(vec![0]));
    host.expect(WebEvent::Refused(WebRefusal::Grant(
        GrantRefusal::OtherHost,
    )))
    .await;
    host.expect(WebEvent::Waiting).await;

    // A page that drops after its grant: the grant is taken, so it opens nothing again.
    let first = page(&host, |browser| grant(&host_key, browser, 2)).await;
    let used = first.grant.clone();
    drop(first);
    host.expect(WebEvent::Refused(WebRefusal::Handshake)).await;
    host.expect(WebEvent::Waiting).await;
    let mut again = page(&host, |_| used).await;
    assert_eq!(binary(&mut again.socket).await, Some(vec![0]));
    host.expect(WebEvent::Refused(WebRefusal::Grant(GrantRefusal::Replayed)))
        .await;
    host.expect(WebEvent::Waiting).await;

    host.enabled.store(false, Ordering::SeqCst);
    let mut off = page(&host, |browser| grant(&host_key, browser, 3)).await;
    assert_eq!(binary(&mut off.socket).await, Some(vec![0]));
    host.expect(WebEvent::Refused(WebRefusal::Off)).await;

    // A relay pairs a grant for another account with this standby: a standby whose computer is
    // signed in to another account, its seat still naming the grant's, stands for that.
    host.enabled.store(true, Ordering::SeqCst);
    drop(host.handle.take());
    host.expect(WebEvent::Stopped).await;
    host.serve_as([0x33; 16]);
    host.expect(WebEvent::Waiting).await;
    let mut other_account = page(&host, |browser| grant(&host_key, browser, 4)).await;
    assert_eq!(binary(&mut other_account.socket).await, Some(vec![0]));
    host.expect(WebEvent::Refused(WebRefusal::Grant(
        GrantRefusal::OtherAccount,
    )))
    .await;
}

/// A page that does not hold the browser key its grant names cannot finish the handshake.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_without_the_grant_s_browser_key_is_not_let_in() {
    let host = Host::start().await;
    host.expect(WebEvent::Waiting).await;
    let host_key = host.host_public;
    let (_, someone_else) = web_keypair().expect("a key");
    let mut page = page(&host, |_| grant(&host_key, &someone_else, 1)).await;
    assert!(handshake(&mut page, &host_key, &NO_PASSWORD).await.is_err());
    host.expect(WebEvent::Refused(WebRefusal::Handshake)).await;
}

/// A standby started again still knows the grants the one before it took, so the relay cannot
/// open a second session with a grant by waiting for the host to come back.
#[tokio::test(flavor = "multi_thread")]
async fn a_standby_started_again_refuses_a_grant_taken_before() {
    let mut host = Host::start().await;
    host.expect(WebEvent::Waiting).await;
    let host_key = host.host_public;
    let first = page(&host, |browser| grant(&host_key, browser, 5)).await;
    let used = first.grant.clone();
    drop(first);
    host.expect(WebEvent::Refused(WebRefusal::Handshake)).await;
    drop(host.handle.take());
    host.expect(WebEvent::Stopped).await;
    host.serve();
    host.expect(WebEvent::Waiting).await;
    let mut again = page(&host, |_| used).await;
    assert_eq!(binary(&mut again.socket).await, Some(vec![0]));
    host.expect(WebEvent::Refused(WebRefusal::Grant(GrantRefusal::Replayed)))
        .await;
}

/// Stopping the service stops its standby: the standby says so, and the relay no longer holds
/// it.
#[tokio::test(flavor = "multi_thread")]
async fn stopping_the_service_stops_its_standby() {
    let mut host = Host::start().await;
    host.expect(WebEvent::Waiting).await;
    let handle = host.handle.take();
    let service = std::mem::replace(
        &mut host.service,
        GuestService::start(
            ServiceConfig {
                plan_key: SigningKey::from_bytes(&[9; 32]).verifying_key(),
                clock: system_clock(),
                owner_session: Arc::new(|| false),
                host_name: String::new(),
            },
            Box::new(Still),
        )
        .expect("start")
        .0,
    );
    tokio::task::block_in_place(|| service.stop());
    host.expect(WebEvent::Stopped).await;
    drop(handle);
}

/// While one of the owner's own sessions holds this computer, a browser with a good grant and
/// both keys is refused after the handshake, and the standby waits again.
#[tokio::test(flavor = "multi_thread")]
async fn a_browser_is_refused_while_the_owner_s_own_session_holds_the_computer() {
    let host = Host::start().await;
    host.expect(WebEvent::Waiting).await;
    host.owner.store(true, Ordering::SeqCst);
    let host_key = host.host_public;
    let mut page = page(&host, |browser| grant(&host_key, browser, 6)).await;
    assert!(handshake(&mut page, &host_key, &NO_PASSWORD).await.is_err());
    host.expect(WebEvent::Refused(WebRefusal::OwnerSession))
        .await;
    host.expect(WebEvent::Waiting).await;
}

mod hosted {
    //! The standby as a host process runs it: on the guest-link host (`control::GuestHost`) that
    //! also answers `rdx host guest`.
    use super::*;
    use rdx_control::guest::{GuestLinks, GuestOpenRefusal};
    use rdx_guest_link::control::{GuestHost, OnWeb, Start};

    struct Hosted {
        splice: Splice,
        host: GuestHost,
        _states: std_mpsc::Receiver<Option<GuestLinks>>,
        host_private: Zeroizing<[u8; 32]>,
        host_public: [u8; 32],
    }

    fn start_with(refusal: Option<GuestOpenRefusal>, splice: Splice) -> Hosted {
        let start: Start = Box::new(move || {
            if let Some(refusal) = refusal {
                return Err(refusal);
            }
            let config = ServiceConfig {
                plan_key: SigningKey::from_bytes(&[9; 32]).verifying_key(),
                clock: system_clock(),
                owner_session: Arc::new(|| false),
                host_name: String::new(),
            };
            Ok((config, Box::new(Still) as Box<dyn SharedDesktop>))
        });
        let (said, states) = std_mpsc::channel();
        let host = GuestHost::start(
            start,
            Box::new(move |state| {
                let _ = said.send(state);
            }),
        )
        .expect("start");
        let (host_private, host_public) = web_keypair().expect("a key");
        Hosted {
            splice,
            host,
            _states: states,
            host_private,
            host_public,
        }
    }

    impl Hosted {
        fn serve(&self) -> std_mpsc::Receiver<WebEvent> {
            let (told, events) = std_mpsc::channel();
            let on_web: OnWeb = Box::new(move |event| {
                let _ = told.send(event);
            });
            let config = WebConfig {
                relay: format!("ws://{}", self.splice.local_addr()),
                holder: HOLDER,
                host_id: HOST,
                host_private: self.host_private.clone(),
                grant_key: signer().verifying_key(),
                seat: Arc::new(|| Some(seat())),
                enabled: Arc::new(|| true),
                sound: Arc::new(|| false),
                password: rdx_guest_link::no_password(),
            };
            self.host.serve_web(Some((config, on_web)));
            events
        }
    }

    fn next(events: &std_mpsc::Receiver<WebEvent>) -> Option<WebEvent> {
        tokio::task::block_in_place(|| events.recv_timeout(WAIT).ok())
    }

    async fn splice() -> Splice {
        Splice::bind_web(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            None,
            signer().verifying_key(),
        )
        .await
        .expect("bind")
    }

    /// One standby at a time: a second start stops the first, which says so before the second
    /// waits, and a stop ends its session and says so too.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_host_runs_one_standby_and_a_stop_ends_its_session() {
        let hosted = start_with(None, splice().await);
        let first = hosted.serve();
        assert_eq!(next(&first), Some(WebEvent::Waiting));
        let second = hosted.serve();
        assert_eq!(next(&first), Some(WebEvent::Stopped));
        assert_eq!(next(&second), Some(WebEvent::Waiting));

        let host_key = hosted.host_public;
        let (private, public) = web_keypair().expect("a key");
        let grant = grant(&host_key, &public, 9);
        let url = format!(
            "ws://{}/w/{HOST_TEXT}?side=guest",
            hosted.splice.local_addr()
        );
        let (mut socket, _) = connect_async(url.into_client_request().unwrap())
            .await
            .expect("dial");
        socket
            .send(Message::Binary(grant.clone().into()))
            .await
            .expect("the grant");
        let mut page = Page {
            socket,
            private,
            grant,
        };
        assert_eq!(
            handshake(&mut page, &host_key, &NO_PASSWORD).await,
            Ok(GuestAnswer::Accepted { input: true })
        );
        assert_eq!(next(&second), Some(WebEvent::Admitted));
        hosted.host.serve_web(None);
        assert_eq!(
            next(&second),
            Some(WebEvent::SessionEnded(SessionEnd::LinkOff))
        );
        assert_eq!(next(&second), Some(WebEvent::Stopped));
    }

    /// A host whose service cannot start says at once that its standby stopped.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_standby_on_a_host_that_cannot_start_says_it_stopped() {
        let hosted = start_with(Some(GuestOpenRefusal::HostStartFailed), splice().await);
        let events = hosted.serve();
        assert_eq!(next(&events), Some(WebEvent::Stopped));
    }
}
