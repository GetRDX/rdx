//! The guest datagram lane at a splice with a WebTransport endpoint, as a host's seat and lane,
//! a guest's page and its carrier, and billing's `report-relay` meet it (§10 and §11 of
//! `docs/superpowers/specs/2026-11-18-guest-datagram-lane-design.md`).
//!
//! The page's side of a carrier is a real WebTransport client on quinn, at the 1200-byte MTU a
//! browser starts at and with the 20-byte connection ids that leave a datagram the least room.
//! Every test runs on a paused clock; QUIC's own timers are let run by moving it a millisecond
//! at a time while a test waits on the carrier.

mod carrier_client;
mod fake_http;

use std::{
    future::Future,
    net::SocketAddr,
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use carrier_client::client;
use ed25519_dalek::{Signer, SigningKey};
use fake_http::{json, Answer, FakeHttp, Reply};
use futures_util::{SinkExt, StreamExt};
use rdx_guest::{GuestLink, LinkId};
use rdx_guest_link::{Meter, Splice, WebTransport, WebTransportError, GUEST_CLOSE_REFUSED};
use serde_json::{json as body, Value};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Error, Message},
    MaybeTlsStream, WebSocketStream,
};
use web_transport_quinn::Session;
use zeroize::Zeroizing;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const SECRET: &str = "a-splice-secret-of-at-least-32-characters";
/// A ticket's form: 128 base64url characters. Only billing checks its signature.
const TICKET: &str = "oJql9HpnWYAv-VX43C0qFKXJnSO-l_hkEn_5ODRVpPAbNo-SlC3a8xVGFtbvdYiiLKKguO3MfrdLADBk2OgSpLMxNnxNqpOs9umP-D6UZRWlM1PzX-bXGzXSJXRyduYN";
/// The origin the page is told to dial. The test's client dials the endpoint's own address and
/// checks the certificate by its hash, as a browser does with `serverCertificateHashes`.
const ORIGIN: &str = "https://localhost:4433";
/// How long of real time a test waits for something that should come.
const WAIT: Duration = Duration::from_secs(5);
/// How long of real time a test waits to see that something does not come.
const QUIET: Duration = Duration::from_millis(300);
/// The largest datagram the splice hands on (§10.5).
const MAX: usize = 1148;

/// Every pairing allowed, and every byte report answered `bytes`.
fn allowing(bytes: &'static str) -> FakeHttp {
    answering(move |request| {
        let decision = if request["event"] == "paired" {
            "allow"
        } else {
            bytes
        };
        json(200, body!({ "decision": decision }))
    })
}

fn answering(answer: impl Fn(&Value) -> Reply + Send + Sync + 'static) -> FakeHttp {
    let answer: Answer = Arc::new(answer);
    FakeHttp::start(answer)
}

/// A metered splice with a rig's endpoint on 127.0.0.1.
async fn splice(relay: &FakeHttp) -> Splice {
    let meter = Meter::new(&relay.url(), &Zeroizing::new(SECRET.to_owned())).expect("meter");
    let any = SocketAddr::from(([127, 0, 0, 1], 0));
    let endpoint = WebTransport::self_signed_rig(any, ORIGIN).expect("the endpoint");
    Splice::metered_webtransport(any, None, meter, endpoint)
        .await
        .expect("bind")
}

/// A host's claim key and the generation it dials with.
struct Claim {
    key: SigningKey,
    generation: u64,
}

impl Claim {
    fn new(seed: u8, generation: u64) -> Self {
        Self {
            key: SigningKey::from_bytes(&[seed; 32]),
            generation,
        }
    }

    /// `x-rdx-relay-claim` for `id`.
    fn claim(&self, id: LinkId) -> String {
        let public = self.key.verifying_key().to_bytes();
        let mut message = b"RDX-RELAY-CLAIM\x01".to_vec();
        message.extend_from_slice(&id.as_bytes());
        message.extend_from_slice(&public);
        message.extend_from_slice(&self.generation.to_be_bytes());
        let signature = self.key.sign(&message).to_bytes();
        format!("1.{}.{}.{}", hex(&public), self.generation, hex(&signature))
    }

    /// `x-rdx-lane-proof` for `id`'s offer `nonce`, as the host signs it (§10.3).
    fn proof(&self, id: LinkId, generation: u64, nonce: &[u8; 32]) -> String {
        let mut message = b"RDX-GUEST-LANE\x01".to_vec();
        message.extend_from_slice(&id.as_bytes());
        message.extend_from_slice(&generation.to_be_bytes());
        message.extend_from_slice(nonce);
        assert_eq!(message.len(), 71);
        format!(
            "1.{generation}.{}",
            hex(&self.key.sign(&message).to_bytes())
        )
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> [u8; 32] {
    let bytes: Vec<u8> = (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
        .collect();
    bytes.try_into().unwrap()
}

/// A dial to `splice` at `id` carrying `headers`, each line as given.
async fn dial(
    splice: &Splice,
    id: LinkId,
    side: &str,
    headers: &[(&'static str, &str)],
) -> Result<Socket, u16> {
    let url = format!("ws://{}/g/{}?side={side}", splice.local_addr(), id.text());
    let mut request = url.into_client_request().unwrap();
    for (name, value) in headers {
        request.headers_mut().append(*name, value.parse().unwrap());
    }
    match connect_async(request).await {
        Ok((socket, _)) => Ok(socket),
        Err(Error::Http(response)) => Err(response.status().as_u16()),
        Err(error) => panic!("{error}"),
    }
}

/// A host seated with its ticket and claim, saying it can take a lane when `is_capable`.
async fn host(splice: &Splice, id: LinkId, claim: &Claim, is_capable: bool) -> Socket {
    let text = claim.claim(id);
    let mut headers = vec![("x-rdx-ticket", TICKET), ("x-rdx-relay-claim", &*text)];
    if is_capable {
        headers.push(("x-rdx-lane", "1"));
    }
    dial(splice, id, "host", &headers).await.expect("host")
}

async fn guest(splice: &Splice, id: LinkId) -> Socket {
    dial(splice, id, "guest", &[]).await.expect("guest")
}

/// The host's lane, with `proof`.
async fn lane(splice: &Splice, id: LinkId, proof: &str) -> Result<Socket, u16> {
    dial(splice, id, "lane", &[("x-rdx-lane-proof", proof)]).await
}

/// The next message that is not a ping or a pong, within `wait` of real time.
async fn next(socket: &mut Socket, wait: Duration) -> Option<Message> {
    within(wait, async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(message)) => return Some(message),
                Some(Err(_)) | None => return None,
            }
        }
    })
    .await
    .flatten()
}

/// The next message as a relay text message, or `None` if the next is anything else.
async fn text(socket: &mut Socket) -> Option<Value> {
    match next(socket, WAIT).await? {
        Message::Text(text) => serde_json::from_str(&text).ok(),
        _ => None,
    }
}

async fn binary(socket: &mut Socket) -> Option<Vec<u8>> {
    match next(socket, WAIT).await? {
        Message::Binary(bytes) => Some(bytes.to_vec()),
        _ => None,
    }
}

/// Whether the splice closed `socket` within `wait`, with nothing else first.
async fn closed(socket: &mut Socket) -> bool {
    within(WAIT, async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Close(_)) | Err(_)) | None => return true,
                Some(Ok(_)) => return false,
            }
        }
    })
    .await
    .unwrap_or(false)
}

/// Whether nothing at all comes on `socket` for a short while of real time.
async fn quiet(socket: &mut Socket) -> bool {
    within(QUIET, socket.next()).await.is_none()
}

async fn send_text(socket: &mut Socket, text: &str) {
    socket
        .send(Message::Text(text.to_owned().into()))
        .await
        .unwrap();
}

async fn send_binary(socket: &mut Socket, bytes: Vec<u8>) {
    socket.send(Message::Binary(bytes.into())).await.unwrap();
}

const ASK: &str = r#"{"v":1,"t":"carrier?"}"#;

/// A `lane-offer` in its extended form (with host QUIC `/h` carrier fields on a rig splice).
fn offered_value(offer: Option<Value>) -> Value {
    let offer = offer.expect("a lane-offer");
    assert_eq!(offer["v"], 1, "{offer}");
    assert_eq!(offer["t"], "lane-offer", "{offer}");
    assert_eq!(offer["carrier"], "wt", "{offer}");
    assert_eq!(offer["max"], MAX, "{offer}");
    assert_eq!(offer["url"], format!("{ORIGIN}/h"), "{offer}");
    assert_eq!(offer["token"].as_str().map(str::len), Some(43), "{offer}");
    assert_eq!(
        offer["cert_sha256"].as_str().map(str::len),
        Some(64),
        "{offer}"
    );
    assert_eq!(offer.as_object().map(|keys| keys.len()), Some(8), "{offer}");
    offer
}

/// A `lane-offer` in its one form, and its nonce.
fn offered(offer: Option<Value>) -> [u8; 32] {
    let offer = offered_value(offer);
    let nonce = URL_SAFE_NO_PAD
        .decode(offer["nonce"].as_str().expect("a nonce"))
        .unwrap();
    nonce.try_into().expect("32 bytes")
}

/// A `carrier` answer in its one form.
fn carrier(answer: Option<Value>) -> Value {
    let answer = answer.expect("an answer");
    assert_eq!(answer["t"], "carrier", "{answer}");
    assert_eq!(answer["v"], 1, "{answer}");
    assert_eq!(answer["carrier"], "wt", "{answer}");
    assert_eq!(answer["url"], format!("{ORIGIN}/l"), "{answer}");
    assert_eq!(answer["max"], MAX, "{answer}");
    assert_eq!(answer["token"].as_str().map(str::len), Some(43), "{answer}");
    assert_eq!(answer["cert_sha256"].as_str().map(str::len), Some(64));
    assert_eq!(
        answer.as_object().map(|keys| keys.len()),
        Some(7),
        "{answer}"
    );
    answer
}

