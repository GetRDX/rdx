//! The direct machine (`--unproxied`, §3.2 and §6 of
//! `docs/superpowers/specs/2026-11-23-guest-route-handout-design.md`), as a host's direct dial,
//! a page's ticket, billing and, in one test, the protected relay that hands out the route meet
//! it.
//!
//! Tickets are minted here with `issued` a skew past a wall-clock reading taken after the direct
//! machine started, so check 5c (nothing issued within the skew of the start) passes without
//! waiting. Only the test where the protected relay mints on its own clock waits out the skew,
//! once. Every other wait is the splice's own timer on a paused clock that moves only when the
//! test advances it.

mod fake_http;

use std::{
    future::Future,
    net::SocketAddr,
    sync::{mpsc, Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ed25519_dalek::{Signer, SigningKey};
use fake_http::{json, Answer, FakeHttp};
use futures_util::{SinkExt, StreamExt};
use rdx_guest::{GuestLink, LinkId};
use rdx_guest_link::{
    lane::RelayText,
    route::{
        AcceptedKeys, Authority, Handout, HandoutAnswer, HandoutKey, RouteTicket, CLOCK_SKEW,
        NO_HOST_WAIT, ROUTE_CLOSE_BUSY, ROUTE_CLOSE_NO_HOST, ROUTE_CLOSE_TICKET, TICKET_LIFE,
        TICKET_TIME, UNPAIRED_HOST_WAIT,
    },
    Handouts, Meter, Splice,
};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Error, Message},
    MaybeTlsStream, WebSocketStream,
};
use zeroize::Zeroizing;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
/// A request's header lines, each a name and a value.
type Headers<'a> = Vec<(&'static str, &'a str)>;
/// A dial's name, its headers and the status it is answered with.
type DialCase<'a> = (&'a str, Headers<'a>, u16);
/// A request's method, target and header lines.
type RequestCase<'a> = (&'a str, String, &'a [(&'a str, &'a str)]);

/// The handout key's seed, §3.3's vector: bytes 0x30 to 0x4f.
const SEED: [u8; 32] = {
    let mut seed = [0u8; 32];
    let mut at = 0;
    while at < 32 {
        seed[at] = 0x30 + at as u8;
        at += 1;
    }
    seed
};
/// A handout key the direct machine does not accept.
const STRANGER_SEED: [u8; 32] = [0x22; 32];
/// A usage ticket's form: 128 base64url characters. Only billing checks its signature.
const TICKET: &str = "oJql9HpnWYAv-VX43C0qFKXJnSO-l_hkEn_5ODRVpPAbNo-SlC3a8xVGFtbvdYiiLKKguO3MfrdLADBk2OgSpLMxNnxNqpOs9umP-D6UZRWlM1PzX-bXGzXSJXRyduYN";
/// The direct machine's own splice secret.
const SECRET: &str = "a-direct-machine-secret-of-at-least-32-characters";
/// The plain policy, which every response of the direct machine carries.
const POLICY: &str = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src blob:; worker-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
/// How long of real time a test waits for something that should come.
const WAIT: Duration = Duration::from_secs(5);
/// How long of real time a test waits to see that something does not come.
const QUIET: Duration = Duration::from_millis(300);
const MS: Duration = Duration::from_millis(1);
/// The splice's MAX_SLOTS: the most guest link ids seated at once.
const MAX_SLOTS: usize = 512;
const LOOPBACK: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0);

