//! The protected relay's handouts (§5 of
//! `docs/superpowers/specs/2026-11-23-guest-route-handout-design.md`), as a page's ask, a host's
//! seat and, on a metered relay, billing meet them.
//!
//! Timed cases run on a paused clock that moves only when the test advances it, so a wait is
//! judged by the splice's own timers and never by how long real time took. An ask answered "at
//! once" is one answered while the clock has not moved at all.

#[cfg(feature = "meter")]
mod fake_http;

use std::{
    future::Future,
    net::SocketAddr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ed25519_dalek::{Signer, SigningKey};
use futures_util::{SinkExt, StreamExt};
use rdx_guest::{GuestLink, LinkId};
use rdx_guest_link::{
    lane::RelayText,
    route::{AcceptedKeys, Authority, HandoutAnswer, HandoutKey, RouteSide, RouteTicket},
    Handouts, Splice,
};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    task::JoinHandle,
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Error, Message},
    MaybeTlsStream, WebSocketStream,
};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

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
/// The direct machine, at a documentation address.
const AUTHORITY: &str = "192.0.2.7:4433";
/// A ticket's form: 128 base64url characters. Only billing checks its signature.
const TICKET: &str = "oJql9HpnWYAv-VX43C0qFKXJnSO-l_hkEn_5ODRVpPAbNo-SlC3a8xVGFtbvdYiiLKKguO3MfrdLADBk2OgSpLMxNnxNqpOs9umP-D6UZRWlM1PzX-bXGzXSJXRyduYN";
/// The policy of every response today, and with handouts.
const POLICY: &str = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src blob:; worker-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
const HANDOUT_POLICY: &str = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src blob:; worker-src 'self'; connect-src 'self' wss: https:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
/// How long of real time a test waits for something that should come.
const WAIT: Duration = Duration::from_secs(5);
/// How long of real time a test waits to see that something does not come.
const QUIET: Duration = Duration::from_millis(300);
/// §12's HANDOUT_WAIT and HANDOUT_WINDOW, as the tests move the clock by them.
const HANDOUT_WAIT: Duration = Duration::from_secs(5);
const HANDOUT_WINDOW: Duration = Duration::from_secs(60);
const LOOPBACK: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0);

fn handouts(is_rig: bool) -> Handouts {
    Handouts {
        key: HandoutKey::from_seed(SEED),
        authority: Authority::parse(AUTHORITY).expect("an authority"),
        is_rig,
    }
}

