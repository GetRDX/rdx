//! The real client against the stand-in server. What an answer means is not tested here: the
//! client gives bytes, and the parsers above the seam have their own tests.

use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use super::{
    answers, at_lookup,
    stand_in::{
        api_with, chunked, ok, read_request, refusal, Canned, Lines, OverSocket, Question, StandIn,
        Step, PATIENT,
    },
    ApiTailscale, Connected, Connecting, Connector, Credentials, NoConnection, LOOKUP_WAIT,
    MAX_CONNECTIONS,
};
use crate::tailscale::local::{
    table, LocalTailscale, NoAnswer, Peers, Proto, Subject, DEADLINE, MAX_ANSWER,
};

const GOOD: &[u8] = br#"{"BackendState":"Running"}"#;

struct Bench {
    api: ApiTailscale<OverSocket>,
    lines: Arc<Lines>,
    server: StandIn,
}

/// The real client over a server that does what `script` says, asking within [`PATIENT`].
fn bench(script: impl Fn(&Question) -> Vec<Step> + Send + Sync + 'static) -> Bench {
    bench_with(None, PATIENT, script)
}

fn bench_with(
    token: Option<&str>,
    deadline: Duration,
    script: impl Fn(&Question) -> Vec<Step> + Send + Sync + 'static,
) -> Bench {
    let server = StandIn::start(script);
    let connector = server.connector(token);
    let lines = connector.lines();
    Bench {
        api: ApiTailscale::within(connector, deadline),
        lines,
        server,
    }
}

fn head(lines: &str) -> Vec<u8> {
    format!("HTTP/1.1 200 OK\r\n{lines}\r\n").into_bytes()
}

fn socket(text: &str) -> Subject {
    Subject::Socket(text.parse::<SocketAddr>().unwrap())
}

fn address(text: &str) -> Subject {
    Subject::Address(text.parse().unwrap())
}

/// Whether a question came to exactly `body`. Not `assert_eq`: a failure would print bodies
/// of megabytes.
fn is(answer: &Result<Vec<u8>, NoAnswer>, body: &[u8]) -> bool {
    answer.as_deref().ok() == Some(body)
}

/// What a question came to, with a body as its length only, for a comparison that may print.
async fn outcome<C: Connector>(api: &ApiTailscale<C>) -> Result<usize, NoAnswer> {
    status(api).await.map(|body| body.len())
}

async fn status<C: Connector>(api: &ApiTailscale<C>) -> Result<Vec<u8>, NoAnswer> {
    let answer = api.status(Peers::Omitted).await?;
    Ok(answer.as_bytes().to_vec())
}

#[tokio::test]
async fn the_requests_are_these_bytes_and_carry_the_token_only_where_one_is_given() {
    const HOST: &str = " HTTP/1.1\r\nHost: local-tailscaled.sock\r\n";
    let targets = [
        "GET /localapi/v0/status?peers=false",
        "GET /localapi/v0/status",
        "GET /localapi/v0/whois?proto=tcp&addr=192.0.2.7",
        "GET /localapi/v0/whois?proto=tcp&addr=192.0.2.7%3A49152",
        "GET /localapi/v0/whois?proto=tcp&addr=2001%3Adb8%3A%3A7",
        "GET /localapi/v0/whois?proto=tcp&addr=%5B2001%3Adb8%3A%3A7%5D%3A49152",
    ];
    // The whole request is compared, so a header that must not be there (`Origin`,
    // `Referer`, or the token without credentials) fails it.
    for (token, authorization) in [
        (None, ""),
        (Some("token"), "Authorization: Basic OnRva2Vu\r\n"),
    ] {
        let bench = bench_with(token, PATIENT, |_| vec![Step::Send(ok(GOOD))]);
        let api = &bench.api;
        api.status(Peers::Omitted).await.unwrap();
        api.status(Peers::Included).await.unwrap();
        api.whois(Proto::Tcp, address("192.0.2.7")).await.unwrap();
        api.whois(Proto::Tcp, socket("192.0.2.7:49152"))
            .await
            .unwrap();
        api.whois(Proto::Tcp, address("2001:db8::7")).await.unwrap();
        api.whois(Proto::Tcp, socket("[2001:db8::7]:49152"))
            .await
            .unwrap();
        let received = bench.server.questions();
        assert_eq!(received.len(), targets.len());
        for (question, target) in received.iter().zip(targets) {
            let expected = format!("{target}{HOST}{authorization}\r\n");
            assert_eq!(String::from_utf8_lossy(&question.bytes), expected);
        }
    }
}

#[tokio::test]
async fn complete_replies_in_either_framing_are_answers_in_order_on_one_kept_connection() {
    let full = vec![b'x'; MAX_ANSWER];
    let replies: Vec<(Vec<u8>, Vec<u8>)> = vec![
        (ok(GOOD), GOOD.to_vec()),
        (
            chunked(&[b"{\"Backend", b"State\":", b"\"Running\"}"]),
            GOOD.to_vec(),
        ),
        (
            [
                &head("transfer-ENCODING:  Chunked \r\n")[..],
                b"00A\r\n0123456789\r\n0\r\nX-After: 1\r\n\r\n",
            ]
            .concat(),
            b"0123456789".to_vec(),
        ),
        (
            [
                &head("content-LENGTH:  5 \r\nConnection: keep-alive\r\n")[..],
                b"hello",
            ]
            .concat(),
            b"hello".to_vec(),
        ),
        // Valid JSON of a shape no parser accepts is still an answer here: this layer does
        // not read it, and the parsers above the seam turn it away.
        (ok(b"[1,2,3]"), b"[1,2,3]".to_vec()),
        // A body of exactly the limit, each way.
        (ok(&full), full.clone()),
        (chunked(&[&full[..MAX_ANSWER - 1], b"x"]), full.clone()),
    ];
    let sent: Vec<Vec<u8>> = replies.iter().map(|(reply, _)| reply.clone()).collect();
    let bench = bench(move |question| vec![Step::Send(sent[question.number].clone())]);
    for (number, (_, body)) in replies.iter().enumerate() {
        assert!(is(&status(&bench.api).await, body), "reply {number}");
    }
    assert_eq!(bench.lines.opened(), 1);
    assert!(bench
        .server
        .questions()
        .iter()
        .all(|question| question.connection == 0));
}

