//! Reverse viewer-to-host microphone contracts across guest links and Web Connect:
//! - Minting with `Control::ViewOnly` + `mic: true` is strictly refused (`MicRequiresInput`).
//! - Links minted with `mic: false` omit `OFFERS_EXT_MICROPHONE` and `HOST_CAP_DATAGRAM_MIC`,
//!   and close as `Damaged` if the guest sends `MicRequest` or `MicAudio`.
//! - Links minted with `Control::Input` + `mic: true` advertise both flags, round-trip
//!   `MicRequest` -> `MicState` -> deduplicated `MicAudio` (plus reset epochs and async host-off
//!   state updates), and call `MicSink::end()` on teardown.
//! - Web Connect offers `OFFERS_EXT_MICROPHONE` only when `web_mic` is enabled.

use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc, Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ed25519_dalek::{Signer, SigningKey};
use futures_util::{SinkExt, StreamExt};
use rdx_control::guest::GuestOpenRefusal;
use rdx_guest::{
    accept, guest::Dial, web_keypair, Control, FrameReader, FrameStep, GuestAnswer, GuestLink,
    GuestRequest, Media, MicAudio, MicHostState, MicRequest, MicRequestFlags, MicRequestState,
    MicState, MicStateFlags, PageSession, PageStep, Picture, Pointer, WebKeys,
    MIC_CODEC_OPUS_MONO_20MS, NO_PASSWORD, OFFERS_EXT_MICROPHONE,
};
use rdx_guest_link::{
    no_password, sign, system_clock, DesktopFault, GuestService, LinkEventKind, MicFeed, MicSink,
    MintRefusal, MintRequest, Minted, ServiceConfig, SessionEnd, SharedDesktop, Splice, WebConfig,
    WebEvent,
};
use tokio::sync::mpsc;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
};

const WAIT: Duration = Duration::from_secs(10);
const HOLDER: [u8; 16] = [0x11; 16];
const HOST: [u8; 16] = [0x22; 16];
const HOST_TEXT: &str = "22222222-2222-2222-2222-222222222222";

#[derive(Debug, Clone, PartialEq, Eq)]
enum MicSeen {
    Request(MicRequest),
    Audio(MicAudio),
    Ended,
}

struct RecordingMicSink {
    events: mpsc::UnboundedSender<MicSeen>,
    reply_state: MicHostState,
}

impl MicSink for RecordingMicSink {
    fn on_request(&mut self, request: MicRequest) -> Option<MicState> {
        let _ = self.events.send(MicSeen::Request(request));
        let state = match request.state {
            MicRequestState::Off => MicHostState::Ready,
            MicRequestState::Active | MicRequestState::PushToTalk => self.reply_state,
        };
        Some(MicState {
            state,
            flags: MicStateFlags { accepts_10ms: true },
        })
    }

    fn on_audio(&mut self, audio: MicAudio) {
        let _ = self.events.send(MicSeen::Audio(audio));
    }

    fn end(&mut self) {
        let _ = self.events.send(MicSeen::Ended);
    }
}

struct MicDesktop {
    events: mpsc::UnboundedSender<MicSeen>,
    states: Arc<std::sync::Mutex<Option<mpsc::Receiver<MicState>>>>,
    reply_state: MicHostState,
}

impl MicDesktop {
    fn new(
        events: mpsc::UnboundedSender<MicSeen>,
        states: Option<mpsc::Receiver<MicState>>,
        reply_state: MicHostState,
    ) -> Self {
        Self {
            events,
            states: Arc::new(std::sync::Mutex::new(states)),
            reply_state,
        }
    }
}

impl SharedDesktop for MicDesktop {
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

    fn mic(&mut self) -> Option<MicFeed> {
        let sink = Box::new(RecordingMicSink {
            events: self.events.clone(),
            reply_state: self.reply_state,
        });
        match self.states.lock().unwrap().take() {
            Some(states) => Some(MicFeed::with_states(sink, states)),
            None => Some(MicFeed::new(sink)),
        }
    }
}

fn plan_key() -> SigningKey {
    SigningKey::from_bytes(&[0x33; 32])
}

