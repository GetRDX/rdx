//! The runner's rules at the boundary its jobs cross: a stand-in for the bridge's client whose
//! every ask the test answers by hand, whose pairing codes record how they were told and let go
//! of, and whose watch records its stop. Everything the jobs told is fed back to the pages as
//! the window's task would, with the clock given; what was asked is read once every job's
//! thread has ended.

use super::pages::{Acted, Effects, Pages};
use super::work::{Bridge, Guest, Heard, Offer, Stop, Watch, finders};
use crate::faults::Faults;
use rdx_app_chrome::hub::{
    Act, Block, FOLLOW_EVERY_MS, Field, HostArm, LinkView, Page, Reading, RestartView,
};
use rdx_control::app_bridge::{
    AccountPlan, AccountState, Answer, Fault, FeatureAccess, GuestEvent, GuestLinks, HostStart,
    HostState, PairingCode, PlanTier, PremiumFeature, QuickStatus, Request, RunningHost,
    SettingState, SignInStartup, Status, TailscaleState,
};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

/// How long a test waits for a job's thread before it fails, rather than hangs.
const LIMIT: Duration = Duration::from_secs(10);

const FOLLOW: u64 = FOLLOW_EVERY_MS as u64;

/// The stand-in's offer for this "code" is the host's refusal, with no code in it.
const REFUSED: &str = "(refused)";

/// An ask the stand-in handed to the test, which answers it.
struct Asked {
    request: Request,
    reply: mpsc::Sender<Result<Answer, Fault>>,
}

impl Asked {
    fn answer(self, answer: Result<Answer, Fault>) {
        self.reply
            .send(answer)
            .expect("the ask waits for its answer");
    }
}

/// How one pairing code's offer went.
struct OfferSeen {
    code: String,
    shown: AtomicUsize,
    /// The thread that let go of it unshown.
    dropped_on: Mutex<Option<ThreadId>>,
}

#[derive(Default)]
struct Seen {
    asked: Mutex<Vec<Request>>,
    offers: Mutex<Vec<Arc<OfferSeen>>>,
    watches: AtomicUsize,
    stops: AtomicUsize,
    /// What the test tells the guest link it made, and how often that link's stop was used.
    guest_events: Mutex<Option<mpsc::Sender<GuestEvent>>>,
    guest_stops: AtomicUsize,
}

impl Seen {
    fn asked(&self) -> Vec<Request> {
        self.asked.lock().unwrap().clone()
    }

    fn offer(&self, code: &str) -> Arc<OfferSeen> {
        let offers = self.offers.lock().unwrap();
        let found = offers.iter().find(|offer| offer.code == code);
        Arc::clone(found.expect("the code was offered"))
    }
}

#[derive(Clone)]
struct StandIn {
    asks: mpsc::Sender<Asked>,
    codes: Arc<Mutex<VecDeque<&'static str>>>,
    seen: Arc<Seen>,
    ending: Arc<Ended>,
}

struct StandInOffer {
    answer: Answer,
    seen: Arc<OfferSeen>,
    is_shown: bool,
    _ending: Arc<Ended>,
}

struct StandInWatch {
    stopped: mpsc::Receiver<()>,
    stop: Option<mpsc::Sender<()>>,
    seen: Arc<Seen>,
}

struct StandInStop {
    stop: mpsc::Sender<()>,
    seen: Arc<Seen>,
}

/// A guest link whose events the test sends, ending once its stop is used, as the bridge's
/// says the link is off once its input closes.
struct StandInGuest {
    events: mpsc::Receiver<GuestEvent>,
    stop: Option<StandInGuestStop>,
    is_over: bool,
}

struct StandInGuestStop {
    events: mpsc::Sender<GuestEvent>,
    seen: Arc<Seen>,
}

impl Bridge for StandIn {
    type Offer = StandInOffer;
    type Watch = StandInWatch;
    type Guest = StandInGuest;

    fn ask(&self, request: &Request) -> Result<Answer, Fault> {
        self.seen.asked.lock().unwrap().push(request.clone());
        let (reply, answered) = mpsc::channel();
        let asked = Asked {
            request: request.clone(),
            reply,
        };
        if self.asks.send(asked).is_err() {
            return Err(Fault::Failed);
        }
        // A test that ended without answering lets go of the ask.
        answered.recv().unwrap_or(Err(Fault::Failed))
    }

    fn ask_within(&self, request: &Request, _limit: Duration) -> Result<Answer, Fault> {
        self.ask(request)
    }

    fn pairing_code(&self) -> Result<StandInOffer, Fault> {
        let code = self
            .codes
            .lock()
            .unwrap()
            .pop_front()
            .expect("a code to give");
        let seen = Arc::new(OfferSeen {
            code: code.to_owned(),
            shown: AtomicUsize::new(0),
            dropped_on: Mutex::new(None),
        });
        self.seen.offers.lock().unwrap().push(Arc::clone(&seen));
        let answer = if code == REFUSED {
            Answer::Refused {
                sentence: "No host is running on this computer.".to_owned(),
            }
        } else {
            Answer::PairingCode(PairingCode {
                code: code.to_owned(),
                expires_in_secs: 300,
                invitation: None,
                lines: Vec::new(),
            })
        };
        Ok(StandInOffer {
            answer,
            seen,
            is_shown: false,
            _ending: Arc::clone(&self.ending),
        })
    }

    fn watch(&self, _sign_in_startup: SignInStartup) -> Result<StandInWatch, Fault> {
        self.seen.watches.fetch_add(1, Ordering::SeqCst);
        let (stop, stopped) = mpsc::channel();
        Ok(StandInWatch {
            stopped,
            stop: Some(stop),
            seen: Arc::clone(&self.seen),
        })
    }

