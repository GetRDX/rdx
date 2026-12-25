//! A guest-link host that reports its links to billing's `guest-links`, as the owner who asked
//! for a link over a control connection and a `guest-links` on 127.0.0.1 meet it.

#![cfg(unix)]

mod fake_http;

use std::{
    collections::HashSet,
    net::SocketAddr,
    os::unix::net::UnixStream,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Condvar, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime},
};

use ed25519_dalek::SigningKey;
use fake_http::{json, Answer, FakeHttp, Seen};
use rdx_control::guest::{
    GuestBillingRefusal, GuestLine, GuestLinkClient, GuestLinkClose, GuestLinkRequest, GuestOpen,
    GuestOpenRefusal, GuestReport,
};
use rdx_guest::{LinkId, Now, Picture, Pointer};
use rdx_guest_link::{
    bundle, control::GuestHost, sign, Clock, DesktopFault, ServiceConfig, SharedDesktop, Splice,
    UsageKey,
};
use serde_json::{json as body, Value};

const WAIT: Duration = Duration::from_secs(10);
const SEED: [u8; 32] = [0x44; 32];
const PAGE: &str = "http://127.0.0.1:9";

/// A screen with no picture: no guest comes in these tests.
struct Blank;

impl SharedDesktop for Blank {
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
}

/// A clock the test moves by hand, both halves together.
#[derive(Clone)]
struct Manual {
    start: Now,
    offset_ms: Arc<AtomicU64>,
}

impl Manual {
    fn new() -> Self {
        Self {
            start: Now {
                mono: Instant::now(),
                wall: SystemTime::now(),
            },
            offset_ms: Arc::default(),
        }
    }

    fn advance(&self, by: Duration) {
        let ms = u64::try_from(by.as_millis()).expect("a test step");
        self.offset_ms.fetch_add(ms, Ordering::SeqCst);
    }

    fn clock(&self) -> Clock {
        let manual = self.clone();
        Arc::new(move || {
            let offset = Duration::from_millis(manual.offset_ms.load(Ordering::SeqCst));
            Now {
                mono: manual.start.mono + offset,
                wall: manual.start.wall + offset,
            }
        })
    }
}

