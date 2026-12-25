//! A splice that meters, as a host's dial, a guest's and billing's `report-relay` meet it.

mod fake_http;

use std::{
    future::Future,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use fake_http::{json, Answer, FakeHttp, Reply, Seen};
use futures_util::{FutureExt, SinkExt, StreamExt};
use rdx_guest::GuestLink;
use rdx_guest_link::{Meter, Splice, GUEST_CLOSE_REFUSED};
use serde_json::{json as body, Value};
use tokio::net::{TcpSocket, TcpStream};
use tokio_tungstenite::{
    client_async, connect_async,
    tungstenite::{client::IntoClientRequest, Error, Message},
    MaybeTlsStream, WebSocketStream,
};
use zeroize::Zeroizing;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const SECRET: &str = "a-splice-secret-of-at-least-32-characters";
/// A ticket's form: 128 base64url characters. Only billing checks its signature.
const TICKET: &str = "oJql9HpnWYAv-VX43C0qFKXJnSO-l_hkEn_5ODRVpPAbNo-SlC3a8xVGFtbvdYiiLKKguO3MfrdLADBk2OgSpLMxNnxNqpOs9umP-D6UZRWlM1PzX-bXGzXSJXRyduYN";
const WAIT: Duration = Duration::from_secs(5);

fn answering(answer: impl Fn(&Value) -> Reply + Send + Sync + 'static) -> FakeHttp {
    let answer: Answer = Arc::new(answer);
    FakeHttp::start(answer)
}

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

async fn metered(relay: &FakeHttp) -> Splice {
    let meter = Meter::new(&relay.url(), &Zeroizing::new(SECRET.to_owned())).expect("meter");
    Splice::metered(SocketAddr::from(([127, 0, 0, 1], 0)), None, meter)
        .await
        .expect("bind")
}

/// A header line of a dial: its name and its value.
type Header = (&'static str, &'static str);

/// A splice behind a reverse proxy that names the guest's address in `header`.
async fn metered_behind(relay: &FakeHttp, header: &str) -> Splice {
    let meter = Meter::new(&relay.url(), &Zeroizing::new(SECRET.to_owned()))
        .expect("meter")
        .client_ip_header(header)
        .expect("a header name");
    Splice::metered(SocketAddr::from(([127, 0, 0, 1], 0)), None, meter)
        .await
        .expect("bind")
}

async fn dial(splice: &Splice, id: &str, side: &str, ticket: Option<&str>) -> Result<Socket, u16> {
    let ticket = ticket.map(|ticket| ("x-rdx-ticket", ticket));
    dial_to(splice.local_addr(), id, side, ticket.as_slice()).await
}

/// A dial to `splice` at `id` carrying `headers`, each line as given.
async fn dial_to(
    splice: SocketAddr,
    id: &str,
    side: &str,
    headers: &[(&'static str, &str)],
) -> Result<Socket, u16> {
    let url = format!("ws://{splice}/g/{id}?side={side}");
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

/// A host seated with the ticket, then a guest on the same id.
async fn pair(splice: &Splice) -> (String, Socket, Socket) {
    let id = GuestLink::mint().expect("random source").id().text();
    let host = dial(splice, &id, "host", Some(TICKET)).await.expect("host");
    let guest = dial(splice, &id, "guest", None).await.expect("guest");
    (id, host, guest)
}

/// The next binary message, or `None` once the socket closed or nothing came within `wait`.
async fn binary(socket: &mut Socket, wait: Duration) -> Option<Vec<u8>> {
    loop {
        match tokio::time::timeout(wait, socket.next()).await {
            Ok(Some(Ok(Message::Binary(bytes)))) => return Some(bytes.to_vec()),
            Ok(Some(Ok(Message::Close(_)) | Err(_)) | None) | Err(_) => return None,
            Ok(Some(Ok(_))) => {}
        }
    }
}

/// How the splice closed `socket` within `wait`, reading nothing binary first: `Some` with the
/// code its Close frame carried, or `Some(None)` for a close that carried none (a frame without a
/// code, or the connection just ending). `None` if something else came, or nothing did.
async fn close_code(socket: &mut Socket, wait: Duration) -> Option<Option<u16>> {
    tokio::time::timeout(wait, async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Close(frame))) => {
                    return Some(frame.map(|frame| u16::from(frame.code)));
                }
                Some(Err(_)) | None => return Some(None),
                Some(Ok(_)) => return None,
            }
        }
    })
    .await
    .ok()
    .flatten()
}

/// Whether the splice closed `socket` within `wait`, reading nothing binary first.
async fn closed_unread(socket: &mut Socket, wait: Duration) -> bool {
    close_code(socket, wait).await.is_some()
}