fn valid_plan() -> Vec<u8> {
    sign(
        SystemTime::now() + Duration::from_secs(7200),
        &[9; 16],
        &plan_key(),
    )
    .expect("sign plan")
}

fn link_of(minted: &Minted) -> GuestLink {
    let (path, fragment) = minted.url.split_once('#').expect("fragment");
    let id = path.rsplit('/').next().expect("id");
    GuestLink::parse(id.as_bytes(), fragment.as_bytes()).expect("link")
}

async fn next_binary<S>(read: &mut S) -> Option<Vec<u8>>
where
    S: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        match tokio::time::timeout(WAIT, read.next()).await {
            Ok(Some(Ok(Message::Binary(bytes)))) => return Some(bytes.to_vec()),
            Ok(Some(Ok(Message::Close(_)) | Err(_)) | None) | Err(_) => return None,
            Ok(Some(Ok(_))) => {}
        }
    }
}

async fn wait_link_event(
    events: &std_mpsc::Receiver<rdx_guest_link::LinkEvent>,
    wanted: impl Fn(&LinkEventKind) -> bool,
) -> LinkEventKind {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        match events.try_recv() {
            Ok(event) if wanted(&event.kind) => return event.kind,
            Ok(_) => {}
            Err(std_mpsc::TryRecvError::Empty) => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for link event"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err(std_mpsc::TryRecvError::Disconnected) => panic!("event channel closed"),
        }
    }
}

async fn admit_guest(
    splice_addr: SocketAddr,
    link: &GuestLink,
    input: bool,
) -> (
    PageSession,
    futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        Message,
    >,
    futures_util::stream::SplitStream<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    >,
) {
    let id = link.id().text();
    let fragment = link.fragment();
    let (mut page, hello) =
        PageSession::start(id.as_bytes(), fragment.as_bytes(), GuestRequest::new(input))
            .expect("page start");
    let url = format!("ws://{splice_addr}/g/{id}?side=guest");
    let (socket, _) = connect_async(url).await.expect("dial guest");
    let (mut write, mut read) = socket.split();
    write
        .send(Message::Binary(hello.into()))
        .await
        .expect("hello");
    let reply = next_binary(&mut read).await.expect("host reply");
    let PageStep::Send(proof) = page.take(&reply).expect("msg2") else {
        panic!("expected proof");
    };
    write
        .send(Message::Binary(proof.into()))
        .await
        .expect("proof");
    let sealed = next_binary(&mut read).await.expect("answer");
    let PageStep::Answer(_) = page.take(&sealed).expect("answer") else {
        panic!("expected answer");
    };
    (page, write, read)
}

async fn read_offer_ext<S>(page: &mut PageSession, read: &mut S) -> u16
where
    S: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        assert!(tokio::time::Instant::now() < deadline, "no OfferExt");
        let bytes = next_binary(read).await.expect("binary frame");
        if let PageStep::Media(Media::OfferExt(bits)) = page.take(&bytes).expect("page take") {
            return bits;
        }
    }
}

#[tokio::test]
async fn view_only_mint_with_mic_is_strictly_refused() {
    let splice = Splice::bind(SocketAddr::from(([127, 0, 0, 1], 0)), None)
        .await
        .expect("splice");
    let (mic_tx, _mic_rx) = mpsc::unbounded_channel();
    let config = ServiceConfig {
        plan_key: plan_key().verifying_key(),
        clock: system_clock(),
        owner_session: Arc::new(|| false),
        host_name: String::new(),
    };
    let (service, _events) = GuestService::start(
        config,
        Box::new(MicDesktop::new(mic_tx, None, MicHostState::Active)),
    )
    .expect("service");
    let plan = valid_plan();
    let result = service.mint(&MintRequest {
        splice: &format!("ws://{}", splice.local_addr()),
        page: "http://127.0.0.1:9",
        plan: &plan,
        seconds: 3600,
        control: Control::ViewOnly,
        sound: false,
        mic: true,
        billing: None,
    });
    assert_eq!(result.err(), Some(MintRefusal::MicRequiresInput));
    assert_eq!(
        GuestOpenRefusal::from(MintRefusal::MicRequiresInput),
        GuestOpenRefusal::MicRequiresInput
    );
    service.stop();
}