/// The splice on this computer, on a runtime of its own until it is dropped.
struct LocalSplice {
    address: SocketAddr,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl LocalSplice {
    fn start() -> Self {
        let (ready, bound) = mpsc::channel();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(async move {
                let loopback = SocketAddr::from(([127, 0, 0, 1], 0));
                let splice = Splice::bind(loopback, None).await.expect("bind");
                ready.send(splice.local_addr()).expect("the test waits");
                let _ = stopped.await;
            });
        });
        Self {
            address: bound.recv().expect("the splice is bound"),
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}

impl Drop for LocalSplice {
    fn drop(&mut self) {
        let _ = self.stop.take().map(|stop| stop.send(()));
        let _ = self.thread.take().map(JoinHandle::join);
    }
}

fn key() -> SigningKey {
    SigningKey::from_bytes(&[0x11; 32])
}

/// A guest-link host on `clock` with a blank screen, as a host serves its control connections.
fn host(clock: Clock) -> GuestHost {
    let start: rdx_guest_link::control::Start = Box::new(move || {
        let config = ServiceConfig {
            plan_key: key().verifying_key(),
            clock: Arc::clone(&clock),
            owner_session: Arc::new(|| false),
            host_name: "studio".into(),
        };
        Ok((config, Box::new(Blank) as Box<dyn SharedDesktop>))
    });
    GuestHost::start(start, Box::new(|_| {})).expect("start")
}

/// A plan of the tests' key, without a usage key.
fn bare_plan() -> Vec<u8> {
    let end = SystemTime::now() + Duration::from_secs(7200);
    sign(end, &[7; 16], &key()).expect("sign")
}

/// Asks `host` for one link through `splice`, reported to `billing`.
fn ask(host: &GuestHost, splice: &LocalSplice, billing: &str) -> GuestLinkClient {
    ask_with(host, splice, billing, &bundle(&bare_plan(), &SEED))
}

/// Asks `host` for one link of `plan` through `splice`, reported to `billing`.
fn ask_with(host: &GuestHost, splice: &LocalSplice, billing: &str, plan: &[u8]) -> GuestLinkClient {
    let splice = format!("ws://{}", splice.address);
    let open = GuestOpen {
        splice: &splice,
        page: PAGE,
        plan,
        seconds: 3600,
        input: false,
        audio: false,
        mic: false,
        billing: Some(billing),
    };
    let (asker, served) = UnixStream::pair().expect("pair");
    let client = GuestLinkClient::open(asker, &open).expect("ask");
    (host.deliverer())(GuestLinkRequest::read(served).expect("a request"));
    client
}

/// The host's next word, which must come within the wait.
fn next(client: &mut GuestLinkClient) -> GuestLine {
    client
        .next(WAIT)
        .expect("the host")
        .expect("a word in time")
}

/// Reads the link's reports until `wanted`, and returns every report before it.
fn until(client: &mut GuestLinkClient, wanted: GuestReport) -> Vec<GuestReport> {
    let mut before = Vec::new();
    loop {
        match next(client) {
            GuestLine::Report { report, .. } if report == wanted => return before,
            GuestLine::Report { report, .. } => before.push(report),
            GuestLine::Ready { .. } | GuestLine::Unregistered => {
                panic!("the link was shown before {wanted:?}")
            }
            GuestLine::Refused(refusal) => panic!("refused: {refusal:?}"),
        }
    }
}

/// The link's last report, and whether its address was ever sent.
fn close_of(client: &mut GuestLinkClient) -> (GuestLinkClose, bool) {
    let mut is_shown = false;
    loop {
        match next(client) {
            GuestLine::Report {
                report: GuestReport::Closed { close },
                ..
            } => return (close, is_shown),
            GuestLine::Ready { .. } | GuestLine::Unregistered => is_shown = true,
            GuestLine::Report { .. } => {}
            GuestLine::Refused(refusal) => panic!("refused: {refusal:?}"),
        }
    }
}

/// The next request billing was sent with `op`, passing over any other.
fn next_op(billing: &FakeHttp, op: &str) -> Seen {
    let until = Instant::now() + WAIT;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        let seen = billing
            .next(left)
            .unwrap_or_else(|| panic!("no {op} in time"));
        if seen.body["op"] == op {
            return seen;
        }
    }
}

/// Reads until billing registered the link and its address came.
fn shown(client: &mut GuestLinkClient) {
    until(client, GuestReport::Registered);
    loop {
        match next(client) {
            GuestLine::Ready { .. } => return,
            GuestLine::Report { .. } => {}
            GuestLine::Unregistered => panic!("an address before billing registered the link"),
            GuestLine::Refused(refusal) => panic!("refused: {refusal:?}"),
        }
    }
}

fn link_of(seen: &Seen) -> LinkId {
    let text = seen.body["link"].as_str().expect("a link");
    LinkId::parse(text.as_bytes()).expect("a link id")
}

fn ticket_of(link: LinkId) -> String {
    UsageKey::from_seed(&SEED).ticket(link).as_str().to_owned()
}

/// Holds `created` answers until opened.
#[derive(Clone, Default)]
struct Gate(Arc<(Mutex<bool>, Condvar)>);

impl Gate {
    fn open(&self) {
        *self.0 .0.lock().unwrap() = true;
        self.0 .1.notify_all();
    }

    fn pass(&self) {
        let (open, changed) = &*self.0;
        let mut open = open.lock().unwrap();
        while !*open {
            open = changed.wait(open).unwrap();
        }
    }
}