/// Whether `socket`, whose Close frame has been read, then ends as a closing handshake does,
/// and not with the reset that a connection dropped with unread input sends, which a proxy in
/// between may pass on in place of the frame.
async fn ends_without_reset(socket: &mut Socket) -> bool {
    matches!(tokio::time::timeout(WAIT, socket.next()).await, Ok(None))
}

/// Billing hears of a pairing from the splice alone, with its secret, the host's ticket and,
/// when the splice knows it, the guest's address.
fn assert_paired(seen: &Seen, id: &str, ip: Option<&str>) {
    assert_eq!(
        seen.authorization.as_deref(),
        Some(&*format!("Bearer {SECRET}"))
    );
    assert_eq!(seen.body["event"], "paired");
    assert_eq!(seen.body["link"], id);
    assert_eq!(seen.body["ticket"], TICKET);
    let pipe = seen.body["pipe"].as_str().expect("a pipe");
    assert_eq!(pipe.len(), 22);
    assert_eq!(seen.body.get("ip").and_then(Value::as_str), ip);
    let keys = 4 + usize::from(ip.is_some());
    assert_eq!(seen.body.as_object().map(|object| object.len()), Some(keys));
}

/// A metered splice seats no host without a ticket, since billing could name its link by none.
#[tokio::test]
async fn a_metered_splice_seats_no_host_without_a_ticket() {
    let relay = allowing("allow");
    let splice = metered(&relay).await;
    let id = GuestLink::mint().expect("random source").id().text();
    assert_eq!(dial(&splice, &id, "host", None).await.err(), Some(400));
    assert!(relay.arrives(Duration::from_millis(200)).await.is_none());
}

/// What a guest meets once billing answered: its host, or a close with the code it carries.
#[derive(Debug, PartialEq)]
enum Met {
    Paired,
    Closed(Option<u16>),
}