#[tokio::test]
async fn input_link_without_mic_omits_offer_and_closes_damaged_on_mic_request() {
    let splice = Splice::bind(SocketAddr::from(([127, 0, 0, 1], 0)), None)
        .await
        .expect("splice");
    let (mic_tx, mut mic_rx) = mpsc::unbounded_channel();
    let config = ServiceConfig {
        plan_key: plan_key().verifying_key(),
        clock: system_clock(),
        owner_session: Arc::new(|| false),
        host_name: String::new(),
    };
    let (service, events) = GuestService::start(
        config,
        Box::new(MicDesktop::new(mic_tx, None, MicHostState::Active)),
    )
    .expect("service");
    let plan = valid_plan();
    let minted = service
        .mint(&MintRequest {
            splice: &format!("ws://{}", splice.local_addr()),
            page: "http://127.0.0.1:9",
            plan: &plan,
            seconds: 3600,
            control: Control::Input,
            sound: false,
            mic: false,
            billing: None,
        })
        .expect("mint");
    wait_link_event(&events, |kind| *kind == LinkEventKind::Waiting).await;

    let link = link_of(&minted);
    let (mut page, mut write, mut read) = admit_guest(splice.local_addr(), &link, true).await;
    assert!(
        !page.host_supports_datagram_mic(),
        "mic: false must not advertise HOST_CAP_DATAGRAM_MIC"
    );
    let ext = read_offer_ext(&mut page, &mut read).await;
    assert_eq!(
        ext & OFFERS_EXT_MICROPHONE,
        0,
        "mic: false must not offer OFFERS_EXT_MICROPHONE"
    );

    let sealed = page
        .seal(&Media::MicRequest(MicRequest {
            state: MicRequestState::Active,
            flags: MicRequestFlags::default(),
        }))
        .expect("seal");
    write
        .send(Message::Binary(sealed.into()))
        .await
        .expect("send mic request");

    let ended = wait_link_event(&events, |kind| {
        matches!(kind, LinkEventKind::SessionEnded(_))
    })
    .await;
    assert_eq!(ended, LinkEventKind::SessionEnded(SessionEnd::Damaged));
    assert!(
        mic_rx.try_recv().is_err(),
        "desktop mic sink must never be created or invoked when mic: false"
    );
    service.stop();
}