    fn guest(
        &self,
        _seconds: Option<u64>,
        _input: bool,
        _audio: bool,
        _mic: bool,
    ) -> Result<StandInGuest, Fault> {
        let (told, events) = mpsc::channel();
        *self.seen.guest_events.lock().unwrap() = Some(told.clone());
        Ok(StandInGuest {
            events,
            stop: Some(StandInGuestStop {
                events: told,
                seen: Arc::clone(&self.seen),
            }),
            is_over: false,
        })
    }
}

impl Guest for StandInGuest {
    type Stop = StandInGuestStop;

    fn next_event(&mut self) -> Option<GuestEvent> {
        if self.is_over {
            return None;
        }
        let event = self.events.recv().ok()?;
        self.is_over = matches!(event, GuestEvent::Ended { .. });
        Some(event)
    }

    fn stopper(&mut self) -> Option<StandInGuestStop> {
        self.stop.take()
    }
}

impl Stop for StandInGuestStop {
    fn stop(self) {
        self.seen.guest_stops.fetch_add(1, Ordering::SeqCst);
        let ended = GuestEvent::Ended {
            ok: true,
            line: None,
        };
        let _ = self.events.send(ended);
    }
}

impl Offer for StandInOffer {
    fn answer(&self) -> &Answer {
        &self.answer
    }

    fn shown(mut self) -> bool {
        self.is_shown = true;
        self.seen.shown.fetch_add(1, Ordering::SeqCst);
        true
    }
}

impl Drop for StandInOffer {
    fn drop(&mut self) {
        if !self.is_shown {
            *self.seen.dropped_on.lock().unwrap() = Some(std::thread::current().id());
        }
    }
}

impl Watch for StandInWatch {
    type Stop = StandInStop;

    /// Gives no read, and ends once stopped, as the bridge's watch does once its input closes.
    fn next_read(&mut self) -> Option<QuickStatus> {
        let _stopped_or_let_go = self.stopped.recv();
        None
    }

    fn stopper(&mut self) -> Option<StandInStop> {
        let seen = Arc::clone(&self.seen);
        self.stop.take().map(|stop| StandInStop { stop, seen })
    }
}

impl Stop for StandInStop {
    fn stop(self) {
        self.seen.stops.fetch_add(1, Ordering::SeqCst);
        let _ = self.stop.send(());
    }
}

/// Told once every job's thread and the pages have let go of what finds the stand-in, and every
/// code's offer has been let go of, by whichever thread did.
struct Ended(mpsc::Sender<()>);

impl Drop for Ended {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// The pages over the stand-in, as the test drives them on its own thread.
struct Run {
    pages: Pages<StandIn>,
    heard: async_channel::Receiver<Heard<StandIn>>,
    asks: mpsc::Receiver<Asked>,
    /// Asks received while the test waited for another.
    held: Vec<Asked>,
    codes: Arc<Mutex<VecDeque<&'static str>>>,
    seen: Arc<Seen>,
    ended: mpsc::Receiver<()>,
}

impl Run {
    fn new() -> Self {
        Self::with_faults(Faults::default())
    }

    /// The pages over the stand-in, found as the development `faults` say.
    fn with_faults(faults: Faults) -> Self {
        let (asks_to, asks) = mpsc::channel();
        let seen = Arc::new(Seen::default());
        let codes = Arc::new(Mutex::new(VecDeque::new()));
        let (ended_to, ended) = mpsc::channel();
        let stand_in = StandIn {
            asks: asks_to,
            codes: Arc::clone(&codes),
            seen: Arc::clone(&seen),
            ending: Arc::new(Ended(ended_to)),
        };
        let find = move || Ok(stand_in.clone());
        let (pages, heard) = Pages::new(finders(faults, find));
        Self {
            pages,
            heard,
            asks,
            held: Vec::new(),
            codes,
            seen,
            ended,
        }
    }

    /// The next ask of `request`, which waits for the test's answer.
    fn asked(&mut self, request: &Request) -> Asked {
        if let Some(at) = self.held.iter().position(|asked| asked.request == *request) {
            return self.held.remove(at);
        }
        loop {
            let asked = self.asks.recv_timeout(LIMIT).expect("the ask was made");
            if asked.request == *request {
                return asked;
            }
            self.held.push(asked);
        }
    }

    fn answer(&mut self, request: &Request, answer: Result<Answer, Fault>) {
        self.asked(request).answer(answer);
    }

    /// What one job told, handed to the pages at `now`, as the window's task hands it.
    fn hear(&mut self, now: u64) -> Effects {
        self.wait_told();
        let told = self.heard.try_recv().expect("what was told is there");
        self.pages.heard(now, told)
    }