fn no_carrier(answer: Option<Value>) {
    assert_eq!(answer, Some(body!({"v": 1, "t": "no-carrier"})));
}

/// A pipe with its host's lane attached and its page's carrier open.
struct Pipe {
    id: LinkId,
    claim: Claim,
    host: Socket,
    guest: Socket,
    lane: Socket,
    page: Session,
    /// The carrier answer the page attached with.
    answer: Value,
}

/// Seats a lane-capable host and a guest, waits for billing's allow, attaches the host's lane
/// and the page's carrier.
async fn pipe(splice: &Splice, relay: &FakeHttp, seed: u8) -> Pipe {
    let id = GuestLink::mint().unwrap().id();
    let claim = Claim::new(seed, 1);
    let mut host = host(splice, id, &claim, true).await;
    let mut guest = guest(splice, id).await;
    let paired = relay.arrives(WAIT).await.expect("billing is asked");
    assert_eq!(paired.body["event"], "paired");
    let nonce = offered(text(&mut host).await);
    let lane = lane(splice, id, &claim.proof(id, 1, &nonce))
        .await
        .expect("the lane");
    send_text(&mut guest, ASK).await;
    let answer = carrier(text(&mut guest).await);
    let page = attach(splice, &answer).await.expect("the carrier");
    Pipe {
        id,
        claim,
        host,
        guest,
        lane,
        page,
        answer,
    }
}

/// The page's carrier, dialled as `answer` says.
async fn attach(splice: &Splice, answer: &Value) -> Option<Session> {
    let url = format!(
        "{}/{}",
        answer["url"].as_str().unwrap(),
        answer["token"].as_str().unwrap()
    );
    connect(splice, &answer["cert_sha256"], &url).await
}

/// A WebTransport session to the splice's endpoint at `url`, or `None` once it is refused.
async fn connect(splice: &Splice, cert_sha256: &Value, url: &str) -> Option<Session> {
    let (endpoint, config) = client(unhex(cert_sha256.as_str().unwrap()));
    let address = splice.webtransport_addr().expect("an endpoint");
    let url = url::Url::parse(url).unwrap();
    driven(async move {
        let connection = endpoint.connect_with(config, address, "localhost").ok()?;
        let connection = connection.await.ok()?;
        Session::connect(connection, url).await.ok()
    })
    .await
    .flatten()
}

/// The next datagram on the page's carrier.
async fn datagram(page: &Session, wait: Duration) -> Option<Vec<u8>> {
    let read = async { page.read_datagram().await.ok().map(|bytes| bytes.to_vec()) };
    driven_for(wait, read).await.flatten()
}

/// Whether the carrier closed.
async fn carrier_closed(page: &Session) -> bool {
    driven(page.closed()).await.is_some()
}

/// `future`'s output, moving the paused clock on a millisecond at a time while it waits, so
/// that QUIC's pacing, acknowledgement and loss timers fire; `None` once [`WAIT`] of real time
/// passes.
async fn driven<T>(future: impl Future<Output = T>) -> Option<T> {
    driven_for(WAIT, future).await
}

/// The same within `wait` of the paused clock's time.
///
/// The clock never runs ahead of real time: what the future waits on crosses real sockets, which
/// deliver when the kernel hands their bytes on, and a clock moved a millisecond each scheduler
/// step would spend a budget in microseconds on a loaded or slow machine. Each millisecond waits
/// for a millisecond of real time first, so `wait` gives a delivery at least as long in real time
/// on any machine, while what the test judges still runs on the paused clock alone.
async fn driven_for<T>(wait: Duration, future: impl Future<Output = T>) -> Option<T> {
    let mut future = std::pin::pin!(future);
    let mut ticks = real_milliseconds();
    let steps = wait.as_millis();
    within(2 * wait + WAIT, async {
        for _ in 0..steps {
            tokio::select! {
                biased;
                value = &mut future => return Some(value),
                tick = ticks.recv() => {
                    tick?;
                    tokio::time::advance(Duration::from_millis(1)).await;
                }
            }
        }
        futures_util::FutureExt::now_or_never(&mut future)
    })
    .await
    .flatten()
}

/// One message each millisecond of real time, from a thread that ends with the receiver. Ticks
/// the receiver did not take in time are not kept, so the clock it moves falls behind real time
/// and never ahead.
fn real_milliseconds() -> tokio::sync::mpsc::Receiver<()> {
    let (tick, ticks) = tokio::sync::mpsc::channel(1);
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(1));
        if let Err(tokio::sync::mpsc::error::TrySendError::Closed(())) = tick.try_send(()) {
            return;
        }
    });
    ticks
}

/// Runs `test` on a paused clock that moves only when the test advances it. A blocking task
/// holds tokio's auto-advance off for the whole test. A real-time guard outside the runtime
/// ends a test that hangs.
fn paused<F, Fut>(test: F)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = ()>,
{
    let (done, finished) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .expect("runtime");
        runtime.block_on(async move {
            let (release, hold) = std::sync::mpsc::channel::<()>();
            let holding = tokio::task::spawn_blocking(move || {
                let _ = hold.recv();
            });
            test().await;
            drop(release);
            holding.await.expect("the hold");
        });
        let _ = done.send(());
    });
    match finished.recv_timeout(Duration::from_secs(90)) {
        Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            if let Err(panic) = thread.join() {
                std::panic::resume_unwind(panic);
            }
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!("the test hung"),
    }
}

/// `future`'s output, unless `wait` of real time passes first.
async fn within<T>(wait: Duration, future: impl Future<Output = T>) -> Option<T> {
    let (ring, rung) = tokio::sync::oneshot::channel::<()>();
    std::thread::spawn(move || {
        std::thread::sleep(wait);
        let _ = ring.send(());
    });
    tokio::select! {
        value = future => Some(value),
        _ = rung => None,
    }
}

/// The byte totals billing is sent, in order, until one is `last` or none comes in time.
async fn totals_until(relay: &FakeHttp, last: u64) -> Vec<u64> {
    let mut totals = Vec::new();
    while totals.last() != Some(&last) {
        let Some(seen) = relay.arrives(WAIT).await else {
            break;
        };
        if seen.body["event"] == "bytes" {
            totals.push(seen.body["total"].as_u64().expect("a total"));
        }
    }
    totals
}

/// Datagrams cross one to one both ways, each counted with the pipe's bytes once and the relay's
/// text messages not at all; the pipe's end takes the lane and the carrier with it.
#[test]
fn a_lane_and_its_carrier_carry_datagrams_one_to_one_counted_once() {
    paused(|| async {
        let relay = allowing("allow");
        let splice = splice(&relay).await;
        let mut pipe = pipe(&splice, &relay, 0x51).await;
        for length in [1, 600, MAX] {
            send_binary(&mut pipe.lane, vec![0xa1; length]).await;
            assert_eq!(datagram(&pipe.page, WAIT).await, Some(vec![0xa1; length]));
        }
        for length in [2, 700, MAX] {
            pipe.page
                .send_datagram(vec![0xb2; length].into())
                .expect("a datagram");
            assert_eq!(binary(&mut pipe.lane).await, Some(vec![0xb2; length]));
        }
        send_binary(&mut pipe.guest, vec![0xc3; 10]).await;
        assert_eq!(binary(&mut pipe.host).await, Some(vec![0xc3; 10]));
        assert!(
            quiet(&mut pipe.lane).await,
            "a copied message reached the lane"
        );
        assert_eq!(datagram(&pipe.page, QUIET).await, None, "or the carrier");

        pipe.guest.close(None).await.unwrap();
        assert!(closed(&mut pipe.host).await, "host seat");
        assert!(closed(&mut pipe.lane).await, "lane");
        assert!(carrier_closed(&pipe.page).await, "carrier");
        let expected = (1 + 600 + MAX as u64) + (2 + 700 + MAX as u64) + 10;
        let totals = totals_until(&relay, expected).await;
        assert_eq!(totals.last(), Some(&expected), "{totals:?}");
    });
}

/// §10.5: a datagram of `max` bytes reaches a page whose connection ids are 20 bytes and which
/// takes no UDP payload over 1200 bytes, so that the splice's path cannot grow past 1200 however
/// its MTU discovery is set; and one goes the other way.
#[test]
fn the_largest_datagram_fits_a_1200_byte_path_to_20_byte_connection_ids() {
    paused(|| async {
        let relay = allowing("allow");
        let splice = splice(&relay).await;
        let mut pipe = pipe(&splice, &relay, 0x52).await;
        send_binary(&mut pipe.lane, vec![1; MAX]).await;
        assert_eq!(datagram(&pipe.page, WAIT).await, Some(vec![1; MAX]));
        pipe.page.send_datagram(vec![2; MAX].into()).unwrap();
        assert_eq!(binary(&mut pipe.lane).await, Some(vec![2; MAX]));
        assert_eq!(quinn::Connection::stats(&pipe.page).path.current_mtu, 1200);
    });
}

/// The splice's own bound, which no path decides: a datagram from the page over `max` is
/// dropped, and a lane message over `max` closes the lane, after which a new lane is offered.
#[test]
fn a_datagram_over_max_is_dropped_and_a_lane_message_over_it_closes_the_lane() {
    paused(|| async {
        let relay = allowing("allow");
        let splice = splice(&relay).await;
        let mut pipe = pipe(&splice, &relay, 0x5e).await;
        pipe.page
            .send_datagram(vec![2; MAX + 1].into())
            .expect("the page may send it");
        pipe.page.send_datagram(vec![3; 1].into()).unwrap();
        assert_eq!(
            binary(&mut pipe.lane).await,
            Some(vec![3]),
            "the longer datagram was dropped"
        );

        send_binary(&mut pipe.lane, vec![4; MAX + 1]).await;
        assert!(closed(&mut pipe.lane).await, "the lane is closed");
        assert_eq!(datagram(&pipe.page, QUIET).await, None);
        let nonce = offered(text(&mut pipe.host).await);
        let proof = pipe.claim.proof(pipe.id, 1, &nonce);
        let mut again = lane(&splice, pipe.id, &proof).await.expect("a new lane");
        send_binary(&mut again, vec![5; MAX]).await;
        assert_eq!(datagram(&pipe.page, WAIT).await, Some(vec![5; MAX]));
    });
}