#[tokio::test]
async fn input_link_with_mic_round_trips_signaling_audio_dedupe_and_teardown() {
    let splice = Splice::bind(SocketAddr::from(([127, 0, 0, 1], 0)), None)
        .await
        .expect("splice");
    let (mic_tx, mut mic_rx) = mpsc::unbounded_channel();
    let (state_tx, state_rx) = mpsc::channel(4);
    let config = ServiceConfig {
        plan_key: plan_key().verifying_key(),
        clock: system_clock(),
        owner_session: Arc::new(|| false),
        host_name: String::new(),
    };
    let (service, events) = GuestService::start(
        config,
        Box::new(MicDesktop::new(
            mic_tx,
            Some(state_rx),
            MicHostState::Active,
        )),
    )
    .expect("service");
    let plan = valid_plan();
    let minted = service
        .mint(&MintRequest {
            splice: &format!("ws://{}", splice.local_addr()),
            page: "http://127.0.0.1:9",
            plan: &plan,
            seconds: 3600,
            control: Control::Input,
            sound: false,
            mic: true,
            billing: None,
        })
        .expect("mint");
    wait_link_event(&events, |kind| *kind == LinkEventKind::Waiting).await;

    let link = link_of(&minted);
    let (mut page, mut write, mut read) = admit_guest(splice.local_addr(), &link, true).await;
    assert!(
        page.host_supports_datagram_mic(),
        "mic: true must advertise HOST_CAP_DATAGRAM_MIC"
    );
    let ext = read_offer_ext(&mut page, &mut read).await;
    assert_ne!(
        ext & OFFERS_EXT_MICROPHONE,
        0,
        "mic: true must offer OFFERS_EXT_MICROPHONE"
    );

    let req = MicRequest {
        state: MicRequestState::Active,
        flags: MicRequestFlags {
            prefer_10ms: false,
            viewer_aec_active: true,
        },
    };
    let sealed = page.seal(&Media::MicRequest(req)).expect("seal");
    write
        .send(Message::Binary(sealed.into()))
        .await
        .expect("send request");

    let state = loop {
        let bytes = next_binary(&mut read).await.expect("frame");
        if let PageStep::Media(Media::MicState(state)) = page.take(&bytes).expect("take") {
            break state;
        }
    };
    assert_eq!(
        state,
        MicState {
            state: MicHostState::Active,
            flags: MicStateFlags { accepts_10ms: true },
        }
    );
    assert_eq!(
        tokio::time::timeout(WAIT, mic_rx.recv())
            .await
            .expect("request event"),
        Some(MicSeen::Request(req))
    );

    // Send seq 10, duplicate seq 10 (must be dropped), and reset seq 0 (new epoch, accepted).
    let frame1 = MicAudio {
        seq: 10,
        capture_us: 20_000,
        codec: MIC_CODEC_OPUS_MONO_20MS,
        reset: false,
        pause: false,
        opus: vec![0xaa, 0xbb, 0xcc],
    };
    let frame_reset = MicAudio {
        seq: 0,
        capture_us: 40_000,
        codec: MIC_CODEC_OPUS_MONO_20MS,
        reset: true,
        pause: false,
        opus: vec![0x11, 0x22],
    };
    for audio in [&frame1, &frame1, &frame_reset] {
        let sealed = page
            .seal(&Media::MicAudio(audio.clone()))
            .expect("seal audio");
        write
            .send(Message::Binary(sealed.into()))
            .await
            .expect("send audio");
    }
    assert_eq!(
        tokio::time::timeout(WAIT, mic_rx.recv())
            .await
            .expect("first audio"),
        Some(MicSeen::Audio(frame1))
    );
    assert_eq!(
        tokio::time::timeout(WAIT, mic_rx.recv())
            .await
            .expect("reset audio"),
        Some(MicSeen::Audio(frame_reset))
    );

    // Push an async HostOff state update; subsequent audio must be dropped until Active again.
    let off = MicState {
        state: MicHostState::HostOff,
        flags: MicStateFlags::default(),
    };
    state_tx.send(off).await.expect("push host off");
    let heard_off = loop {
        let bytes = next_binary(&mut read).await.expect("frame");
        if let PageStep::Media(Media::MicState(state)) = page.take(&bytes).expect("take") {
            break state;
        }
    };
    assert_eq!(heard_off, off);

    let post_off = MicAudio {
        seq: 1,
        capture_us: 60_000,
        codec: MIC_CODEC_OPUS_MONO_20MS,
        reset: false,
        pause: false,
        opus: vec![0x99],
    };
    let sealed = page.seal(&Media::MicAudio(post_off)).expect("seal");
    write
        .send(Message::Binary(sealed.into()))
        .await
        .expect("send post-off audio");

    // Closing the guest socket tears down the session and calls MicSink::end() without leaking
    // the post-HostOff frame.
    drop(write);
    drop(read);
    assert_eq!(
        tokio::time::timeout(WAIT, mic_rx.recv())
            .await
            .expect("ended event"),
        Some(MicSeen::Ended)
    );
    service.stop();
}

fn web_signer() -> SigningKey {
    SigningKey::from_bytes(&[7; 32])
}

fn web_channel() -> u8 {
    if rdx_protocol::CHANNEL == "development" {
        1
    } else {
        2
    }
}

fn web_signed(mut body: Vec<u8>) -> Vec<u8> {
    let sig = web_signer().sign(&body);
    body.extend_from_slice(&sig.to_bytes());
    body
}

fn web_seat() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let mut body = b"RDX-WEB-SEAT/1\0\0".to_vec();
    body.push(web_channel());
    body.extend_from_slice(&HOLDER);
    body.extend_from_slice(&HOST);
    body.extend_from_slice(&(now + 600).to_be_bytes());
    URL_SAFE_NO_PAD.encode(web_signed(body))
}

fn web_grant(host_key: &[u8; 32], browser_key: &[u8; 32], id: u8) -> Vec<u8> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let mut body = b"RDX-WEB-GRANT/1\0".to_vec();
    body.push(web_channel());
    body.push(1);
    body.extend_from_slice(&HOLDER);
    body.extend_from_slice(&HOST);
    body.extend_from_slice(host_key);
    body.extend_from_slice(browser_key);
    body.extend_from_slice(&[id; 16]);
    body.extend_from_slice(&(now + 60).to_be_bytes());
    body.extend_from_slice(&3600u32.to_be_bytes());
    web_signed(body)
}