/// A billed link is reported `created` by its ticket, with its end, control and host name and
/// nothing of its plan, and its address goes out only once billing answered: not when the
/// link reaches the splice. Turned off, it is reported `ended`.
#[test]
fn a_billed_link_is_shown_only_after_billing_registered_it() {
    let gate = Gate::default();
    let held = gate.clone();
    let answer: Answer = Arc::new(move |request: &Value| {
        if request["op"] == "created" {
            held.pass();
            json(200, body!({ "result": "created" }))
        } else {
            json(200, body!({ "result": "ended" }))
        }
    });
    let billing = FakeHttp::start(answer);
    let splice = LocalSplice::start();
    let host = host(Manual::new().clock());
    let mut client = ask(&host, &splice, &billing.url());
    let created = billing.next(WAIT).expect("the link was reported");
    until(&mut client, GuestReport::Waiting);
    assert!(
        client
            .next(Duration::from_millis(300))
            .expect("the host")
            .is_none(),
        "a word before billing answered"
    );

    let link = link_of(&created);
    let report = created.body.as_object().expect("an object");
    let keys: HashSet<&str> = report.keys().map(String::as_str).collect();
    let expected = ["op", "link", "ticket", "expires_at", "control", "host_name"];
    assert_eq!(keys, expected.into_iter().collect());
    assert_eq!(created.body["op"], "created");
    assert_eq!(created.body["ticket"], ticket_of(link));
    assert_eq!(created.body["control"], "view");
    assert_eq!(created.body["host_name"], "studio");
    let expires = created.body["expires_at"].as_str().expect("an end");
    assert_eq!(expires.len(), "2026-10-21T12:00:00Z".len(), "{expires}");
    assert!(expires.ends_with('Z'), "{expires}");
    assert_eq!(created.authorization, None);

    gate.open();
    assert!(matches!(
        next(&mut client),
        GuestLine::Report {
            report: GuestReport::Registered,
            ..
        }
    ));
    let GuestLine::Ready { url, .. } = next(&mut client) else {
        panic!("the link after it was registered");
    };
    assert!(url.contains(&format!("/g/{}#", link.text())));
    client.turn_off().expect("turn off");
    assert_eq!(close_of(&mut client).0, GuestLinkClose::TurnedOff);
    let ended = next_op(&billing, "ended");
    assert_eq!(
        ended.body,
        body!({ "op": "ended", "link": link.text(), "ticket": ticket_of(link) })
    );
    host.join();
}

/// A link billing will not register is turned off and never shown, whatever the reason, and
/// billing is not asked again of it: neither a second `created` nor an `ended`.
#[test]
fn a_link_billing_will_not_register_is_turned_off_unshown_and_not_reported_again() {
    let cases = [
        (
            409,
            body!({ "error": "forbidden" }),
            GuestBillingRefusal::Forbidden,
        ),
        (
            409,
            body!({ "error": "conflict" }),
            GuestBillingRefusal::Conflict,
        ),
        (
            400,
            body!({ "error": "bad_end" }),
            GuestBillingRefusal::BadEnd,
        ),
        (410, body!({ "error": "ended" }), GuestBillingRefusal::Ended),
        (
            404,
            body!({ "error": "unknown_issue" }),
            GuestBillingRefusal::UnknownIssue,
        ),
        (
            500,
            body!({ "error": "unavailable" }),
            GuestBillingRefusal::Unavailable,
        ),
        (
            200,
            body!({ "result": "maybe" }),
            GuestBillingRefusal::Unavailable,
        ),
    ];
    let splice = LocalSplice::start();
    let host = host(Manual::new().clock());
    for (status, answer, refusal) in cases {
        let reply = answer.clone();
        let billing = FakeHttp::start(Arc::new(move |_: &Value| json(status, reply.clone())));
        let mut client = ask(&host, &splice, &billing.url());
        let (close, is_shown) = close_of(&mut client);
        assert_eq!(close, GuestLinkClose::BillingRefused(refusal), "{answer}");
        assert!(!is_shown, "{answer}");
        let created = billing.next(WAIT).expect("the link was reported");
        assert_eq!(created.body["op"], "created");
        assert!(
            billing.next(Duration::from_millis(300)).is_none(),
            "{answer}"
        );
    }
    host.join();
}

