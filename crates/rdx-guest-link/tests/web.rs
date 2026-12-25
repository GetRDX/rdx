//! Web Connect at the splice (`docs/web-connect.md`): a computer's standby with its seat ticket,
//! a browser with its grant, and billing's `report-relay` hearing of the pairing and its time.

mod fake_http;

use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ed25519_dalek::{Signer, SigningKey};
use fake_http::{json, Answer, FakeHttp, Reply};
use futures_util::{SinkExt, StreamExt};
use rdx_guest_link::{Meter, Splice, WEB_CLOSE_GRANT, WEB_CLOSE_OFFLINE, WEB_CLOSE_REFUSED};
use serde_json::{json as body, Value};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Error, Message},
    MaybeTlsStream, WebSocketStream,
};
use zeroize::Zeroizing;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const SECRET: &str = "a-splice-secret-of-at-least-32-characters";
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

fn signed(mut body: Vec<u8>, key: &SigningKey) -> Vec<u8> {
    let signature = key.sign(&body);
    body.extend_from_slice(&signature.to_bytes());
    body
}

/// A seat ticket for `holder`'s computer `host`, as `web-hosts` signs one.
fn seat(holder: [u8; 16], host: [u8; 16], key: &SigningKey) -> String {
    let mut body = b"RDX-WEB-SEAT/1\0\0".to_vec();
    body.push(channel());
    body.extend_from_slice(&holder);
    body.extend_from_slice(&host);
    body.extend_from_slice(&(unix_now() + 600).to_be_bytes());
    URL_SAFE_NO_PAD.encode(signed(body, key))
}

/// A grant for `holder`'s computer `host`, with grant id `id`, as `web-connect` signs one.
fn grant(holder: [u8; 16], host: [u8; 16], id: u8) -> Vec<u8> {
    let mut body = b"RDX-WEB-GRANT/1\0".to_vec();
    body.push(channel());
    body.push(1);
    body.extend_from_slice(&holder);
    body.extend_from_slice(&host);
    body.extend_from_slice(&[0x21; 32]);
    body.extend_from_slice(&[0x42; 32]);
    body.extend_from_slice(&[id; 16]);
    body.extend_from_slice(&(unix_now() + 60).to_be_bytes());
    body.extend_from_slice(&3600u32.to_be_bytes());
    signed(body, &signer())
}

async fn unmetered() -> Splice {
    let addr = SocketAddr::from(([127, 0, 0, 1], 0));
    Splice::bind_web(addr, None, signer().verifying_key())
        .await
        .expect("bind")
}

async fn metered(relay: &FakeHttp) -> Splice {
    let meter = Meter::new(&relay.url(), &Zeroizing::new(SECRET.to_owned())).expect("meter");
    let addr = SocketAddr::from(([127, 0, 0, 1], 0));
    Splice::metered_web(addr, None, meter, signer().verifying_key())
        .await
        .expect("bind")
}

fn answering(answer: impl Fn(&Value) -> Reply + Send + Sync + 'static) -> FakeHttp {
    let answer: Answer = Arc::new(answer);
    FakeHttp::start(answer)
}