/// An unmetered splice whose endpoint presents `certificate`, for the tests of a connection that
/// never names a token.
async fn bare_splice(certificate: &Certificate) -> Splice {
    let any = SocketAddr::from(([127, 0, 0, 1], 0));
    let endpoint =
        WebTransport::with_certificate(any, ORIGIN, &certificate.cert, &certificate.key, false)
            .expect("the endpoint");
    Splice::bind_webtransport(any, None, endpoint)
        .await
        .expect("bind")
}

/// A QUIC connection to the endpoint that says nothing yet, or `None` once it is refused.
///
/// The handshake runs with the paused clock standing still, bounded in real time only: loopback
/// UDP reaches the other socket when the kernel hands it on, and a clock moved while waiting for
/// that would move the endpoint's own timers (HANDSHAKE_TIME, CONNECT_TIME) by however loaded the
/// machine is.
async fn bare(
    splice: &Splice,
    client: &(quinn::Endpoint, quinn::ClientConfig),
) -> Option<quinn::Connection> {
    let address = splice.webtransport_addr().expect("an endpoint");
    let connecting = client
        .0
        .connect_with(client.1.clone(), address, "localhost")
        .ok()?;
    within(WAIT, connecting).await?.ok()
}

/// How many of `chunk` bytes at a time `stream` takes before it would wait, up to `most`.
async fn writable(stream: &mut quinn::SendStream, most: usize) -> usize {
    let mut written = 0;
    while written < most {
        match driven_for(Duration::from_millis(50), stream.write(&[0x5a; 1024])).await {
            Some(Ok(taken)) => written += taken,
            Some(Err(_)) | None => break,
        }
    }
    written
}

/// Before any token, a connection may open the three unidirectional streams a browser's HTTP/3
/// needs and no more, and the splice takes at most 16 KiB on each stream it does not read: what
/// a client sends there cannot grow the splice's buffers.
#[test]
fn a_connection_opens_three_streams_and_fills_none_past_its_window() {
    paused(|| async {
        let certificate = Certificate::new("localhost");
        let splice = bare_splice(&certificate).await;
        let client = client(certificate.sha256);
        let connection = bare(&splice, &client).await.expect("the handshake");
        let mut control = connection.open_uni().await.expect("the control stream");
        let mut settings = web_transport_quinn::proto::Settings::default();
        settings.enable_webtransport(1);
        let mut frame = Vec::new();
        settings.encode(&mut frame);
        driven(control.write_all(&frame)).await.unwrap().unwrap();
        let mut unread = Vec::new();
        for _ in 0..2 {
            let stream = driven_for(Duration::from_millis(100), connection.open_uni()).await;
            unread.push(stream.expect("a stream").expect("opened"));
        }
        let fourth = driven_for(Duration::from_millis(200), connection.open_uni()).await;
        assert!(fourth.is_none(), "a fourth unidirectional stream");
        for stream in &mut unread {
            let taken = writable(stream, 64 * 1024).await;
            assert!(
                (1..=16 * 1024).contains(&taken),
                "{taken} bytes on one stream"
            );
        }
        assert!(
            connection.close_reason().is_none(),
            "{:?}",
            connection.close_reason()
        );
    });
}

/// A connection that names no CONNECT is closed three seconds after its handshake, and not
/// before.
#[test]
fn a_connection_without_a_connect_is_closed_after_three_seconds() {
    paused(|| async {
        let certificate = Certificate::new("localhost");
        let splice = bare_splice(&certificate).await;
        let client = client(certificate.sha256);
        let connection = bare(&splice, &client).await.expect("the handshake");
        // The splice's own SETTINGS stream says its side of the handshake is done too.
        let settings = driven_for(Duration::from_millis(100), connection.accept_uni()).await;
        assert!(matches!(settings, Some(Ok(_))), "{settings:?}");
        tokio::time::advance(Duration::from_millis(2_800)).await;
        let early = driven_for(Duration::from_millis(100), connection.closed()).await;
        assert!(early.is_none(), "closed before three seconds: {early:?}");
        let late = driven_for(Duration::from_millis(300), connection.closed()).await;
        assert!(late.is_some(), "still open after three seconds");
    });
}

/// One address holds at most 16 connections to the endpoint at once; the next is refused, and
/// one more is taken once another has gone.
#[test]
fn one_address_holds_at_most_sixteen_connections() {
    paused(|| async {
        let certificate = Certificate::new("localhost");
        let splice = bare_splice(&certificate).await;
        let client = client(certificate.sha256);
        let mut held = Vec::new();
        for _ in 0..16 {
            held.push(
                bare(&splice, &client)
                    .await
                    .expect("a connection within the cap"),
            );
        }
        assert!(
            bare(&splice, &client).await.is_none(),
            "a seventeenth connection"
        );
        let gone = held.pop().unwrap();
        gone.close(0u32.into(), b"");
        // The endpoint frees the place once the close has reached it and the connection's task
        // has ended, which takes the sockets and the scheduler as long as they take; meanwhile
        // each try is refused. Every held connection's handshake finished with the clock at its
        // start, and this moves it a second at most, so no held connection reaches CONNECT_TIME
        // (three seconds) and only the close can free a place.
        let retaken = driven_for(Duration::from_secs(1), async {
            loop {
                if let Some(connection) = bare(&splice, &client).await {
                    return connection;
                }
            }
        })
        .await;
        assert!(retaken.is_some(), "the place it left");
        assert!(
            bare(&splice, &client).await.is_none(),
            "only the one place it left"
        );
    });
}

/// Two pipes on one splice: what each lane sends reaches its own page only, and what each page
/// sends its own lane only.
#[test]
fn a_carrier_never_carries_another_pairs_datagrams() {
    paused(|| async {
        let relay = allowing("allow");
        let splice = splice(&relay).await;
        let mut first = pipe(&splice, &relay, 0x53).await;
        let mut second = pipe(&splice, &relay, 0x54).await;
        send_binary(&mut first.lane, vec![0x11; 10]).await;
        send_binary(&mut second.lane, vec![0x22; 10]).await;
        assert_eq!(datagram(&first.page, WAIT).await, Some(vec![0x11; 10]));
        assert_eq!(datagram(&second.page, WAIT).await, Some(vec![0x22; 10]));
        assert_eq!(datagram(&first.page, QUIET).await, None);
        assert_eq!(datagram(&second.page, QUIET).await, None);

        first.page.send_datagram(vec![0x33; 10].into()).unwrap();
        second.page.send_datagram(vec![0x44; 10].into()).unwrap();
        assert_eq!(binary(&mut first.lane).await, Some(vec![0x33; 10]));
        assert_eq!(binary(&mut second.lane).await, Some(vec![0x44; 10]));
        assert!(quiet(&mut first.lane).await);
        assert!(quiet(&mut second.lane).await);
    });
}

/// A CONNECT is accepted only for a token handed to the pipe's page and not used: not for one
/// never handed, nor the same token twice, nor one whose pipe has since been replaced, nor at
/// any other path; and a newer carrier of the pipe closes the older.
#[test]
fn a_carrier_is_refused_for_a_token_missing_used_or_of_a_retired_pipe() {
    paused(|| async {
        let relay = allowing("allow");
        let splice = splice(&relay).await;
        let mut pipe = pipe(&splice, &relay, 0x55).await;
        let url = pipe.answer["url"].as_str().unwrap().to_owned();
        let hash = pipe.answer["cert_sha256"].clone();
        let made_up = URL_SAFE_NO_PAD.encode([7; 32]);
        assert!(connect(&splice, &hash, &format!("{url}/{made_up}"))
            .await
            .is_none());
        assert!(attach(&splice, &pipe.answer).await.is_none(), "used");

        send_text(&mut pipe.guest, ASK).await;
        let next = carrier(text(&mut pipe.guest).await);
        let token = next["token"].as_str().unwrap();
        for wrong in [
            format!("{ORIGIN}/l/{token}?x=1"),
            format!("{ORIGIN}/x/{token}"),
            format!("{ORIGIN}/l/{token}/"),
            format!("{ORIGIN}/l"),
        ] {
            assert!(connect(&splice, &hash, &wrong).await.is_none(), "{wrong}");
        }
        // A refused CONNECT spends nothing: the token still opens the pipe's carrier, which
        // closes the one before it.
        let newer = attach(&splice, &next).await.expect("the newer carrier");
        assert!(carrier_closed(&pipe.page).await, "the older carrier");
        send_binary(&mut pipe.lane, vec![9; 3]).await;
        assert_eq!(datagram(&newer, WAIT).await, Some(vec![9; 3]));

        send_text(&mut pipe.guest, ASK).await;
        let stale = carrier(text(&mut pipe.guest).await);
        let replacement = Claim::new(0x55, 2);
        let mut host = host(&splice, pipe.id, &replacement, true).await;
        assert!(closed(&mut pipe.lane).await, "the replaced pipe's lane");
        assert!(carrier_closed(&newer).await, "and its carrier");
        let _guest = guest(&splice, pipe.id).await;
        offered(text(&mut host).await);
        assert!(
            attach(&splice, &stale).await.is_none(),
            "a retired pipe's token"
        );
    });
}