fn millis(duration: Duration) -> u64 {
    duration.as_millis() as u64
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn accepted() -> AcceptedKeys {
    AcceptedKeys::parse(&[&hex(&HandoutKey::from_seed(SEED).public())]).expect("the key")
}

fn link() -> LinkId {
    GuestLink::mint().expect("random source").id()
}

/// A fresh random handout id.
fn handout_id() -> [u8; 16] {
    link().as_bytes()
}

fn wall_ms() -> u64 {
    millis(SystemTime::now().duration_since(UNIX_EPOCH).unwrap())
}

/// An `issued` a direct machine that started before this call takes: a skew past its wall
/// clock now, so neither within the skew of its start nor too far ahead.
fn issued_now() -> u64 {
    wall_ms() + millis(CLOCK_SKEW)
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

    fn public(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    /// `x-rdx-relay-claim` for `id`.
    fn header(&self, id: LinkId) -> String {
        let public = self.public();
        let mut message = b"RDX-RELAY-CLAIM\x01".to_vec();
        message.extend_from_slice(&id.as_bytes());
        message.extend_from_slice(&public);
        message.extend_from_slice(&self.generation.to_be_bytes());
        let signature = self.key.sign(&message).to_bytes();
        format!("1.{}.{}.{}", hex(&public), self.generation, hex(&signature))
    }
}

/// A handout of `id` for `claim`'s key, as the protected relay mints one now.
fn mint(id: LinkId, claim: &Claim) -> Handout {
    HandoutKey::from_seed(SEED).mint(id, handout_id(), claim.public(), issued_now())
}

async fn direct() -> Splice {
    let splice = Splice::bind_unproxied(LOOPBACK, accepted())
        .await
        .expect("bind");
    // Ensure wall_ms() is strictly past started_ms so tickets minted at `issued_now()` pass
    // check 5c (`issued > started_ms + CLOCK_SKEW`) deterministically even within one millisecond.
    std::thread::sleep(Duration::from_millis(2));
    splice
}

async fn metered_direct(billing: &FakeHttp) -> Splice {
    let secret = Zeroizing::new(SECRET.to_owned());
    let meter = Meter::new(&billing.url(), &secret).expect("meter");
    let splice = Splice::metered_unproxied(LOOPBACK, meter, accepted())
        .await
        .expect("bind");
    std::thread::sleep(Duration::from_millis(2));
    splice
}

/// Billing that allows every pairing and every report.
fn allowing() -> FakeHttp {
    let answer: Answer = Arc::new(|_| json(200, serde_json::json!({ "decision": "allow" })));
    FakeHttp::start(answer)
}

/// Billing that answers a pairing `allow` only once the test sends on the returned sender, so
/// the test decides what happens while billing is being asked.
fn held_billing() -> (FakeHttp, mpsc::Sender<()>) {
    let (release, released) = mpsc::channel::<()>();
    let released = Mutex::new(released);
    let answer: Answer = Arc::new(move |request: &Value| {
        if request["event"] == "paired" {
            let _ = released.lock().unwrap().recv();
        }
        json(200, serde_json::json!({ "decision": "allow" }))
    });
    (FakeHttp::start(answer), release)
}

/// A dial of `side` at `id` with `headers`: the socket, or the status it was refused with.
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

/// A host's direct seat: a fresh claim of `claim`, the route ticket and the usage ticket.
async fn host(
    splice: &Splice,
    id: LinkId,
    claim: &Claim,
    ticket: &RouteTicket,
) -> Result<Socket, u16> {
    let (claim, ticket) = (claim.header(id), ticket.text());
    let headers = [
        ("x-rdx-relay-claim", claim.as_str()),
        ("x-rdx-route-ticket", ticket.as_str()),
        ("x-rdx-ticket", TICKET),
    ];
    dial(splice, id, "host", &headers).await
}

/// A guest's seat whose first message is `first`.
async fn guest(splice: &Splice, id: LinkId, first: Message) -> Socket {
    let mut socket = dial(splice, id, "guest", &[]).await.expect("the upgrade");
    socket.send(first).await.expect("the first message");
    socket
}

/// A guest's first message: its ticket's 185 bytes.
fn ticket_of(ticket: &RouteTicket) -> Message {
    Message::Binary(ticket.bytes().to_vec().into())
}

fn binary_of(bytes: &[u8]) -> Message {
    Message::Binary(bytes.to_vec().into())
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

/// The next binary message within [`WAIT`] of real time, skipping pings.
async fn binary(socket: &mut Socket) -> Option<Vec<u8>> {
    within(WAIT, async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Binary(bytes))) => return Some(bytes.to_vec()),
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                _ => return None,
            }
        }
    })
    .await
    .flatten()
}

/// How the splice closed `socket` within [`WAIT`] of real time, reading nothing else first:
/// `Some` with the code its Close frame carried, or `Some(None)` for a close that carried none
/// (a frame without a code, or the connection just ending). `None` if something else came, or
/// nothing did.
async fn close_code(socket: &mut Socket) -> Option<Option<u16>> {
    let next = within(WAIT, async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                other => return other,
            }
        }
    })
    .await?;
    match next {
        Some(Ok(Message::Close(frame))) => Some(frame.map(|frame| u16::from(frame.code))),
        Some(Err(_)) | None => Some(None),
        Some(Ok(_)) => None,
    }
}

/// Whether nothing comes on `socket` for [`QUIET`] of real time.
async fn quiet(socket: &mut Socket) -> bool {
    within(QUIET, socket.next()).await.is_none()
}

/// Closes `socket` and waits for its connection to end, which the splice does only after it let
/// the seat go: whatever the test does next meets the slot without it.
async fn leave(mut socket: Socket) {
    let _ = socket.close(None).await;
    let ended = within(WAIT, async {
        while let Some(Ok(_)) = socket.next().await {}
    })
    .await;
    assert!(ended.is_some(), "the splice let the seat go");
}

/// A guest's seat with `ticket` again is refused as a used ticket: so the seat that first came
/// with it spent it, and was seated in the same step.
async fn replay_is_refused(splice: &Splice, id: LinkId, ticket: &RouteTicket) {
    let mut replay = guest(splice, id, ticket_of(ticket)).await;
    assert_eq!(
        close_code(&mut replay).await,
        Some(Some(ROUTE_CLOSE_TICKET)),
        "a used ticket"
    );
}

/// Every pairing billing hears of until it is quiet for [`QUIET`] of real time.
async fn pairings(billing: &FakeHttp) -> usize {
    let mut count = 0;
    while let Some(seen) = billing.arrives(QUIET).await {
        count += usize::from(seen.body["event"] == "paired");
    }
    count
}