/// Each reply that is not a complete 200 within the limits, with what the question comes to.
fn not_answers() -> Vec<(&'static str, Vec<Step>, NoAnswer)> {
    use NoAnswer::{DaemonUnavailable as Unavailable, LimitExceeded};
    let send = |bytes: &[u8]| Step::Send(bytes.to_vec());
    let with_head = |lines: &str, rest: &[u8]| Step::Send([&head(lines)[..], rest].concat());
    let past_limit = vec![b'x'; MAX_ANSWER + 1];
    let long_header = format!("Content-Length: 2\r\nX-Fill: {}\r\n", "a".repeat(17 * 1024));
    let many_headers = format!("Content-Length: 2\r\n{}", "X-One: 1\r\n".repeat(64));
    let long_trailer = format!("0\r\nX-After: {}\r\n\r\n", "a".repeat(2000));
    vec![
        (
            "401",
            vec![Step::Send(refusal(401, "Unauthorized"))],
            Unavailable,
        ),
        (
            "403",
            vec![Step::Send(refusal(403, "Forbidden"))],
            Unavailable,
        ),
        (
            "404",
            vec![Step::Send(refusal(404, "Not Found"))],
            Unavailable,
        ),
        (
            "500",
            vec![Step::Send(refusal(500, "Internal Server Error"))],
            Unavailable,
        ),
        (
            "301",
            vec![Step::Send(refusal(301, "Moved Permanently"))],
            Unavailable,
        ),
        (
            "204",
            vec![send(b"HTTP/1.1 204 No Content\r\n\r\n")],
            Unavailable,
        ),
        (
            "an interim reply before the 200",
            vec![send(b"HTTP/1.1 100 Continue\r\n\r\n"), Step::Send(ok(GOOD))],
            Unavailable,
        ),
        (
            "a head that is not HTTP",
            vec![send(b"{\"BackendState\":\"Running\"}\r\n\r\n")],
            Unavailable,
        ),
        (
            "HTTP/1.0",
            vec![send(b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\n{}")],
            Unavailable,
        ),
        (
            "a head past its limit",
            vec![with_head(&long_header, b"{}")],
            Unavailable,
        ),
        (
            "more headers than are read",
            vec![with_head(&many_headers, b"{}")],
            Unavailable,
        ),
        (
            "a head cut short",
            vec![send(b"HTTP/1.1 200 OK\r\nContent-Le"), Step::Close],
            Unavailable,
        ),
        (
            "a connection closed with nothing said",
            vec![Step::Close],
            Unavailable,
        ),
        (
            "both framings",
            vec![with_head(
                // Twelve bytes, so the body is whole whichever header is believed.
                "Content-Length: 12\r\nTransfer-Encoding: chunked\r\n",
                b"2\r\n{}\r\n0\r\n\r\n",
            )],
            Unavailable,
        ),
        // The server holds the connection open: the client must not wait for its end.
        (
            "neither framing",
            vec![with_head("", b"{}"), Step::Hold],
            Unavailable,
        ),
        (
            "neither framing, then closed",
            vec![with_head("", b"{}"), Step::Close],
            Unavailable,
        ),
        (
            "two lengths",
            vec![with_head(
                "Content-Length: 2\r\nContent-Length: 2\r\n",
                b"{}",
            )],
            Unavailable,
        ),
        (
            "a length that is no number",
            vec![with_head("Content-Length: 0x2\r\n", b"{}")],
            Unavailable,
        ),
        (
            "a transfer encoding besides chunked",
            vec![with_head(
                "Transfer-Encoding: gzip, chunked\r\n",
                b"2\r\n{}\r\n0\r\n\r\n",
            )],
            Unavailable,
        ),
        (
            "a length one byte past the limit",
            vec![Step::Send(ok(&past_limit))],
            LimitExceeded,
        ),
        (
            "chunks that come to one byte past the limit",
            vec![Step::Send(chunked(&[&past_limit[..MAX_ANSWER], b"x"]))],
            LimitExceeded,
        ),
        (
            "a chunk length no body can have",
            vec![with_head(
                "Transfer-Encoding: chunked\r\n",
                b"ffffffffffffffff\r\n{}",
            )],
            LimitExceeded,
        ),
        (
            "a chunk length that overflows",
            vec![with_head(
                "Transfer-Encoding: chunked\r\n",
                b"10000000000000000\r\n{}",
            )],
            Unavailable,
        ),
        (
            "a body cut short",
            vec![
                with_head("Content-Length: 26\r\n", &GOOD[..10]),
                Step::Close,
            ],
            Unavailable,
        ),
        (
            "a chunk cut short",
            vec![
                with_head("Transfer-Encoding: chunked\r\n", b"1a\r\n{\"Backend"),
                Step::Close,
            ],
            Unavailable,
        ),
        (
            "chunks with no last one",
            vec![
                with_head("Transfer-Encoding: chunked\r\n", b"2\r\n{}\r\n"),
                Step::Close,
            ],
            Unavailable,
        ),
        (
            "a chunk length that lies",
            vec![with_head(
                "Transfer-Encoding: chunked\r\n",
                b"3\r\n{\"a\":1}\r\n0\r\n\r\n",
            )],
            Unavailable,
        ),
        (
            "a chunk extension",
            vec![with_head(
                "Transfer-Encoding: chunked\r\n",
                b"2;x=y\r\n{}\r\n0\r\n\r\n",
            )],
            Unavailable,
        ),
        (
            "trailers past their bound",
            vec![with_head(
                "Transfer-Encoding: chunked\r\n",
                &[b"2\r\n{}\r\n", long_trailer.as_bytes()].concat(),
            )],
            Unavailable,
        ),
        (
            "bytes after the body",
            vec![Step::Send(
                [ok(GOOD), ok(b"{\"BackendState\":\"Stopped\"}")].concat(),
            )],
            Unavailable,
        ),
    ]
}

/// Numbers and line ends in a form other than the one HTTP gives them, each of which a
/// lenient reader would take for the plain form. The bodies are whole under that reading, so
/// a row that is accepted shows as an answer.
fn loose_forms() -> Vec<(&'static str, Vec<Step>, NoAnswer)> {
    const CHUNKED: &str = "Transfer-Encoding: chunked\r\n";
    let with_head = |lines: &str, rest: &[u8]| Step::Send([&head(lines)[..], rest].concat());
    let length = |value: &str| vec![with_head(&format!("Content-Length:{value}\r\n"), b"{}")];
    let encoding = |lines: &str| vec![with_head(lines, b"2\r\n{}\r\n0\r\n\r\n")];
    let chunk = |size: &str| {
        let body = format!("{size}\r\n{{}}\r\n0\r\n\r\n");
        vec![with_head(CHUNKED, body.as_bytes())]
    };
    let raw = |bytes: &[u8]| vec![Step::Send(bytes.to_vec()), Step::Close];
    let rows = vec![
        ("a length with a plus sign", length(" +2")),
        ("a length with a minus sign", length(" -2")),
        ("a length given as a list", length(" 2, 2")),
        ("a length of two numbers", length(" 2 2")),
        ("a length of nothing", length("")),
        ("chunked given in two headers", encoding(&CHUNKED.repeat(2))),
        (
            "chunked given twice in one header",
            encoding("Transfer-Encoding: chunked, chunked\r\n"),
        ),
        ("a chunk size with a plus sign", chunk("+2")),
        ("a chunk size after a space", chunk(" 2")),
        ("a chunk size before a space", chunk("2 ")),
        ("a chunk size with a prefix", chunk("0x2")),
        (
            "a head whose lines end in a line feed alone",
            raw(b"HTTP/1.1 200 OK\nContent-Length: 2\n\n{}"),
        ),
        (
            "a header line that ends in a line feed alone",
            raw(b"HTTP/1.1 200 OK\r\nX-One: 1\nContent-Length: 2\r\n\r\n{}"),
        ),
        (
            "a head that ends in a line feed alone",
            raw(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\n{}"),
        ),
        (
            "chunk lines that end in a line feed alone",
            vec![with_head(CHUNKED, b"2\n{}\n0\n\n"), Step::Close],
        ),
        (
            "a last chunk that ends in a line feed alone",
            vec![with_head(CHUNKED, b"2\r\n{}\r\n0\r\n\n"), Step::Close],
        ),
        (
            "a folded header",
            vec![with_head(
                "X-Folded: a\r\n b\r\nContent-Length: 2\r\n",
                b"{}",
            )],
        ),
        (
            "a folded length",
            vec![with_head("Content-Length:\r\n 2\r\n", b"{}")],
        ),
    ];
    let unavailable = |(name, steps)| (name, steps, NoAnswer::DaemonUnavailable);
    rows.into_iter().map(unavailable).collect()
}

/// Asks once against a server that plays each row's steps and then answers properly. A row
/// holds when the question comes to what the row says, was not asked a second time on the
/// client's own account, and left no connection behind for the next question.
async fn rows_that_do_not_hold(
    rows: Vec<(&'static str, Vec<Step>, NoAnswer)>,
) -> Vec<&'static str> {
    let mut failed = Vec::new();
    for (name, steps, expected) in rows {
        let steps = std::sync::Mutex::new(Some(steps));
        let bench = bench(move |question| match question.number {
            0 => steps.lock().unwrap().take().unwrap(),
            _ => vec![Step::Send(ok(GOOD))],
        });
        let first = outcome(&bench.api).await;
        let seen_once = bench.server.questions().len() == 1 && bench.lines.open() == 0;
        let second = is(&status(&bench.api).await, GOOD);
        let questions = bench.server.questions();
        let on_a_new_connection = questions.len() == 2 && questions[1].connection == 1;
        if first != Err(expected) || !seen_once || !second || !on_a_new_connection {
            failed.push(name);
        }
    }
    failed
}

#[tokio::test]
async fn anything_but_a_complete_200_is_no_answer_and_its_connection_is_not_used_again() {
    assert_eq!(
        rows_that_do_not_hold(not_answers()).await,
        Vec::<&str>::new()
    );
}

#[tokio::test]
async fn a_number_or_a_line_end_in_a_loose_form_is_no_answer() {
    assert_eq!(
        rows_that_do_not_hold(loose_forms()).await,
        Vec::<&str>::new()
    );
}

#[tokio::test]
async fn a_reply_that_comes_in_pieces_is_an_answer_and_leaves_the_connection_fit() {
    // Cut inside the head, inside a chunk's length, between a carriage return and its line
    // feed, inside a chunk and inside the trailer.
    let pieces: [&[u8]; 9] = [
        b"HTTP/1.1 200 OK\r\nTransfer-Enc",
        b"oding: chunked\r\n\r\n1",
        b"a\r",
        b"\n{\"Backend",
        b"State\":\"Running\"}\r",
        b"\n0\r\nX-Af",
        b"ter: 1\r",
        b"\n\r",
        b"\n",
    ];
    let bench = bench(move |_| {
        let apart = Duration::from_millis(10);
        let sent = pieces
            .iter()
            .map(|piece| [Step::Send(piece.to_vec()), Step::Wait(apart)]);
        sent.flatten().collect()
    });
    assert!(is(&status(&bench.api).await, GOOD));
    assert!(is(&status(&bench.api).await, GOOD));
    assert_eq!(bench.lines.opened(), 1);
}

/// A connector to a server in memory that reads each question and never replies, and which
/// counts both. Nothing in it waits on the system, so a paused clock moves only once every
/// question waits for a reply or a turn.
#[derive(Default)]
struct Silent {
    attempts: Arc<AtomicUsize>,
    asked: Arc<AtomicUsize>,
}

impl Connector for Silent {
    type Stream = tokio::io::DuplexStream;

    fn connect(&self) -> Connecting<'_, Self::Stream> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let (client, mut server) = tokio::io::duplex(4096);
        let asked = Arc::clone(&self.asked);
        tokio::spawn(async move {
            while read_request(&mut server).await.is_some() {
                asked.fetch_add(1, Ordering::SeqCst);
            }
        });
        Box::pin(async { Ok(Connected::new(client)) })
    }
}

/// Five questions asked together, of which four may be open: the four that get a turn are
/// sent and get no reply, and the fifth gets its turn only as the deadline they all share
/// comes, which is too late to send it. The clock is paused, so the five deadlines are one
/// instant: on a running clock the fifth is asked a little after the others, and a turn
/// that comes before its own deadline is rightly taken.
#[tokio::test(start_paused = true)]
async fn a_question_that_gets_no_turn_by_its_deadline_is_no_answer_and_is_never_sent() {
    let silent = Silent::default();
    let (attempts, asked) = (Arc::clone(&silent.attempts), Arc::clone(&silent.asked));
    let api = ApiTailscale::new(silent);
    let started = tokio::time::Instant::now();
    let ask = || outcome(&api);
    // Biased, so the four that get a turn are polled before the fifth each time: unbiased,
    // the fifth is sometimes polled first and gives up at its deadline before it is handed
    // the turn, and the check that turn has to pass is never reached.
    let outcomes = <[_; MAX_CONNECTIONS + 1]>::from(tokio::join!(
        biased;
        ask(),
        ask(),
        ask(),
        ask(),
        ask()
    ));
    assert_eq!(
        outcomes,
        [Err(NoAnswer::IdentityTimeout); MAX_CONNECTIONS + 1]
    );
    assert_eq!(started.elapsed().as_secs(), DEADLINE.as_secs());
    // The server reads whatever was sent before it sees the connection end.
    tokio::task::yield_now().await;
    let reached = (
        attempts.load(Ordering::SeqCst),
        asked.load(Ordering::SeqCst),
    );
    assert_eq!(reached, (MAX_CONNECTIONS, MAX_CONNECTIONS));
}

#[tokio::test(start_paused = true)]
async fn a_reply_after_the_deadline_is_no_answer_and_never_answers_a_later_question() {
    let late = Duration::from_secs(4);
    let bench = bench_with(None, DEADLINE, move |question| match question.number {
        0 => vec![Step::Wait(late), Step::Send(ok(b"{\"late\":true}"))],
        _ => vec![Step::Send(ok(GOOD))],
    });
    let asked = tokio::time::Instant::now();
    assert_eq!(outcome(&bench.api).await, Err(NoAnswer::IdentityTimeout));
    assert!((3..4).contains(&asked.elapsed().as_secs()));
    assert_eq!(bench.lines.open(), 0);
    // The paused clock runs ahead of the socket, which would end the next question early.
    tokio::time::resume();
    assert!(is(&status(&bench.api).await, GOOD));
    assert_eq!(bench.lines.opened(), 2);
}

#[tokio::test]
async fn a_connection_the_server_ended_or_wrote_on_unasked_is_replaced_before_a_question_is_sent() {
    // The server says it closes: the reply is an answer and the connection is let go.
    let says_close = [
        &head("Content-Length: 26\r\nConnection: Keep-Alive, close\r\n")[..],
        GOOD,
    ]
    .concat();
    let bench_closing = bench(move |_| vec![Step::Send(says_close.clone())]);
    assert!(is(&status(&bench_closing.api).await, GOOD));
    assert_eq!(bench_closing.lines.open(), 0);
    assert!(is(&status(&bench_closing.api).await, GOOD));
    assert_eq!(bench_closing.lines.opened(), 2);

    // The server closes without saying so, after a reply that is an answer.
    let bench_closed = bench(|question| match question.number {
        0 => vec![Step::Send(ok(GOOD)), Step::Close],
        _ => vec![Step::Send(ok(GOOD))],
    });
    assert!(is(&status(&bench_closed.api).await, GOOD));
    bench_closed.server.closed(1).await;
    assert!(is(&status(&bench_closed.api).await, GOOD));
    assert_eq!(bench_closed.lines.opened(), 2);

    // The server writes a second reply once the first was read. It answers nothing.
    let bench_unasked = bench(|question| match question.number {
        0 => vec![
            Step::Send(ok(GOOD)),
            Step::Hold,
            Step::Send(ok(b"{\"unasked\":true}")),
        ],
        _ => vec![Step::Send(ok(GOOD))],
    });
    assert!(is(&status(&bench_unasked.api).await, GOOD));
    bench_unasked.server.release(1);
    bench_unasked.server.served(1).await;
    assert!(is(&status(&bench_unasked.api).await, GOOD));
    assert_eq!(bench_unasked.server.questions()[1].connection, 1);
}

#[tokio::test]
async fn questions_asked_together_open_at_most_four_connections_and_one_is_kept() {
    const TOGETHER: usize = 9;
    let bench = bench(|_| vec![Step::Hold, Step::Send(ok(GOOD))]);
    let asking = async {
        let ask = || status(&bench.api);
        tokio::join!(
            ask(),
            ask(),
            ask(),
            ask(),
            ask(),
            ask(),
            ask(),
            ask(),
            ask()
        )
    };
    let releasing = async {
        bench.server.asked(MAX_CONNECTIONS).await;
        // Time for a fifth connection to show, were one opened.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(bench.server.questions().len(), MAX_CONNECTIONS);
        bench.server.release(TOGETHER);
    };
    let (answers, ()) = tokio::join!(asking, releasing);
    let answers = <[Result<Vec<u8>, NoAnswer>; TOGETHER]>::from(answers);
    assert!(answers.iter().all(|answer| is(answer, GOOD)));
    assert_eq!(bench.lines.most_open(), MAX_CONNECTIONS);
    assert_eq!(bench.lines.open(), 1);
}

#[tokio::test]
async fn a_connector_that_gives_no_connection_is_no_answer_and_is_asked_again_next_time() {
    let server = StandIn::start(|_| vec![Step::Send(ok(GOOD))]);
    let connector = server.connector(None);
    let lines = connector.lines();
    // Its socket goes with it.
    drop(server);
    let api = ApiTailscale::new(connector);
    assert_eq!(outcome(&api).await, Err(NoAnswer::DaemonUnavailable));
    assert_eq!(outcome(&api).await, Err(NoAnswer::DaemonUnavailable));
    assert_eq!((lines.attempts(), lines.opened()), (2, 0));
}

#[tokio::test]
async fn a_canned_server_plays_a_local_tailscale_behind_the_seam() {
    let peer = socket("[2001:db8::7]:49152");
    let canned = Canned::default()
        .status(GOOD)
        .whois(address("192.0.2.1"), b"{\"own\":true}")
        .whois(peer, b"{\"peer\":true}");
    let (api, _server) = api_with(canned);
    let api: Arc<dyn LocalTailscale> = Arc::new(api);
    let said =
        |answer: Result<crate::Answer, NoAnswer>| answer.map(|answer| answer.as_bytes().to_vec());
    assert!(is(&said(api.status(Peers::Omitted).await), GOOD));
    assert!(is(&said(api.status(Peers::Included).await), GOOD));
    let own = api.whois(Proto::Tcp, address("192.0.2.1")).await;
    assert!(is(&said(own), b"{\"own\":true}"));
    assert!(is(
        &said(api.whois(Proto::Tcp, peer).await),
        b"{\"peer\":true}"
    ));
    // The real server's "no match" for an address it has no node for.
    let stranger = api.whois(Proto::Tcp, address("192.0.2.9")).await;
    assert_eq!(said(stranger), Err(NoAnswer::DaemonUnavailable));
}

/// The table's stand-in for the local-API backend: a server that answers each of the three
/// questions of a row, and says "no match" to every other, as the real one does.
struct Daemon {
    /// The server of the row that is being asked.
    serving: Option<StandIn>,
}

impl table::Driver for Daemon {
    async fn backend(&mut self, said: &table::StandIn) -> Arc<dyn LocalTailscale> {
        let mut canned = Canned::default()
            .status(&said.status)
            .whois(Subject::Address(said.local), &said.own);
        if let Some(remote) = &said.remote {
            canned = canned.whois(Subject::Socket(said.peer), remote);
        }
        let (api, server) = api_with(canned);
        self.serving = Some(server);
        Arc::new(api)
    }
}

#[tokio::test]
async fn the_local_api_backend_gives_admission_what_the_daemon_said() {
    table::run(&mut Daemon { serving: None }).await;
}

/// The lookup selects the local API only for a server that answers its one question with a
/// JSON object. The question is the status without peers, it is put once, and the connection
/// it was put on is closed when it is answered: what the lookup hands back opens its own.
#[tokio::test]
async fn the_lookups_question_takes_only_a_json_object_for_an_answer() {
    let rows: [(&str, Vec<u8>, bool); 6] = [
        ("an object", ok(GOOD), true),
        ("a list", ok(b"[1,2,3]"), false),
        ("a word", ok(b"\"Running\""), false),
        ("an object cut short", ok(b"{\"BackendState\":"), false),
        ("401", refusal(401, "Unauthorized"), false),
        ("500", refusal(500, "Internal Server Error"), false),
    ];
    for (name, reply, is_one) in rows {
        let server = StandIn::start(move |_| vec![Step::Send(reply.clone())]);
        let connector = server.connector(None);
        let verified = connector.connect().await.unwrap();
        assert_eq!(answers(verified, PATIENT).await, is_one, "{name}");
        let asked: Vec<String> = server
            .questions()
            .into_iter()
            .map(|question| question.target)
            .collect();
        assert_eq!(asked, ["/localapi/v0/status?peers=false"], "{name}");
        assert_eq!(connector.lines().open(), 0, "{name}");
    }
}

/// A lookup is made by commands that have no runtime and by a host from inside one, where a
/// second cannot be entered. Either way it is waited for on the thread that asked, and no
/// longer than its limit: a daemon that says nothing does not hold a host's thread, and
/// neither does a process start that the system holds, which runs on a blocking thread.
#[tokio::test]
async fn a_lookup_is_waited_for_from_inside_a_runtime_and_given_up_at_its_limit() {
    assert_eq!(at_lookup(LOOKUP_WAIT, async { 7 }), Some(7));
    let held_start = async {
        let start = tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_secs(6)));
        start.await.ok()
    };
    type Asking = std::pin::Pin<Box<dyn std::future::Future<Output = Option<()>> + Send>>;
    let silent: [Asking; 2] = [Box::pin(std::future::pending()), Box::pin(held_start)];
    for asking in silent {
        let asked = std::time::Instant::now();
        assert_eq!(at_lookup(LOOKUP_WAIT, asking), None);
        let waited = asked.elapsed();
        assert!((1..3).contains(&waited.as_secs()), "{waited:?}");
    }
}