/// A case's name, how billing answers, and what the guest meets.
type Case = (&'static str, fn() -> Reply, Met);

/// A guest is paired only on `allow` or `throttle`. A refusal, a fault, an answer that is not
/// a decision and a function that closes without one each close the guest, and nothing the
/// guest sent before reaches the host. Only a refusal closes it with [`GUEST_CLOSE_REFUSED`],
/// whatever its reason, so that the page stops; any other close may pass, and carries no code.
/// The guest's hello, which the splice never read, does not cost it the frame. The host's close
/// carries no code.
#[tokio::test]
async fn a_guest_billing_does_not_allow_is_closed_before_any_byte_is_copied() {
    let cases: [Case; 9] = [
        (
            "allow",
            || json(200, body!({ "decision": "allow" })),
            Met::Paired,
        ),
        (
            "throttle",
            || json(200, body!({ "decision": "throttle" })),
            Met::Paired,
        ),
        (
            "refuse",
            || json(200, body!({ "decision": "refuse", "reason": "no_credit" })),
            Met::Closed(Some(GUEST_CLOSE_REFUSED)),
        ),
        (
            "refuse revoked",
            || json(200, body!({ "decision": "refuse", "reason": "revoked" })),
            Met::Closed(Some(GUEST_CLOSE_REFUSED)),
        ),
        (
            "unavailable",
            || json(500, body!({ "error": "unavailable" })),
            Met::Closed(None),
        ),
        (
            "allow under 404",
            || json(404, body!({ "decision": "allow" })),
            Met::Closed(None),
        ),
        (
            "refuse under 404",
            || json(404, body!({ "decision": "refuse" })),
            Met::Closed(None),
        ),
        (
            "no decision",
            || fake_http::text(200, "allow"),
            Met::Closed(None),
        ),
        (
            "end",
            || json(200, body!({ "decision": "end" })),
            Met::Closed(None),
        ),
    ];
    for (name, reply, met) in cases {
        let relay = answering(move |_| reply());
        let splice = metered(&relay).await;
        let (id, mut host, mut guest) = pair(&splice).await;
        guest
            .send(Message::Binary(vec![1, 2, 3].into()))
            .await
            .expect("message 1");
        let seen = relay
            .arrives(WAIT)
            .await
            .unwrap_or_else(|| panic!("{name}: billing was asked"));
        assert_paired(&seen, &id, Some("127.0.0.1"));
        let Met::Closed(code) = met else {
            assert_eq!(binary(&mut host, WAIT).await, Some(vec![1, 2, 3]), "{name}");
            host.send(Message::Binary(vec![4].into())).await.unwrap();
            assert_eq!(binary(&mut guest, WAIT).await, Some(vec![4]), "{name}");
            continue;
        };
        assert_eq!(
            close_code(&mut guest, WAIT).await,
            Some(code),
            "{name}: guest"
        );
        if code.is_some() {
            assert!(ends_without_reset(&mut guest).await, "{name}: guest reset");
        }
        assert_eq!(
            close_code(&mut host, WAIT).await,
            Some(None),
            "{name}: host"
        );
    }
}

#[tokio::test]
async fn a_pairing_names_the_guests_peer_address_and_not_the_hosts() {
    let (listener, host, guest) = if cfg!(windows) {
        ("127.0.0.1", "127.0.0.1", "127.0.0.2")
    } else {
        ("::", "::1", "127.0.0.1")
    };
    let relay = allowing("allow");
    let meter = Meter::new(&relay.url(), &Zeroizing::new(SECRET.to_owned())).expect("meter");
    let splice = Splice::metered(SocketAddr::new(listener.parse().unwrap(), 0), None, meter)
        .await
        .expect("bind");
    let port = splice.local_addr().port();
    let id = GuestLink::mint().expect("random source").id().text();
    let _host = dial_to(
        SocketAddr::new(host.parse().unwrap(), port),
        &id,
        "host",
        &[("x-rdx-ticket", TICKET)],
    )
    .await
    .expect("host");
    let tcp = TcpSocket::new_v4().unwrap();
    tcp.bind(SocketAddr::new(guest.parse().unwrap(), 0))
        .unwrap();
    let stream = tcp
        .connect(SocketAddr::from(([127, 0, 0, 1], port)))
        .await
        .expect("guest");
    let (_guest, _) = client_async(format!("ws://127.0.0.1:{port}/g/{id}?side=guest"), stream)
        .await
        .expect("guest upgrade");
    let seen = relay.arrives(WAIT).await.expect("billing was asked");
    assert_paired(&seen, &id, Some(guest));
}

/// Behind a reverse proxy the guest's address is taken from the header the splice was told
/// of, and from nothing else: not the peer (the proxy), not the host's dial, not another
/// header. A request missing the configured client-IP header, or carrying a malformed or
/// duplicate value, fails closed with 400 so per-IP DoS controls cannot be bypassed.
#[tokio::test]
async fn behind_a_proxy_a_pairing_names_only_the_guests_header_address() {
    let meter = || Meter::new("http://127.0.0.1:9/fn", &Zeroizing::new(SECRET.to_owned()));
    for bad in ["", "CF Connecting-IP", "CF-Connecting-IP:", "x\u{e9}"] {
        assert!(meter().unwrap().client_ip_header(bad).is_err(), "{bad:?}");
    }
    const HEADER: &str = "CF-Connecting-IP";
    let valid_cases: [(&[Header], &str); 3] = [
        (&[(HEADER, "192.0.2.1")], "192.0.2.1"),
        (&[("cf-connecting-ip", "2001:db8::7")], "2001:db8::7"),
        (&[(HEADER, "::ffff:192.0.2.1")], "192.0.2.1"),
    ];
    let bad_cases: [&[Header]; 7] = [
        &[],
        &[("x-forwarded-for", "192.0.2.1")],
        &[(HEADER, "192.0.2.1, 198.51.100.2")],
        &[(HEADER, "192.0.2.1:443")],
        &[(HEADER, "[2001:db8::7]")],
        &[(HEADER, "not-an-address")],
        &[(HEADER, "192.0.2.1"), (HEADER, "192.0.2.1")],
    ];
    let relay = allowing("allow");
    let splice = metered_behind(&relay, HEADER).await;
    for (headers, ip) in valid_cases {
        let id = GuestLink::mint().expect("random source").id().text();
        let host_headers = [("x-rdx-ticket", TICKET), (HEADER, "198.51.100.9")];
        let mut host = dial_to(splice.local_addr(), &id, "host", &host_headers)
            .await
            .expect("host");
        let mut guest = dial_to(splice.local_addr(), &id, "guest", headers)
            .await
            .expect("guest");
        // The last case's pipe reports its byte at its close; this case's pairing follows.
        let seen = loop {
            let seen = relay.arrives(WAIT).await.expect("billing was asked");
            if seen.body["event"] == "paired" {
                break seen;
            }
        };
        assert_paired(&seen, &id, Some(ip));
        guest
            .send(Message::Binary(vec![1].into()))
            .await
            .expect("message");
        assert_eq!(binary(&mut host, WAIT).await, Some(vec![1]), "{headers:?}");
    }
    for headers in bad_cases {
        let id = GuestLink::mint().expect("random source").id().text();
        assert_eq!(
            dial_to(splice.local_addr(), &id, "guest", headers)
                .await
                .err(),
            Some(400),
            "guest fails closed on {headers:?}"
        );
        let mut host_headers = vec![("x-rdx-ticket", TICKET)];
        host_headers.extend_from_slice(headers);
        assert_eq!(
            dial_to(splice.local_addr(), &id, "host", &host_headers)
                .await
                .err(),
            Some(400),
            "host fails closed on {headers:?}"
        );
    }
}

/// `--client-ip-header` with no name after it, or with the next flag where its name should be,
/// is refused with the tool's usage: neither may start a splice that reads the guest's address
/// from its peer, or from a header named `--meter`, while its operator asked for a proxy's.
#[test]
fn the_splice_tool_refuses_a_client_ip_header_flag_without_its_name() {
    let meter = "http://127.0.0.1:9/fn";
    let cases: [&[&str]; 2] = [
        &[
            "--bind",
            "127.0.0.1:0",
            "--meter",
            meter,
            "--client-ip-header",
        ],
        &[
            "--bind",
            "127.0.0.1:0",
            "--client-ip-header",
            "--meter",
            meter,
        ],
    ];
    for args in cases {
        let mut tool = std::process::Command::new(env!("CARGO_BIN_EXE_rdx-guest-splice"))
            .args(args)
            .env("GUEST_SPLICE_SECRET", SECRET)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("the splice tool runs");
        // Only a guard against a tool that started a splice and waits for Ctrl-C.
        let until = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = tool.try_wait().expect("the tool's status") {
                break status;
            }
            if Instant::now() > until {
                let _ = tool.kill();
                let _ = tool.wait();
                panic!("{args:?}: the tool started a splice");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut said = String::new();
        std::io::Read::read_to_string(&mut tool.stderr.take().expect("stderr"), &mut said)
            .expect("the tool's words");
        assert_eq!(status.code(), Some(2), "{args:?}");
        assert_eq!(
            said.trim_end(),
            rdx_words::guest::SPLICE_TOOL_USAGE,
            "{args:?}"
        );
    }
}

/// Runs `test` on a paused clock that moves only when the test advances it. A blocking task
/// holds tokio's auto-advance off for the whole test, so the splice's timers fire only at the
/// test's `advance`, however long the sockets and the relay take on real time. A real-time
/// guard outside the runtime ends a test that hangs.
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
    match finished.recv_timeout(Duration::from_secs(60)) {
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

/// A dial of `side` at `id` on sockets with 1 KiB buffers, so that a peer that reads nothing
/// soon holds up whoever sends to it.
async fn dial_narrow(splice: &Splice, id: &str, side: &str) -> Socket {
    let tcp = TcpSocket::new_v4().unwrap();
    tcp.set_recv_buffer_size(1024).unwrap();
    tcp.set_send_buffer_size(1024).unwrap();
    let stream = tcp.connect(splice.local_addr()).await.unwrap();
    let mut request = format!("ws://{}/g/{id}?side={side}", splice.local_addr())
        .into_client_request()
        .unwrap();
    if side == "host" {
        request
            .headers_mut()
            .insert("x-rdx-ticket", TICKET.parse().unwrap());
    }
    let (socket, _) = client_async(request, MaybeTlsStream::Plain(stream))
        .await
        .unwrap();
    socket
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

/// A `report-relay` that takes the pairing and never answers refuses it once the report's 10
/// seconds pass, and not before; the guest is closed with nothing copied.
#[test]
fn a_pairing_billing_never_answers_is_refused_at_its_limit() {
    paused(|| async {
        let relay = answering(|_| Reply::Silent);
        let splice = metered(&relay).await;
        let (_, mut host, mut guest) = pair(&splice).await;
        let _ = guest.send(Message::Binary(vec![1].into())).await;
        assert!(relay.arrives(WAIT).await.is_some(), "billing was asked");
        tokio::time::advance(Duration::from_millis(9_900)).await;
        let early = within(Duration::from_millis(300), closed_unread(&mut guest, WAIT)).await;
        assert_eq!(early, None, "closed before the report's limit");
        tokio::time::advance(Duration::from_millis(200)).await;
        assert_eq!(close_code(&mut guest, WAIT).await, Some(None), "guest");
        assert!(closed_unread(&mut host, WAIT).await, "host");
    });
}

/// A pipe's bytes go to billing as a running total, in few reports however many messages
/// cross: at most one per five seconds while they move, and one more once the pipe closes,
/// which carries every byte copied in both directions.
#[test]
fn a_pipes_bytes_are_reported_in_few_totals_and_once_more_at_its_close() {
    const SECONDS: u64 = 40;
    const SIZE: usize = 1000;
    paused(|| async {
        let relay = allowing("allow");
        let splice = metered(&relay).await;
        let (_, mut host, mut guest) = pair(&splice).await;
        assert_eq!(
            relay
                .arrives(WAIT)
                .await
                .map(|seen| seen.body["event"].clone()),
            Some(body!("paired"))
        );
        for _ in 0..SECONDS {
            guest
                .send(Message::Binary(vec![9; SIZE].into()))
                .await
                .unwrap();
            assert_eq!(
                binary(&mut host, WAIT).await.map(|bytes| bytes.len()),
                Some(SIZE)
            );
            host.send(Message::Binary(vec![8; 10].into()))
                .await
                .unwrap();
            assert_eq!(
                binary(&mut guest, WAIT).await.map(|bytes| bytes.len()),
                Some(10)
            );
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        let expected = SECONDS * (SIZE as u64 + 10);
        guest.close(None).await.unwrap();
        let totals = totals_until(&relay, expected).await;
        assert_eq!(totals.last(), Some(&expected), "{totals:?}");
        assert!(
            totals.windows(2).all(|pair| pair[0] < pair[1]),
            "{totals:?}"
        );
        assert!(totals.len() >= 2, "only the last: {totals:?}");
        assert!(totals.len() as u64 <= SECONDS / 5 + 1, "{totals:?}");
    });
}

/// `end` in answer to a byte report closes the pipe: the host and the guest both, the guest
/// with [`GUEST_CLOSE_REFUSED`] so that its page stops, the host with no code.
#[test]
fn a_byte_report_answered_end_closes_the_pipe() {
    paused(|| async {
        let relay = allowing("end");
        let splice = metered(&relay).await;
        let (_, mut host, mut guest) = pair(&splice).await;
        guest
            .send(Message::Binary(vec![5; 100].into()))
            .await
            .unwrap();
        assert_eq!(binary(&mut host, WAIT).await, Some(vec![5; 100]));
        tokio::time::advance(Duration::from_secs(6)).await;
        assert_eq!(totals_until(&relay, 100).await.last(), Some(&100));
        assert_eq!(
            close_code(&mut guest, WAIT).await,
            Some(Some(GUEST_CLOSE_REFUSED)),
            "guest"
        );
        assert_eq!(close_code(&mut host, WAIT).await, Some(None), "host");
    });
    paused(|| async {
        let relay = allowing("end");
        let splice = metered(&relay).await;
        let id = GuestLink::mint().expect("random source").id().text();
        let mut peers = Vec::new();
        for side in ["host", "guest"] {
            peers.push(dial_narrow(&splice, &id, side).await);
        }
        let paired = relay.arrives(WAIT).await.expect("pairing");
        assert_paired(&paired, &id, Some("127.0.0.1"));
        peers[1]
            .send(Message::Binary(vec![0].into()))
            .await
            .unwrap();
        assert_eq!(binary(&mut peers[0], WAIT).await, Some(vec![0]));
        let flood = |mut socket: Socket| async move {
            for _ in 0..1024 {
                socket
                    .send(Message::Binary(vec![7; rdx_guest::MAX_MESSAGE].into()))
                    .await?;
            }
            Ok::<(), Error>(())
        };
        let mut host = tokio::spawn(flood(peers.remove(0)));
        let mut guest = tokio::spawn(flood(peers.remove(0)));
        for producer in [&mut host, &mut guest] {
            assert!(
                within(Duration::from_millis(300), producer).await.is_none(),
                "producer did not block"
            );
        }
        tokio::time::advance(Duration::from_secs(6)).await;
        let report = relay.arrives(WAIT).await.expect("byte report");
        assert_eq!(report.body["event"], "bytes");
        assert_eq!(report.body["pipe"], paired.body["pipe"]);
        let mut old_total = report.body["total"].as_u64().unwrap();
        assert!(old_total > 0);
        // A guest due the refusal's frame has the splice's 2 seconds to take what was handed it
        // first, from when billing's answer reaches the splice; one that reads nothing is let go
        // once they pass. The clock moves on until both producers have ended.
        let (mut host_end, mut guest_end) = (None, None);
        within(WAIT, async {
            while host_end.is_none() || guest_end.is_none() {
                tokio::time::advance(Duration::from_millis(500)).await;
                for (producer, end) in [(&mut host, &mut host_end), (&mut guest, &mut guest_end)] {
                    if end.is_none() {
                        *end = within(Duration::from_millis(20), producer).await;
                    }
                }
            }
        })
        .await;
        assert!(
            matches!(
                (&host_end, &guest_end),
                (Some(Ok(Err(_))), Some(Ok(Err(_))))
            ),
            "billing end left backpressured producers open: {host_end:?} {guest_end:?}"
        );
        let mut next_host = dial(&splice, &id, "host", Some(TICKET)).await.unwrap();
        let mut next_guest = dial(&splice, &id, "guest", None).await.unwrap();
        next_guest
            .send(Message::Binary(vec![1, 2, 3].into()))
            .await
            .unwrap();
        assert_eq!(binary(&mut next_host, WAIT).await, Some(vec![1, 2, 3]));
        next_host
            .send(Message::Binary(vec![4, 5].into()))
            .await
            .unwrap();
        assert_eq!(binary(&mut next_guest, WAIT).await, Some(vec![4, 5]));
        next_guest.close(None).await.unwrap();
        let mut next_pipe = None;
        loop {
            let seen = relay.arrives(WAIT).await.expect("fresh pipe reports");
            if seen.body["event"] == "paired" {
                assert_paired(&seen, &id, Some("127.0.0.1"));
                assert_ne!(seen.body["pipe"], paired.body["pipe"]);
                assert!(next_pipe.replace(seen.body["pipe"].clone()).is_none());
            } else {
                assert_eq!(seen.body["event"], "bytes");
                let total = seen.body["total"].as_u64().unwrap();
                if seen.body["pipe"] == paired.body["pipe"] {
                    assert!(total > old_total);
                    assert!(total <= 1 + 2 * 1024 * rdx_guest::MAX_MESSAGE as u64);
                    old_total = total;
                } else {
                    assert_eq!(Some(&seen.body["pipe"]), next_pipe.as_ref());
                    assert_eq!(total, 5);
                    break;
                }
            }
        }
    });
}

/// A splice that goes away reports what its open pipes copied before it stops, without
/// waiting for their next report.
#[test]
fn a_splice_that_goes_away_reports_what_its_pipes_copied() {
    paused(|| async {
        let relay = allowing("allow");
        let splice = metered(&relay).await;
        let (_, mut host, mut guest) = pair(&splice).await;
        guest
            .send(Message::Binary(vec![1; 300].into()))
            .await
            .unwrap();
        assert_eq!(
            binary(&mut host, WAIT).await.map(|bytes| bytes.len()),
            Some(300)
        );
        host.send(Message::Binary(vec![2; 20].into()))
            .await
            .unwrap();
        assert_eq!(
            binary(&mut guest, WAIT).await.map(|bytes| bytes.len()),
            Some(20)
        );
        drop(splice);
        assert_eq!(totals_until(&relay, 320).await.last(), Some(&320));
    });
}

/// A guest whose message to the host waits for room, since the host reads nothing, is still
/// told that billing ended its pipe, as long as it reads.
#[test]
fn a_guest_held_up_by_its_host_is_closed_with_the_refusal_when_billing_ends_the_pipe() {
    paused(|| async {
        let relay = allowing("end");
        let splice = metered(&relay).await;
        let id = GuestLink::mint().expect("random source").id().text();
        let _host = dial_narrow(&splice, &id, "host").await;
        let guest = dial_narrow(&splice, &id, "guest").await;
        assert!(relay.arrives(WAIT).await.is_some(), "pairing");
        let (mut sending, mut reading) = guest.split();
        let flood = async move {
            for _ in 0..1024 {
                sending
                    .send(Message::Binary(vec![7; rdx_guest::MAX_MESSAGE].into()))
                    .await?;
            }
            Ok::<(), Error>(())
        }
        // Polled again by the read below, which it may end before.
        .fuse();
        tokio::pin!(flood);
        assert!(
            within(Duration::from_millis(300), &mut flood)
                .await
                .is_none(),
            "the guest's sending did not block"
        );
        tokio::time::advance(Duration::from_secs(6)).await;
        assert_eq!(
            relay.arrives(WAIT).await.expect("byte report").body["event"],
            "bytes"
        );
        // The guest reads on while its sending goes on as far as it can: the next thing the
        // splice sent, then the connection's end. What the guest sent and the splice never
        // forwarded is read, not left to reset the connection under the frame.
        let mut reads = Vec::new();
        within(WAIT, async {
            while reads.len() < 2 {
                tokio::select! {
                    next = reading.next() => reads.push(next.map(|read| match read {
                        Ok(Message::Close(frame)) => Ok(frame.map(|frame| u16::from(frame.code))),
                        other => Err(format!("{other:?}")),
                    })),
                    _ = &mut flood => {}
                }
            }
        })
        .await;
        assert!(
            matches!(reads[..], [Some(Ok(Some(GUEST_CLOSE_REFUSED))), None]),
            "the Close frame and a clean end: {reads:?}"
        );
    });
}

/// A guest that waited for its host, so that billing is asked by the host's connection while the
/// guest's is already copying, is closed with the refusal all the same; the host with no code.
#[tokio::test]
async fn a_guest_seated_first_is_closed_with_the_refusal_when_billing_refuses() {
    let relay = answering(|_| json(200, body!({ "decision": "refuse", "reason": "revoked" })));
    let splice = metered(&relay).await;
    let id = GuestLink::mint().expect("random source").id().text();
    let mut guest = dial(&splice, &id, "guest", None).await.expect("guest");
    guest
        .send(Message::Binary(vec![1, 2, 3].into()))
        .await
        .expect("message 1");
    let mut host = dial(&splice, &id, "host", Some(TICKET))
        .await
        .expect("host");
    assert_paired(
        &relay.arrives(WAIT).await.expect("billing was asked"),
        &id,
        Some("127.0.0.1"),
    );
    assert_eq!(
        close_code(&mut guest, WAIT).await,
        Some(Some(GUEST_CLOSE_REFUSED)),
        "guest"
    );
    assert!(ends_without_reset(&mut guest).await, "guest reset");
    assert_eq!(close_code(&mut host, WAIT).await, Some(None), "host");
}

/// A guest that leaves while billing is asked about its pairing takes the pairing with it:
/// the host is closed with it, nothing is copied and no byte is reported.
#[test]
fn a_guest_that_leaves_while_billing_is_asked_takes_its_pairing_with_it() {
    paused(|| async {
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let held = Arc::clone(&gate);
        let relay = answering(move |request| {
            if request["event"] == "paired" {
                let (open, changed) = &*held;
                let mut open = open.lock().unwrap();
                while !*open {
                    open = changed.wait(open).unwrap();
                }
            }
            json(200, body!({ "decision": "allow" }))
        });
        let splice = metered(&relay).await;
        let id = GuestLink::mint().expect("random source").id().text();
        // The host fills the second seat, so its connection asks while the guest's reads.
        let mut guest = dial(&splice, &id, "guest", None).await.expect("guest");
        let mut host = dial(&splice, &id, "host", Some(TICKET))
            .await
            .expect("host");
        assert!(relay.arrives(WAIT).await.is_some(), "billing was asked");
        guest
            .send(Message::Binary(vec![3; 50].into()))
            .await
            .unwrap();
        guest.close(None).await.unwrap();
        // The splice lets the guest's connection go only once it freed the guest's seat.
        assert!(closed_unread(&mut guest, WAIT).await, "guest");
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        assert!(closed_unread(&mut host, WAIT).await, "host");
        tokio::time::advance(Duration::from_secs(6)).await;
        assert!(
            relay.arrives(Duration::from_millis(300)).await.is_none(),
            "a byte report of a pipe that never was"
        );
    });
}

/// A screen with no picture: these hosts let no guest in.
struct Blank;

impl rdx_guest_link::SharedDesktop for Blank {
    fn begin(&mut self) -> Result<(), rdx_guest_link::DesktopFault> {
        Ok(())
    }
    fn picture(&mut self) -> Result<Option<rdx_guest::Picture>, rdx_guest_link::DesktopFault> {
        Ok(None)
    }
    fn point(
        &mut self,
        _: rdx_guest::Pointer,
        _: (u16, u16),
    ) -> Result<(), rdx_guest_link::DesktopFault> {
        Ok(())
    }
    fn end(&mut self) {}
}

/// The next event of `link` that `wanted` picks, within the wait.
fn event_of(
    events: &std::sync::mpsc::Receiver<rdx_guest_link::LinkEvent>,
    link: rdx_guest::LinkId,
    wanted: impl Fn(&rdx_guest_link::LinkEventKind) -> bool,
) -> rdx_guest_link::LinkEventKind {
    let until = Instant::now() + WAIT;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        let event = events.recv_timeout(left).expect("the event in time");
        if event.link == link && wanted(&event.kind) {
            return event.kind;
        }
    }
}

/// A link minted from a plan bundle dials with its own ticket, which billing then hears from
/// the splice; one minted from a bare plan dials with none, which a metered splice refuses.
#[test]
fn a_host_dials_with_its_links_ticket_and_with_none_for_a_bare_plan() {
    use ed25519_dalek::SigningKey;
    use rdx_guest::Control;
    use rdx_guest_link::{
        bundle, sign, system_clock, DialFault, GuestService, LinkEventKind, MintRequest,
        ServiceConfig, UsageKey,
    };
    use std::time::SystemTime;

    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let relay = allowing("allow");
    let splice = runtime.block_on(metered(&relay));
    let key = SigningKey::from_bytes(&[0x11; 32]);
    let config = ServiceConfig {
        plan_key: key.verifying_key(),
        clock: system_clock(),
        owner_session: Arc::new(|| false),
        host_name: "studio".into(),
    };
    let (service, events) = GuestService::start(config, Box::new(Blank)).expect("start");
    let plan = sign(
        SystemTime::now() + Duration::from_secs(3600),
        &[7; 16],
        &key,
    )
    .unwrap();
    let seed = [0x33; 32];
    let splice_url = format!("ws://{}", splice.local_addr());
    let mint = |plan: &[u8]| {
        service
            .mint(&MintRequest {
                splice: &splice_url,
                page: "http://127.0.0.1:9",
                plan,
                seconds: 60,
                control: Control::ViewOnly,
                sound: false,
                mic: false,
                billing: None,
            })
            .expect("mint")
    };
    let billed = mint(&bundle(&plan, &seed));
    event_of(&events, billed.id, |kind| *kind == LinkEventKind::Waiting);
    let _guest = runtime
        .block_on(dial(&splice, &billed.id.text(), "guest", None))
        .expect("guest");
    let seen = relay.next(WAIT).expect("billing heard of the pairing");
    let ticket = UsageKey::from_seed(&seed).ticket(billed.id);
    assert_eq!(seen.body["ticket"], ticket.as_str());
    assert_eq!(seen.body["link"], billed.id.text());

    let bare = mint(&plan);
    let refused = event_of(&events, bare.id, |kind| {
        matches!(kind, LinkEventKind::Unreachable { .. })
    });
    assert!(matches!(
        refused,
        LinkEventKind::Unreachable {
            cause: DialFault::Upgrade,
            ..
        }
    ));
    service.stop();
}

#[tokio::test]
async fn a_retired_pairings_late_billing_cannot_release_or_admit_the_new_pairing() {
    use ed25519_dalek::Signer;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let held = Arc::clone(&gate);
    let calls = AtomicUsize::new(0);
    let relay = answering(move |request| {
        if request["event"] == "paired" {
            match calls.fetch_add(1, Ordering::SeqCst) {
                0 => {
                    let (open, changed) = &*held;
                    let guard = open.lock().unwrap();
                    let _ = changed
                        .wait_timeout_while(guard, WAIT * 2, |open| !*open)
                        .unwrap();
                }
                1 => return json(200, body!({ "decision": "refuse", "reason": "no_credit" })),
                _ => {}
            }
            json(200, body!({ "decision": "allow" }))
        } else {
            json(200, body!({ "decision": "bytes" }))
        }
    });
    let splice = metered(&relay).await;
    let id = GuestLink::mint().unwrap().id();
    let key = ed25519_dalek::SigningKey::from_bytes(&[0x38; 32]);
    let public = key.verifying_key().to_bytes();
    let claim = |generation: u64| {
        let mut message = b"RDX-RELAY-CLAIM\x01".to_vec();
        message.extend_from_slice(&id.as_bytes());
        message.extend_from_slice(&public);
        message.extend_from_slice(&generation.to_be_bytes());
        let hex = |bytes: &[u8]| {
            bytes
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        format!(
            "1.{}.{}.{}",
            hex(&public),
            generation,
            hex(&key.sign(&message).to_bytes())
        )
    };
    let first = claim(1);
    let mut old_host = dial_to(
        splice.local_addr(),
        &id.text(),
        "host",
        &[("x-rdx-ticket", TICKET), ("x-rdx-relay-claim", &first)],
    )
    .await
    .unwrap();
    let mut old_guest = dial(&splice, &id.text(), "guest", None).await.unwrap();
    assert!(relay.arrives(WAIT).await.is_some());
    old_host
        .send(Message::Binary(vec![0x10; 5].into()))
        .await
        .unwrap();
    old_host
        .send(Message::Ping(vec![0x12].into()))
        .await
        .unwrap();
    let pong = tokio::time::timeout(WAIT, old_host.next()).await.unwrap();
    assert!(matches!(pong, Some(Ok(Message::Pong(bytes))) if bytes.as_ref() == [0x12]));
    old_guest
        .send(Message::Binary(vec![0x11; 7].into()))
        .await
        .unwrap();

    let second = claim(2);
    let mut refused_host = dial_to(
        splice.local_addr(),
        &id.text(),
        "host",
        &[("x-rdx-ticket", TICKET), ("x-rdx-relay-claim", &second)],
    )
    .await
    .unwrap();
    assert!(closed_unread(&mut old_host, WAIT).await);
    let mut refused_guest = dial(&splice, &id.text(), "guest", None).await.unwrap();
    refused_guest
        .send(Message::Binary(vec![0x22; 9].into()))
        .await
        .unwrap();
    assert!(
        closed_unread(&mut refused_guest, WAIT).await,
        "replacement must pass fresh billing"
    );
    assert!(closed_unread(&mut refused_host, WAIT).await);

    let third = claim(3);
    let mut host = dial_to(
        splice.local_addr(),
        &id.text(),
        "host",
        &[("x-rdx-ticket", TICKET), ("x-rdx-relay-claim", &third)],
    )
    .await
    .unwrap();
    let mut guest = dial(&splice, &id.text(), "guest", None).await.unwrap();
    guest
        .send(Message::Binary(vec![0x33; 11].into()))
        .await
        .unwrap();
    assert_eq!(binary(&mut host, WAIT).await, Some(vec![0x33; 11]));
    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();
    assert!(closed_unread(&mut old_guest, WAIT).await);
    guest
        .send(Message::Binary(vec![0x44; 13].into()))
        .await
        .unwrap();
    assert_eq!(
        binary(&mut host, WAIT).await,
        Some(vec![0x44; 13]),
        "old cleanup must leave the new host seated"
    );
    host.send(Message::Binary(vec![0x55; 15].into()))
        .await
        .unwrap();
    assert_eq!(binary(&mut guest, WAIT).await, Some(vec![0x55; 15]));
}