/// Runs `test` on a paused clock that moves only when the test advances it. A blocking task
/// holds tokio's auto-advance off for the whole test. A real-time guard outside the runtime
/// ends a test that hangs.
fn paused<F, Fut>(test: F)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = ()>,
{
    let (done, finished) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .expect("runtime");
        runtime.block_on(async move {
            let (release, hold) = mpsc::channel::<()>();
            let holding = tokio::task::spawn_blocking(move || {
                let _ = hold.recv();
            });
            test().await;
            drop(release);
            holding.await.expect("the hold");
        });
        let _ = done.send(());
    });
    match finished.recv_timeout(Duration::from_secs(120)) {
        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
            if let Err(panic) = thread.join() {
                std::panic::resume_unwind(panic);
            }
        }
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("the test hung"),
    }
}

/// A response: its status, its headers with lower-cased names, and its body.
struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find_map(|(key, value)| (key == name).then_some(value.as_str()))
    }
}

/// The request `method target` with `headers`, each line as given, and its response.
async fn request(
    splice: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
) -> Response {
    let mut stream = TcpStream::connect(splice).await.unwrap();
    let mut head = format!("{method} {target} HTTP/1.1\r\nHost: direct.example\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await.unwrap();
    let split = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("a head and a body");
    let head = String::from_utf8(bytes[..split].to_vec()).unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    let headers = head
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(": "))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.to_owned()))
        .collect();
    Response {
        status,
        headers,
        body: bytes[split + 4..].to_vec(),
    }
}

/// The guest's half of a handout the protected relay answers a page's ask with.
async fn ask_handout(relay: &Splice, id: LinkId) -> (String, RouteTicket) {
    let target = format!("/g/{}?side=handout", id.text());
    let asked = [("x-rdx-route", "1"), ("content-length", "0")];
    let answer = request(relay.local_addr(), "POST", &target, &asked).await;
    let text = String::from_utf8(answer.body).unwrap();
    match HandoutAnswer::parse(&text) {
        Some(HandoutAnswer::Handout { authority, ticket }) => {
            (authority.as_str().to_owned(), ticket)
        }
        _ => panic!("a handout: {text}"),
    }
}

/// The host's half, from its protected seat.
async fn host_handout(socket: &mut Socket) -> RouteTicket {
    let message = within(WAIT, socket.next()).await.flatten();
    let Some(Ok(Message::Text(text))) = message else {
        panic!("a text message: {message:?}");
    };
    match RelayText::parse(&text) {
        Some(RelayText::Handout { ticket, .. }) => ticket,
        _ => panic!("a handout: {text}"),
    }
}

/// The whole route: a host seated at the protected relay is handed a handout there, dials the
/// direct machine with a newer claim, its ticket and its usage ticket. A second handout's guest
/// then meets that host and is refused, and billing hears nothing of it. The first handout's page
/// dials with its own ticket first and then message 1: they pair, billing is asked once, and
/// bytes go both ways, none of them the ticket.
#[tokio::test]
async fn a_handout_pairs_its_own_two_ends_at_the_direct_machine() {
    let billing = allowing();
    let direct = metered_direct(&billing).await;
    let started = tokio::time::Instant::now();
    let authority = Authority::parse(&direct.local_addr().to_string()).expect("an authority");
    let handouts = Handouts {
        key: HandoutKey::from_seed(SEED),
        authority,
        is_rig: false,
    };
    let relay = Splice::bind_handouts(LOOPBACK, None, handouts)
        .await
        .expect("bind");
    let id = link();
    let (first, fresh) = (Claim::new(0x21, 1), Claim::new(0x21, 2));
    let first_claim = first.header(id);
    let seat = [
        ("x-rdx-relay-claim", first_claim.as_str()),
        ("x-rdx-route", "1"),
        ("x-rdx-ticket", TICKET),
    ];
    let mut protected = dial(&relay, id, "host", &seat).await.expect("a seat");
    // The protected relay mints on its own wall clock, which check 5c holds to the direct
    // machine's start and the skew: a lower bound to wait, once.
    tokio::time::sleep((CLOCK_SKEW + MS).saturating_sub(started.elapsed())).await;

    let (authority, guest_ticket) = ask_handout(&relay, id).await;
    assert_eq!(authority, direct.local_addr().to_string());
    let host_ticket = host_handout(&mut protected).await;
    let mut host = host(&direct, id, &fresh, &host_ticket)
        .await
        .expect("the host's direct seat");

    // A second handout's guest meets the first's host alone in the slot, and is refused.
    let (_, second_guest) = ask_handout(&relay, id).await;
    host_handout(&mut protected).await;
    let mut stranger = guest(&direct, id, ticket_of(&second_guest)).await;
    assert_eq!(
        close_code(&mut stranger).await,
        Some(Some(ROUTE_CLOSE_TICKET))
    );

    let mut page = guest(&direct, id, ticket_of(&guest_ticket)).await;
    page.send(binary_of(&[1])).await.unwrap();
    assert_eq!(binary(&mut host).await, Some(vec![1]), "message 1 first");
    host.send(binary_of(&[2])).await.unwrap();
    assert_eq!(binary(&mut page).await, Some(vec![2]));
    let paired = billing.arrives(WAIT).await.expect("billing is asked");
    assert_eq!(paired.body["event"], "paired");
    assert_eq!(paired.body["link"], id.text());
    assert_eq!(paired.body["ticket"], TICKET);
    assert_eq!(pairings(&billing).await, 0, "billing was asked again");
}