#[test]
fn credentials_do_not_print_their_token() {
    let printed = format!("{:?}", Credentials::token("stand-in-token".to_owned()));
    assert_eq!(printed, "Credentials(..)");
}

const BUS: &str = "/localapi/v0/watch-ipn-bus";

fn is_bus(question: &Question) -> bool {
    question.target.starts_with(BUS)
}

/// The head of the reply that the notification bus is: a 200 that goes on.
fn bus_head() -> Vec<u8> {
    head("Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n")
}

/// One chunk of a reply that goes on.
fn chunk(bytes: &[u8]) -> Vec<u8> {
    [format!("{:x}\r\n", bytes.len()).as_bytes(), bytes, b"\r\n"].concat()
}

/// One notification as the daemon writes it: a JSON object and a line feed, in one chunk.
fn notification(json: &str) -> Step {
    Step::Send(chunk(format!("{json}\n").as_bytes()))
}

/// A server whose bus does `steps` on each subscription, counted from zero, and then stays
/// open and silent, and which answers every question.
fn bus_bench(steps: impl Fn(usize) -> Vec<Step> + Send + Sync + 'static) -> Bench {
    let subscriptions = AtomicUsize::new(0);
    bench(move |question| {
        if !is_bus(question) {
            return vec![Step::Send(ok(GOOD))];
        }
        let mut scripted = steps(subscriptions.fetch_add(1, Ordering::SeqCst));
        scripted.push(Step::Hold);
        scripted
    })
}