/// Billing's `end` closes the guest with 4003, the host seat, the lane and the carrier.
#[test]
fn billing_end_closes_the_lane_and_the_carrier() {
    paused(|| async {
        let relay = allowing("end");
        let splice = splice(&relay).await;
        let mut pipe = pipe(&splice, &relay, 0x56).await;
        send_binary(&mut pipe.lane, vec![1; 100]).await;
        assert_eq!(datagram(&pipe.page, WAIT).await, Some(vec![1; 100]));
        tokio::time::advance(Duration::from_secs(6)).await;
        assert_eq!(totals_until(&relay, 100).await.last(), Some(&100));
        let code = match next(&mut pipe.guest, WAIT).await {
            Some(Message::Close(frame)) => frame.map(|frame| u16::from(frame.code)),
            other => panic!("{other:?}"),
        };
        assert_eq!(code, Some(GUEST_CLOSE_REFUSED));
        assert!(closed(&mut pipe.host).await, "host seat");
        assert!(closed(&mut pipe.lane).await, "lane");
        assert!(carrier_closed(&pipe.page).await, "carrier");
    });
}

/// While billing has not allowed the pipe nothing of the lane happens: no offer, no lane, no
/// carrier, and the page's ask is not even read. Once it allows, the offer comes, and the ask is
/// answered once the lane attaches.
#[test]
fn no_offer_lane_or_carrier_before_billing_allows_the_pipe() {
    paused(|| async {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let held = Arc::clone(&gate);
        let relay = answering(move |request| {
            if request["event"] == "paired" {
                let (open, opened) = &*held;
                let mut is_open = open.lock().unwrap();
                while !*is_open {
                    is_open = opened.wait(is_open).unwrap();
                }
            }
            json(200, body!({ "decision": "allow" }))
        });
        let splice = splice(&relay).await;
        let id = GuestLink::mint().unwrap().id();
        let claim = Claim::new(0x57, 1);
        let mut host = host(&splice, id, &claim, true).await;
        let mut guest = guest(&splice, id).await;
        assert!(relay.arrives(WAIT).await.is_some(), "billing is asked");
        assert!(
            quiet(&mut host).await,
            "an offer before billing allowed the pipe"
        );
        send_text(&mut guest, ASK).await;
        assert!(
            quiet(&mut guest).await,
            "an answer before billing allowed the pipe"
        );
        assert_eq!(
            lane(&splice, id, &claim.proof(id, 1, &[0; 32])).await.err(),
            Some(403)
        );

        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        let nonce = offered(text(&mut host).await);
        let _lane = lane(&splice, id, &claim.proof(id, 1, &nonce))
            .await
            .unwrap();
        let answer = carrier(text(&mut guest).await);
        assert!(attach(&splice, &answer).await.is_some());
    });
}

/// A lane is refused before the upgrade without one proof of the offer outstanding for the
/// host seat's generation: a claim or no proof (400), another generation, a stale nonce or a
/// spent one (403). A pipe is offered a lane at most three times.
#[test]
fn a_lane_is_refused_without_a_proof_of_its_offer() {
    paused(|| async {
        let relay = allowing("allow");
        let splice = splice(&relay).await;
        let id = GuestLink::mint().unwrap().id();
        let claim = Claim::new(0x58, 1);
        let mut host = host(&splice, id, &claim, true).await;
        let _guest = guest(&splice, id).await;
        let nonce = offered(text(&mut host).await);
        let proof = claim.proof(id, 1, &nonce);
        let seat_claim = claim.claim(id);
        assert_eq!(lane(&splice, id, &seat_claim).await.err(), Some(400));
        assert_eq!(dial(&splice, id, "lane", &[]).await.err(), Some(400));
        let with_claim = [
            ("x-rdx-lane-proof", &*proof),
            ("x-rdx-relay-claim", &*seat_claim),
        ];
        assert_eq!(
            dial(&splice, id, "lane", &with_claim).await.err(),
            Some(400)
        );
        let twice = [("x-rdx-lane-proof", &*proof), ("x-rdx-lane-proof", &*proof)];
        assert_eq!(dial(&splice, id, "lane", &twice).await.err(), Some(400));
        let wrong_generation = claim.proof(id, 2, &nonce);
        assert_eq!(lane(&splice, id, &wrong_generation).await.err(), Some(403));
        let other_key = Claim::new(0x59, 1).proof(id, 1, &nonce);
        assert_eq!(lane(&splice, id, &other_key).await.err(), Some(403));

        // None of those spent the nonce; the proof is taken once, and the spent nonce is refused
        // while a lane is attached and after it closed.
        let mut proofs = vec![proof];
        for _ in 0..3 {
            let current = proofs.last().unwrap().clone();
            let mut attached = lane(&splice, id, &current).await.expect("a lane");
            for spent in &proofs {
                assert_eq!(lane(&splice, id, spent).await.err(), Some(403));
            }
            attached.close(None).await.unwrap();
            assert!(closed(&mut attached).await);
            for spent in &proofs {
                assert_eq!(lane(&splice, id, spent).await.err(), Some(403));
            }
            if proofs.len() < 3 {
                let nonce = offered(text(&mut host).await);
                proofs.push(claim.proof(id, 1, &nonce));
            }
        }
        assert!(quiet(&mut host).await, "a fourth offer");
    });
    paused(|| async {
        let relay = allowing("allow");
        let splice = splice(&relay).await;
        let id = GuestLink::mint().unwrap().id();
        let claim = Claim::new(0x5a, 1);
        let mut host = host(&splice, id, &claim, true).await;
        let _guest = guest(&splice, id).await;
        let nonce = offered(text(&mut host).await);
        tokio::time::advance(Duration::from_secs(120)).await;
        let stale = claim.proof(id, 1, &nonce);
        assert_eq!(lane(&splice, id, &stale).await.err(), Some(403));
    });
}

/// A host seat that never sent `x-rdx-lane: 1` is offered no lane and can attach none, and its
/// page is told `no-carrier` at once.
#[test]
fn a_host_seat_without_the_lane_header_gets_no_lane() {
    paused(|| async {
        let relay = allowing("allow");
        let splice = splice(&relay).await;
        let id = GuestLink::mint().unwrap().id();
        let claim = Claim::new(0x5b, 1);
        let mut host = host(&splice, id, &claim, false).await;
        let mut guest = guest(&splice, id).await;
        assert!(relay.arrives(WAIT).await.is_some());
        send_text(&mut guest, ASK).await;
        no_carrier(text(&mut guest).await);
        assert!(
            quiet(&mut host).await,
            "an offer to a seat without the header"
        );
        let guessed = claim.proof(id, 1, &[0; 32]);
        assert_eq!(lane(&splice, id, &guessed).await.err(), Some(403));
    });
}

/// A page's ask waits for the host's lane up to LANE_WAIT, and is told `no-carrier` then and
/// not before, once however often it asked meanwhile; a lane that attaches meanwhile answers
/// it with a carrier at once.
#[test]
fn no_carrier_is_handed_before_the_hosts_lane_attaches() {
    paused(|| async {
        let relay = allowing("allow");
        let splice = splice(&relay).await;
        let id = GuestLink::mint().unwrap().id();
        let claim = Claim::new(0x5c, 1);
        let mut host = host(&splice, id, &claim, true).await;
        let mut guest = guest(&splice, id).await;
        let nonce = offered(text(&mut host).await);

        send_text(&mut guest, ASK).await;
        assert!(quiet(&mut guest).await);
        // A second ask while the first waits is ignored.
        send_text(&mut guest, ASK).await;
        tokio::time::advance(Duration::from_millis(4_999)).await;
        assert!(quiet(&mut guest).await, "answered before LANE_WAIT");
        tokio::time::advance(Duration::from_millis(1)).await;
        no_carrier(text(&mut guest).await);
        assert!(quiet(&mut guest).await, "the second ask was answered");

        send_text(&mut guest, ASK).await;
        assert!(quiet(&mut guest).await);
        let _lane = lane(&splice, id, &claim.proof(id, 1, &nonce))
            .await
            .unwrap();
        carrier(text(&mut guest).await);
    });
}