/// What spoils a ticket, one check of §3.2 at a time.
#[derive(Clone, Copy, Debug)]
enum Spoil {
    OtherSide,
    OtherLink,
    OtherClaim,
    UnacceptedSigner,
    Forged,
    Expired,
    TooFarAhead,
    BeforeStart,
}

/// The ticket of `side` for handout `handout` of `id` and `claim`, spoiled by `spoil`.
/// `before` is a wall-clock reading taken before the direct machine started.
fn spoiled(
    spoil: Spoil,
    side: Side,
    id: LinkId,
    handout: [u8; 16],
    claim: &Claim,
    before: u64,
) -> RouteTicket {
    let issued = match spoil {
        Spoil::Expired => before - millis(TICKET_LIFE + CLOCK_SKEW) - 1_000,
        Spoil::TooFarAhead => wall_ms() + millis(CLOCK_SKEW) + 20_000,
        Spoil::BeforeStart => before + millis(CLOCK_SKEW) - 1,
        _ => issued_now(),
    };
    let seed = match spoil {
        Spoil::UnacceptedSigner => STRANGER_SEED,
        _ => SEED,
    };
    let link = match spoil {
        Spoil::OtherLink => link(),
        _ => id,
    };
    let claim_key = match spoil {
        Spoil::OtherClaim => Claim::new(0x3f, 1).public(),
        _ => claim.public(),
    };
    let minted = HandoutKey::from_seed(seed).mint(link, handout, claim_key, issued);
    let (own, other) = match side {
        Side::Host => (minted.host, minted.guest),
        Side::Guest => (minted.guest, minted.host),
    };
    match spoil {
        Spoil::OtherSide => other,
        // The first byte of the signature.
        Spoil::Forged => {
            let mut bytes = own.bytes();
            bytes[121] ^= 1;
            RouteTicket::from_bytes(&bytes).unwrap()
        }
        _ => own,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Host,
    Guest,
}

/// Every ticket the direct machine cannot take is refused, and before billing is asked: each
/// host is refused beside a seated guest of its own handout, and each guest beside a seated host
/// of its own, that a seat taken would have paired with. A host's ticket fails its checks before
/// the upgrade (403, and 400 with none); a guest's closes with 4001. Then a good guest of one of
/// those handouts pairs, and billing hears of that.
#[test]
fn every_ticket_the_direct_machine_cannot_take_is_refused_before_billing_is_asked() {
    paused(|| async {
        let before = wall_ms();
        let billing = allowing();
        let direct = metered_direct(&billing).await;
        let claim = Claim::new(0x31, 1);
        let mut seated = Vec::new();
        let host_spoils = [
            Spoil::OtherSide,
            Spoil::OtherLink,
            Spoil::OtherClaim,
            Spoil::UnacceptedSigner,
            Spoil::Forged,
            Spoil::Expired,
            Spoil::TooFarAhead,
            Spoil::BeforeStart,
        ];
        for spoil in host_spoils {
            let (id, handout) = (link(), handout_id());
            let good = HandoutKey::from_seed(SEED).mint(id, handout, claim.public(), issued_now());
            seated.push(guest(&direct, id, ticket_of(&good.guest)).await);
            replay_is_refused(&direct, id, &good.guest).await;
            let ticket = spoiled(spoil, Side::Host, id, handout, &claim, before);
            let refused = host(&direct, id, &claim, &ticket).await.err();
            assert_eq!(refused, Some(403), "{spoil:?}");
        }
        let id = link();
        let good = mint(id, &claim);
        seated.push(guest(&direct, id, ticket_of(&good.guest)).await);
        let claim_text = claim.header(id);
        let without = [
            ("x-rdx-relay-claim", claim_text.as_str()),
            ("x-rdx-ticket", TICKET),
        ];
        assert_eq!(dial(&direct, id, "host", &without).await.err(), Some(400));
        let replayed = mint(link(), &claim);
        let first = host(&direct, link_of(&replayed), &claim, &replayed.host).await;
        seated.push(first.expect("the first use"));
        let again = Claim::new(0x31, 2);
        let replay = host(&direct, link_of(&replayed), &again, &replayed.host).await;
        assert_eq!(replay.err(), Some(403), "a replay");

        let guest_spoils = [
            Spoil::OtherSide,
            Spoil::OtherLink,
            Spoil::UnacceptedSigner,
            Spoil::Forged,
            Spoil::Expired,
            Spoil::TooFarAhead,
            Spoil::BeforeStart,
        ];
        let mut control = None;
        for spoil in guest_spoils {
            let (id, handout) = (link(), handout_id());
            let good = HandoutKey::from_seed(SEED).mint(id, handout, claim.public(), issued_now());
            seated.push(host(&direct, id, &claim, &good.host).await.expect("a host"));
            let ticket = spoiled(spoil, Side::Guest, id, handout, &claim, before);
            let mut refused = guest(&direct, id, ticket_of(&ticket)).await;
            let code = close_code(&mut refused).await;
            assert_eq!(code, Some(Some(ROUTE_CLOSE_TICKET)), "{spoil:?}");
            control = Some((id, good.guest));
        }
        let (id, handout) = (link(), handout_id());
        let good = HandoutKey::from_seed(SEED).mint(id, handout, claim.public(), issued_now());
        seated.push(host(&direct, id, &claim, &good.host).await.expect("a host"));
        let short = Message::Binary(good.guest.bytes()[..184].to_vec().into());
        let long = Message::Binary([&good.guest.bytes()[..], &[0]].concat().into());
        let text = Message::Text(good.guest.text().into());
        for (name, first) in [("short", short), ("long", long), ("text", text)] {
            let mut refused = guest(&direct, id, first).await;
            let code = close_code(&mut refused).await;
            assert_eq!(code, Some(Some(ROUTE_CLOSE_TICKET)), "{name}");
        }
        assert_eq!(pairings(&billing).await, 0, "billing was asked");

        let (id, ticket) = control.expect("a seated host");
        let mut paired = guest(&direct, id, ticket_of(&ticket)).await;
        paired.send(binary_of(&[1])).await.unwrap();
        assert_eq!(pairings(&billing).await, 1, "the control pairing");
        assert!(quiet(&mut paired).await);
        drop(seated);
    });
}

/// The link a handout's tickets name.
fn link_of(handout: &Handout) -> LinkId {
    handout.host.link()
}

/// A guest with no host of its handout is closed 4004 NO_HOST_WAIT after it sat down, and not a
/// moment before; one whose host came is not.
#[test]
fn a_guest_alone_is_closed_no_host_after_no_host_wait() {
    paused(|| async {
        let direct = direct().await;
        let claim = Claim::new(0x41, 1);
        let (alone_id, paired_id) = (link(), link());
        let (alone, paired) = (mint(alone_id, &claim), mint(paired_id, &claim));
        let mut lone = guest(&direct, alone_id, ticket_of(&alone.guest)).await;
        replay_is_refused(&direct, alone_id, &alone.guest).await;
        let mut page = guest(&direct, paired_id, ticket_of(&paired.guest)).await;
        replay_is_refused(&direct, paired_id, &paired.guest).await;
        let mut host = host(&direct, paired_id, &claim, &paired.host)
            .await
            .expect("a host");
        tokio::time::advance(NO_HOST_WAIT - MS).await;
        assert!(quiet(&mut lone).await, "closed before NO_HOST_WAIT");
        tokio::time::advance(MS).await;
        assert_eq!(close_code(&mut lone).await, Some(Some(ROUTE_CLOSE_NO_HOST)));
        page.send(binary_of(&[1])).await.unwrap();
        assert_eq!(binary(&mut host).await, Some(vec![1]), "a paired guest");
    });
}

/// A guest whose host leaves while billing is still being asked is closed 4004; once billing
/// allowed the pipe, a host that leaves closes it as today, with no code.
#[test]
fn a_guest_whose_host_leaves_before_the_pipe_is_allowed_is_closed_no_host() {
    paused(|| async {
        let (billing, release) = held_billing();
        let direct = metered_direct(&billing).await;
        let claim = Claim::new(0x42, 1);
        let id = link();
        let handout = mint(id, &claim);
        let host_seat = host(&direct, id, &claim, &handout.host)
            .await
            .expect("a host");
        let mut page = guest(&direct, id, ticket_of(&handout.guest)).await;
        let asked = billing.arrives(WAIT).await.expect("billing is asked");
        assert_eq!(asked.body["event"], "paired");
        leave(host_seat).await;
        release.send(()).unwrap();
        assert_eq!(close_code(&mut page).await, Some(Some(ROUTE_CLOSE_NO_HOST)));

        let billing = allowing();
        let direct = metered_direct(&billing).await;
        let id = link();
        let handout = mint(id, &claim);
        let mut host_seat = host(&direct, id, &claim, &handout.host)
            .await
            .expect("a host");
        let mut page = guest(&direct, id, ticket_of(&handout.guest)).await;
        page.send(binary_of(&[1])).await.unwrap();
        assert_eq!(binary(&mut host_seat).await, Some(vec![1]));
        leave(host_seat).await;
        assert_eq!(close_code(&mut page).await, Some(None));
    });
}

/// A host with no guest is closed UNPAIRED_HOST_WAIT after it sat down, with no code, and not a
/// moment before; one with its guest is not.
#[test]
fn a_host_alone_is_closed_without_a_code_after_unpaired_host_wait() {
    paused(|| async {
        let direct = direct().await;
        let claim = Claim::new(0x43, 1);
        let (alone_id, paired_id) = (link(), link());
        let (alone, paired) = (mint(alone_id, &claim), mint(paired_id, &claim));
        let mut lone = host(&direct, alone_id, &claim, &alone.host)
            .await
            .expect("a host");
        let mut host_seat = host(&direct, paired_id, &claim, &paired.host)
            .await
            .expect("a host");
        let mut page = guest(&direct, paired_id, ticket_of(&paired.guest)).await;
        page.send(binary_of(&[1])).await.unwrap();
        assert_eq!(binary(&mut host_seat).await, Some(vec![1]));
        tokio::time::advance(UNPAIRED_HOST_WAIT - MS).await;
        assert!(quiet(&mut lone).await, "closed before UNPAIRED_HOST_WAIT");
        tokio::time::advance(MS).await;
        assert_eq!(close_code(&mut lone).await, Some(None));
        page.send(binary_of(&[2])).await.unwrap();
        assert_eq!(binary(&mut host_seat).await, Some(vec![2]), "a paired host");
    });
}

/// A guest that sends nothing is closed 4001 TICKET_TIME after its upgrade, and not before.
#[test]
fn a_guest_without_its_ticket_in_ticket_time_is_closed_ticket() {
    paused(|| async {
        let direct = direct().await;
        let mut silent = dial(&direct, link(), "guest", &[])
            .await
            .expect("the upgrade");
        tokio::time::advance(TICKET_TIME - MS).await;
        assert!(quiet(&mut silent).await, "closed before TICKET_TIME");
        tokio::time::advance(MS).await;
        assert_eq!(
            close_code(&mut silent).await,
            Some(Some(ROUTE_CLOSE_TICKET))
        );
    });
}

/// With every slot held, a host is answered 503 and a guest closed 4029, and neither ticket is
/// spent: once slots come free, the same tickets are taken.
#[test]
fn with_the_slots_full_a_seat_is_busy_and_its_ticket_is_not_spent() {
    paused(|| async {
        let direct = direct().await;
        let claim = Claim::new(0x44, 1);
        let mut held = Vec::new();
        for _ in 0..MAX_SLOTS {
            let id = link();
            let handout = mint(id, &claim);
            let seat = host(&direct, id, &claim, &handout.host).await;
            held.push(seat.expect("a slot"));
        }
        let (host_id, guest_id) = (link(), link());
        let (for_host, for_guest) = (mint(host_id, &claim), mint(guest_id, &claim));
        let refused = host(&direct, host_id, &claim, &for_host.host).await;
        assert_eq!(refused.err(), Some(503));
        let mut busy = guest(&direct, guest_id, ticket_of(&for_guest.guest)).await;
        assert_eq!(close_code(&mut busy).await, Some(Some(ROUTE_CLOSE_BUSY)));

        leave(held.pop().unwrap()).await;
        leave(held.pop().unwrap()).await;
        let taken = host(&direct, host_id, &claim, &for_host.host).await;
        let _taken = taken.expect("the same host ticket");
        let mut sat = guest(&direct, guest_id, ticket_of(&for_guest.guest)).await;
        replay_is_refused(&direct, guest_id, &for_guest.guest).await;
        assert!(quiet(&mut sat).await, "the same guest ticket");
    });
}

/// A host of another handout than the slot's pipe retires that pipe only with a greater
/// generation of the key the slot pins: the pipe's guest is closed 4004 and its host with no code.
/// The same generation, an older one or another key is refused after its upgrade, and the pipe
/// goes on.
#[test]
fn a_host_of_another_handout_retires_a_pipe_only_with_a_newer_claim_of_its_key() {
    paused(|| async {
        let direct = direct().await;
        let id = link();
        let first = Claim::new(0x51, 2);
        let handout = mint(id, &first);
        let mut old_host = host(&direct, id, &first, &handout.host)
            .await
            .expect("a host");
        let mut old_guest = guest(&direct, id, ticket_of(&handout.guest)).await;
        old_guest.send(binary_of(&[1])).await.unwrap();
        assert_eq!(binary(&mut old_host).await, Some(vec![1]));
        let refused = [
            ("the same generation", Claim::new(0x51, 2)),
            ("an older one", Claim::new(0x51, 1)),
            ("another key", Claim::new(0x52, 9)),
        ];
        for (name, claim) in refused {
            let other = mint(id, &claim);
            let mut seat = host(&direct, id, &claim, &other.host)
                .await
                .expect("its ticket checks");
            assert_eq!(close_code(&mut seat).await, Some(None), "{name}");
            old_guest.send(binary_of(&[2])).await.unwrap();
            assert_eq!(binary(&mut old_host).await, Some(vec![2]), "{name}");
        }
        let newer = Claim::new(0x51, 3);
        let other = mint(id, &newer);
        let mut new_host = host(&direct, id, &newer, &other.host)
            .await
            .expect("a host");
        assert_eq!(
            close_code(&mut old_guest).await,
            Some(Some(ROUTE_CLOSE_NO_HOST))
        );
        assert_eq!(close_code(&mut old_host).await, Some(None));
        let mut new_guest = guest(&direct, id, ticket_of(&other.guest)).await;
        new_guest.send(binary_of(&[3])).await.unwrap();
        assert_eq!(binary(&mut new_host).await, Some(vec![3]));
    });
}

/// A guest alone in its slot gives way to a host of another handout only once that host passes
/// the generation rule against the identity the slot still pins: then the guest is closed 4004,
/// the host sits down and is handed nothing the guest sent. A host that fails the rule is refused
/// and the guest is untouched: its own host still pairs with it and gets its message 1.
#[test]
fn a_lone_guest_gives_way_only_to_a_host_that_passes_the_generation_rule() {
    paused(|| async {
        let direct = direct().await;
        let id = link();
        let pinned = Claim::new(0x61, 5);
        let gone = mint(id, &pinned);
        leave(
            host(&direct, id, &pinned, &gone.host)
                .await
                .expect("a host"),
        )
        .await;
        let own = Claim::new(0x61, 6);
        let handout = mint(id, &own);
        let mut lone = guest(&direct, id, ticket_of(&handout.guest)).await;
        replay_is_refused(&direct, id, &handout.guest).await;
        lone.send(binary_of(&[1])).await.unwrap();
        for (name, claim) in [
            ("an older generation", Claim::new(0x61, 4)),
            ("another key", Claim::new(0x62, 9)),
        ] {
            let other = mint(id, &claim);
            let mut seat = host(&direct, id, &claim, &other.host)
                .await
                .expect("its ticket checks");
            assert_eq!(close_code(&mut seat).await, Some(None), "{name}");
            assert!(quiet(&mut lone).await, "{name}: the guest was touched");
        }
        let mut own_host = host(&direct, id, &own, &handout.host)
            .await
            .expect("its own host");
        assert_eq!(binary(&mut own_host).await, Some(vec![1]));

        let id = link();
        let first = Claim::new(0x63, 1);
        let handout = mint(id, &first);
        let mut lone = guest(&direct, id, ticket_of(&handout.guest)).await;
        replay_is_refused(&direct, id, &handout.guest).await;
        lone.send(binary_of(&[9])).await.unwrap();
        let newer = Claim::new(0x63, 2);
        let other = mint(id, &newer);
        let mut new_host = host(&direct, id, &newer, &other.host)
            .await
            .expect("a host");
        assert_eq!(close_code(&mut lone).await, Some(Some(ROUTE_CLOSE_NO_HOST)));
        let mut new_guest = guest(&direct, id, ticket_of(&other.guest)).await;
        new_guest.send(binary_of(&[2])).await.unwrap();
        assert_eq!(
            binary(&mut new_host).await,
            Some(vec![2]),
            "handed the other handout's message"
        );
    });
}

/// A host in a slot that holds no seat sits down only under the generation rule against the
/// identity the slot still pins.
#[test]
fn a_host_in_a_slot_with_no_seats_sits_only_under_the_identity_it_pins() {
    paused(|| async {
        let direct = direct().await;
        let id = link();
        let pinned = Claim::new(0x71, 5);
        let gone = mint(id, &pinned);
        leave(
            host(&direct, id, &pinned, &gone.host)
                .await
                .expect("a host"),
        )
        .await;
        for (name, claim) in [
            ("an older generation", Claim::new(0x71, 4)),
            ("the same generation", Claim::new(0x71, 5)),
            ("another key", Claim::new(0x72, 9)),
        ] {
            let other = mint(id, &claim);
            let mut seat = host(&direct, id, &claim, &other.host)
                .await
                .expect("its ticket checks");
            assert_eq!(close_code(&mut seat).await, Some(None), "{name}");
        }
        let newer = Claim::new(0x71, 6);
        let handout = mint(id, &newer);
        let mut new_host = host(&direct, id, &newer, &handout.host)
            .await
            .expect("a host");
        let mut page = guest(&direct, id, ticket_of(&handout.guest)).await;
        page.send(binary_of(&[1])).await.unwrap();
        assert_eq!(binary(&mut new_host).await, Some(vec![1]));
    });
}

/// A host's direct seat needs exactly one claim, one route ticket and, on a metered machine, one
/// usage ticket, and no web seat; `x-rdx-route` is not minded. Each case is refused before its
/// ticket is checked, or (a claim for another link) at the claim, so the ticket is still good for
/// the seat that carries everything.
#[tokio::test]
async fn a_host_seat_needs_one_claim_one_route_ticket_and_its_usage_ticket() {
    let billing = allowing();
    let direct = metered_direct(&billing).await;
    let id = link();
    let claim = Claim::new(0x81, 1);
    let handout = mint(id, &claim);
    let (claim_text, other_link) = (claim.header(id), claim.header(link()));
    let route = handout.host.text();
    let claim_header = ("x-rdx-relay-claim", claim_text.as_str());
    let route_header = ("x-rdx-route-ticket", route.as_str());
    let usage = ("x-rdx-ticket", TICKET);
    let cases: [DialCase; 9] = [
        ("no claim", vec![route_header, usage], 400),
        (
            "two claims",
            vec![claim_header, claim_header, route_header, usage],
            400,
        ),
        (
            "a claim out of form",
            vec![("x-rdx-relay-claim", "broken"), route_header, usage],
            400,
        ),
        (
            "a claim for another link",
            vec![
                ("x-rdx-relay-claim", other_link.as_str()),
                route_header,
                usage,
            ],
            403,
        ),
        ("no route ticket", vec![claim_header, usage], 400),
        (
            "two route tickets",
            vec![claim_header, route_header, route_header, usage],
            400,
        ),
        (
            "a route ticket out of form",
            vec![claim_header, ("x-rdx-route-ticket", &route[1..]), usage],
            400,
        ),
        ("no usage ticket", vec![claim_header, route_header], 400),
        (
            "a web seat",
            vec![claim_header, route_header, usage, ("x-rdx-web-seat", "x")],
            400,
        ),
    ];
    for (name, headers, status) in cases {
        assert_eq!(
            dial(&direct, id, "host", &headers).await.err(),
            Some(status),
            "{name}"
        );
    }
    let seat = [claim_header, route_header, usage, ("x-rdx-route", "2")];
    assert!(dial(&direct, id, "host", &seat).await.is_ok());
}

/// The direct machine serves nothing but a guest link's seats and lanes: the page, its files,
/// Web Connect, a handout ask (and its pre-flight), any request that is not a WebSocket upgrade
/// and an upgrade to anything else are not found, each with the plain policy.
#[tokio::test]
async fn everything_but_a_seat_is_not_found_with_the_plain_policy() {
    let direct = direct().await;
    let id = link().text();
    let upgrade = [
        ("upgrade", "websocket"),
        ("connection", "upgrade"),
        ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ("sec-websocket-version", "13"),
    ];
    let route = [("x-rdx-route", "1"), ("content-length", "0")];
    let web = "/w/00000000-0000-0000-0000-000000000000";
    let cases: Vec<RequestCase> = vec![
        ("GET", "/".to_owned(), &[]),
        ("GET", format!("/g/{id}"), &[]),
        ("GET", "/v/0123456789abcdef/guest.js".to_owned(), &[]),
        ("GET", format!("/g/{id}?side=host"), &[]),
        ("GET", format!("/g/{id}?side=guest"), &[]),
        ("GET", format!("/g/{id}?side=lane"), &[]),
        ("POST", format!("/g/{id}?side=handout"), &route),
        ("OPTIONS", format!("/g/{id}?side=handout"), &route),
        ("GET", format!("/g/{id}?side=handout"), &upgrade),
        ("GET", format!("/g/{id}"), &upgrade),
        ("GET", format!("/g/{id}/more?side=guest"), &upgrade),
        ("GET", format!("{web}?side=guest"), &upgrade),
        ("GET", format!("{web}?side=host"), &upgrade),
        ("GET", "/?side=guest".to_owned(), &upgrade),
        ("POST", format!("/g/{id}?side=guest"), &upgrade),
    ];
    for (method, target, headers) in cases {
        let answer = request(direct.local_addr(), method, &target, headers).await;
        assert_eq!(answer.status, 404, "{method} {target}");
        assert_eq!(
            answer.header("content-security-policy"),
            Some(POLICY),
            "{method} {target}"
        );
    }
    assert!(dial(&direct, link(), "guest", &[]).await.is_ok(), "a seat");
}

/// With the lane's endpoint too, the direct machine's policy stays the plain one: it serves no
/// page that would connect anywhere.
#[cfg(feature = "webtransport")]
#[tokio::test]
async fn with_an_endpoint_the_policy_is_still_the_plain_one() {
    let direct = endpoint_direct().await;
    let answer = request(direct.local_addr(), "GET", "/", &[]).await;
    assert_eq!(answer.status, 404);
    assert_eq!(answer.header("content-security-policy"), Some(POLICY));
}

#[cfg(feature = "webtransport")]
async fn endpoint_direct() -> Splice {
    let config = rdx_guest_link::WebTransport::self_signed_rig(LOOPBACK, "https://localhost:4433")
        .expect("an endpoint");
    Splice::bind_unproxied_webtransport(LOOPBACK, accepted(), config)
        .await
        .expect("bind")
}

/// `x-rdx-route-ticket` belongs to a host's seat alone: a guest's seat that carries one is
/// refused before its upgrade.
#[tokio::test]
async fn a_route_ticket_on_a_guest_seat_is_refused() {
    let direct = direct().await;
    let id = link();
    let handout = mint(id, &Claim::new(0x91, 1));
    let text = handout.guest.text();
    let carried = [("x-rdx-route-ticket", text.as_str())];
    assert_eq!(dial(&direct, id, "guest", &carried).await.err(), Some(400));
    assert!(dial(&direct, id, "guest", &[]).await.is_ok());
}

/// A lane's request that carries `x-rdx-route-ticket` is refused as out of form (400), where the
/// same request without it reaches the lane's checks (403: no lane was offered).
#[cfg(feature = "webtransport")]
#[tokio::test]
async fn a_route_ticket_on_a_lane_is_refused() {
    let direct = endpoint_direct().await;
    let id = link();
    let handout = mint(id, &Claim::new(0x92, 1));
    let (proof, text) = (format!("1.1.{}", "00".repeat(64)), handout.host.text());
    let lane = [("x-rdx-lane-proof", proof.as_str())];
    let carried = [lane[0], ("x-rdx-route-ticket", text.as_str())];
    assert_eq!(dial(&direct, id, "lane", &carried).await.err(), Some(400));
    assert_eq!(dial(&direct, id, "lane", &lane).await.err(), Some(403));
}