async fn relay() -> Splice {
    Splice::bind_handouts(LOOPBACK, None, handouts(false))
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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn link() -> LinkId {
    GuestLink::mint().expect("random source").id()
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

/// A host seat with `claim`, if any, saying it can take the route when `is_capable`.
async fn host(splice: &Splice, id: LinkId, claim: Option<&Claim>, is_capable: bool) -> Socket {
    let text = claim.map(|claim| claim.header(id));
    let mut headers = vec![("x-rdx-ticket", TICKET)];
    if let Some(text) = &text {
        headers.push(("x-rdx-relay-claim", text));
    }
    if is_capable {
        headers.push(("x-rdx-route", "1"));
    }
    dial(splice, id, "host", &headers).await.expect("host")
}

/// A response: its status, its headers with lower-cased names, and its body.
#[derive(Debug)]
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

    /// The answer of a handout ask, in the form §5.3 gives every one.
    fn answer(&self) -> HandoutAnswer {
        assert_eq!(self.status, 200, "{self:?}");
        assert_eq!(self.header("content-type"), Some("application/json"));
        assert_eq!(self.header("cache-control"), Some("no-store"));
        assert_eq!(self.header("content-security-policy"), Some(HANDOUT_POLICY));
        let text = std::str::from_utf8(&self.body).expect("text");
        HandoutAnswer::parse(text).unwrap_or_else(|| panic!("an answer: {text}"))
    }

    fn is_no_handout(&self) -> bool {
        matches!(self.answer(), HandoutAnswer::NoHandout)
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
    let mut head = format!("{method} {target} HTTP/1.1\r\nHost: relay.example\r\n");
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

/// The ask's headers as a page's `fetch` sends them.
const ASK: [(&str, &str); 2] = [("x-rdx-route", "1"), ("content-length", "0")];

fn ask_target(id: LinkId) -> String {
    format!("/g/{}?side=handout", id.text())
}

/// A page's handout ask for `id`, sent at once and answered whenever the splice answers it.
fn ask(splice: &Splice, id: LinkId) -> Pending {
    let addr = splice.local_addr();
    Pending(tokio::spawn(async move {
        request(addr, "POST", &ask_target(id), &ASK).await
    }))
}

/// An ask answered without the clock moving.
async fn ask_at_once(splice: &Splice, id: LinkId) -> Response {
    ask(splice, id).answered().await
}

struct Pending(JoinHandle<Response>);

impl Pending {
    async fn answered(self) -> Response {
        within(WAIT, self.0)
            .await
            .expect("answered without the clock moving")
            .expect("the ask")
    }

    /// Whether no answer comes for a short while of real time.
    async fn is_waiting(&mut self) -> bool {
        within(QUIET, &mut self.0).await.is_none()
    }
}

/// Proves that an ask of `id` is waiting: a second ask of the same link is refused at once,
/// which a relay does only while one already waits for that link. So the clock the test then
/// moves starts the first ask's wait no later than now.
async fn second_ask_is_refused_at_once(splice: &Splice, id: LinkId) {
    assert!(
        ask_at_once(splice, id).await.is_no_handout(),
        "a second waiter on one link"
    );
}

/// The next message that is not a ping or a pong, within [`WAIT`] of real time.
async fn next(socket: &mut Socket) -> Option<Message> {
    within(WAIT, async {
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

/// The host's next message as the handout a host reads: its authority and ticket.
async fn host_handout(socket: &mut Socket) -> (String, RouteTicket) {
    let Some(Message::Text(text)) = next(socket).await else {
        panic!("a text message");
    };
    match RelayText::parse(&text) {
        Some(RelayText::Handout { authority, ticket }) => (authority.as_str().to_owned(), ticket),
        _ => panic!("a handout: {text}"),
    }
}

async fn quiet(socket: &mut Socket) -> bool {
    within(QUIET, socket.next()).await.is_none()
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

/// The page's root element and the policy of its responses.
async fn root_and_policy(splice: &Splice) -> (String, String) {
    let page = request(
        splice.local_addr(),
        "GET",
        &format!("/g/{}", link().text()),
        &[],
    )
    .await;
    assert_eq!(page.status, 200);
    let html = String::from_utf8(page.body.clone()).unwrap();
    let root = html.lines().find(|line| line.starts_with("<html")).unwrap();
    let policy = page.header("content-security-policy").unwrap();
    (root.to_owned(), policy.to_owned())
}

/// With handouts the page says so in its root, a rig's too, and may connect to any `wss:` and
/// `https:` origin, which is all its policy changes; without them both are today's.
#[tokio::test]
async fn with_handouts_the_root_and_the_policy_widen_by_scheme_only() {
    let plain = Splice::bind(LOOPBACK, None).await.unwrap();
    let (root, policy) = root_and_policy(&plain).await;
    assert_eq!(root, r#"<html lang="en">"#);
    assert_eq!(policy, POLICY);

    let (root, policy) = root_and_policy(&relay().await).await;
    assert_eq!(root, r#"<html lang="en" data-route="handout">"#);
    assert_eq!(policy, HANDOUT_POLICY);

    let rig = Splice::bind_handouts(LOOPBACK, None, handouts(true))
        .await
        .unwrap();
    let (root, policy) = root_and_policy(&rig).await;
    assert_eq!(
        root,
        r#"<html lang="en" data-route="handout" data-rig="1">"#
    );
    assert_eq!(policy, HANDOUT_POLICY);
}

/// A relay without handouts knows no such ask: a well-formed one is not found, and nothing
/// waits for a host.
#[tokio::test]
async fn a_relay_without_handouts_answers_a_handout_ask_not_found() {
    let plain = Splice::bind(LOOPBACK, None).await.unwrap();
    let id = link();
    let _host = host(&plain, id, Some(&Claim::new(0x11, 1)), true).await;
    for method in ["POST", "OPTIONS", "GET"] {
        let answer = request(plain.local_addr(), method, &ask_target(id), &ASK).await;
        assert_eq!(answer.status, 404, "{method}");
        assert_eq!(answer.header("content-security-policy"), Some(POLICY));
    }
}

/// One form of request: its name, method, target and headers, and the status it is answered.
type Form<'a> = (&'a str, &'a str, String, Vec<(&'a str, &'a str)>, u16);

/// Only a `POST` with exactly one `x-rdx-route: 1`, no body and none of a seat's headers is an
/// ask: the pre-flight is refused, a path that names no link is not found, and any other form
/// is a bad request. Each case differs from the ask that is answered in one thing only.
#[test]
fn a_handout_ask_in_any_other_form_is_refused() {
    paused(|| async {
        let relay = relay().await;
        let id = link();
        let claim = Claim::new(0x12, 1);
        // A seated host that cannot take the route has every well-formed ask answered at once.
        let _host = host(&relay, id, Some(&claim), false).await;
        let target = ask_target(id);
        let claim_text = claim.header(id);
        let proof = format!("1.1.{}", "00".repeat(64));
        let ticket = HandoutKey::from_seed(SEED)
            .mint(id, [7; 16], claim.public(), 1)
            .host
            .text();
        let route = ("x-rdx-route", "1");
        let empty = ("content-length", "0");
        let other_target = |path: &str| format!("{path}?side=handout");
        let cases: Vec<Form> = vec![
            ("the ask", "POST", target.clone(), vec![route, empty], 200),
            ("no length", "POST", target.clone(), vec![route], 200),
            (
                "a pre-flight",
                "OPTIONS",
                target.clone(),
                vec![route, empty],
                405,
            ),
            (
                "a browser's pre-flight",
                "OPTIONS",
                target.clone(),
                vec![("access-control-request-headers", "x-rdx-route")],
                405,
            ),
            ("GET", "GET", target.clone(), vec![route, empty], 400),
            ("PUT", "PUT", target.clone(), vec![route, empty], 400),
            (
                "no link",
                "POST",
                other_target("/g/"),
                vec![route, empty],
                404,
            ),
            (
                "a bad link",
                "POST",
                other_target("/g/not-a-link"),
                vec![route, empty],
                404,
            ),
            (
                "a path below the link",
                "POST",
                other_target(&format!("/g/{}/more", id.text())),
                vec![route, empty],
                404,
            ),
            (
                "a web host",
                "POST",
                other_target("/w/00000000-0000-0000-0000-000000000000"),
                vec![route, empty],
                404,
            ),
            (
                "the root",
                "POST",
                other_target("/"),
                vec![route, empty],
                404,
            ),
            (
                "an upgrade",
                "POST",
                target.clone(),
                vec![
                    route,
                    empty,
                    ("upgrade", "websocket"),
                    ("connection", "upgrade"),
                ],
                400,
            ),
            (
                "another upgrade",
                "POST",
                target.clone(),
                vec![route, empty, ("upgrade", "h2c")],
                400,
            ),
            ("no x-rdx-route", "POST", target.clone(), vec![empty], 400),
            (
                "x-rdx-route 2",
                "POST",
                target.clone(),
                vec![("x-rdx-route", "2"), empty],
                400,
            ),
            (
                "two x-rdx-route",
                "POST",
                target.clone(),
                vec![route, route, empty],
                400,
            ),
            (
                "a body",
                "POST",
                target.clone(),
                vec![route, ("content-length", "5")],
                400,
            ),
            (
                "two lengths",
                "POST",
                target.clone(),
                vec![route, empty, empty],
                400,
            ),
            (
                "a transfer encoding",
                "POST",
                target.clone(),
                vec![route, ("transfer-encoding", "chunked")],
                400,
            ),
            (
                "a usage ticket",
                "POST",
                target.clone(),
                vec![route, empty, ("x-rdx-ticket", TICKET)],
                400,
            ),
            (
                "a relay claim",
                "POST",
                target.clone(),
                vec![route, empty, ("x-rdx-relay-claim", claim_text.as_str())],
                400,
            ),
            (
                "a web seat",
                "POST",
                target.clone(),
                vec![route, empty, ("x-rdx-web-seat", "x")],
                400,
            ),
            (
                "a web grant",
                "POST",
                target.clone(),
                vec![route, empty, ("x-rdx-web-grant", "x")],
                400,
            ),
            (
                "a lane header",
                "POST",
                target.clone(),
                vec![route, empty, ("x-rdx-lane", "1")],
                400,
            ),
            (
                "a lane proof",
                "POST",
                target.clone(),
                vec![route, empty, ("x-rdx-lane-proof", proof.as_str())],
                400,
            ),
            (
                "a route ticket",
                "POST",
                target.clone(),
                vec![route, empty, ("x-rdx-route-ticket", ticket.as_str())],
                400,
            ),
        ];
        for (name, method, target, headers, status) in cases {
            let answered = within(WAIT, request(relay.local_addr(), method, &target, &headers))
                .await
                .unwrap_or_else(|| panic!("{name}: not answered at once"));
            assert_eq!(answered.status, status, "{name}");
            assert_eq!(
                answered.header("content-security-policy"),
                Some(HANDOUT_POLICY),
                "{name}"
            );
            if status == 200 {
                assert!(answered.is_no_handout(), "{name}");
            }
        }
    });
}

/// `x-rdx-route-ticket` belongs to the direct machine alone: a protected relay refuses it on a
/// host's seat and on the page, with handouts or without.
#[tokio::test]
async fn a_protected_relay_refuses_a_route_ticket_on_a_seat_and_on_the_page() {
    let id = link();
    let claim = Claim::new(0x13, 1);
    let ticket = HandoutKey::from_seed(SEED)
        .mint(id, [7; 16], claim.public(), 1)
        .host
        .text();
    let claim_text = claim.header(id);
    let seat = [
        ("x-rdx-ticket", TICKET),
        ("x-rdx-relay-claim", claim_text.as_str()),
        ("x-rdx-route", "1"),
        ("x-rdx-route-ticket", ticket.as_str()),
    ];
    let page = format!("/g/{}", id.text());
    for splice in [Splice::bind(LOOPBACK, None).await.unwrap(), relay().await] {
        assert_eq!(dial(&splice, id, "host", &seat).await.err(), Some(400));
        let refused = request(
            splice.local_addr(),
            "GET",
            &page,
            &[("x-rdx-route-ticket", ticket.as_str())],
        )
        .await;
        assert_eq!(refused.status, 400);
        // Without it the same seat and page are taken.
        assert!(dial(&splice, id, "host", &seat[..3]).await.is_ok());
        assert_eq!(
            request(splice.local_addr(), "GET", &page, &[]).await.status,
            200
        );
    }
}

/// A host seat that can take the route and holds the link's claim is sent its ticket, and the
/// page the guest's: one handout of that link, for the host's claim key, signed by the relay's
/// handout key, one ticket a side. The seat then goes on carrying its pipe as before.
#[tokio::test]
async fn a_capable_claimed_host_is_sent_its_ticket_and_the_page_the_guests() {
    let relay = relay().await;
    let id = link();
    let claim = Claim::new(0x14, 1);
    let mut host = host(&relay, id, Some(&claim), true).await;
    let answer = ask_at_once(&relay, id).await;
    let body: Value = serde_json::from_slice(&answer.body).unwrap();
    assert_eq!(body.as_object().map(|keys| keys.len()), Some(4), "{body}");
    let HandoutAnswer::Handout {
        authority,
        ticket: guest,
    } = answer.answer()
    else {
        panic!("a handout: {body}");
    };
    assert_eq!(authority.as_str(), AUTHORITY);
    let (host_authority, host_ticket) = host_handout(&mut host).await;
    assert_eq!(host_authority, AUTHORITY);

    let public = HandoutKey::from_seed(SEED).public();
    let accepted = AcceptedKeys::parse(&[&hex(&public)]).unwrap();
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    for (ticket, side) in [(&host_ticket, RouteSide::Host), (&guest, RouteSide::Guest)] {
        assert_eq!(ticket.side(), side);
        assert_eq!(ticket.link(), id);
        assert_eq!(ticket.claim(), claim.public());
        assert_eq!(ticket.signer(), public);
        let seat_claim = (side == RouteSide::Host).then(|| claim.public());
        let checked = ticket.check(side, id, seat_claim, &accepted, now_ms, 0);
        assert!(checked.is_ok(), "{side:?}: {checked:?}");
    }
    assert_eq!(host_ticket.handout(), guest.handout());
    assert_eq!(host_ticket.issued_ms(), guest.issued_ms());

    let mut page = dial(&relay, id, "guest", &[]).await.unwrap();
    page.send(Message::Binary(vec![1].into())).await.unwrap();
    assert_eq!(next(&mut host).await, Some(Message::Binary(vec![1].into())));
    host.send(Message::Binary(vec![2].into())).await.unwrap();
    assert_eq!(next(&mut page).await, Some(Message::Binary(vec![2].into())));
}

/// With no host seated, an ask waits HANDOUT_WAIT for one and is then told there is none, and
/// not a moment before.
#[test]
fn with_no_host_seated_an_ask_waits_handout_wait_then_says_no_handout() {
    paused(|| async {
        let relay = relay().await;
        let id = link();
        let mut asked = ask(&relay, id);
        second_ask_is_refused_at_once(&relay, id).await;
        tokio::time::advance(HANDOUT_WAIT - Duration::from_millis(1)).await;
        assert!(asked.is_waiting().await, "answered before HANDOUT_WAIT");
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(asked.answered().await.is_no_handout());
    });
}

/// A host that sits down while an ask waits is handed it, without the clock moving.
#[test]
fn a_host_that_sits_down_during_the_wait_is_handed_one() {
    paused(|| async {
        let relay = relay().await;
        let id = link();
        let asked = ask(&relay, id);
        second_ask_is_refused_at_once(&relay, id).await;
        let mut host = host(&relay, id, Some(&Claim::new(0x15, 1)), true).await;
        assert!(matches!(
            asked.answered().await.answer(),
            HandoutAnswer::Handout { .. }
        ));
        host_handout(&mut host).await;
    });
}

/// A seated host that did not say it can take the route, or holds no claim, is no host for a
/// handout: the ask is refused at once and the host is sent nothing.
#[test]
fn a_host_that_cannot_take_the_route_or_has_no_claim_is_refused_at_once() {
    paused(|| async {
        let relay = relay().await;
        let claim = Claim::new(0x16, 1);
        for (name, claim, is_capable) in [
            ("not capable", Some(&claim), false),
            ("no claim", None, true),
        ] {
            let id = link();
            let mut host = host(&relay, id, claim, is_capable).await;
            assert!(ask_at_once(&relay, id).await.is_no_handout(), "{name}");
            assert!(
                quiet(&mut host).await,
                "{name}: the host was sent something"
            );
        }
    });
}

/// A link is handed at most HANDOUTS_PER_LINK a window, counted by the link and not by its
/// seat, so a host that leaves and sits down again does not start the count over; an ask
/// refused before minting counts for nothing; and a new window hands out again.
#[test]
fn a_link_is_handed_six_a_window_however_often_its_host_sits_down() {
    paused(|| async {
        let relay = relay().await;
        let id = link();
        let incapable = host(&relay, id, Some(&Claim::new(0x17, 1)), false).await;
        for _ in 0..7 {
            assert!(ask_at_once(&relay, id).await.is_no_handout());
        }
        drop(incapable);
        let mut capable = host(&relay, id, Some(&Claim::new(0x17, 2)), true).await;
        for round in 0..6 {
            let answer = ask_at_once(&relay, id).await;
            assert!(!answer.is_no_handout(), "handout {round}");
            host_handout(&mut capable).await;
        }
        assert!(ask_at_once(&relay, id).await.is_no_handout(), "a seventh");

        drop(capable);
        let mut again = host(&relay, id, Some(&Claim::new(0x17, 3)), true).await;
        assert!(ask_at_once(&relay, id).await.is_no_handout(), "a new seat");
        tokio::time::advance(HANDOUT_WINDOW - Duration::from_millis(1)).await;
        assert!(
            ask_at_once(&relay, id).await.is_no_handout(),
            "within the window"
        );
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(
            !ask_at_once(&relay, id).await.is_no_handout(),
            "a new window"
        );
        host_handout(&mut again).await;
    });
}

/// At most HANDOUT_WAITERS asks wait in a relay: the next, of any other link, is refused at once,
/// and the asks already waiting are untouched by it.
#[test]
fn past_the_waiters_a_relay_holds_an_ask_is_refused_at_once() {
    paused(|| async {
        let relay = relay().await;
        let ids: Vec<LinkId> = (0..64).map(|_| link()).collect();
        let mut waiting = Vec::new();
        for id in &ids {
            waiting.push(ask(&relay, *id));
            second_ask_is_refused_at_once(&relay, *id).await;
        }
        assert!(
            ask_at_once(&relay, link()).await.is_no_handout(),
            "the 65th"
        );
        let mut host = host(&relay, ids[0], Some(&Claim::new(0x18, 1)), true).await;
        let first = waiting.swap_remove(0);
        assert!(!first.answered().await.is_no_handout());
        host_handout(&mut host).await;
    });
}

/// A wait that ends, by its time running out or by its page hanging up, gives the link's place
/// back: the next ask of that link waits again.
#[test]
fn a_wait_that_ends_lets_the_next_ask_of_its_link_wait() {
    paused(|| async {
        let relay = relay().await;
        let id = link();
        let timed_out = ask(&relay, id);
        second_ask_is_refused_at_once(&relay, id).await;
        tokio::time::advance(HANDOUT_WAIT).await;
        assert!(timed_out.answered().await.is_no_handout());

        let hung_up = ask(&relay, id);
        second_ask_is_refused_at_once(&relay, id).await;
        hung_up.0.abort();
        // The splice sees the hang-up in its own time; until it does, asks are refused at once.
        let waiter = within(WAIT, async {
            loop {
                let mut asked = ask(&relay, id);
                second_ask_is_refused_at_once(&relay, id).await;
                if asked.is_waiting().await {
                    return asked;
                }
            }
        })
        .await
        .expect("an ask that waits once the page hung up");
        let mut host = host(&relay, id, Some(&Claim::new(0x19, 1)), true).await;
        assert!(!waiter.answered().await.is_no_handout());
        host_handout(&mut host).await;
    });
}

/// On a metered relay a handout ask is answered by the relay alone: billing hears nothing of
/// it, and the guest seated beside the host is sent nothing.
#[cfg(feature = "meter")]
#[test]
fn on_a_metered_relay_a_handout_never_reaches_billing_nor_the_guest() {
    use fake_http::{json, Answer, FakeHttp};
    use std::sync::Arc;
    paused(|| async {
        let answer: Answer = Arc::new(|_| json(200, serde_json::json!({ "decision": "allow" })));
        let billing = FakeHttp::start(answer);
        let secret =
            zeroize::Zeroizing::new("a-splice-secret-of-at-least-32-characters".to_owned());
        let meter = rdx_guest_link::Meter::new(&billing.url(), &secret).unwrap();
        let relay = Splice::metered_handouts(LOOPBACK, None, meter, handouts(false))
            .await
            .unwrap();
        let id = link();
        let mut host = host(&relay, id, Some(&Claim::new(0x1a, 1)), true).await;
        let mut guest = dial(&relay, id, "guest", &[]).await.unwrap();
        let paired = billing.arrives(WAIT).await.expect("billing is asked");
        assert_eq!(paired.body["event"], "paired");

        assert!(!ask_at_once(&relay, id).await.is_no_handout());
        host_handout(&mut host).await;
        assert!(
            billing.arrives(QUIET).await.is_none(),
            "billing heard of it"
        );
        assert!(quiet(&mut guest).await, "the guest was sent something");
    });
}