    /// Waits for a job to tell something, and leaves it in the runner's channel.
    fn wait_told(&self) {
        let deadline = Instant::now() + LIMIT;
        while self.heard.is_empty() {
            assert!(Instant::now() < deadline, "a job told the runner");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Shows This PC at `now` and answers its two reads.
    fn show_this_pc(&mut self, now: u64, status: Result<Answer, Fault>) {
        let _effects = self.pages.show(now, Some(Page::ThisPc));
        self.answer(&Request::Status, status);
        self.answer(&Request::Pairings, Err(Fault::Failed));
        self.hear(now);
        self.hear(now);
    }

    /// Asks for a new code at `now`, which the stand-in answers with `code`'s offer.
    fn ask_code(&mut self, now: u64, code: &'static str) {
        self.codes.lock().unwrap().push_back(code);
        let _effects = self.pages.set_code_sheet_open(true);
        assert!(matches!(
            self.pages.act(now, Page::ThisPc, Act::ShowCode, "", ""),
            Acted::Done(_)
        ));
    }

    /// Asks for a new code at `now` and hands its offer to the pages.
    fn code(&mut self, now: u64, code: &'static str) {
        self.ask_code(now, code);
        self.hear(now);
        let shown = self.pages.hub().code().map(|shown| shown.code.as_str());
        assert_eq!(shown, Some(code), "the code is on the page");
    }

    /// The thread that let go of `code`'s offer unshown, once one has.
    fn let_go_on(&self, code: &str) -> ThreadId {
        let offer = self.seen.offer(code);
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Some(thread) = *offer.dropped_on.lock().unwrap() {
                return thread;
            }
            assert!(Instant::now() < deadline, "{code} was let go of");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Lets go of the runner, as the window does as it closes, and waits until every job's
    /// thread has ended.
    fn end(self) -> Arc<Seen> {
        let Self {
            pages,
            heard,
            asks,
            held,
            seen,
            ended,
            ..
        } = self;
        drop(held);
        drop(asks);
        drop(heard);
        drop(pages);
        ended
            .recv_timeout(LIMIT)
            .expect("every job's thread ended with the runner");
        seen
    }
}

fn setting(saved: Option<bool>) -> SettingState {
    SettingState {
        saved,
        lines: Vec::new(),
    }
}

/// A status read of a computer that hosts nothing, for the follow to start a watch from.
fn status() -> Answer {
    Answer::Status(Box::new(Status {
        platform: "macos".to_owned(),
        channel: "development".to_owned(),
        version: "rdx 0.2.0".to_owned(),
        can_host: true,
        can_mint_guest_links: true,
        host: HostState::NotRunning,
        sign_in_startup: SignInStartup::Off,
        host_lines: Vec::new(),
        lan: setting(Some(false)),
        audio: Some(setting(Some(true))),
        host_mic: Some(setting(Some(true))),
        virtual_mic: None,
        media_inside_tailscale: Some(setting(None)),
        web: None,
        web_password: None,
        guest_direct_p2p: None,
        elevated: None,
        tailscale: TailscaleState {
            found: true,
            running: false,
            lines: Vec::new(),
        },
        account: AccountState {
            email: None,
            lines: Vec::new(),
        },
        firewall: None,
    }))
}

/// The same read, as the host of `channel` says it.
fn status_of_channel(channel: &str) -> Answer {
    let Answer::Status(mut status) = status() else {
        panic!("not a status");
    };
    status.channel = channel.to_owned();
    Answer::Status(status)
}

/// Asking RDX Host for its permission window (Allow, or the hub's own offer after Start
/// Hosting) tells the window to yield activation to that host, whose bundle names the channel
/// the last full status read named, else this build's own, so macOS brings the host's window
/// forward; no other ask says so.
#[test]
fn asking_for_the_permission_window_yields_activation_to_the_host_of_the_read_channel() {
    let yields = |effects: Acted| match effects {
        Acted::Done(effects) => effects.yields_to,
        _ => panic!("the act was done at once"),
    };
    let mut unread = Run::new();
    assert_eq!(
        yields(
            unread
                .pages
                .act(0, Page::ThisPc, Act::PermissionSetup, "", "")
        ),
        Some(format!("dev.panicisreal.rdx.host.{}", rdx_control::CHANNEL)),
        "before any status was read"
    );
    let _seen = unread.end();

    let mut read = Run::new();
    read.show_this_pc(1, Ok(status_of_channel("elsewhere")));
    assert_eq!(
        yields(read.pages.act(2, Page::ThisPc, Act::Refresh, "", "")),
        None
    );
    assert_eq!(
        yields(
            read.pages
                .act(3, Page::ThisPc, Act::PermissionSetup, "", "")
        ),
        Some("dev.panicisreal.rdx.host.elsewhere".to_owned())
    );
    let _seen = read.end();
}

/// The sentence the host's block shows for a status read that failed.
fn status_failure(run: &Run) -> String {
    match run.pages.hub().host_block() {
        Reading::Failed {
            sentence,
            stale: None,
        } => sentence,
        other => panic!("the status read failed, {other:?}"),
    }
}

/// An act asked behind a question waits for the answer to that question, and is done once on
/// its accept; while it is open nothing else is done, and an answer for anything else leaves
/// it open.
#[test]
fn a_question_is_answered_only_by_its_own_accept_once_and_holds_every_other_act() {
    let mut run = Run::new();
    let Acted::Ask { ticket, .. } = run.pages.act(0, Page::Account, Act::SignOutOthers, "", "")
    else {
        panic!("Sign Out Other Devices is asked first");
    };
    for (page, act) in [
        (Page::Settings, Act::Refresh),
        (Page::Account, Act::SignOutOthers),
    ] {
        assert!(
            matches!(run.pages.act(1, page, act.clone(), "", ""), Acted::Refused),
            "{act:?} while the question is open"
        );
    }
    let _effects = run.pages.answer(2, ticket + 1, true);
    assert!(
        matches!(
            run.pages.act(3, Page::Settings, Act::Refresh, "", ""),
            Acted::Refused
        ),
        "an answer for another question leaves this one open"
    );
    let _effects = run.pages.answer(4, ticket, true);
    run.answer(&Request::AccountRevokeOthers, Err(Fault::Failed));
    run.hear(5);
    let _effects = run.pages.answer(6, ticket, true);

    let Acted::Ask {
        ticket: cancelled, ..
    } = run.pages.act(7, Page::Account, Act::SignOutOthers, "", "")
    else {
        panic!("asked first again");
    };
    let _effects = run.pages.answer(8, cancelled, false);
    let _effects = run.pages.answer(9, cancelled, true);
    assert!(
        matches!(
            run.pages.act(10, Page::Settings, Act::Refresh, "", ""),
            Acted::Done(_)
        ),
        "a question answered no longer holds the page"
    );
    let seen = run.end();
    // Settings reads the host for its Hosting section, so its Refresh asks the status.
    assert_eq!(
        seen.asked(),
        [Request::AccountRevokeOthers, Request::Status]
    );
}

/// The code on screen is told to the host once it is drawn, and only once. A code nothing draws
/// (replaced by New Code, hidden, its page gone, the runner gone) is let go of unshown, off the
/// thread the window runs on, since that waits for a process.
#[test]
fn a_drawn_code_is_told_once_and_one_nothing_draws_is_let_go_off_the_main_thread() {
    let main = std::thread::current().id();
    let mut run = Run::new();
    run.show_this_pc(0, Err(Fault::Failed));
    run.code(10, "AAAA-AAAA");
    run.pages.code_drawn("BBBB-BBBB");
    run.pages.code_drawn("AAAA-AAAA");
    run.pages.code_drawn("AAAA-AAAA");

    run.code(20, "CCCC-CCCC");
    run.code(30, "DDDD-DDDD");
    let _effects = run.pages.act(31, Page::ThisPc, Act::HideCode, "", "");
    run.code(40, "EEEE-EEEE");
    let _effects = run.pages.show(41, None);
    assert!(
        run.pages.hub().code().is_none(),
        "a code withdrawn as its page went is not drawn later"
    );
    run.show_this_pc(50, Err(Fault::Failed));
    run.code(60, "FFFF-FFFF");
    let seen = run.end();

    let drawn = seen.offer("AAAA-AAAA");
    assert_eq!(drawn.shown.load(Ordering::SeqCst), 1);
    assert_eq!(*drawn.dropped_on.lock().unwrap(), None);
    for code in ["CCCC-CCCC", "DDDD-DDDD", "EEEE-EEEE", "FFFF-FFFF"] {
        let offer = seen.offer(code);
        assert_eq!(
            offer.shown.load(Ordering::SeqCst),
            0,
            "{code} was never drawn"
        );
        let dropped_on = *offer.dropped_on.lock().unwrap();
        assert!(dropped_on.is_some(), "{code} was let go of");
        assert_ne!(
            dropped_on,
            Some(main),
            "{code} was let go of off the main thread"
        );
    }
}

/// A code whose offer arrives after This PC was left is never drawn: it goes from the hub, and
/// its offer is let go of off the main thread.
#[test]
fn a_code_that_arrives_after_its_page_went_is_withdrawn_off_the_main_thread() {
    let main = std::thread::current().id();
    let mut run = Run::new();
    run.show_this_pc(0, Err(Fault::Failed));
    run.ask_code(10, "AAAA-AAAA");
    run.wait_told();
    let _effects = run.pages.show(11, None);
    run.hear(12);
    assert!(
        run.pages.hub().code().is_none(),
        "the code is not on any page"
    );
    assert_ne!(run.let_go_on("AAAA-AAAA"), main);
    let seen = run.end();
    assert_eq!(seen.offer("AAAA-AAAA").shown.load(Ordering::SeqCst), 0);
}

/// An answer with no code in it (the host refused) holds no process while a code drawn before
/// stays on This PC: its offer is let go of at once, off the main thread.
#[test]
fn an_offer_without_a_code_is_let_go_of_at_once_beside_a_drawn_code() {
    let main = std::thread::current().id();
    let mut run = Run::new();
    run.show_this_pc(0, Err(Fault::Failed));
    run.code(10, "AAAA-AAAA");
    run.pages.code_drawn("AAAA-AAAA");
    run.ask_code(20, REFUSED);
    run.hear(21);
    let shown = run.pages.hub().code().map(|shown| shown.code.as_str());
    assert_eq!(shown, Some("AAAA-AAAA"), "the drawn code stays");
    assert_ne!(run.let_go_on(REFUSED), main);
    let _seen = run.end();
}

/// Saving a password or a pairing's name while a question is open does nothing, and still
/// empties the fields, so nothing typed is left in them.
#[test]
fn a_typed_secret_refused_behind_a_question_is_still_emptied() {
    let mut run = Run::new();
    assert!(matches!(
        run.pages.act(0, Page::Account, Act::SignOutOthers, "", ""),
        Acted::Ask { .. }
    ));
    let password = run.pages.set_password(1, Page::ThisPc, "secret", "secret");
    assert_eq!(password.cleared, [Field::Password, Field::PasswordAgain]);
    let name = run.pages.set_pairing_name(2, "studio");
    assert_eq!(name.cleared, [Field::PairingName]);
    let seen = run.end();
    assert!(
        seen.asked().is_empty(),
        "nothing was sent, {:?}",
        seen.asked()
    );
}

/// The page on screen is followed every few seconds; with none on screen nothing is followed
/// and nothing wakes the runner.
#[test]
fn only_the_page_on_screen_is_followed() {
    let mut run = Run::new();
    run.show_this_pc(0, Err(Fault::Failed));
    let _effects = run.pages.woke(FOLLOW);
    run.answer(&Request::Status, Err(Fault::Failed));
    run.hear(FOLLOW);
    let _effects = run.pages.show(FOLLOW + 1, None);
    assert_eq!(run.pages.due(FOLLOW + 2), None, "nothing waits");
    let _effects = run.pages.woke(3 * FOLLOW);
    let seen = run.end();
    let statuses = seen
        .asked()
        .iter()
        .filter(|request| **request == Request::Status)
        .count();
    assert_eq!(
        statuses,
        2,
        "the page's read and one follow, {:?}",
        seen.asked()
    );
}

/// The watch of the host runs only while a page is on screen, and no longer than the runner,
/// also when the runner goes before the watch's stop has reached it.
#[test]
fn the_watch_stops_when_no_page_is_on_screen_and_with_the_runner() {
    fn watching() -> Run {
        let mut run = Run::new();
        run.show_this_pc(0, Ok(status()));
        let _effects = run.pages.woke(FOLLOW);
        run.wait_told();
        assert_eq!(
            run.seen.watches.load(Ordering::SeqCst),
            1,
            "the follow watches"
        );
        run
    }

    let mut hidden = watching();
    hidden.hear(FOLLOW);
    let _effects = hidden.pages.show(FOLLOW + 1, None);
    assert_eq!(
        hidden.seen.stops.load(Ordering::SeqCst),
        1,
        "stopped as the page went"
    );
    hidden.hear(FOLLOW + 2);
    let _seen = hidden.end();

    // The page goes before the watch's stop reaches the runner: the stop is used as it lands.
    let mut late = watching();
    let _effects = late.pages.show(FOLLOW + 1, None);
    assert_eq!(
        late.seen.stops.load(Ordering::SeqCst),
        0,
        "no stop is held yet"
    );
    late.hear(FOLLOW + 2);
    assert_eq!(
        late.seen.stops.load(Ordering::SeqCst),
        1,
        "stopped as it landed"
    );
    late.hear(FOLLOW + 3);
    let _seen = late.end();

    let in_flight = watching();
    let seen = in_flight.end();
    assert_eq!(
        seen.stops.load(Ordering::SeqCst),
        1,
        "stopped with the runner"
    );
}

/// A status answer asked before Check Again does not land after it: each status ask carries
/// the round it was asked under, not the one current when it answers.
#[test]
fn a_status_asked_before_check_again_does_not_land_after_it() {
    let mut run = Run::new();
    let _effects = run.pages.show(0, Some(Page::Devices));
    for request in [Request::Status, Request::GuestLinks, Request::AccountPlan] {
        run.answer(&request, Err(Fault::Failed));
    }
    for _ in 0..3 {
        run.hear(1);
    }
    let _effects = run.pages.woke(FOLLOW);
    let followed = run.asked(&Request::Status);
    assert!(matches!(
        run.pages
            .act(FOLLOW + 1, Page::Devices, Act::Refresh, "", ""),
        Acted::Done(_)
    ));
    let again = run.asked(&Request::Status);

    followed.answer(Err(Fault::Failed));
    run.hear(FOLLOW + 2);
    assert_eq!(
        status_failure(&run),
        Fault::Failed.sentence(),
        "the follow's late answer is dropped"
    );
    again.answer(Err(Fault::Failed));
    run.hear(FOLLOW + 3);
    assert_eq!(
        status_failure(&run),
        Fault::Failed.sentence(),
        "Check Again's answer lands"
    );
    run.answer(&Request::GuestLinks, Err(Fault::Failed));
    run.hear(FOLLOW + 4);
    let _seen = run.end();
}

/// The faults a development launch would take.
#[cfg(feature = "development")]
fn faults(kinds: &[&str]) -> Faults {
    let mut faults = Faults::default();
    for kind in kinds {
        faults.add(kind).expect("a known fault");
    }
    faults
}

/// `hub-code-failed` answers the ask for a pairing code as a bridge that failed, without asking
/// for one, and leaves the status read to the host: Show Pairing Code is there to press.
#[cfg(feature = "development")]
#[test]
fn a_failed_code_ask_fails_only_the_code() {
    let mut run = Run::with_faults(faults(&["hub-code-failed"]));
    run.show_this_pc(0, Ok(status()));
    assert!(
        !matches!(run.pages.hub().host_block(), Reading::Failed { .. }),
        "the status read was answered by the host"
    );
    run.ask_code(1, "ABCD-EFGH");
    let effects = run.hear(1);
    assert_eq!(
        effects.told,
        vec![rdx_app_chrome::hub::Toast::told(
            Fault::Failed.sentence(),
            false
        )]
    );
    assert!(run.pages.hub().code().is_none(), "no code is shown");
    let seen = run.end();
    assert!(
        seen.offers.lock().unwrap().is_empty(),
        "no code was asked for"
    );
}

/// With every read of this computer failed (`hub-failed`), a Computers row's Update Its RDX… and
/// Reset Quality Settings… still arm and still act on the other machine: the second press is
/// asked, and the failure of that ask lands on the told line rather than the sheet's buttons
/// standing grey with no word.
#[cfg(feature = "development")]
#[test]
fn a_rows_acts_still_act_while_this_computers_reads_failed() {
    let mut run = Run::with_faults(faults(&["hub-failed"]));
    let _effects = run.pages.show(0, Some(Page::Devices));
    // The three reads Computers opens with: the status, the guest links and the plan.
    for _ in 0..3 {
        let effects = run.hear(0);
        assert!(effects.told.is_empty(), "a failed read is no toast");
    }
    assert!(
        matches!(run.pages.hub().host_block(), Reading::Failed { .. }),
        "this computer's status read failed"
    );
    for (at, target) in [
        (1_000, HostArm::UpdateDevice("studio-ts".to_owned())),
        (10_000, HostArm::ResetDeviceQuality("studio".to_owned())),
    ] {
        let arm = Act::ArmHost(target.clone());
        assert!(matches!(
            run.pages.act(at, Page::Devices, arm, "", ""),
            Acted::Done(_)
        ));
        let confirm = Act::ConfirmHost(target);
        assert!(matches!(
            run.pages.act(at + 1, Page::Devices, confirm, "", ""),
            Acted::Done(_)
        ));
        let effects = run.hear(at + 1);
        assert_eq!(
            effects.told,
            vec![rdx_app_chrome::hub::Toast::told(
                Fault::Failed.sentence(),
                false
            )]
        );
    }
    let _seen = run.end();
}

/// The one-press Reset Quality for Every Device is the chrome's act for a native prompt; the
/// interface's hub asks twice instead, so its pages neither open that prompt nor send anything.
#[test]
fn the_one_press_reset_of_every_quality_is_refused_without_a_prompt() {
    let mut run = Run::new();
    assert!(matches!(
        run.pages
            .act(0, Page::Settings, Act::ResetAllQuality, "", ""),
        Acted::Refused
    ));
    let seen = run.end();
    assert_eq!(seen.asked(), []);
}

/// The one-press Update That Computer is the chrome's act for a native prompt too: the hub arms
/// it first (`ArmHost`), so a stray one opens no prompt that an accept could never act on.
#[test]
fn the_one_press_update_of_a_host_is_refused_without_a_prompt() {
    let mut run = Run::new();
    assert!(matches!(
        run.pages
            .act(0, Page::ThisPc, Act::UpdateHost("h1".to_owned()), "", ""),
        Acted::Refused
    ));
    let seen = run.end();
    assert_eq!(seen.asked(), []);
}

/// The codec ask goes through the same development faults as the hub's jobs: with no `rdx` to
/// find, or a bridge that failed, Settings gets no codec answer and offers H.264 alone.
#[cfg(feature = "development")]
#[test]
fn the_codec_ask_takes_the_hub_faults() {
    assert!(matches!(
        super::ask_codecs(faults(&["hub-failed"])),
        Err(Fault::Failed)
    ));
}

/// `hub-code-slow` holds back only the ask for a pairing code: a wait far past the test's limit
/// leaves the status read and the pairings to be asked at once.
#[cfg(feature = "development")]
#[test]
fn a_slow_code_ask_leaves_the_status_read_alone() {
    let mut run = Run::with_faults(faults(&["hub-code-slow:600000"]));
    run.show_this_pc(0, Ok(status()));
    assert!(
        !matches!(run.pages.hub().host_block(), Reading::Failed { .. }),
        "the status read was answered by the host"
    );
    let _seen = run.end();
}

/// A status read of a computer whose host was started in the background, so Settings' Restart
/// Hosting may be armed.
fn hosting_status() -> Answer {
    let Answer::Status(mut status) = status() else {
        unreachable!("status() is a status");
    };
    status.host = HostState::Running(RunningHost {
        start: HostStart::Background,
        occupancy: "vacant".to_owned(),
        vacant: true,
        permissions: None,
        elevated: None,
        guest_links: None,
        viewer: None,
    });
    Answer::Status(status)
}

/// Settings reads the host for its Hosting section, and Restart Hosting's first press arms it.
/// The router showing another page and then Settings again takes the arm away, so a Restart
/// Now pressed after that, past the settle, sends nothing: no stop is asked.
#[test]
fn an_armed_restart_goes_when_the_router_shows_another_page() {
    let mut run = Run::new();
    let _effects = run.pages.show(0, Some(Page::Settings));
    run.answer(&Request::Status, Ok(hosting_status()));
    run.hear(0);
    assert!(matches!(
        run.pages.act(1, Page::Settings, Act::ArmRestart, "", ""),
        Acted::Done(_)
    ));
    assert!(
        matches!(run.pages.hub().restart_view(), RestartView::Armed),
        "the first press arms"
    );
    let _effects = run.pages.show(2, Some(Page::Account));
    let _effects = run.pages.show(3, Some(Page::Settings));
    assert!(matches!(
        run.pages
            .act(4, Page::Settings, Act::ConfirmRestart, "", ""),
        Acted::Done(_)
    ));
    assert!(
        !matches!(
            run.pages.hub().restart_view(),
            RestartView::Armed | RestartView::Running(_)
        ),
        "no restart began"
    );
    let seen = run.end();
    let stop = Request::Host {
        action: rdx_control::app_bridge::HostAction::Stop,
    };
    assert!(!seen.asked().contains(&stop), "no stop was asked");
}

/// A status read of a signed-in computer whose host runs in the background and may mint guest
/// links.
fn guest_status() -> Answer {
    let Answer::Status(mut status) = hosting_status() else {
        unreachable!("hosting_status() is a status");
    };
    status.account.email = Some("person@example.com".to_owned());
    Answer::Status(status)
}

impl Run {
    /// Shows Guest Links at `now` and answers its three reads: a host that may make links, an
    /// empty list and a plan that has them.
    fn show_guest_links(&mut self, now: u64) {
        let _effects = self.pages.show(now, Some(Page::GuestLinks));
        let plan = AccountPlan {
            tier: PlanTier::Standard,
            lines: Vec::new(),
            usage: None,
            features: vec![FeatureAccess {
                feature: PremiumFeature::GuestLinks,
                unlocked: true,
            }],
        };
        let empty = GuestLinks {
            links: Vec::new(),
            lines: Vec::new(),
        };
        self.answer(&Request::Status, Ok(guest_status()));
        self.answer(&Request::GuestLinks, Ok(Answer::GuestLinks(empty)));
        self.answer(&Request::AccountPlan, Ok(Answer::AccountPlan(plan)));
        for _ in 0..3 {
            self.hear(now);
        }
    }

    fn press(&mut self, at: u64, act: Act) {
        let acted = self.pages.act(at, Page::GuestLinks, act, "", "");
        assert!(matches!(acted, Acted::Done(_)));
    }

    /// Creates a link directly with one press.
    fn create_link(&mut self, at: u64) {
        self.press(at, Act::CreateLink);
    }

    /// Turns the link off by its two presses, the first at `at`.
    fn turn_off_link(&mut self, at: u64) {
        self.press(at, Act::ArmTurnOff);
        self.press(at + 1, Act::ConfirmTurnOff);
    }

    /// The link the stand-in made says `event`.
    fn link_says(&self, event: GuestEvent) {
        let events = self.seen.guest_events.lock().unwrap();
        let events = events.as_ref().expect("a link was made");
        events.send(event).expect("the link listens");
    }

    fn guest_stops(&self) -> usize {
        self.seen.guest_stops.load(Ordering::SeqCst)
    }

    fn link(&self) -> LinkView {
        self.pages.hub().guest_view().link
    }
}

/// A link its two presses made runs on a thread of its own: its stop is held, not used, while
/// it comes up and is live, and its two presses to turn it off use it once; the link then says
/// it ended.
#[test]
fn a_link_is_turned_off_by_its_held_stop_once() {
    let mut run = Run::new();
    run.show_guest_links(0);
    run.create_link(1_000);
    run.hear(2_000);
    assert_eq!(run.guest_stops(), 0, "the stop is held");
    run.link_says(GuestEvent::Ready {
        url: "https://relay.example/g/secret".to_owned(),
    });
    run.hear(2_100);
    assert!(matches!(run.link(), LinkView::Live { .. }));
    run.turn_off_link(3_000);
    assert_eq!(run.guest_stops(), 1);
    run.hear(4_000);
    assert!(matches!(run.link(), LinkView::Idle { ended: Some(_) }));
    let seen = run.end();
    assert_eq!(seen.guest_stops.load(Ordering::SeqCst), 1, "used once");
}

/// A link never outlives the runner: one whose stop the pages hold, and one whose stop had not
/// reached them yet, is turned off as the runner goes.
#[test]
fn the_runner_going_turns_its_link_off() {
    let mut held = Run::new();
    held.show_guest_links(0);
    held.create_link(1_000);
    held.hear(2_000);
    assert_eq!(held.end().guest_stops.load(Ordering::SeqCst), 1);

    let mut told = Run::new();
    told.show_guest_links(0);
    told.create_link(1_000);
    told.wait_told();
    assert_eq!(told.end().guest_stops.load(Ordering::SeqCst), 1);
}

/// A link turned off before its stop reached the pages is turned off as the stop lands.
#[test]
fn a_stop_that_lands_after_the_link_was_turned_off_is_used_at_once() {
    let mut run = Run::new();
    run.show_guest_links(0);
    run.create_link(1_000);
    run.wait_told();
    run.turn_off_link(2_000);
    assert_eq!(run.guest_stops(), 0, "no stop is held yet");
    run.hear(3_000);
    assert_eq!(run.guest_stops(), 1, "used as it landed");
    let seen = run.end();
    assert_eq!(seen.guest_stops.load(Ordering::SeqCst), 1);
}

/// A status read of a computer that hosts in the background with Web Connect on and no
/// connection password set.
fn web_status() -> Answer {
    let Answer::Status(mut status) = hosting_status() else {
        unreachable!("hosting_status() is a status");
    };
    status.web = Some(setting(Some(true)));
    status.web_password = Some(rdx_control::app_bridge::WebPasswordState {
        set: false,
        line: "No connection password is set.".to_owned(),
    });
    Answer::Status(status)
}

fn is_armed(run: &Run, at: u64) -> bool {
    run.pages
        .blocks(at, Page::ThisPc)
        .iter()
        .any(|block| matches!(block, Block::Armed(_)))
}

/// The interface's hub asks twice before destructive Stop Hosting on This PC: the one press
/// sends nothing, the first press opens the inline confirmation, and Confirm stops the host once.
#[test]
fn this_pc_stops_hosting_only_after_confirmation() {
    let mut run = Run::new();
    run.show_this_pc(0, Ok(hosting_status()));
    let press = |run: &mut Run, at: u64, act: Act| {
        assert!(matches!(
            run.pages.act(at, Page::ThisPc, act, "", ""),
            Acted::Done(_)
        ));
    };
    let stop = HostArm::StopHosting;
    press(&mut run, 1, Act::StopHosting);
    press(&mut run, 2, Act::ArmHost(stop.clone()));
    assert!(is_armed(&run, 3), "the first press arms");
    press(&mut run, 3, Act::CancelHostArm);
    assert!(!is_armed(&run, 4), "Cancel disarms");
    press(&mut run, 10, Act::ArmHost(stop.clone()));
    press(&mut run, 11, Act::ConfirmHost(stop));
    let asked_stop = Request::Host {
        action: rdx_control::app_bridge::HostAction::Stop,
    };
    // Asked; it is left unanswered, and its job ends with the runner.
    drop(run.asked(&asked_stop));
    let seen = run.end();
    let stops = seen
        .asked()
        .iter()
        .filter(|asked| **asked == asked_stop)
        .count();
    assert_eq!(stops, 1, "{:?}", seen.asked());
}

/// Set Password acts directly from two matching fields without a second confirmation step,
/// empties both fields, and rejects mismatched fields without sending a password.
#[test]
fn set_password_acts_directly_when_fields_agree() {
    let mut run = Run::new();
    run.show_this_pc(0, Ok(web_status()));
    assert!(matches!(
        run.pages.act(1, Page::ThisPc, Act::EditPassword, "", ""),
        Acted::Done(_)
    ));
    let differ = run.pages.set_password(2, Page::ThisPc, "secret", "secrat");
    assert_eq!(differ.cleared, [Field::Password, Field::PasswordAgain]);
    assert!(!is_armed(&run, 3));
    let agree = run.pages.set_password(6, Page::ThisPc, "secret", "secret");
    assert_eq!(agree.cleared, [Field::Password, Field::PasswordAgain]);
    let seen = run.end();
    let sent = seen
        .asked()
        .into_iter()
        .filter(|asked| matches!(asked, Request::WebPassword { .. }))
        .count();
    assert_eq!(sent, 1, "one password set request was sent");
}

/// Closing the pairing code sheet while staying on This PC must withdraw an in-flight pairing
/// code offer off the main thread instead of leaving it unacknowledged on the page.
#[test]
fn closing_the_code_sheet_on_this_pc_withdraws_an_in_flight_offer() {
    let main = std::thread::current().id();
    let mut run = Run::new();
    run.show_this_pc(0, Err(Fault::Failed));
    run.ask_code(10, "ZZZZ-1111");
    run.wait_told();
    // Close the code sheet while remaining on Page::ThisPc (matching Home::close_code_sheet).
    let _effects = run.pages.set_code_sheet_open(false);
    assert!(matches!(
        run.pages.act(11, Page::ThisPc, Act::HideCode, "", ""),
        Acted::Done(_)
    ));
    run.hear(12);
    assert!(
        run.pages.hub().code().is_none(),
        "an offer arriving after the code sheet closed is withdrawn"
    );
    assert_ne!(run.let_go_on("ZZZZ-1111"), main);
    let seen = run.end();
    assert_eq!(seen.offer("ZZZZ-1111").shown.load(Ordering::SeqCst), 0);
}

#[test]
fn identical_follow_polls_do_not_mark_pages_changed() {
    let mut run = Run::new();
    let initial = status();
    let plan = AccountPlan {
        tier: PlanTier::Free,
        lines: Vec::new(),
        usage: None,
        features: Vec::new(),
    };
    let _ = run.pages.show(0, Some(Page::Account));
    run.answer(&Request::Status, Ok(initial.clone()));
    run.answer(&Request::AccountPlan, Ok(Answer::AccountPlan(plan)));
    let first_a = run.hear(10);
    let first_b = run.hear(11);
    assert!(first_a.changed);
    assert!(first_b.changed);
    let ticks = u64::from(rdx_app_chrome::hub::QUICK_READS_PER_FULL) + 1;
    for step in 1..=ticks {
        let woke = run.pages.woke(step * FOLLOW);
        assert!(!woke.changed);
    }
    run.answer(&Request::Status, Ok(initial));
    let mut identical_changed = true;
    let mut saw_status = false;
    while !saw_status {
        run.wait_told();
        let told = run.heard.try_recv().expect("told");
        let is_watch = matches!(told, Heard::WatchStop(_));
        let effects = run.pages.heard(ticks * FOLLOW + 1, told);
        if !is_watch {
            identical_changed = effects.changed;
            saw_status = true;
        }
    }
    assert!(!identical_changed);
    for step in (ticks + 1)..=(2 * ticks) {
        let woke = run.pages.woke(step * FOLLOW);
        assert!(!woke.changed);
    }
    let Answer::Status(mut updated) = status() else {
        panic!("status");
    };
    updated.lan = setting(Some(true));
    run.answer(&Request::Status, Ok(Answer::Status(updated)));
    let mut updated_changed = false;
    let mut saw_updated = false;
    while !saw_updated {
        run.wait_told();
        let told = run.heard.try_recv().expect("told");
        let is_watch = matches!(told, Heard::WatchStop(_));
        let effects = run.pages.heard(2 * ticks * FOLLOW + 1, told);
        if !is_watch {
            updated_changed = effects.changed;
            saw_updated = true;
        }
    }
    assert!(updated_changed);
    let _ = run.end();
}

#[test]
fn tailscale_grant_clipboard_is_pure_json_and_health_updates_welcome_live() {
    let client = rdx_ops::ops_client::OpsClient::new();
    let raw_json = client
        .access_snippet_json(&[], true)
        .expect("everyone grant json");
    let trimmed = raw_json.trim();
    assert!(trimmed.starts_with('{'), "{raw_json}");
    assert!(trimmed.ends_with('}'), "{raw_json}");
    assert!(trimmed.contains("\"grants\""), "{raw_json}");
    assert!(trimmed.contains("\"autogroup:self\""), "{raw_json}");
    assert!(trimmed.contains("\"getrdx.io/cap/rdx\""), "{raw_json}");
    assert!(!trimmed.contains("Paste"), "{raw_json}");

    let mut run = Run::new();
    let _ = run.pages.show(0, Some(Page::Welcome));
    let Answer::Status(mut st) = status() else {
        panic!("status");
    };
    st.tailscale.found = true;
    st.tailscale.running = true;
    st.tailscale.lines.clear();
    run.answer(&Request::Status, Ok(Answer::Status(st.clone())));
    let _ = run.hear(1);
    let _ = run.pages.act(2, Page::Welcome, Act::WelcomeNext, "", "");
    run.answer(&Request::Status, Ok(Answer::Status(st.clone())));
    let _ = run.hear(3);
    let _ = run.pages.act(4, Page::Welcome, Act::WelcomeNext, "", "");
    run.answer(&Request::Status, Ok(Answer::Status(st)));
    let _ = run.hear(5);

    let missing_effects = run.pages.heard(
        6,
        Heard::TailscaleHealth(rdx_app_chrome::hub::TailscaleHealthInfo {
            found: true,
            running: true,
            causes: Vec::new(),
            shields_up: Some(false),
            route_all: Some(false),
            exit_node_active: false,
            peer_count: Some(1),
            granted_peer_count: Some(0),
            delegated_opt_in: false,
            lines: Vec::new(),
        }),
    );
    assert!(missing_effects.changed);

    let copy_req = Request::AccessSnippet {
        devices: Vec::new(),
        all: true,
    };
    let _ = run
        .pages
        .act(7, Page::Welcome, Act::CopyAccessSnippet, "", "");
    let lines: Vec<String> = raw_json.lines().map(str::to_owned).collect();
    run.answer(
        &copy_req,
        Ok(Answer::Done(rdx_control::app_bridge::Done {
            ok: true,
            lines,
        })),
    );
    let copied_effects = run.hear(8);
    assert_eq!(copied_effects.copies.len(), 1);
    assert_eq!(copied_effects.copies[0].as_str(), raw_json);

    let ready_effects = run.pages.heard(
        9,
        Heard::TailscaleHealth(rdx_app_chrome::hub::TailscaleHealthInfo {
            found: true,
            running: true,
            causes: Vec::new(),
            shields_up: Some(false),
            route_all: Some(false),
            exit_node_active: false,
            peer_count: Some(1),
            granted_peer_count: Some(1),
            delegated_opt_in: false,
            lines: Vec::new(),
        }),
    );
    assert!(ready_effects.changed);
    let _ = run.end();
}