/// Every half minute the host asks billing which of the links it holds were revoked, by their
/// tickets and only those; a revoked one is turned off, and the next ask leaves it out. An ask
/// that fails changes nothing and is said once until one is answered.
#[test]
fn a_revoked_link_is_turned_off_and_billing_is_asked_only_of_the_links_held() {
    let revoked = Arc::new(Mutex::new(Vec::<String>::new()));
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (answer_revoked, answer_failing) = (Arc::clone(&revoked), Arc::clone(&failing));
    let answer: Answer = Arc::new(move |request: &Value| match request["op"].as_str() {
        Some("created") => json(200, body!({ "result": "created" })),
        Some("revoked") if answer_failing.load(Ordering::SeqCst) => {
            json(500, body!({ "error": "unavailable" }))
        }
        Some("revoked") => json(200, body!({ "revoked": *answer_revoked.lock().unwrap() })),
        _ => json(200, body!({ "result": "ended" })),
    });
    let billing = FakeHttp::start(answer);
    let splice = LocalSplice::start();
    let manual = Manual::new();
    let host = host(manual.clock());
    let mut first = ask(&host, &splice, &billing.url());
    shown(&mut first);
    let mut second = ask(&host, &splice, &billing.url());
    shown(&mut second);
    let links: Vec<LinkId> = billing.drain().iter().map(link_of).collect();
    let [one, two] = links[..] else {
        panic!("two links reported: {links:?}");
    };
    // A link billing did not ask about is not this host's to turn off.
    *revoked.lock().unwrap() = vec![one.text(), "A4DQOBYHA4DQOBYHA4DQOBYHA4".into()];

    manual.advance(Duration::from_secs(31));
    let asked = next_op(&billing, "revoked");
    let entry = |link: LinkId| body!({ "link": link.text(), "ticket": ticket_of(link) });
    let mut held: Vec<Value> = asked.body["links"].as_array().expect("links").clone();
    held.sort_by_key(|entry| entry["link"].as_str().unwrap_or_default().to_owned());
    let mut expected = vec![entry(one), entry(two)];
    expected.sort_by_key(|entry| entry["link"].as_str().unwrap_or_default().to_owned());
    assert_eq!(asked.body["op"], "revoked");
    assert_eq!(held, expected);
    let (close, _) = close_of(&mut first);
    assert_eq!(close, GuestLinkClose::Revoked);

    failing.store(true, Ordering::SeqCst);
    manual.advance(Duration::from_secs(31));
    let asked = next_op(&billing, "revoked");
    assert_eq!(asked.body["links"], body!([entry(two)]));
    // A link registered while the asks fail is told of them too, once.
    let mut third = ask(&host, &splice, &billing.url());
    shown(&mut third);
    let three = link_of(&next_op(&billing, "created"));
    let mut both = vec![entry(two), entry(three)];
    both.sort_by_key(|entry| entry["link"].as_str().unwrap_or_default().to_owned());
    for _ in 0..2 {
        manual.advance(Duration::from_secs(31));
        let asked = next_op(&billing, "revoked");
        let mut held: Vec<Value> = asked.body["links"].as_array().expect("links").clone();
        held.sort_by_key(|entry| entry["link"].as_str().unwrap_or_default().to_owned());
        assert_eq!(held, both);
    }
    // A further ask is made only once the last one's failure was dealt with.
    manual.advance(Duration::from_secs(31));
    next_op(&billing, "revoked");
    for client in [&mut second, &mut third] {
        client.turn_off().expect("turn off");
        let said = said_until_closed(client, GuestLinkClose::TurnedOff);
        let unreachable = said
            .iter()
            .filter(|report| **report == GuestReport::BillingUnreachable)
            .count();
        assert_eq!(unreachable, 1, "{said:?}");
    }
    // The revoked link was not reported ended: billing already holds it.
    let ended: HashSet<LinkId> = (0..2)
        .map(|_| link_of(&next_op(&billing, "ended")))
        .collect();
    assert_eq!(ended, HashSet::from([two, three]));
    host.join();
}