async fn dial(
    splice: &Splice,
    path: &str,
    side: &str,
    headers: &[(&'static str, &str)],
) -> Result<Socket, u16> {
    let url = format!("ws://{}/w/{path}?side={side}", splice.local_addr());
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

async fn standby(splice: &Splice) -> Socket {
    let seat = seat(HOLDER, HOST, &signer());
    dial(splice, HOST_TEXT, "host", &[("x-rdx-web-seat", &seat)])
        .await
        .expect("standby")
}

/// A browser that sends `grant` as its first message.
async fn browser(splice: &Splice, grant: &[u8]) -> Socket {
    let mut socket = dial(splice, HOST_TEXT, "guest", &[])
        .await
        .expect("browser");
    socket
        .send(Message::Binary(grant.to_vec().into()))
        .await
        .expect("the grant");
    socket
}

async fn binary(socket: &mut Socket, wait: Duration) -> Option<Vec<u8>> {
    loop {
        match tokio::time::timeout(wait, socket.next()).await {
            Ok(Some(Ok(Message::Binary(bytes)))) => return Some(bytes.to_vec()),
            Ok(Some(Ok(Message::Close(_)) | Err(_)) | None) | Err(_) => return None,
            Ok(Some(Ok(_))) => {}
        }
    }
}

/// The code the splice closed `socket` with, reading nothing binary first; `None` if it sent
/// something, closed without a code, or did not close within the wait.
async fn closed_with(socket: &mut Socket) -> Option<u16> {
    loop {
        match tokio::time::timeout(WAIT, socket.next()).await {
            Ok(Some(Ok(Message::Close(Some(frame))))) => return Some(u16::from(frame.code)),
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {}
            _ => return None,
        }
    }
}

/// Whether the splice closed `socket` within the wait, reading nothing binary first.
async fn closed(socket: &mut Socket) -> bool {
    tokio::time::timeout(WAIT, async {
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

/// An unmetered splice meets no web session at all, with or without a grant key built in: a
/// grant opens one session only because billing marks it used as it pairs.
#[tokio::test]
async fn an_unmetered_splice_has_no_web_path() {
    let splice = Splice::bind(SocketAddr::from(([127, 0, 0, 1], 0)), None)
        .await
        .expect("bind");
    let seat = seat(HOLDER, HOST, &signer());
    let headers = [("x-rdx-web-seat", seat.as_str())];
    assert_eq!(
        dial(&splice, HOST_TEXT, "host", &headers).await.err(),
        Some(404)
    );
    assert_eq!(
        dial(&splice, HOST_TEXT, "guest", &[]).await.err(),
        Some(404)
    );
}

/// A case's name, the headers of its standby's dial, and the status it is refused with.
type Refused = (&'static str, Vec<(&'static str, String)>, u16);

/// A computer waits only with a seat ticket the grant key signed for its own host id; nothing
/// else is let wait, and a browser's request carries no seat.
#[tokio::test]
async fn a_standby_needs_a_seat_signed_for_its_own_host_id() {
    let splice = unmetered().await;
    let other_key = SigningKey::from_bytes(&[8; 32]);
    let cases: [Refused; 6] = [
        ("no seat", vec![], 400),
        (
            "another key",
            vec![("x-rdx-web-seat", seat(HOLDER, HOST, &other_key))],
            403,
        ),
        (
            "another host",
            vec![("x-rdx-web-seat", seat(HOLDER, [0x33; 16], &signer()))],
            403,
        ),
        (
            "two seats",
            vec![
                ("x-rdx-web-seat", seat(HOLDER, HOST, &signer())),
                ("x-rdx-web-seat", seat(HOLDER, HOST, &signer())),
            ],
            400,
        ),
        (
            "not a seat",
            vec![("x-rdx-web-seat", "AAAA".to_owned())],
            400,
        ),
        (
            "a guest link ticket beside it",
            vec![
                ("x-rdx-web-seat", seat(HOLDER, HOST, &signer())),
                ("x-rdx-ticket", "A".repeat(128)),
            ],
            400,
        ),
    ];
    for (name, headers, status) in cases {
        let headers: Vec<(&'static str, &str)> = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        assert_eq!(
            dial(&splice, HOST_TEXT, "host", &headers).await.err(),
            Some(status),
            "{name}"
        );
    }
    let seat = seat(HOLDER, HOST, &signer());
    let with_seat = [("x-rdx-web-seat", seat.as_str())];
    assert_eq!(
        dial(&splice, HOST_TEXT, "guest", &with_seat).await.err(),
        Some(400)
    );
    // An id in any spelling but its canonical lower-case one is no address.
    let upper = "AAAAAAAA-2222-2222-2222-222222222222";
    assert_eq!(dial(&splice, upper, "guest", &[]).await.err(), Some(404));
    assert_eq!(
        dial(&splice, &HOST_TEXT.replace('-', ""), "guest", &[])
            .await
            .err(),
        Some(404)
    );
}

/// A browser with a grant for the waiting computer is paired with it: the grant is the
/// computer's first message, then bytes go both ways. The pairing takes the standby, so a second
/// browser finds the computer not waiting until it dials again.
#[tokio::test]
async fn a_grant_pairs_a_browser_with_its_computer_and_takes_the_standby() {
    let splice = unmetered().await;
    let mut host = standby(&splice).await;
    let first = grant(HOLDER, HOST, 1);
    let mut page = browser(&splice, &first).await;
    assert_eq!(binary(&mut host, WAIT).await, Some(first));
    page.send(Message::Binary(vec![1, 2].into())).await.unwrap();
    assert_eq!(binary(&mut host, WAIT).await, Some(vec![1, 2]));
    host.send(Message::Binary(vec![3].into())).await.unwrap();
    assert_eq!(binary(&mut page, WAIT).await, Some(vec![3]));

    let mut second = browser(&splice, &grant(HOLDER, HOST, 2)).await;
    assert_eq!(closed_with(&mut second).await, Some(WEB_CLOSE_OFFLINE));

    // The computer's next standby takes the next browser; the first session goes on.
    let mut next = standby(&splice).await;
    let third = grant(HOLDER, HOST, 3);
    let _page3 = browser(&splice, &third).await;
    assert_eq!(binary(&mut next, WAIT).await, Some(third));
    page.send(Message::Binary(vec![4].into())).await.unwrap();
    assert_eq!(binary(&mut host, WAIT).await, Some(vec![4]));
}

/// A grant that does not check, names another computer than its address, or names another
/// account than the one waiting there, pairs nothing, and the computer keeps waiting.
#[tokio::test]
async fn a_browser_is_refused_before_pairing_unless_its_grant_names_the_waiting_seat() {
    let splice = unmetered().await;
    let mut host = standby(&splice).await;
    let mut forged = grant(HOLDER, HOST, 1);
    forged[120] ^= 1;
    let cases = [
        ("forged", forged, WEB_CLOSE_GRANT),
        (
            "short",
            grant(HOLDER, HOST, 1)[..205].to_vec(),
            WEB_CLOSE_GRANT,
        ),
        (
            "another computer",
            grant(HOLDER, [0x33; 16], 1),
            WEB_CLOSE_GRANT,
        ),
        (
            "another account",
            grant([0x44; 16], HOST, 1),
            WEB_CLOSE_OFFLINE,
        ),
    ];
    for (name, grant, code) in cases {
        let mut page = browser(&splice, &grant).await;
        assert_eq!(closed_with(&mut page).await, Some(code), "{name}");
    }
    let good = grant(HOLDER, HOST, 9);
    let _page = browser(&splice, &good).await;
    assert_eq!(binary(&mut host, WAIT).await, Some(good));
}

/// The newest standby of a computer takes its place, and the older one is closed.
#[tokio::test]
async fn a_newer_standby_replaces_an_older_one() {
    let splice = unmetered().await;
    let mut older = standby(&splice).await;
    let mut newer = standby(&splice).await;
    assert!(closed(&mut older).await);
    let first = grant(HOLDER, HOST, 1);
    let _page = browser(&splice, &first).await;
    assert_eq!(binary(&mut newer, WAIT).await, Some(first));
}

/// A standby speaks only once paired: a message before that ends it.
#[tokio::test]
async fn a_standby_that_speaks_first_is_closed() {
    let splice = unmetered().await;
    let mut host = standby(&splice).await;
    host.send(Message::Binary(vec![1].into())).await.unwrap();
    assert!(closed(&mut host).await);
    let mut page = browser(&splice, &grant(HOLDER, HOST, 1)).await;
    assert_eq!(closed_with(&mut page).await, Some(WEB_CLOSE_OFFLINE));
}

/// Billing hears of the pairing with the whole grant, before anything is paired; a refusal
/// closes the browser and leaves the computer waiting for the next one.
#[tokio::test]
async fn billing_is_asked_with_the_whole_grant_and_a_refusal_keeps_the_standby() {
    let relay = answering(|request| {
        let grant = request["grant"].as_str().unwrap_or_default();
        // The grant id is the grant's bytes 114 to 130: the refused grant's are 0x01.
        let bytes = URL_SAFE_NO_PAD.decode(grant).unwrap_or_default();
        let decision = if bytes.get(114) == Some(&1) {
            "refuse"
        } else {
            "allow"
        };
        json(200, body!({ "decision": decision }))
    });
    let splice = metered(&relay).await;
    let mut host = standby(&splice).await;
    let refused = grant(HOLDER, HOST, 1);
    let mut page = browser(&splice, &refused).await;
    let seen = relay.arrives(WAIT).await.expect("billing was asked");
    assert_eq!(
        seen.authorization.as_deref(),
        Some(&*format!("Bearer {SECRET}"))
    );
    assert_eq!(seen.body["event"], "web_paired");
    assert_eq!(
        seen.body["grant"].as_str(),
        Some(&*URL_SAFE_NO_PAD.encode(&refused))
    );
    assert_eq!(seen.body["pipe"].as_str().map(str::len), Some(22));
    assert_eq!(seen.body.as_object().map(|object| object.len()), Some(3));
    assert_eq!(closed_with(&mut page).await, Some(WEB_CLOSE_REFUSED));

    let allowed = grant(HOLDER, HOST, 2);
    let _page = browser(&splice, &allowed).await;
    assert_eq!(binary(&mut host, WAIT).await, Some(allowed));
}

/// While a web pipe is open the splice reports its seconds by grant id every five seconds, and
/// billing's `end` closes both sides.
#[tokio::test]
async fn a_web_pipe_reports_its_seconds_and_ends_on_billing_s_word() {
    let relay = answering(|request| {
        let decision = if request["event"] == "web_time" {
            "end"
        } else {
            "allow"
        };
        json(200, body!({ "decision": decision }))
    });
    let splice = metered(&relay).await;
    let mut host = standby(&splice).await;
    let first = grant(HOLDER, HOST, 5);
    let mut page = browser(&splice, &first).await;
    assert_eq!(
        relay.arrives(WAIT).await.expect("paired").body["event"],
        "web_paired"
    );
    assert_eq!(binary(&mut host, WAIT).await, Some(first));
    let time = relay
        .arrives(Duration::from_secs(10))
        .await
        .expect("a time report");
    assert_eq!(time.body["event"], "web_time");
    assert_eq!(
        time.body["grant"].as_str(),
        Some(&*URL_SAFE_NO_PAD.encode([5u8; 16]))
    );
    let total = time.body["total"].as_u64().expect("seconds");
    assert!((5..=7).contains(&total), "{total}");
    assert!(closed(&mut page).await);
    assert!(closed(&mut host).await);
}

/// A paired Web Connect browser that stops answering WebSocket Pings (half-open dead socket) is
/// evicted by the splice's Ping/Pong liveness check, closing the host's pipe so the host can
/// re-dial its standby and accept a returning browser's fresh grant.
#[test]
fn a_silent_half_open_browser_is_evicted_so_host_standby_can_re_seat() {
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let splice = unmetered().await;
            let mut host = standby(&splice).await;
            let first = grant(HOLDER, HOST, 9);
            let _silent_page = browser(&splice, &first).await;
            assert_eq!(binary(&mut host, WAIT).await, Some(first));

            let host_closed = tokio::spawn(async move {
                while let Some(msg) = host.next().await {
                    if matches!(msg, Ok(Message::Close(_)) | Err(_)) {
                        return true;
                    }
                }
                true
            });
            tokio::time::pause();
            for _ in 0..12 {
                tokio::time::advance(Duration::from_secs(1)).await;
                tokio::task::yield_now().await;
            }
            tokio::time::resume();
            assert!(
                tokio::time::timeout(Duration::from_secs(5), host_closed)
                    .await
                    .expect("host closed in time")
                    .expect("task"),
                "host pipe did not close when silent browser timed out"
            );

            // Host re-dials standby and pairs with a returning browser's fresh grant.
            let mut host2 = standby(&splice).await;
            let second = grant(HOLDER, HOST, 10);
            let _page2 = browser(&splice, &second).await;
            assert_eq!(binary(&mut host2, WAIT).await, Some(second));
        });
        let _ = done.send(());
    });
    finished
        .recv_timeout(Duration::from_secs(30))
        .expect("web liveness test finished");
}

/// Web Connect signed direct-machine handout:
/// 1. A route-capable Web Connect standby (`x-rdx-route: 1`) receives a signed `RelayText::Handout`
///    when a browser asks `POST /w/<host>?side=handout` at the protected relay.
/// 2. The host dials the direct `--unproxied` machine with `x-rdx-web-seat` + `x-rdx-route-ticket`,
///    and the browser connects with its `RouteTicket` then `WebGrant`, pairing end-to-end while
///    preserving Web Connect's grant verification and forwarding the grant to the host.
/// 3. A forged/reused route ticket is refused before pairing, and an `--unproxied` direct machine
///    without a Web Connect key returns 404 on `/w/*`.
#[tokio::test]
async fn web_connect_signed_direct_handout_pairs_at_direct_machine_and_refuses_forgery() {
    use rdx_guest_link::{
        route::{AcceptedKeys, Authority, HandoutKey, CLOCK_SKEW},
        Handouts,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let handout_seed = [0x55u8; 32];
    let handout_key = HandoutKey::from_seed(handout_seed);
    let handout_hex: String = handout_key
        .public()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let accepted = || AcceptedKeys::parse(&[&handout_hex]).expect("accepted key");

    // Direct machine configured for Web Connect handouts.
    let direct = Splice::bind_unproxied_web(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        accepted(),
        signer().verifying_key(),
    )
    .await
    .expect("bind direct web");
    let direct_authority = Authority::parse(&direct.local_addr().to_string()).expect("authority");

    // Direct machine WITHOUT Web Connect key must refuse /w/* with 404.
    let direct_no_web = Splice::bind_unproxied(SocketAddr::from(([127, 0, 0, 1], 0)), accepted())
        .await
        .expect("bind direct no web");
    let host_seat = seat(HOLDER, HOST, &signer());
    assert_eq!(
        dial(
            &direct_no_web,
            HOST_TEXT,
            "host",
            &[("x-rdx-web-seat", &host_seat)],
        )
        .await
        .err(),
        Some(404)
    );

    // Protected relay with Web Connect + direct handouts enabled.
    let protected = Splice::bind_web_handouts(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        None,
        signer().verifying_key(),
        Handouts {
            key: handout_key,
            authority: direct_authority,
            is_rig: false,
        },
    )
    .await
    .expect("bind protected web handouts");

    // Host sits as a route-capable Web Connect standby on the protected relay.
    let mut protected_host = dial(
        &protected,
        HOST_TEXT,
        "host",
        &[("x-rdx-web-seat", &host_seat), ("x-rdx-route", "1")],
    )
    .await
    .expect("route-capable standby");

    // Another account seating a computer with the same host_id must be isolated by (holder, host).
    const OTHER_HOLDER: [u8; 16] = [0x99; 16];
    let other_host_seat = seat(OTHER_HOLDER, HOST, &signer());
    let mut other_host = dial(
        &protected,
        HOST_TEXT,
        "host",
        &[("x-rdx-web-seat", &other_host_seat), ("x-rdx-route", "1")],
    )
    .await
    .expect("second holder standby");

    // A direct machine refuses tickets issued within CLOCK_SKEW of its startup (restart-replay guard).
    tokio::time::sleep(CLOCK_SKEW + Duration::from_millis(100)).await;

    let ask_handout = |extra: String| {
        let addr = protected.local_addr();
        async move {
            let mut http = TcpStream::connect(addr).await.unwrap();
            let req = format!(
                "POST /w/{HOST_TEXT}?side=handout HTTP/1.1\r\nHost: 127.0.0.1\r\nx-rdx-route: 1\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n"
            );
            http.write_all(req.as_bytes()).await.unwrap();
            let mut raw = Vec::new();
            http.read_to_end(&mut raw).await.unwrap();
            String::from_utf8(raw).unwrap()
        }
    };

    // Unauthenticated or malformed POST /w/<host>?side=handout must be rejected (400).
    let missing = ask_handout(String::new()).await;
    assert!(
        missing.starts_with("HTTP/1.1 400 "),
        "missing x-rdx-web-grant must be 400, got: {missing}"
    );
    let malformed = ask_handout("x-rdx-web-grant: not-a-valid-grant\r\n".to_owned()).await;
    assert!(
        malformed.starts_with("HTTP/1.1 400 "),
        "malformed x-rdx-web-grant must be 400, got: {malformed}"
    );

    // Forged signature or wrong-host grant must be rejected (403) without waking the standby.
    let web_grant = grant(HOLDER, HOST, 42);
    let mut forged = web_grant.clone();
    let last = forged.len() - 1;
    forged[last] ^= 0xff;
    let forged_resp = ask_handout(format!(
        "x-rdx-web-grant: {}\r\n",
        URL_SAFE_NO_PAD.encode(&forged)
    ))
    .await;
    assert!(
        forged_resp.starts_with("HTTP/1.1 403 "),
        "forged grant must be 403, got: {forged_resp}"
    );
    let wrong_host_grant = grant(HOLDER, [0x33; 16], 43);
    let wrong_host_resp = ask_handout(format!(
        "x-rdx-web-grant: {}\r\n",
        URL_SAFE_NO_PAD.encode(&wrong_host_grant)
    ))
    .await;
    assert!(
        wrong_host_resp.starts_with("HTTP/1.1 403 "),
        "wrong-host grant must be 403, got: {wrong_host_resp}"
    );
    // Valid grant for a third account with no standby on HOST must not match HOLDER's standby
    // (it waits for its own (holder, host) standby rather than handing out HOLDER's seat).
    let quiet = Duration::from_millis(100);
    let unseated_holder_grant = grant([0xaa; 16], HOST, 44);
    assert!(
        tokio::time::timeout(
            quiet,
            ask_handout(format!(
                "x-rdx-web-grant: {}\r\n",
                URL_SAFE_NO_PAD.encode(&unseated_holder_grant)
            )),
        )
        .await
        .is_err(),
        "unseated holder grant must not immediately match HOLDER's standby"
    );
    assert!(
        tokio::time::timeout(quiet, protected_host.next())
            .await
            .is_err(),
        "rejected handout asks must not wake standby"
    );

    // Browser asks protected relay for a Web Connect handout via POST /w/<host>?side=handout
    // carrying its signed WebGrant in x-rdx-web-grant.
    let response = ask_handout(format!(
        "x-rdx-web-grant: {}\r\n",
        URL_SAFE_NO_PAD.encode(&web_grant)
    ))
    .await;
    assert!(
        response.starts_with("HTTP/1.1 200 "),
        "expected 200 handout response, got: {response}"
    );
    let (_, body) = response.split_once("\r\n\r\n").unwrap();
    let guest_handout: Value = serde_json::from_str(body).expect("json handout");
    assert_eq!(
        guest_handout["authority"].as_str(),
        Some(direct.local_addr().to_string().as_str())
    );
    let guest_ticket = guest_handout["ticket"]
        .as_str()
        .expect("guest route ticket")
        .to_owned();

    // Protected standby for HOLDER receives signed RelayText::Handout; OTHER_HOLDER on the same
    // host_id receives nothing.
    let host_text = match tokio::time::timeout(WAIT, protected_host.next()).await {
        Ok(Some(Ok(Message::Text(text)))) => text.to_string(),
        other => panic!("expected host handout text, got {other:?}"),
    };
    assert!(
        tokio::time::timeout(quiet, other_host.next())
            .await
            .is_err(),
        "HOLDER's handout must not wake OTHER_HOLDER's standby for the same host_id"
    );
    let host_handout: Value = serde_json::from_str(&host_text).expect("host handout json");
    assert_eq!(host_handout["t"].as_str(), Some("handout"));
    let host_ticket = host_handout["ticket"]
        .as_str()
        .expect("host route ticket")
        .to_owned();

    // Forged host route ticket (flipped Ed25519 signature byte) is rejected at the direct machine.
    let mut bad_ticket = host_ticket.clone().into_bytes();
    let flip_at = bad_ticket.len() - 4;
    bad_ticket[flip_at] = if bad_ticket[flip_at] == b'A' {
        b'B'
    } else {
        b'A'
    };
    let bad_ticket = String::from_utf8(bad_ticket).unwrap();
    assert_eq!(
        dial(
            &direct,
            HOST_TEXT,
            "host",
            &[
                ("x-rdx-web-seat", &host_seat),
                ("x-rdx-route-ticket", &bad_ticket),
            ],
        )
        .await
        .err(),
        Some(403)
    );

    // Host dials the direct machine with valid seat + signed host route ticket.
    let mut direct_host = dial(
        &direct,
        HOST_TEXT,
        "host",
        &[
            ("x-rdx-web-seat", &host_seat),
            ("x-rdx-route-ticket", &host_ticket),
        ],
    )
    .await
    .expect("direct host seat");

    // Browser dials direct machine, sends guest route ticket (binary), then WebGrant (binary).
    let mut direct_guest = dial(&direct, HOST_TEXT, "guest", &[])
        .await
        .expect("direct guest");
    let ticket_bytes = URL_SAFE_NO_PAD.decode(&guest_ticket).unwrap();
    direct_guest
        .send(Message::Binary(ticket_bytes.into()))
        .await
        .unwrap();
    direct_guest
        .send(Message::Binary(web_grant.clone().into()))
        .await
        .unwrap();

    // Direct machine forwards the whole WebGrant to the host (host still verifies grant itself),
    // and then copies opaque ciphertext bidirectionally.
    assert_eq!(binary(&mut direct_host, WAIT).await, Some(web_grant));
    direct_guest
        .send(Message::Binary(vec![0xaa, 0xbb].into()))
        .await
        .unwrap();
    assert_eq!(binary(&mut direct_host, WAIT).await, Some(vec![0xaa, 0xbb]));
    direct_host
        .send(Message::Binary(vec![0xcc, 0xdd].into()))
        .await
        .unwrap();
    assert_eq!(
        binary(&mut direct_guest, WAIT).await,
        Some(vec![0xcc, 0xdd])
    );
}

/// A browser arriving while its computer has no standby yet, or whose standby rolls over while
/// billing is being asked, waits briefly and pairs once the standby connects instead of failing
/// with `WEB_CLOSE_OFFLINE` (preserving any early binary message sent behind the grant).
#[tokio::test]
async fn a_browser_waits_for_a_standby_arriving_or_rolling_over_during_billing() {
    // 1. Browser arrives ahead of the computer's standby and pipelines a message behind its grant.
    let splice = unmetered().await;
    let first = grant(HOLDER, HOST, 11);
    let mut page = browser(&splice, &first).await;
    page.send(Message::Binary(vec![9, 8, 7].into()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let mut host = standby(&splice).await;
    assert_eq!(binary(&mut host, WAIT).await, Some(first));
    assert_eq!(binary(&mut host, WAIT).await, Some(vec![9, 8, 7]));
    host.send(Message::Binary(vec![6].into())).await.unwrap();
    assert_eq!(binary(&mut page, WAIT).await, Some(vec![6]));

    // 2. Metered rollover: standby drops while billing is in flight and a replacement arrives
    //    shortly after — the browser pairs with the replacement without burning its grant.
    let (release_billing, billing_rx) = std::sync::mpsc::channel::<()>();
    let billing_gate = Arc::new(std::sync::Mutex::new(Some(billing_rx)));
    let relay = answering(move |request| {
        if request["event"] == "web_paired" {
            if let Some(rx) = billing_gate.lock().unwrap().take() {
                let _ = rx.recv_timeout(WAIT);
            }
        }
        json(200, body!({ "decision": "allow" }))
    });
    let splice = metered(&relay).await;
    let first_standby = standby(&splice).await;
    let second = grant(HOLDER, HOST, 12);
    let mut page = browser(&splice, &second).await;
    assert_eq!(
        relay.arrives(WAIT).await.expect("paired").body["event"],
        "web_paired"
    );
    drop(first_standby);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let _ = release_billing.send(());
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut replacement = standby(&splice).await;
    assert_eq!(binary(&mut replacement, WAIT).await, Some(second));
    replacement
        .send(Message::Binary(vec![42].into()))
        .await
        .unwrap();
    assert_eq!(binary(&mut page, WAIT).await, Some(vec![42]));
}