/// The splice consumes `carrier?`, ignores any other text, and forwards none: each seat's next
/// message after the text is the other's binary message, in order.
#[test]
fn relay_text_is_never_forwarded_and_unknown_text_is_ignored() {
    paused(|| async {
        let relay = allowing("allow");
        let splice = splice(&relay).await;
        let id = GuestLink::mint().unwrap().id();
        let claim = Claim::new(0x5d, 1);
        let mut host = host(&splice, id, &claim, true).await;
        let mut guest = guest(&splice, id).await;
        let nonce = offered(text(&mut host).await);
        let _lane = lane(&splice, id, &claim.proof(id, 1, &nonce))
            .await
            .unwrap();

        send_text(&mut guest, ASK).await;
        carrier(text(&mut guest).await);
        for ignored in [
            r#"{"v":1,"t":"bogus"}"#,
            r#"{"v":2,"t":"carrier?"}"#,
            r#"{"v":1,"t":"carrier?","t":"carrier?"}"#,
            &format!(r#"{{"v":1,"t":"carrier?","pad":"{}"}}"#, "x".repeat(1024)),
            r#"{"v":1,"t":"no-carrier"}"#,
            "carrier?",
        ] {
            send_text(&mut guest, ignored).await;
        }
        send_binary(&mut guest, vec![1, 2]).await;
        assert_eq!(
            binary(&mut host).await,
            Some(vec![1, 2]),
            "no text reached the host"
        );
        assert!(quiet(&mut guest).await, "an answer to text that is no ask");

        send_text(&mut host, ASK).await;
        send_text(&mut host, r#"{"v":1,"t":"lane-offer"}"#).await;
        send_binary(&mut host, vec![3]).await;
        assert_eq!(
            binary(&mut guest).await,
            Some(vec![3]),
            "no text reached the guest"
        );
        assert!(quiet(&mut host).await, "an answer to the host's text");
    });
}

/// The page may connect to the endpoint's origin, its root says the relay can give it a carrier
/// (which is what lets the page offer the person the route at connect), and only a rig's page root
/// says it is one.
#[test]
fn the_page_may_dial_the_endpoint_and_a_rigs_page_says_it_is_one() {
    let files = Certificate::new("localhost");
    let any = SocketAddr::from(([127, 0, 0, 1], 0));
    let issued =
        || WebTransport::with_certificate(any, ORIGIN, &files.cert, &files.key, false).unwrap();
    let rig = || WebTransport::self_signed_rig(any, ORIGIN).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for (endpoint, root) in [
        (issued(), "<html lang=\"en\" data-carrier=\"wt\">"),
        (
            rig(),
            "<html lang=\"en\" data-carrier=\"wt\" data-rig=\"1\">",
        ),
    ] {
        let (policy, html) = runtime.block_on(async {
            let splice = Splice::bind_webtransport(any, None, endpoint)
                .await
                .unwrap();
            page(&splice).await
        });
        assert_eq!(
            policy,
            "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; \
             img-src blob:; worker-src 'self'; \
             connect-src 'self' https://localhost:4433; base-uri 'none'; form-action 'none'; \
             frame-ancestors 'none'"
        );
        assert_eq!(html.matches("<html").count(), 1);
        assert!(html.contains(root), "{root}");
    }
}

/// The page of a fresh id: its Content-Security-Policy and its document.
async fn page(splice: &Splice) -> (String, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let id = GuestLink::mint().unwrap().id().text();
    let mut stream = TcpStream::connect(splice.local_addr()).await.unwrap();
    let request = format!("GET /g/{id} HTTP/1.1\r\nHost: getrdx.io\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await.unwrap();
    let response = String::from_utf8(bytes).unwrap();
    let (head, html) = response.split_once("\r\n\r\n").unwrap();
    let policy = head
        .lines()
        .find_map(|line| line.strip_prefix("Content-Security-Policy: "))
        .expect("a policy");
    (policy.to_owned(), html.to_owned())
}

/// A certificate and key for `name` in PEM files, removed with it.
struct Certificate {
    dir: std::path::PathBuf,
    cert: std::path::PathBuf,
    key: std::path::PathBuf,
    sha256: [u8; 32],
}

impl Certificate {
    fn new(name: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rdx-guest-lane-cert-{}-{number}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = rcgen::CertificateParams::new(vec![name.to_owned()])
            .unwrap()
            .self_signed(&pair)
            .unwrap();
        let (cert_path, key_path) = (dir.join("cert.pem"), dir.join("key.pem"));
        std::fs::write(&cert_path, pem("CERTIFICATE", cert.der())).unwrap();
        std::fs::write(&key_path, pem("PRIVATE KEY", &pair.serialize_der())).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let digest = ring::digest::digest(&ring::digest::SHA256, cert.der());
        Self {
            dir,
            cert: cert_path,
            key: key_path,
            sha256: digest.as_ref().try_into().unwrap(),
        }
    }
}

/// `der` as one PEM block labelled `label`.
fn pem(label: &str, der: &[u8]) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(der);
    let lines: Vec<&str> = encoded
        .as_bytes()
        .chunks(64)
        .map(|line| std::str::from_utf8(line).unwrap())
        .collect();
    format!(
        "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
        lines.join("\n")
    )
}

impl Drop for Certificate {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// An endpoint is not set up on an address in another spelling, a certificate that does not
/// cover the address's host, a key that is not the certificate's, or files it cannot read.
#[test]
fn the_endpoint_refuses_an_address_certificate_or_key_it_cannot_use() {
    let files = Certificate::new("localhost");
    let other = Certificate::new("localhost");
    let any = SocketAddr::from(([127, 0, 0, 1], 0));
    let with = |url: &str, cert: &std::path::Path, key: &std::path::Path| {
        WebTransport::with_certificate(any, url, cert, key, false).err()
    };
    assert_eq!(with(ORIGIN, &files.cert, &files.key), None);
    assert_eq!(
        with("https://localhost:4433/", &files.cert, &files.key),
        Some(WebTransportError::Url)
    );
    assert_eq!(
        with("https://relay.example", &files.cert, &files.key),
        Some(WebTransportError::Name)
    );
    assert_eq!(
        with(ORIGIN, &files.cert, &other.key),
        Some(WebTransportError::Key)
    );
    let missing = files.dir.join("missing.pem");
    assert_eq!(
        with(ORIGIN, &missing, &files.key),
        Some(WebTransportError::Certificate)
    );
    assert_eq!(
        with(ORIGIN, &files.key, &files.key),
        Some(WebTransportError::Certificate)
    );
    assert_eq!(
        with(ORIGIN, &files.cert, &missing),
        Some(WebTransportError::Key)
    );
}

/// `rdx-guest-splice`'s WebTransport flags: each is refused without `--webtransport-bind`,
/// a self-signed certificate without `--rig`, and a certificate without its key or beside a
/// self-signed one; a splice with them prints the endpoint's address after the splice's.
#[test]
fn the_splice_tool_takes_its_webtransport_flags_only_together() {
    let bind = ["--bind", "127.0.0.1:0"];
    let endpoint = [
        "--webtransport-bind",
        "127.0.0.1:0",
        "--webtransport-url",
        ORIGIN,
    ];
    let refused: [&[&str]; 7] = [
        &["--webtransport-url", ORIGIN],
        &["--rig"],
        &["--webtransport-self-signed", "--rig"],
        &[
            "--webtransport-bind",
            "127.0.0.1:0",
            "--webtransport-self-signed",
            "--rig",
        ],
        &[&endpoint[..], &["--webtransport-self-signed"]].concat(),
        &[&endpoint[..], &["--webtransport-cert", "cert.pem"]].concat(),
        &[
            &endpoint[..],
            &["--webtransport-cert", "a", "--webtransport-key", "b"],
            &["--webtransport-self-signed", "--rig"],
        ]
        .concat(),
    ];
    for args in refused {
        let (code, said, _) = run_tool(&[&bind[..], args].concat());
        assert_eq!(code, Some(2), "{args:?}");
        assert_eq!(
            said.trim_end(),
            rdx_words::guest::SPLICE_TOOL_USAGE,
            "{args:?}"
        );
    }
    let wrong_url = [
        "--webtransport-bind",
        "127.0.0.1:0",
        "--webtransport-url",
        "https://localhost/l",
        "--webtransport-self-signed",
        "--rig",
    ];
    let (code, said, _) = run_tool(&[&bind[..], &wrong_url[..]].concat());
    assert_eq!(code, Some(1));
    assert_eq!(
        said.trim_end(),
        rdx_words::guest::SPLICE_TOOL_WEBTRANSPORT_URL
    );

    let rig = [
        &bind[..],
        &endpoint[..],
        &["--webtransport-self-signed", "--rig"],
    ]
    .concat();
    let (code, _, printed) = run_tool(&rig);
    assert_eq!(code, None, "the splice started");
    let lines: Vec<&str> = printed.lines().collect();
    assert_eq!(lines.len(), 2, "{printed}");
    for line in lines {
        let address: SocketAddr = line.parse().expect("an address");
        assert!(address.ip().is_loopback() && address.port() != 0, "{line}");
    }
}

/// Runs the splice tool with `args`: its exit code (`None` for one that was still running once
/// it printed two lines, and was then stopped), what it said on stderr and what it printed.
fn run_tool(args: &[&str]) -> (Option<i32>, String, String) {
    use std::io::{BufRead, Read};
    let mut tool = std::process::Command::new(env!("CARGO_BIN_EXE_rdx-guest-splice"))
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("the splice tool runs");
    let stdout = tool.stdout.take().expect("stdout");
    let (lines, printed) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    let mut said_lines = Vec::new();
    // Only a guard against a tool that neither ends nor prints its addresses.
    let until = std::time::Instant::now() + Duration::from_secs(20);
    let code = loop {
        said_lines.extend(printed.try_iter());
        if said_lines.len() >= 2 {
            let _ = tool.kill();
            let _ = tool.wait();
            break None;
        }
        if let Some(status) = tool.try_wait().expect("the tool's status") {
            break status.code();
        }
        assert!(std::time::Instant::now() < until, "{args:?}: the tool hung");
        std::thread::sleep(Duration::from_millis(20));
    };
    said_lines.extend(printed.try_iter());
    let mut said = String::new();
    if code.is_some() {
        let _ = tool
            .stderr
            .take()
            .expect("stderr")
            .read_to_string(&mut said);
    }
    (code, said, said_lines.join("\n"))
}

/// Symmetrical QUIC↔QUIC datagrams: host attaches on `/h/<token>` and guest attaches on
/// `/l/<token>` with zero TCP/WS lane traffic; datagrams flow both ways up to `MAX_DATAGRAM`,
/// oversized datagrams are dropped uncounted, billing counts every forwarded byte once, closing
/// the host QUIC lane triggers a fresh `lane-offer`, and closing the pipe closes both QUIC legs.
#[test]
fn a_quic_host_lane_and_guest_carrier_carry_datagrams_symmetrically() {
    paused(|| async {
        let relay = allowing("allow");
        let splice = splice(&relay).await;
        let id = GuestLink::mint().unwrap().id();
        let claim = Claim::new(0x61, 1);
        let mut host = host(&splice, id, &claim, true).await;
        let mut guest = guest(&splice, id).await;
        let paired = relay.arrives(WAIT).await.expect("billing is asked");
        assert_eq!(paired.body["event"], "paired");

        let offer = offered_value(text(&mut host).await);
        let nonce: [u8; 32] = URL_SAFE_NO_PAD
            .decode(offer["nonce"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        let host_quic = attach(&splice, &offer).await.expect("host QUIC lane");
        // Once the QUIC host lane attached, the same offer's TCP/WS fallback nonce is spent.
        assert_eq!(
            lane(&splice, id, &claim.proof(id, 1, &nonce)).await.err(),
            Some(403),
            "fallback WS nonce refused after QUIC attach"
        );

        send_text(&mut guest, ASK).await;
        let answer = carrier(text(&mut guest).await);
        let page_quic = attach(&splice, &answer).await.expect("guest QUIC carrier");

        let mut expected = 0u64;
        for length in [1, 600, MAX] {
            host_quic
                .send_datagram(vec![0xa1; length].into())
                .expect("host datagram");
            assert_eq!(datagram(&page_quic, WAIT).await, Some(vec![0xa1; length]));
            expected += length as u64;
        }
        for length in [2, 700, MAX] {
            page_quic
                .send_datagram(vec![0xb2; length].into())
                .expect("guest datagram");
            assert_eq!(datagram(&host_quic, WAIT).await, Some(vec![0xb2; length]));
            expected += length as u64;
        }

        // MAX_DATAGRAM enforced in both directions; dropped datagrams are not counted.
        host_quic
            .send_datagram(vec![0xd4; MAX + 1].into())
            .expect("host oversized datagram");
        host_quic
            .send_datagram(vec![0xd5; 1].into())
            .expect("host marker");
        assert_eq!(
            datagram(&page_quic, WAIT).await,
            Some(vec![0xd5]),
            "oversized host datagram dropped"
        );
        expected += 1;

        page_quic
            .send_datagram(vec![0xe6; MAX + 1].into())
            .expect("guest oversized datagram");
        page_quic
            .send_datagram(vec![0xe7; 1].into())
            .expect("guest marker");
        assert_eq!(
            datagram(&host_quic, WAIT).await,
            Some(vec![0xe7]),
            "oversized guest datagram dropped"
        );
        expected += 1;

        // Closing the host QUIC lane while the pipe lives triggers a fresh lane-offer.
        host_quic.close(0, b"");
        let second_offer = offered_value(text(&mut host).await);
        let host_quic2 = attach(&splice, &second_offer)
            .await
            .expect("reattached host QUIC lane");
        host_quic2
            .send_datagram(vec![0xf8; 12].into())
            .expect("after reattach");
        assert_eq!(datagram(&page_quic, WAIT).await, Some(vec![0xf8; 12]));
        expected += 12;

        guest.close(None).await.unwrap();
        assert!(closed(&mut host).await, "host seat");
        assert!(carrier_closed(&host_quic2).await, "host QUIC lane");
        assert!(carrier_closed(&page_quic).await, "guest QUIC carrier");

        let totals = totals_until(&relay, expected).await;
        assert_eq!(totals.last(), Some(&expected), "{totals:?}");
    });
}

/// Role isolation: a host token is refused on `/l/<token>`, a guest token is refused on
/// `/h/<token>`, neither wrong-role attempt spends the token, and each token works once on its
/// own path.
#[test]
fn host_and_guest_quic_tokens_are_isolated_by_path_role() {
    paused(|| async {
        let relay = allowing("allow");
        let splice = splice(&relay).await;
        let id = GuestLink::mint().unwrap().id();
        let claim = Claim::new(0x62, 1);
        let mut host = host(&splice, id, &claim, true).await;
        let mut guest = guest(&splice, id).await;
        let _ = relay.arrives(WAIT).await.expect("billing is asked");

        let offer = offered_value(text(&mut host).await);
        let host_token = offer["token"].as_str().unwrap();
        let hash = &offer["cert_sha256"];

        // Host token must be refused on the guest `/l/` path without spending it.
        assert!(
            connect(&splice, hash, &format!("{ORIGIN}/l/{host_token}"))
                .await
                .is_none(),
            "host token accepted on /l/"
        );
        let host_quic = attach(&splice, &offer)
            .await
            .expect("host token still valid on /h/");
        assert!(
            attach(&splice, &offer).await.is_none(),
            "host token is single-use"
        );

        send_text(&mut guest, ASK).await;
        let answer = carrier(text(&mut guest).await);
        let guest_token = answer["token"].as_str().unwrap();

        // Guest token must be refused on the host `/h/` path without spending it.
        assert!(
            connect(&splice, hash, &format!("{ORIGIN}/h/{guest_token}"))
                .await
                .is_none(),
            "guest token accepted on /h/"
        );
        let page_quic = attach(&splice, &answer)
            .await
            .expect("guest token still valid on /l/");
        assert!(
            attach(&splice, &answer).await.is_none(),
            "guest token is single-use"
        );

        host_quic.send_datagram(vec![0x11; 8].into()).unwrap();
        assert_eq!(datagram(&page_quic, WAIT).await, Some(vec![0x11; 8]));
        page_quic.send_datagram(vec![0x22; 8].into()).unwrap();
        assert_eq!(datagram(&host_quic, WAIT).await, Some(vec![0x22; 8]));
    });
}

/// Automatic TCP/WS fallback: when the host's UDP path to the advertised `/h/<token>` endpoint is
/// blackholed, `LaneLink` attempts QUIC first, times out cleanly, and falls back automatically to
/// TCP/WS `/g/<id>?side=lane`, allowing the guest carrier to attach and datagrams to flow both ways.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_falls_back_to_tcp_ws_lane_when_quic_is_unreachable() {
    use std::time::SystemTime;

    use rdx_guest::{
        Codec, Control, GuestRequest, LaneStep, Media, PageSession, PageStep, Picture, Pointer,
        VideoCodec,
    };
    use rdx_guest_link::{
        sign, system_clock, DesktopFault, FrameWake, GuestService, Latched, LinkEventKind,
        MintRequest, ServiceConfig, SharedDesktop, VideoFault, VideoFrame, VideoPoll, VideoSource,
    };

    struct StubDesktop {
        wake: Arc<Mutex<Option<FrameWake>>>,
        output_wake: Arc<Mutex<Option<FrameWake>>>,
        pending: Arc<Mutex<Option<VideoPoll>>>,
        shown: Arc<Mutex<bool>>,
    }

    struct StubVideo {
        output_wake: Arc<Mutex<Option<FrameWake>>>,
        pending: Arc<Mutex<Option<VideoPoll>>>,
        shown: Arc<Mutex<bool>>,
    }

    impl SharedDesktop for StubDesktop {
        fn begin(&mut self) -> Result<(), DesktopFault> {
            Ok(())
        }
        fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
            Ok(None)
        }
        fn point(&mut self, _: Pointer, _: (u16, u16)) -> Result<(), DesktopFault> {
            Ok(())
        }
        fn end(&mut self) {}
        fn video(&mut self) -> Option<Box<dyn VideoSource>> {
            Some(Box::new(StubVideo {
                output_wake: Arc::clone(&self.output_wake),
                pending: Arc::clone(&self.pending),
                shown: Arc::clone(&self.shown),
            }))
        }
        fn watch(&mut self, wake: FrameWake) {
            *self.wake.lock().unwrap() = Some(wake);
        }
    }

    impl VideoSource for StubVideo {
        fn codecs(&self) -> u8 {
            Codec::H264.bit()
        }
        fn latch(&mut self) -> Result<Option<Latched>, VideoFault> {
            let mut shown = self.shown.lock().unwrap();
            let is_new = !*shown;
            *shown = true;
            Ok(Some(Latched {
                width: 64,
                height: 64,
                is_new,
            }))
        }
        fn submit(&mut self, _: (u16, u16), _: VideoCodec, key: bool) -> Result<(), VideoFault> {
            *self.pending.lock().unwrap() = Some(VideoPoll::Frame(VideoFrame {
                key,
                annex_b: vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }, 1, 2, 3],
            }));
            if let Some(wake) = self.output_wake.lock().unwrap().clone() {
                wake.frame();
            }
            Ok(())
        }
        fn poll(&mut self) -> VideoPoll {
            self.pending
                .lock()
                .unwrap()
                .take()
                .unwrap_or(VideoPoll::Pending)
        }
        fn watch_output(&mut self, wake: FrameWake) {
            *self.output_wake.lock().unwrap() = Some(wake);
        }
    }

    // Hold a blackhole UDP socket that never answers QUIC Initial packets.
    let blackhole = std::net::UdpSocket::bind("127.0.0.1:0").expect("blackhole udp");
    let dead_port = blackhole.local_addr().unwrap().port();
    blackhole.set_nonblocking(true).unwrap();

    let any = SocketAddr::from(([127, 0, 0, 1], 0));
    let dead_origin = format!("https://127.0.0.1:{dead_port}");
    let endpoint = WebTransport::self_signed_rig(any, &dead_origin).expect("endpoint");
    let splice = Splice::bind_webtransport(any, None, endpoint)
        .await
        .expect("bind");

    let plan_key = SigningKey::from_bytes(&[0x33; 32]);
    let plan = sign(
        SystemTime::now() + Duration::from_secs(3600),
        &[9; 16],
        &plan_key,
    )
    .expect("plan");
    let desktop = StubDesktop {
        wake: Arc::default(),
        output_wake: Arc::default(),
        pending: Arc::default(),
        shown: Arc::default(),
    };
    let (service, events) = GuestService::start(
        ServiceConfig {
            plan_key: plan_key.verifying_key(),
            clock: system_clock(),
            owner_session: Arc::new(|| false),
            host_name: "fallback-host".into(),
        },
        Box::new(desktop),
    )
    .expect("service");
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

    // Wait until host is seated at the splice.
    let seated = tokio::task::spawn_blocking(move || loop {
        let ev = events.recv_timeout(WAIT).expect("host waiting");
        if ev.kind == LinkEventKind::Waiting {
            return;
        }
    });
    seated.await.expect("seated");

    // Admit a real PageSession guest on the splice.
    let (path, fragment) = minted.url.split_once('#').unwrap();
    let link_id = path.rsplit('/').next().unwrap();
    let link = GuestLink::parse(link_id.as_bytes(), fragment.as_bytes()).unwrap();
    let (mut page, hello) = PageSession::start(
        link.id().text().as_bytes(),
        link.fragment().as_bytes(),
        GuestRequest::new(false),
    )
    .unwrap();
    let mut guest = guest(&splice, minted.id).await;
    send_binary(&mut guest, hello).await;
    let reply = binary(&mut guest).await.expect("msg 2");
    let PageStep::Send(proof) = page.take(&reply).expect("msg 2") else {
        panic!("expected msg 3");
    };
    send_binary(&mut guest, proof).await;
    let ans = binary(&mut guest).await.expect("answer");
    assert!(matches!(page.take(&ans), Ok(PageStep::Answer(_))));

    // Choose H.264 so the host allows datagrams, then ask for a carrier.
    loop {
        let msg = binary(&mut guest).await.expect("media");
        if matches!(page.take(&msg), Ok(PageStep::Media(Media::Offer(_)))) {
            break;
        }
    }
    send_binary(&mut guest, page.seal(&Media::Choose(Codec::H264)).unwrap()).await;
    send_text(&mut guest, ASK).await;

    // Host tries QUIC against `dead_port` (1.5s timeout), falls back to TCP/WS `/g/<id>?side=lane`,
    // and the splice answers `carrier` within `LANE_WAIT` (5s).
    let answer = loop {
        match next(&mut guest, Duration::from_secs(6))
            .await
            .expect("carrier answer")
        {
            Message::Text(text) => break serde_json::from_str::<Value>(&text).unwrap(),
            Message::Binary(bytes) => {
                if let Ok(PageStep::Media(Media::Video(video))) = page.take(&bytes) {
                    send_binary(&mut guest, page.seal(&Media::Shown(video.frame)).unwrap()).await;
                }
            }
            other => panic!("unexpected: {other:?}"),
        }
    };
    assert_eq!(answer["t"], "carrier", "{answer}");

    // Confirm the host genuinely attempted QUIC to the blackhole port before falling back.
    let mut probe_pkt = [0u8; 2048];
    assert!(
        blackhole.recv(&mut probe_pkt).is_ok(),
        "host did not attempt QUIC before falling back to TCP/WS"
    );

    // Attach guest carrier to the splice's real WebTransport UDP port and verify datagram flow.
    let (endpoint, config) = client(unhex(answer["cert_sha256"].as_str().unwrap()));
    let address = splice.webtransport_addr().expect("wt addr");
    let url = url::Url::parse(&format!(
        "{}/{}",
        answer["url"].as_str().unwrap(),
        answer["token"].as_str().unwrap()
    ))
    .unwrap();
    let carrier = tokio::time::timeout(WAIT, async move {
        let conn = endpoint.connect_with(config, address, "127.0.0.1").unwrap();
        let conn = conn.await.expect("QUIC");
        Session::connect(conn, url).await.expect("WebTransport")
    })
    .await
    .expect("carrier connect");

    let dg_hello = page
        .datagram_hello(0, carrier.max_datagram_size() as u32, MAX as u32)
        .expect("hello");
    send_binary(&mut guest, dg_hello).await;

    // Wait for ANSWER on stream, then exchange a real PING -> PONG datagram through the fallback
    // TCP/WS host lane -> splice -> guest QUIC carrier path.
    let mut answered = false;
    let mut echoed_pong = false;
    let deadline = tokio::time::Instant::now() + WAIT;
    while !answered || !echoed_pong {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                panic!("timed out: answered={answered}, echoed_pong={echoed_pong}");
            }
            msg = guest.next() => {
                if let Some(Ok(Message::Binary(bytes))) = msg {
                    if let Ok(PageStep::Datagram(LaneStep::Answered)) = page.take(&bytes) {
                        answered = true;
                    }
                }
            }
            dg = carrier.read_datagram() => {
                let mut bytes = dg.expect("datagram from host fallback lane").to_vec();
                let out = page.datagram(&mut bytes, 1000);
                for reply in out.datagrams {
                    carrier.send_datagram(reply.into()).expect("pong back to host");
                    echoed_pong = true;
                }
            }
        }
    }
    drop(service);
}