/// A notification of the kind the daemon sends first: every field that the daemon always
/// writes is there, as `null` where it has nothing to say.
const STATE: &str = r#"{"Version":"1.0","SessionID":"s","ErrMessage":null,"LoginFinished":null,"State":6,"Prefs":null,"Engine":null,"BrowseToURL":null,"DriveShares":null}"#;

/// One that carries only what cannot bear on an answer.
const QUIET: &str = r#"{"Version":"1.0","SessionID":"s","ErrMessage":null,"LoginFinished":null,"State":null,"Prefs":null,"Engine":{"RBytes":1,"WBytes":2},"BrowseToURL":null,"FilesWaiting":{},"IncomingFiles":[],"OutgoingFiles":[],"ClientVersion":{"RunningLatest":true},"DriveShares":null,"Health":{"Warnings":{}}}"#;

/// What the bus sends on one subscription, and whether that makes a tick.
fn bus_rows() -> Vec<(&'static str, Vec<Step>, bool)> {
    const MESSAGE: usize = 1024 * 1024;
    let send = |bytes: &[u8]| Step::Send(bytes.to_vec());
    let head = || Step::Send(bus_head());
    let one = |json: &str| vec![head(), notification(json)];
    // Something that cannot be read, and the state after it.
    let then_state = |unread: &str| vec![head(), notification(unread), notification(STATE)];
    // A notification of exactly `length` bytes before its line feed.
    let sized = |length: usize| format!("{{\"State\":\"{}\"}}", "x".repeat(length - 12));
    let in_two_chunks = [chunk(b"{\"Sta"), chunk(b"te\":6}\n")].concat();
    let both = chunk(format!("{QUIET}\n{STATE}\n").as_bytes());
    let lying_chunk = [b"3\r\n".as_slice(), STATE.as_bytes(), b"\n\r\n"].concat();
    let with_length = ok(format!("{STATE}\n").as_bytes());
    vec![
        ("the state", one(STATE), true),
        ("this node changed", one(r#"{"SelfChange":{"ID":1}}"#), true),
        (
            "another device changed",
            one(r#"{"PeersChanged":[{}]}"#),
            true,
        ),
        ("a patch", one(r#"{"PeerChangedPatch":[{}]}"#), true),
        (
            "another device removed",
            one(r#"{"PeersRemoved":[2]}"#),
            true,
        ),
        (
            "an older daemon's network map",
            one(r#"{"NetMap":{}}"#),
            true,
        ),
        (
            "a field this build does not know",
            one(r#"{"Later":0}"#),
            true,
        ),
        ("in two chunks", vec![head(), send(&in_two_chunks)], true),
        (
            "after a quiet one in its chunk",
            vec![head(), send(&both)],
            true,
        ),
        ("of the most it may hold", one(&sized(MESSAGE)), true),
        ("only what bears on no answer", one(QUIET), false),
        ("an empty notification", one("{}"), false),
        ("fields that are all null", one(r#"{"State":null}"#), false),
        ("one byte past the most", one(&sized(MESSAGE + 1)), false),
        // What cannot be read ends the connection: the state after it is not read either.
        ("no JSON object", then_state("[6]"), false),
        ("no JSON", then_state("State"), false),
        ("a notification cut short", then_state("{\"State\":"), false),
        ("an empty line", then_state(""), false),
        (
            "a chunk length that lies",
            vec![head(), send(&lying_chunk)],
            false,
        ),
        (
            "a refusal",
            vec![Step::Send(refusal(403, "Forbidden"))],
            false,
        ),
        (
            "a bad request",
            vec![Step::Send(refusal(400, "Bad Request"))],
            false,
        ),
        (
            "a reply that has a length",
            vec![Step::Send(with_length)],
            false,
        ),
        (
            "a head that is not HTTP",
            vec![send(b"{\"State\":6}\n\r\n\r\n")],
            false,
        ),
        ("nothing at all", vec![], false),
    ]
}

/// A notification makes a tick when it carries anything that could bear on what RDX asks
/// its Tailscale, a field this build does not know included. What only counts traffic or
/// reports on files, versions and health makes none, and neither does anything that is not
/// one whole notification within the limit: that is never taken for a change.
#[tokio::test]
async fn a_notification_ticks_unless_it_is_quiet_or_cannot_be_read() {
    let mut rows = tokio::task::JoinSet::new();
    for (name, steps, ticks) in bus_rows() {
        rows.spawn(async move {
            let steps = Mutex::new(Some(steps));
            // Only the first subscription is scripted. One that follows it says nothing.
            let bench = bus_bench(move |_| steps.lock().unwrap().take().unwrap_or_default());
            let mut changes = bench.api.changes();
            let wait = if ticks {
                PATIENT
            } else {
                Duration::from_millis(400)
            };
            let ticked = tokio::time::timeout(wait, changes.changed()).await.is_ok();
            assert_eq!(ticked, ticks, "{name}");
        });
    }
    while let Some(row) = rows.join_next().await {
        row.unwrap();
    }
}

/// The subscription is one request on a connection of its own, which carries the token
/// where the endpoint has one. Everyone who reads the backend's changes shares it, it ends
/// when the last of them is gone, and the next to ask starts another.
#[tokio::test]
async fn one_subscription_serves_every_reader_and_ends_with_the_last() {
    for (token, authorization) in [
        (None, ""),
        (Some("token"), "Authorization: Basic OnRva2Vu\r\n"),
    ] {
        let bench = bench_with(token, PATIENT, |_| {
            vec![Step::Send(bus_head()), notification(STATE), Step::Hold]
        });
        let (mut first, mut second) = (bench.api.changes(), bench.api.changes());
        let wait = Duration::from_secs(10);
        tokio::time::timeout(wait, first.changed()).await.unwrap();
        tokio::time::timeout(wait, second.changed()).await.unwrap();
        let asked = bench.server.questions();
        assert_eq!(asked.len(), 1);
        let expected = format!(
            "GET {BUS}?mask=307222 HTTP/1.1\r\nHost: local-tailscaled.sock\r\n{authorization}\r\n"
        );
        assert_eq!(String::from_utf8_lossy(&asked[0].bytes), expected);

        drop(first);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(bench.lines.open(), 1, "a reader is left");
        drop(second);
        let ended = tokio::time::timeout(wait, async {
            while bench.lines.open() > 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
        ended.await.expect("the subscription outlived its readers");

        let mut later = bench.api.changes();
        tokio::time::timeout(wait, later.changed()).await.unwrap();
        assert_eq!(bench.server.questions().len(), 2);
    }
}

/// A bus that ends is taken up again on a new connection, and what it then says first makes
/// a tick: what changed in between is not known.
#[tokio::test]
async fn a_bus_that_ends_is_taken_up_again_on_a_new_connection() {
    let bench = bus_bench(|subscription| match subscription {
        0 => vec![Step::Send(bus_head()), notification(STATE), Step::Close],
        _ => vec![Step::Send(bus_head()), notification(STATE)],
    });
    let mut changes = bench.api.changes();
    let wait = Duration::from_secs(10);
    tokio::time::timeout(wait, changes.changed()).await.unwrap();
    tokio::time::timeout(wait, changes.changed()).await.unwrap();
    assert_eq!(bench.lines.opened(), 2);
}

/// A connector with nothing to connect to, which counts how often it was asked.
struct Nowhere(Arc<AtomicUsize>);

impl Connector for Nowhere {
    type Stream = tokio::io::DuplexStream;

    fn connect(&self) -> Connecting<'_, Self::Stream> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(NoConnection) })
    }
}

/// A bus that cannot be had is asked for again ever more rarely, and its absence makes no
/// tick.
#[tokio::test(start_paused = true)]
async fn a_bus_that_cannot_be_had_is_asked_for_ever_more_rarely_and_never_ticks() {
    let asked = Arc::new(AtomicUsize::new(0));
    let api = ApiTailscale::new(Nowhere(Arc::clone(&asked)));
    let mut changes = api.changes();
    // Asked for at once, and then 1, 2, 4, 8, 16, 30 and 30 seconds after each failure.
    let ticked = tokio::time::timeout(Duration::from_secs(100), changes.changed()).await;
    assert!(ticked.is_err());
    assert_eq!(asked.load(Ordering::SeqCst), 8);
}

/// A host's watch over a session asks the daemon again when the bus says that something
/// changed, and goes by that answer: with the capability gone the session ends there, long
/// before the next timed look, and with the capability held it goes on. The notification
/// itself says nothing of the peer.
#[tokio::test]
async fn a_notification_makes_the_watch_ask_again_and_only_the_answer_ends_a_session() {
    use crate::{
        access::watch::{AccessWatch, Recheck, Revoked},
        tailscale::{Authority, VerifiedConnection},
    };
    const STATUS: &str = r#"{"BackendState":"Running","Self":{"ID":"host-fixture","UserID":7,"TailscaleIPs":["192.0.2.1"]}}"#;
    let whois = |id: &str, ip: &str, holds: bool| {
        let cap_map = if holds {
            r#"{"getrdx.io/cap/rdx":[]}"#
        } else {
            "null"
        };
        format!(
            r#"{{"Node":{{"StableID":"{id}","User":7,"Addresses":["{ip}/32"],"MachineAuthorized":true}},"UserProfile":{{"ID":7}},"CapMap":{cap_map}}}"#
        )
    };
    for is_removed in [true, false] {
        let holds = Arc::new(AtomicBool::new(true));
        let granted = holds.clone();
        let server = StandIn::start(move |question| {
            let body = match question.target.as_str() {
                bus if bus.starts_with(BUS) => {
                    let said = [Step::Hold, notification(STATE), Step::Hold];
                    return [Step::Send(bus_head())].into_iter().chain(said).collect();
                }
                "/localapi/v0/status?peers=false" => STATUS.to_owned(),
                "/localapi/v0/whois?proto=tcp&addr=192.0.2.1" => {
                    whois("host-fixture", "192.0.2.1", false)
                }
                _ => whois(
                    "client-fixture",
                    "192.0.2.2",
                    granted.load(Ordering::SeqCst),
                ),
            };
            vec![Step::Send(ok(body.as_bytes()))]
        });
        let authority = Authority::asking(Arc::new(ApiTailscale::new(server.connector(None))));
        let admitted = VerifiedConnection {
            local_node: "host-fixture".to_owned(),
            remote_node: "client-fixture".to_owned(),
        };
        let local = "192.0.2.1:47600".parse().unwrap();
        let peer = "192.0.2.2:49152".parse().unwrap();
        let recheck = Recheck::new(authority, local, peer, admitted);
        let mut watch = tokio::spawn(AccessWatch::new(recheck).revoked());
        // The watch has subscribed, and nothing was asked about the peer yet.
        server.asked(1).await;
        holds.store(!is_removed, Ordering::SeqCst);
        server.release(1);
        // The extra look's three questions, far sooner than the first timed look.
        server.served(3).await;
        let ended = tokio::time::timeout(Duration::from_millis(500), &mut watch).await;
        if is_removed {
            assert_eq!(ended.unwrap().unwrap(), Revoked::NotGranted);
        } else {
            assert!(
                ended.is_err(),
                "a notification ended a session that may stay"
            );
            watch.abort();
        }
    }
}

#[test]
fn watch_bus_mask_excludes_obsolete_bits_and_includes_required_flags() {
    let mask = super::bus::MASK;
    assert_eq!(mask, 307_222);
    assert_eq!(mask & (1 << 3), 0);
    assert_eq!(mask & (1 << 8), 0);
    for bit in [1, 2, 4, 12, 13, 15, 18] {
        assert_ne!(mask & (1 << bit), 0, "missing bit {bit}");
    }
}

#[tokio::test(start_paused = true)]
async fn idle_watch_bus_does_not_disconnect_spuriously_and_reconnects_on_daemon_restart() {
    use tokio::io::AsyncWriteExt;

    let attempts = Arc::new(AtomicUsize::new(0));
    let first_close = Arc::new(tokio::sync::Notify::new());

    struct Restarting {
        attempts: Arc<AtomicUsize>,
        first_close: Arc<tokio::sync::Notify>,
    }

    impl Connector for Restarting {
        type Stream = tokio::io::DuplexStream;

        fn connect(&self) -> Connecting<'_, Self::Stream> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
            let close_signal = Arc::clone(&self.first_close);
            let (client, mut server) = tokio::io::duplex(4096);
            tokio::spawn(async move {
                if read_request(&mut server).await.is_none() {
                    return;
                }
                let _ = server.write_all(&bus_head()).await;
                let _ = server
                    .write_all(&chunk(format!("{STATE}\n").as_bytes()))
                    .await;
                if attempt == 0 {
                    close_signal.notified().await;
                    let _ = server.shutdown().await;
                } else {
                    std::future::pending::<()>().await;
                }
            });
            Box::pin(async { Ok(Connected::new(client)) })
        }
    }

    let api = ApiTailscale::new(Restarting {
        attempts: Arc::clone(&attempts),
        first_close: Arc::clone(&first_close),
    });
    let mut changes = api.changes();
    changes.changed().await;
    assert_eq!(attempts.load(Ordering::SeqCst), 1);

    let idle_wait = tokio::time::timeout(Duration::from_secs(3600), changes.changed()).await;
    assert!(idle_wait.is_err());
    assert_eq!(attempts.load(Ordering::SeqCst), 1);

    first_close.notify_one();
    tokio::time::timeout(Duration::from_secs(10), changes.changed())
        .await
        .unwrap();
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn prefs_endpoint_decodes_tolerantly_and_redacts_debug() {
    use crate::tailscale::local::LocalPrefs;

    let body = br#"{"ShieldsUp":true,"RouteAll":true,"ExitNodeID":"exit-1","ExitNodeIP":"192.0.2.99","CorpDNS":true,"UnknownFutureField":[1,2,3]}"#;
    let bench = bench(move |_| vec![Step::Send(ok(body))]);
    let prefs = bench.api.prefs().await.unwrap();
    assert_eq!(
        prefs,
        LocalPrefs {
            shields_up: true,
            route_all: true,
            exit_node_id: Some("exit-1".to_owned()),
            exit_node_ip: Some("192.0.2.99".to_owned()),
            corp_dns: true,
        }
    );
    let questions = bench.server.questions();
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].target, "/localapi/v0/prefs");
    assert!(questions[0]
        .bytes
        .starts_with(b"GET /localapi/v0/prefs HTTP/1.1\r\n"));

    let debug = format!("{prefs:?}");
    assert!(!debug.contains("192.0.2.99"));
    assert!(!debug.contains("exit-1"));

    let empty =
        LocalPrefs::parse(br#"{"ExitNodeID":"","ExitNodeIP":null,"ShieldsUp":null}"#).unwrap();
    assert_eq!(empty, LocalPrefs::default());
    assert_eq!(LocalPrefs::parse(b"[]"), Err(NoAnswer::DaemonUnavailable));
}

#[tokio::test]
async fn ping_endpoint_uses_post_and_decodes_reports_tolerantly() {
    use crate::tailscale::local::PingReport;
    use std::net::IpAddr;

    let reply = br#"{"Endpoint":"192.0.2.10:41641","PeerRelay":"","DERPRegionID":0,"DERPRegionCode":"","LatencySeconds":0.0125,"Err":""}"#;
    let bench = bench(move |_| vec![Step::Send(ok(reply))]);
    let ip4: IpAddr = "192.0.2.10".parse().unwrap();
    let report = bench.api.ping(ip4).await.unwrap();
    assert_eq!(report.endpoint.as_deref(), Some("192.0.2.10:41641"));
    assert_eq!(report.peer_relay, None);
    assert_eq!(report.derp_region_id, None);
    assert_eq!(report.derp_region_code, None);
    assert_eq!(report.latency_ms, Some(12.5));
    assert_eq!(report.err, None);

    let ip6: IpAddr = "2001:db8::5".parse().unwrap();
    let _ = bench.api.ping(ip6).await.unwrap();
    let questions = bench.server.questions();
    assert_eq!(
        String::from_utf8_lossy(&questions[0].bytes),
        "POST /localapi/v0/ping?ip=192.0.2.10&type=disco HTTP/1.1\r\nHost: local-tailscaled.sock\r\nContent-Length: 0\r\n\r\n"
    );
    assert_eq!(
        String::from_utf8_lossy(&questions[1].bytes),
        "POST /localapi/v0/ping?ip=2001%3Adb8%3A%3A5&type=disco HTTP/1.1\r\nHost: local-tailscaled.sock\r\nContent-Length: 0\r\n\r\n"
    );

    let debug = format!("{report:?}");
    assert!(!debug.contains("192.0.2.10"));

    let derp = PingReport::parse(
        br#"{"PeerRelay":"192.0.2.11:40000:7","DERPRegionID":4,"DERPRegionCode":"fra","LatencySeconds":0.045,"Err":""}"#,
    )
    .unwrap();
    assert_eq!(derp.peer_relay.as_deref(), Some("192.0.2.11:40000:7"));
    assert_eq!(derp.derp_region_id, Some(4));
    assert_eq!(derp.derp_region_code.as_deref(), Some("fra"));
    assert_eq!(derp.latency_ms, Some(45.0));

    let failed = PingReport::parse(br#"{"Err":"timeout","LatencySeconds":0.0}"#).unwrap();
    assert_eq!(failed.err.as_deref(), Some("timeout"));
    assert_eq!(failed.latency_ms, None);
    assert!(!format!("{failed:?}").contains("timeout"));
    assert_eq!(PingReport::parse(b"[]"), Err(NoAnswer::DaemonUnavailable));
}

#[tokio::test]
async fn peer_path_by_id_uses_endpoint_directly_and_falls_back_to_status_on_404() {
    use crate::{
        tailscale::local::{PeerPath, RelayRegion, Route},
        NodeId,
    };

    let node = NodeId::try_from("peer-42".to_owned()).unwrap();
    let direct_bench = bench(|question| {
        if question.target == "/localapi/v0/peer-by-id?id=peer-42" {
            vec![Step::Send(ok(
                br#"{"ID":"peer-42","Online":true,"Active":true,"CurAddr":"192.0.2.7:41641"}"#,
            ))]
        } else {
            vec![Step::Send(refusal(500, "unexpected"))]
        }
    });
    let found = direct_bench.api.peer_path_by_id(&node).await.unwrap();
    assert_eq!(
        found,
        Some(PeerPath {
            route: Route::Direct,
            last_handshake: None,
            online: true,
        })
    );
    assert_eq!(direct_bench.server.questions().len(), 1);

    let fallback_bench = bench(|question| match question.target.as_str() {
        "/localapi/v0/peer-by-id?id=peer-42" => vec![Step::Send(refusal(404, "Not Found"))],
        "/localapi/v0/status" => vec![Step::Send(ok(
            br#"{"Peer":{"k":{"ID":"peer-42","Online":true,"Active":true,"Relay":"fra"}}}"#,
        ))],
        _ => vec![Step::Send(refusal(500, "unexpected"))],
    });
    let found = fallback_bench.api.peer_path_by_id(&node).await.unwrap();
    assert_eq!(
        found,
        Some(PeerPath {
            route: Route::Relayed {
                region: RelayRegion::new("fra"),
            },
            last_handshake: None,
            online: true,
        })
    );
    let targets: Vec<String> = fallback_bench
        .server
        .questions()
        .into_iter()
        .map(|q| q.target)
        .collect();
    assert_eq!(
        targets,
        ["/localapi/v0/peer-by-id?id=peer-42", "/localapi/v0/status"]
    );
}

#[tokio::test]
async fn probe_answers_distinguishes_401_from_other_failures() {
    use super::{probe_answers, ProbeReply};

    for (reply, expected) in [
        (ok(GOOD), ProbeReply::Answered),
        (refusal(401, "Unauthorized"), ProbeReply::Unauthorized),
        (
            refusal(500, "Internal Server Error"),
            ProbeReply::Unavailable,
        ),
        (ok(b"[]"), ProbeReply::Unavailable),
    ] {
        let server = StandIn::start(move |_| vec![Step::Send(reply.clone())]);
        let connector = server.connector(None);
        let verified = connector.connect().await.unwrap();
        assert_eq!(probe_answers(verified, PATIENT).await, expected);
    }
}