/// Every report of a link until its close, which must be `close`.
fn said_until_closed(client: &mut GuestLinkClient, close: GuestLinkClose) -> Vec<GuestReport> {
    let mut said = Vec::new();
    loop {
        match next(client) {
            GuestLine::Report {
                report: GuestReport::Closed { close: closed },
                ..
            } => {
                assert_eq!(closed, close);
                return said;
            }
            GuestLine::Report { report, .. } => said.push(report),
            GuestLine::Ready { .. } | GuestLine::Unregistered => {
                panic!("the link was shown again")
            }
            GuestLine::Refused(refusal) => panic!("refused: {refusal:?}"),
        }
    }
}

/// Billing is asked of a link only with a ticket: a bare plan has no usage key to sign one
/// with, so asking for billing with it is refused before anything is minted or reported.
#[test]
fn a_bare_plan_is_refused_for_billing_before_anything_is_reported() {
    let billing = FakeHttp::start(Arc::new(|_: &Value| {
        json(200, body!({ "result": "created" }))
    }));
    let splice = LocalSplice::start();
    let host = host(Manual::new().clock());
    let mut client = ask_with(&host, &splice, &billing.url(), &bare_plan());
    assert!(matches!(
        next(&mut client),
        GuestLine::Refused(GuestOpenRefusal::NoUsageKey)
    ));
    assert!(billing.next(Duration::from_millis(300)).is_none());
    host.join();
}

/// While billing is slow, a mint is refused once 64 links wait to be registered, and every
/// link turned off meanwhile is still reported ended once billing registered it: no `ended` is
/// lost to a full queue, so the host asks billing afterwards only of the link it still holds.
#[test]
fn a_mint_past_64_waiting_is_refused_and_every_link_turned_off_is_reported_ended() {
    let gate = Gate::default();
    let held = gate.clone();
    let answer: Answer = Arc::new(move |request: &Value| match request["op"].as_str() {
        Some("created") => {
            held.pass();
            json(200, body!({ "result": "created" }))
        }
        Some("revoked") => json(200, body!({ "revoked": [] })),
        _ => json(200, body!({ "result": "ended" })),
    });
    let billing = FakeHttp::start(answer);
    let splice = LocalSplice::start();
    let manual = Manual::new();
    let host = host(manual.clock());
    let mut churned = HashSet::new();
    // The first is taken up by the reporter, which then waits for billing; 64 more wait.
    for index in 0..65 {
        let mut client = ask(&host, &splice, &billing.url());
        if index == 0 {
            churned.insert(link_of(&next_op(&billing, "created")));
        }
        client.turn_off().expect("turn off");
        assert_eq!(close_of(&mut client), (GuestLinkClose::TurnedOff, false));
    }
    let mut refused = ask(&host, &splice, &billing.url());
    assert!(matches!(
        next(&mut refused),
        GuestLine::Refused(GuestOpenRefusal::BillingUnavailable)
    ));
    gate.open();
    let mut ended = HashSet::new();
    while ended.len() < 65 {
        let seen = billing.next(WAIT).expect("every link reported");
        match seen.body["op"].as_str() {
            Some("created") => churned.insert(link_of(&seen)),
            Some("ended") => ended.insert(link_of(&seen)),
            _ => false,
        };
    }
    assert_eq!(churned.len(), 65);
    assert_eq!(ended, churned);

    let mut live = ask(&host, &splice, &billing.url());
    shown(&mut live);
    let link = link_of(&next_op(&billing, "created"));
    manual.advance(Duration::from_secs(31));
    let asked = next_op(&billing, "revoked");
    assert_eq!(
        asked.body["links"],
        body!([{ "link": link.text(), "ticket": ticket_of(link) }])
    );
    host.join();
}