/// Demuxed reflexive UDP probe on the splice's WebTransport UDP port:
/// - Both host and guest seats receive a probe address and token for `{"v":1,"t":"probe?"}` on an
///   allowed pipe (and `no-probe` on a splice without WebTransport).
/// - Valid 64-byte probe requests return a 45-byte authenticated response carrying the client's
///   observed UDP address while QUIC/WebTransport datagrams continue flowing on the same port.
/// - Per-token quota caps echoes at 8; invalid tokens, guest/host carrier tokens, and expired
///   tokens are silently dropped with zero response (and carrier tokens remain unspent).
#[test]
fn demuxed_reflexive_probe_answers_valid_tokens_beside_quic_and_drops_invalid_expired_and_wrong_role(
) {
    paused(|| async {
        use rdx_guest::p2p::{encode_probe_request, verify_probe_response, PROBE_RESP_V4_LEN};
        use rdx_guest_link::lane::{AttachToken, RelayText, TOKEN_LIFE};
        use tokio::net::UdpSocket;

        const PROBE_ASK: &str = r#"{"v":1,"t":"probe?"}"#;

        let relay = allowing("continue");
        let splice = splice(&relay).await;
        let mut pipe = pipe(&splice, &relay, 0x91).await;
        let wt_addr = splice.webtransport_addr().expect("wt udp addr");

        // Both guest and host seats can request a probe token.
        send_text(&mut pipe.guest, PROBE_ASK).await;
        let guest_probe = text(&mut pipe.guest).await.expect("guest probe reply");
        assert_eq!(guest_probe["v"], 1);
        assert_eq!(guest_probe["t"], "probe");
        assert_eq!(guest_probe["addr"], "localhost:4433");
        let guest_token = AttachToken::parse(guest_probe["token"].as_str().unwrap()).unwrap();

        send_text(&mut pipe.host, PROBE_ASK).await;
        let host_probe = text(&mut pipe.host).await.expect("host probe reply");
        assert_eq!(host_probe["t"], "probe");
        let host_token = AttachToken::parse(host_probe["token"].as_str().unwrap()).unwrap();

        // Send a valid probe from a real UDP socket; expect 45-byte authenticated response with our
        // observed local socket address.
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let local = udp.local_addr().unwrap();
        let mut buf = [0u8; 128];
        for echo in 0..8u8 {
            let nonce = [echo; 16];
            let req = encode_probe_request(guest_token.as_bytes(), &nonce);
            udp.send_to(&req, wt_addr).await.unwrap();
            let (len, from) = driven_for(WAIT, udp.recv_from(&mut buf))
                .await
                .expect("probe response in time")
                .expect("recv");
            assert_eq!(from, wt_addr);
            assert_eq!(len, PROBE_RESP_V4_LEN);
            assert_eq!(
                verify_probe_response(&buf[..len], guest_token.as_bytes(), &nonce),
                Some(local),
                "echo {echo}"
            );
        }

        // 9th echo exceeds per-token budget (8) and is silently dropped.
        let req9 = encode_probe_request(guest_token.as_bytes(), &[9; 16]);
        udp.send_to(&req9, wt_addr).await.unwrap();
        assert!(
            driven_for(QUIET, udp.recv_from(&mut buf)).await.is_none(),
            "9th echo must be silently dropped"
        );

        // Random unknown token is silently dropped.
        let unknown = AttachToken::random().unwrap();
        udp.send_to(
            &encode_probe_request(unknown.as_bytes(), &[0xaa; 16]),
            wt_addr,
        )
        .await
        .unwrap();
        assert!(
            driven_for(QUIET, udp.recv_from(&mut buf)).await.is_none(),
            "unknown token must be silently dropped"
        );

        // A fresh guest carrier token is rejected as a probe token AND remains unspent for WebTransport.
        send_text(&mut pipe.guest, ASK).await;
        let carrier_reply = carrier(text(&mut pipe.guest).await);
        let carrier_token = AttachToken::parse(carrier_reply["token"].as_str().unwrap()).unwrap();
        udp.send_to(
            &encode_probe_request(carrier_token.as_bytes(), &[0xbb; 16]),
            wt_addr,
        )
        .await
        .unwrap();
        assert!(
            driven_for(QUIET, udp.recv_from(&mut buf)).await.is_none(),
            "carrier token must not answer UDP probes"
        );
        let new_page = attach(&splice, &carrier_reply)
            .await
            .expect("carrier token must remain unspent after probe rejection");

        // QUIC/WebTransport datagrams still work on the exact same UDP port after probe demuxing.
        send_binary(&mut pipe.lane, b"still-quic".to_vec()).await;
        assert_eq!(
            datagram(&new_page, WAIT).await.as_deref(),
            Some(&b"still-quic"[..])
        );

        // Advancing past TOKEN_LIFE expires the unused host probe token (silently dropped).
        tokio::time::advance(TOKEN_LIFE + Duration::from_secs(1)).await;
        udp.send_to(
            &encode_probe_request(host_token.as_bytes(), &[0xcc; 16]),
            wt_addr,
        )
        .await
        .unwrap();
        assert!(
            driven_for(QUIET, udp.recv_from(&mut buf)).await.is_none(),
            "expired probe token must be silently dropped"
        );

        // A splice without WebTransport replies `no-probe` to `probe?`.
        let plain = Splice::bind(SocketAddr::from(([127, 0, 0, 1], 0)), None)
            .await
            .unwrap();
        let id = GuestLink::mint().unwrap().id();
        let mut h = dial(&plain, id, "host", &[]).await.unwrap();
        let mut g = dial(&plain, id, "guest", &[]).await.unwrap();
        send_text(&mut g, PROBE_ASK).await;
        assert_eq!(
            text(&mut g).await,
            Some(serde_json::from_str::<Value>(&RelayText::NoProbe.text()).unwrap())
        );
        send_text(&mut h, PROBE_ASK).await;
        assert_eq!(
            text(&mut h).await,
            Some(serde_json::from_str::<Value>(&RelayText::NoProbe.text()).unwrap())
        );
    });
}