async fn web_connect_offer_ext(web_mic_enabled: bool) -> u16 {
    let splice = Splice::bind_web(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        None,
        web_signer().verifying_key(),
    )
    .await
    .expect("bind web splice");
    let (mic_tx, _mic_rx) = mpsc::unbounded_channel();
    let config = ServiceConfig {
        plan_key: plan_key().verifying_key(),
        clock: system_clock(),
        owner_session: Arc::new(|| false),
        host_name: String::new(),
    };
    let (service, _links) = GuestService::start(
        config,
        Box::new(MicDesktop::new(mic_tx, None, MicHostState::Active)),
    )
    .expect("service");
    service.set_web_mic(web_mic_enabled);

    let (host_private, host_public) = web_keypair().expect("host keypair");
    let enabled = Arc::new(AtomicBool::new(true));
    let web = WebConfig {
        relay: format!("ws://{}", splice.local_addr()),
        holder: HOLDER,
        host_id: HOST,
        host_private,
        grant_key: web_signer().verifying_key(),
        seat: Arc::new(|| Some(web_seat())),
        enabled: Arc::new(move || enabled.load(Ordering::SeqCst)),
        sound: Arc::new(|| false),
        password: no_password(),
    };
    let (handle, web_events) = service.serve_web(web).expect("serve web");
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        match web_events.try_recv() {
            Ok(WebEvent::Waiting) => break,
            Ok(_) => {}
            Err(std_mpsc::TryRecvError::Empty) => {
                assert!(tokio::time::Instant::now() < deadline, "web never waited");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err(std_mpsc::TryRecvError::Disconnected) => panic!("web events closed"),
        }
    }

    let (browser_private, browser_public) = web_keypair().expect("browser keypair");
    let grant = web_grant(&host_public, &browser_public, 0x42);
    let url = format!("ws://{}/w/{HOST_TEXT}?side=guest", splice.local_addr());
    let (mut socket, _) = connect_async(url.into_client_request().unwrap())
        .await
        .expect("dial web");
    socket
        .send(Message::Binary(grant.clone().into()))
        .await
        .expect("send grant");

    let keys = WebKeys {
        own_private: &browser_private,
        peer_public: &host_public,
        psk: &NO_PASSWORD,
        grant: &grant,
    };
    let (dial, first) = Dial::start_web(keys).expect("start_web");
    socket
        .send(Message::Binary(first.into()))
        .await
        .expect("msg1");
    let reply = next_binary(&mut socket).await.expect("msg2");
    let (mut channel, _, proof) = dial
        .finish(&reply, GuestRequest::new(true))
        .expect("finish");
    socket
        .send(Message::Binary(proof.into()))
        .await
        .expect("msg3");
    let sealed = next_binary(&mut socket).await.expect("answer");
    let _answer = GuestAnswer::read(&channel.open(&sealed).expect("open answer")).expect("answer");

    let mut reader = FrameReader::default();
    let offer_ext = loop {
        let frame = next_binary(&mut socket).await.expect("frame");
        let plain = channel.open(&frame).expect("open frame");
        if let FrameStep::Media(Media::OfferExt(bits)) = accept(&mut reader, &plain).expect("take")
        {
            break bits;
        }
    };
    drop(socket);
    drop(handle);
    service.stop();
    offer_ext
}

#[tokio::test]
async fn web_connect_respects_set_web_mic_toggle() {
    let ext_on = web_connect_offer_ext(true).await;
    assert_ne!(
        ext_on & OFFERS_EXT_MICROPHONE,
        0,
        "Web Connect must offer OFFERS_EXT_MICROPHONE when web_mic is enabled"
    );
    let ext_off = web_connect_offer_ext(false).await;
    assert_eq!(
        ext_off & OFFERS_EXT_MICROPHONE,
        0,
        "Web Connect must omit OFFERS_EXT_MICROPHONE when web_mic is disabled"
    );
}