/// Web Connect (`Key::Web`) QUIC datagram lane & reflexive UDP probe end to end:
/// - A lane-capable Web Connect standby (`x-rdx-lane: 1`, no relay claim) receives a `lane-offer`
///   immediately after the browser's grant.
/// - Host attaches on `/h/<token>`, browser asks `carrier?` on `/w/<host>?side=guest` and attaches
///   on `/l/<token>`, and datagrams flow symmetrically both ways.
/// - Both seats can ask `probe?` and get echoed on the demuxed UDP port.
/// - Closing the browser closes both QUIC legs.
#[test]
fn web_connect_carries_symmetrical_quic_datagrams_and_probes() {
    paused(|| async {
        use std::time::{SystemTime, UNIX_EPOCH};

        use rdx_guest::p2p::{encode_probe_request, verify_probe_response, PROBE_RESP_V4_LEN};
        use rdx_guest_link::lane::AttachToken;
        use tokio::net::UdpSocket;

        const HOLDER: [u8; 16] = [0x11; 16];
        const HOST: [u8; 16] = [0x22; 16];
        const HOST_TEXT: &str = "22222222-2222-2222-2222-222222222222";
        const PROBE_ASK: &str = r#"{"v":1,"t":"probe?"}"#;

        let web_signer = SigningKey::from_bytes(&[0x77; 32]);
        let chan = if rdx_protocol::CHANNEL == "development" {
            1u8
        } else {
            2u8
        };
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let sign_blob = |mut body: Vec<u8>| {
            let sig = web_signer.sign(&body);
            body.extend_from_slice(&sig.to_bytes());
            body
        };
        let mut seat_body = b"RDX-WEB-SEAT/1\0\0".to_vec();
        seat_body.push(chan);
        seat_body.extend_from_slice(&HOLDER);
        seat_body.extend_from_slice(&HOST);
        seat_body.extend_from_slice(&(now_secs + 600).to_be_bytes());
        let seat_ticket = URL_SAFE_NO_PAD.encode(sign_blob(seat_body));

        let mut grant_body = b"RDX-WEB-GRANT/1\0".to_vec();
        grant_body.push(chan);
        grant_body.push(1);
        grant_body.extend_from_slice(&HOLDER);
        grant_body.extend_from_slice(&HOST);
        grant_body.extend_from_slice(&[0xaa; 32]);
        grant_body.extend_from_slice(&[0xbb; 32]);
        grant_body.extend_from_slice(&[0x01; 16]);
        grant_body.extend_from_slice(&(now_secs + 60).to_be_bytes());
        grant_body.extend_from_slice(&3600u32.to_be_bytes());
        let grant_bytes = sign_blob(grant_body);

        let any = SocketAddr::from(([127, 0, 0, 1], 0));
        let endpoint = WebTransport::self_signed_rig(any, ORIGIN).expect("endpoint");
        let splice = Splice::bind_web_webtransport(any, None, web_signer.verifying_key(), endpoint)
            .await
            .expect("bind");

        let host_url = format!("ws://{}/w/{HOST_TEXT}?side=host", splice.local_addr());
        let mut host_req = host_url.into_client_request().unwrap();
        host_req
            .headers_mut()
            .insert("x-rdx-web-seat", seat_ticket.parse().unwrap());
        host_req
            .headers_mut()
            .insert("x-rdx-lane", "1".parse().unwrap());
        let (mut host, _) = connect_async(host_req).await.expect("web standby");

        let guest_url = format!("ws://{}/w/{HOST_TEXT}?side=guest", splice.local_addr());
        let (mut guest, _) = connect_async(guest_url.into_client_request().unwrap())
            .await
            .expect("web browser");
        send_binary(&mut guest, grant_bytes.clone()).await;

        // Host receives the grant first, then the lane-offer carrying the QUIC /h/<token>.
        assert_eq!(binary(&mut host).await, Some(grant_bytes));
        let offer = offered_value(text(&mut host).await);
        let host_quic = attach(&splice, &offer).await.expect("web host QUIC lane");

        // Browser asks `carrier?` on /w/ and attaches its QUIC /l/<token> carrier.
        send_text(&mut guest, ASK).await;
        let answer = carrier(text(&mut guest).await);
        let page_quic = attach(&splice, &answer)
            .await
            .expect("web browser QUIC carrier");

        host_quic
            .send_datagram(vec![0x42; 128].into())
            .expect("host->page");
        assert_eq!(datagram(&page_quic, WAIT).await, Some(vec![0x42; 128]));
        page_quic
            .send_datagram(vec![0x24; 64].into())
            .expect("page->host");
        assert_eq!(datagram(&host_quic, WAIT).await, Some(vec![0x24; 64]));

        // Reflexive UDP probe works on Key::Web seats too.
        send_text(&mut guest, PROBE_ASK).await;
        let probe = text(&mut guest).await.expect("web probe reply");
        assert_eq!(probe["t"], "probe");
        let probe_token = AttachToken::parse(probe["token"].as_str().unwrap()).unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let local = udp.local_addr().unwrap();
        let wt_addr = splice.webtransport_addr().expect("wt addr");
        let nonce = [0x5a; 16];
        udp.send_to(
            &encode_probe_request(probe_token.as_bytes(), &nonce),
            wt_addr,
        )
        .await
        .unwrap();
        let mut buf = [0u8; 64];
        let (len, _) = driven_for(WAIT, udp.recv_from(&mut buf))
            .await
            .expect("probe reply")
            .expect("recv");
        assert_eq!(len, PROBE_RESP_V4_LEN);
        assert_eq!(
            verify_probe_response(&buf[..len], probe_token.as_bytes(), &nonce),
            Some(local)
        );

        guest.close(None).await.unwrap();
        assert!(closed(&mut host).await, "web host seat");
        assert!(carrier_closed(&host_quic).await, "web host QUIC lane");
        assert!(carrier_closed(&page_quic).await, "web browser QUIC carrier");
    });
}

/// Attaching via the TCP/WS fallback lane (`/g/<id>?side=lane`) forgets the companion `/h/<token>`
/// minted in the same `lane-offer`, and 0-byte datagrams in either direction are dropped uncounted.
#[test]
fn ws_fallback_forgets_companion_quic_token_and_empty_datagrams_are_dropped() {
    paused(|| async {
        let relay = allowing("allow");
        let splice = splice(&relay).await;
        let id = GuestLink::mint().unwrap().id();
        let claim = Claim::new(0x69, 1);
        let mut host = host(&splice, id, &claim, true).await;
        let mut guest = guest(&splice, id).await;
        let _ = relay.arrives(WAIT).await.expect("billing is asked");

        let offer = offered_value(text(&mut host).await);
        let nonce: [u8; 32] = URL_SAFE_NO_PAD
            .decode(offer["nonce"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        let mut ws_lane = lane(&splice, id, &claim.proof(id, 1, &nonce))
            .await
            .expect("WS fallback lane");
        // Companion `/h/<token>` from the same offer must now be forgotten and refused.
        assert!(
            attach(&splice, &offer).await.is_none(),
            "companion /h/<token> stayed valid after WS fallback attach"
        );

        send_text(&mut guest, ASK).await;
        let answer = carrier(text(&mut guest).await);
        let page_quic = attach(&splice, &answer).await.expect("guest carrier");

        // Empty 0-byte datagrams from either side are dropped; following non-empty markers arrive.
        send_binary(&mut ws_lane, Vec::new()).await;
        send_binary(&mut ws_lane, vec![0x42]).await;
        assert_eq!(datagram(&page_quic, WAIT).await, Some(vec![0x42]));

        page_quic.send_datagram(Vec::new().into()).unwrap();
        page_quic.send_datagram(vec![0x24].into()).unwrap();
        assert_eq!(binary(&mut ws_lane).await, Some(vec![0x24]));
    });
}

/// A TCP-only splice configured with `stun_addr` advertises `"stun"` on `no-probe` ONLY once both
/// seats are paired and allowed (never to an unpaired seat), refuses invalid STUN addresses at
/// bind time, and emits a message older hosts still read cleanly as `no-probe`.
#[test]
fn splice_with_stun_advertises_stun_only_when_paired_and_allowed() {
    paused(|| async {
        use rdx_guest_link::lane::RelayText;

        const PROBE_ASK: &str = r#"{"v":1,"t":"probe?"}"#;
        const STUN: &str = "198.51.100.10:443";

        // Malformed STUN address is refused at bind time.
        assert!(Splice::bind_with_stun(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            None,
            Some("not-a-host-port".to_owned()),
        )
        .await
        .is_err());

        let splice = Splice::bind_with_stun(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            None,
            Some(STUN.to_owned()),
        )
        .await
        .unwrap();
        let id = GuestLink::mint().unwrap().id();
        let mut h = dial(&splice, id, "host", &[]).await.unwrap();

        // Lone unpaired seat receives plain `no-probe` with zero STUN leak.
        send_text(&mut h, PROBE_ASK).await;
        assert_eq!(
            text(&mut h).await,
            Some(serde_json::from_str::<Value>(&RelayText::NoProbe.text()).unwrap()),
            "unpaired seat must not receive stun address"
        );

        // Once the guest pairs, both seats receive `no-probe` carrying `"stun"`.
        let mut g = dial(&splice, id, "guest", &[]).await.unwrap();
        let expected: Value = serde_json::from_str(
            &RelayText::NoProbeWithStun {
                stun: STUN.to_owned(),
            }
            .text(),
        )
        .unwrap();
        assert_eq!(expected["t"], "no-probe");
        assert_eq!(expected["stun"], STUN);

        send_text(&mut h, PROBE_ASK).await;
        assert_eq!(text(&mut h).await, Some(expected.clone()));
        send_text(&mut g, PROBE_ASK).await;
        assert_eq!(text(&mut g).await, Some(expected));
    });
}
