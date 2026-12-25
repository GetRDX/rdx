//! `/host guest`: a guest link from this interface, one at a time. The worker below asks for it
//! over a control connection it holds for the link's life (`crate::host_guest`): on a Mac and on
//! Windows the running RDX Host serves it; on Linux the interface holds one guest-link host for
//! as long as it runs, started at the first link, which captures the screen, so leaving stops
//! it. A link is
//! shown only in its card, and only once the host has sent it, after it said that it waits at
//! the splice; the card stays until it is closed, and closing it forgets the link. The link
//! with its secret is never put in a notice, the log or a file.
use super::app::{Effect, Msg};
use super::effects::panic_text;
use super::model::Tone;
use super::state::{LogEntry, Overlay, State};
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use rdx_words::guest as words;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{self, Sender};
use std::thread;
use zeroize::Zeroizing;

/// The label of a link's entry in the activity log.
const LABEL: &str = "host guest";
/// The newest lines of one link that the card and its log entry keep.
const LINES_KEPT: usize = 32;

/// A minted link, secret and all. No `Debug` shows it.
pub struct SecretUrl(pub Zeroizing<String>);

impl std::fmt::Debug for SecretUrl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SecretUrl(..)")
    }
}

/// What a line the host reported means to the interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The host waits at the splice for its guest.
    Waiting,
    /// A guest is in and sees the screen.
    GuestIn,
    /// The guest's session ended; the link stays.
    GuestOut,
    /// The link opens nothing more. Always the link's last line.
    Closed {
        is_fault: bool,
    },
    Other,
}

/// The worker's word on start `run` of `/host guest`, or on the host it holds.
#[derive(Debug)]
pub enum Report {
    /// The host took the request and reports of a link, which lets its guest do what `may`
    /// says. `holds_host` as for `Refused`.
    Minted {
        run: u64,
        may: words::GuestMay,
        holds_host: bool,
    },
    /// The link's address, which the host sends once its link waits at the splice.
    Ready { run: u64, url: SecretUrl },
    /// No link: the host could not start, or would not mint. `holds_host` says whether the
    /// worker holds a host of its own that captures the screen all the same.
    Refused {
        run: u64,
        text: String,
        holds_host: bool,
    },
    /// One thing the host reported of the link, in its own words.
    Event { run: u64, step: Step, line: String },
    /// The worker stopped its host and let go of the screen.
    Stopped,
}

/// What the reducer asks of the worker. Jobs are done in the order they are asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    Mint {
        run: u64,
        command: crate::host_guest::Command,
    },
    TurnOff {
        run: u64,
    },
    /// Stop the host, wait for it, and answer with `Report::Stopped`.
    Stop,
}

#[derive(Debug, Default)]
pub struct Guest {
    /// Starts of `/host guest` so far; the worker's reports name the start they are about.
    runs: u64,
    link: Link,
    /// The worker holds a started host, which captures the screen until it is stopped.
    holds_host: bool,
}

#[derive(Debug, Default)]
enum Link {
    #[default]
    Idle,
    Minting {
        run: u64,
        is_turning_off: bool,
    },
    Live(Box<Live>),
}

#[derive(Debug)]
struct Live {
    run: u64,
    /// Until the card is closed. Dropping it wipes the text.
    url: Option<SecretUrl>,
    may: words::GuestMay,
    has_waited: bool,
    is_guest_in: bool,
    is_turning_off: bool,
    /// What the host reported of this link, oldest first.
    lines: Vec<String>,
}

/// What the card draws.
pub struct Card<'a> {
    pub url: &'a str,
    pub may: words::GuestMay,
    pub last: Option<&'a str>,
    pub is_turning_off: bool,
}

impl Guest {
    /// A link is being minted or is live.
    pub fn is_live(&self) -> bool {
        !matches!(self.link, Link::Idle)
    }

    pub fn is_guest_in(&self) -> bool {
        matches!(&self.link, Link::Live(live) if live.is_guest_in)
    }

    /// Leaving waits for the worker: a link is live, or its host still captures the screen.
    pub fn has_work(&self) -> bool {
        self.holds_host || self.is_live()
    }

    /// The card's contents while the link is held for it.
    pub fn card(&self) -> Option<Card<'_>> {
        let Link::Live(live) = &self.link else {
            return None;
        };
        Some(Card {
            url: live.url.as_ref()?.0.as_str(),
            may: live.may,
            last: live.lines.last().map(String::as_str),
            is_turning_off: live.is_turning_off,
        })
    }

    fn live_run(&self) -> Option<u64> {
        match &self.link {
            Link::Idle => None,
            Link::Minting { run, .. } => Some(*run),
            Link::Live(live) => Some(live.run),
        }
    }
}

/// `/host guest` with its flags: the worker starts the host if it holds none, and mints.
pub fn start(state: &mut State, command: crate::host_guest::Command) -> Vec<Effect> {
    if state.guest.is_live() {
        state.notify(words::TUI_ONE_LINK, Tone::Warn);
        return Vec::new();
    }
    state.guest.runs += 1;
    let run = state.guest.runs;
    state.guest.link = Link::Minting {
        run,
        is_turning_off: false,
    };
    state.notify(words::TUI_MINTING, Tone::Muted);
    vec![Effect::Guest(Job::Mint { run, command })]
}

/// `/host guest off` and `x` in the card. The link is gone once the host says so.
pub fn turn_off(state: &mut State) -> Vec<Effect> {
    let Some(run) = state.guest.live_run() else {
        state.notify(words::TUI_NO_LINK, Tone::Muted);
        return Vec::new();
    };
    let flag = match &mut state.guest.link {
        Link::Minting { is_turning_off, .. } => is_turning_off,
        Link::Live(live) => &mut live.is_turning_off,
        Link::Idle => return Vec::new(),
    };
    let was_asked = std::mem::replace(flag, true);
    state.notify(words::TUI_TURNING_OFF, Tone::Muted);
    if was_asked {
        return Vec::new();
    }
    vec![Effect::Guest(Job::TurnOff { run })]
}

pub fn on_report(state: &mut State, report: Report) {
    match report {
        Report::Minted {
            run,
            may,
            holds_host,
        } => {
            state.guest.holds_host = holds_host;
            minted(state, run, may);
        }
        Report::Ready { run, url } => ready(state, run, url),
        Report::Refused {
            run,
            text,
            holds_host,
        } => {
            state.guest.holds_host = holds_host;
            if state.guest.live_run() == Some(run) {
                state.guest.link = Link::Idle;
                record(state, vec![text.clone()], false);
                state.notify(text, Tone::Warn);
            }
        }
        Report::Event { run, step, line } => on_event(state, run, step, line),
        Report::Stopped => {
            state.guest.holds_host = false;
            let link = std::mem::take(&mut state.guest.link);
            if let Link::Live(live) = link {
                record(state, live.lines, true);
            }
            close_cards(state);
            state.finish_shutdown();
        }
    }
}

fn minted(state: &mut State, run: u64, may: words::GuestMay) {
    let Link::Minting {
        run: asked,
        is_turning_off,
    } = state.guest.link
    else {
        return;
    };
    if asked != run {
        return;
    }
    state.guest.link = Link::Live(Box::new(Live {
        run,
        url: None,
        may,
        has_waited: false,
        is_guest_in: false,
        is_turning_off,
        lines: Vec::new(),
    }));
}

fn ready(state: &mut State, run: u64, url: SecretUrl) {
    let Link::Live(live) = &mut state.guest.link else {
        return;
    };
    // A link asked off before its address came is never shown.
    if live.run == run && !live.is_turning_off {
        live.url = Some(url);
        show_card(state);
    }
}

fn on_event(state: &mut State, run: u64, step: Step, line: String) {
    if let Step::Closed { is_fault } = step {
        if matches!(state.guest.link, Link::Minting { run: asked, .. } if asked == run) {
            return closed(state, line, is_fault);
        }
    }
    let Link::Live(live) = &mut state.guest.link else {
        return;
    };
    if live.run != run {
        return;
    }
    live.lines.push(line.clone());
    let extra = live.lines.len().saturating_sub(LINES_KEPT);
    live.lines.drain(..extra);
    let tone = match step {
        Step::Waiting => {
            live.has_waited = true;
            Tone::Muted
        }
        Step::GuestIn => {
            live.is_guest_in = true;
            Tone::Warn
        }
        Step::GuestOut => {
            live.is_guest_in = false;
            Tone::Muted
        }
        Step::Closed { is_fault } => return closed(state, line, is_fault),
        Step::Other => Tone::Muted,
    };
    show_card(state);
    // The card shows the newest line itself.
    if state.overlay != Some(Overlay::Guest) {
        state.notify(line, tone);
    }
}

fn closed(state: &mut State, line: String, is_fault: bool) {
    let link = std::mem::take(&mut state.guest.link);
    match link {
        Link::Live(live) => record(state, live.lines, !is_fault),
        Link::Minting { .. } => record(state, vec![line.clone()], !is_fault),
        Link::Idle => {}
    }
    close_cards(state);
    let tone = if is_fault { Tone::Warn } else { Tone::Good };
    state.notify(line, tone);
}

/// The card opens once the host waits at the splice, when nothing else is open; a tick tries
/// again while something is.
fn show_card(state: &mut State) {
    let is_due = matches!(
        &state.guest.link,
        Link::Live(live) if live.has_waited && live.url.is_some() && !live.is_turning_off
    );
    if is_due && state.overlay.is_none() && !state.is_shutting_down() && !state.should_quit {
        state.overlay = Some(Overlay::Guest);
    }
}

pub fn on_tick(state: &mut State) {
    show_card(state);
}

/// A link that closed takes its card with it, and the quit question about it.
fn close_cards(state: &mut State) {
    match state.overlay {
        Some(Overlay::Guest) => state.overlay = None,
        Some(Overlay::QuitGuest(_)) => super::quit::close_host_card(state),
        _ => {}
    }
}

/// A key while the card is open. Esc and Enter close it and forget the link; `x` turns the
/// link off; every other key leaves the card.
pub fn on_card_key(state: &mut State, key: KeyEvent) -> Vec<Effect> {
    match key.code {
        KeyCode::Esc | KeyCode::Enter => {
            let is_turning_off = state.guest.card().is_some_and(|card| card.is_turning_off);
            if let Link::Live(live) = &mut state.guest.link {
                live.url = None;
            }
            let text = if is_turning_off {
                words::TUI_TURNING_OFF
            } else {
                words::TUI_FORGOTTEN
            };
            state.notify(text, Tone::Muted);
            Vec::new()
        }
        KeyCode::Char('x') => {
            state.overlay = Some(Overlay::Guest);
            turn_off(state)
        }
        _ => {
            state.overlay = Some(Overlay::Guest);
            Vec::new()
        }
    }
}

/// Called by `join::begin_shutdown`: leaving stops the host and waits for its word.
pub fn stop_for_quit(state: &mut State) -> Vec<Effect> {
    if state.guest.has_work() {
        vec![Effect::Guest(Job::Stop)]
    } else {
        Vec::new()
    }
}

fn record(state: &mut State, lines: Vec<String>, has_succeeded: bool) {
    state.record(LogEntry {
        label: LABEL.into(),
        has_succeeded,
        lines,
    });
}

/// The interface's end of its guest-link host: one worker thread that holds the host and does
/// the jobs in order. Starting the host and minting block, so they run there and never on the
/// thread that draws. The worker ends when the interface's sender goes, and the host it still
/// holds then turns its links off as it is dropped.
pub struct GuestHandle {
    jobs: Sender<Job>,
}

impl GuestHandle {
    pub fn spawn(messages: &Sender<Msg>) -> Self {
        let (jobs, inbox) = mpsc::channel();
        let messages = messages.clone();
        thread::spawn(move || {
            let serve = || worker::serve(&inbox, &messages);
            if let Err(payload) = catch_unwind(AssertUnwindSafe(serve)) {
                let reason = format!("guest link: {}", panic_text(payload.as_ref()));
                let _ = messages.send(Msg::WorkerFailed(reason));
            }
        });
        Self { jobs }
    }

    pub fn send(&self, job: Job) {
        let _ = self.jobs.send(job);
    }
}

fn post(messages: &Sender<Msg>, report: Report) {
    // A closed channel means the interface already left.
    let _ = messages.send(Msg::Guest(report));
}

mod worker {
    use super::{post, Job, Report, SecretUrl, Step};
    use crate::host_guest::Asking;
    use crate::tui::app::Msg;
    use rdx_control::guest::{
        refusal_line, report_line, GuestLine, GuestLinkClient, GuestLinkClose, GuestReport,
    };
    use rdx_words::guest as words;
    use std::io;
    use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
    use std::time::{Duration, Instant};

    /// How often a worker that holds a link passes on what the host reported.
    const EVENT_POLL: Duration = Duration::from_millis(100);
    /// How long leaving waits for the host to say the link is off.
    const STOP_WAIT: Duration = Duration::from_secs(5);

    /// The connection of the live link, and the start it belongs to.
    struct Link {
        run: u64,
        may: words::GuestMay,
        client: GuestLinkClient,
        has_answered: bool,
        /// Its plan file's mode let others read it, which is said once the host answers.
        is_plan_readable_by_others: bool,
    }

    #[derive(Default)]
    struct Held {
        /// Where links are asked for, from the first `/host guest` until the interface leaves.
        asking: Option<Asking>,
        link: Option<Link>,
    }

    impl Held {
        fn holds_host(&self) -> bool {
            self.asking.as_ref().is_some_and(Asking::holds_screen)
        }
    }

    pub(super) fn serve(jobs: &Receiver<Job>, messages: &Sender<Msg>) {
        let mut held = Held::default();
        loop {
            let job = if held.link.is_some() {
                match jobs.recv_timeout(EVENT_POLL) {
                    Ok(job) => Some(job),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            } else {
                match jobs.recv() {
                    Ok(job) => Some(job),
                    Err(_) => return,
                }
            };
            if let Some(job) = job {
                run(job, &mut held, messages);
            }
            pass_on(&mut held, Duration::ZERO, messages);
        }
    }

    fn run(job: Job, held: &mut Held, messages: &Sender<Msg>) {
        match job {
            Job::Mint { run, command } => mint(run, &command, held, messages),
            Job::TurnOff { run } => {
                if let Some(link) = held.link.as_mut().filter(|link| link.run == run) {
                    let _ = link.client.turn_off();
                }
            }
            Job::Stop => {
                if let Some(link) = held.link.as_mut() {
                    let _ = link.client.turn_off();
                }
                let until = Instant::now() + STOP_WAIT;
                while held.link.is_some() && Instant::now() < until {
                    pass_on(held, EVENT_POLL, messages);
                }
                held.link = None;
                if let Some(asking) = held.asking.take() {
                    asking.finish();
                }
                post(messages, Report::Stopped);
            }
        }
    }

    fn mint(
        run: u64,
        command: &crate::host_guest::Command,
        held: &mut Held,
        messages: &Sender<Msg>,
    ) {
        let mut is_plan_readable_by_others = false;
        // A plan asked of the account comes over the network: here, never on the drawing
        // thread, and said in the interface's spelling of the sign-in.
        let sign_in = crate::tui::account::LOGIN;
        let asked = crate::host_guest::plan_for(command, sign_in).and_then(|plan| {
            is_plan_readable_by_others = plan.is_readable_by_others;
            if held.asking.is_none() {
                held.asking = Some(Asking::start()?);
            }
            let asking = held.asking.as_ref().expect("started above");
            asking.ask(command, &plan.bytes)
        });
        match asked {
            Ok(client) => {
                // What the link asks for: the card says only that its guest may be offered
                // sound, since no host has said yet whether it gives any.
                let may = words::GuestMay {
                    input: command.input,
                    sound: command.audio,
                };
                held.link = Some(Link {
                    run,
                    may,
                    client,
                    has_answered: false,
                    is_plan_readable_by_others,
                });
            }
            Err(text) => {
                let holds_host = held.holds_host();
                post(
                    messages,
                    Report::Refused {
                        run,
                        text,
                        holds_host,
                    },
                );
            }
        }
    }

    /// Passes on every word the host sent of the live link, waiting `wait` for the first.
    fn pass_on(held: &mut Held, wait: Duration, messages: &Sender<Msg>) {
        let holds_host = held.holds_host();
        let Some(link) = held.link.as_mut() else {
            return;
        };
        let mut wait = wait;
        loop {
            let line = match link.client.next(wait) {
                Ok(Some(line)) => line,
                Ok(None) => return,
                Err(error) => {
                    return gone(held, error.kind(), holds_host, messages);
                }
            };
            wait = Duration::ZERO;
            let run = link.run;
            if !link.has_answered {
                link.has_answered = true;
                if !matches!(line, GuestLine::Refused(_)) {
                    let may = link.may;
                    post(
                        messages,
                        Report::Minted {
                            run,
                            may,
                            holds_host,
                        },
                    );
                    if link.is_plan_readable_by_others {
                        let step = Step::Other;
                        let line = words::PLAN_READABLE_BY_OTHERS.into();
                        post(messages, Report::Event { run, step, line });
                    }
                }
            }
            match line {
                GuestLine::Report {
                    link: short,
                    report,
                } => {
                    let step = step_of(report);
                    let line = report_line(&short, report);
                    post(messages, Report::Event { run, step, line });
                    if matches!(step, Step::Closed { .. }) {
                        held.link = None;
                        return;
                    }
                }
                GuestLine::Ready { url, .. } => {
                    let url = SecretUrl(url);
                    post(messages, Report::Ready { run, url });
                }
                // Never shown: billing has not said it knows the link. Dropping the
                // connection turns the link off, and the interface hears it as a fault.
                GuestLine::Unregistered => {
                    let _ = link.client.turn_off();
                    held.link = None;
                    let step = Step::Closed { is_fault: true };
                    let line = words::LINK_UNREGISTERED.into();
                    return post(messages, Report::Event { run, step, line });
                }
                GuestLine::Refused(refusal) => {
                    held.link = None;
                    let text = refusal_line(refusal);
                    return post(
                        messages,
                        Report::Refused {
                            run,
                            text,
                            holds_host,
                        },
                    );
                }
            }
        }
    }

    /// The host closed or broke the link's connection without its last word: before any answer
    /// no link was minted (`Report::Refused`), and after one the live link closed with a fault.
    fn gone(held: &mut Held, error_kind: io::ErrorKind, holds_host: bool, messages: &Sender<Msg>) {
        let Some(link) = held.link.take() else {
            return;
        };
        let run = link.run;
        let report = if !link.has_answered {
            let text = if error_kind == io::ErrorKind::UnexpectedEof {
                words::HOST_UNANSWERED
            } else {
                words::HOST_LOST
            }
            .into();
            Report::Refused {
                run,
                text,
                holds_host,
            }
        } else {
            let step = Step::Closed { is_fault: true };
            let line = words::HOST_LOST.into();
            Report::Event { run, step, line }
        };
        post(messages, report);
    }

    fn step_of(report: GuestReport) -> Step {
        match report {
            GuestReport::Waiting => Step::Waiting,
            GuestReport::Admitted { .. } => Step::GuestIn,
            GuestReport::SessionEnded { .. } => Step::GuestOut,
            GuestReport::Closed { close } => Step::Closed {
                is_fault: matches!(
                    close,
                    GuestLinkClose::ScreenFailed
                        | GuestLinkClose::HostStopped
                        | GuestLinkClose::BillingRefused(_)
                ),
            },
            GuestReport::Dialing
            | GuestReport::Registered
            | GuestReport::BillingUnreachable
            | GuestReport::Unreachable { .. }
            | GuestReport::SpliceClosed
            | GuestReport::NotAdmitted { .. } => Step::Other,
        }
    }

    #[cfg(all(test, unix))]
    mod tests {
        use super::*;
        use rdx_control::guest::GuestOpen;
        use std::io::Write;
        use std::os::unix::net::UnixStream;
        use std::sync::mpsc;

        fn opened_link(has_answered: bool) -> (Held, UnixStream) {
            let (client_end, server_end) = UnixStream::pair().unwrap();
            let open = GuestOpen {
                splice: "ws://127.0.0.1:9",
                page: "http://127.0.0.1:9",
                plan: &[0; 4],
                seconds: 60,
                input: false,
                audio: false,
                mic: false,
                billing: None,
            };
            let client = GuestLinkClient::open(client_end, &open).unwrap();
            let held = Held {
                asking: None,
                link: Some(Link {
                    run: 1,
                    may: words::GuestMay::default(),
                    client,
                    has_answered,
                    is_plan_readable_by_others: false,
                }),
            };
            (held, server_end)
        }

        /// Any I/O error before the host's first answer (not only `UnexpectedEof`, e.g.
        /// `InvalidData`) emits `Report::Refused` so the reducer exits `Link::Minting` cleanly
        /// instead of wedging `/host guest` and `/host guest off`.
        #[test]
        fn pre_answer_io_errors_refuse_minting_and_post_answer_errors_close_live_link() {
            let (tx, rx) = mpsc::channel();
            // InvalidData before first answer -> Report::Refused with HOST_LOST.
            let (mut held, mut server) = opened_link(false);
            server.write_all(b"not json\n").unwrap();
            pass_on(&mut held, Duration::from_secs(1), &tx);
            assert!(held.link.is_none());
            match rx.try_recv().unwrap() {
                Msg::Guest(Report::Refused {
                    run: 1,
                    text,
                    holds_host: false,
                }) => assert_eq!(text, words::HOST_LOST),
                other => panic!("expected Refused, got {other:?}"),
            }

            // UnexpectedEof before first answer -> Report::Refused with HOST_UNANSWERED.
            let (mut held, server) = opened_link(false);
            drop(server);
            pass_on(&mut held, Duration::from_secs(1), &tx);
            assert!(held.link.is_none());
            match rx.try_recv().unwrap() {
                Msg::Guest(Report::Refused {
                    run: 1,
                    text,
                    holds_host: false,
                }) => assert_eq!(text, words::HOST_UNANSWERED),
                other => panic!("expected Refused, got {other:?}"),
            }

            // InvalidData after first answer -> Report::Event(Step::Closed { is_fault: true }).
            let (mut held, mut server) = opened_link(true);
            server.write_all(b"not json\n").unwrap();
            pass_on(&mut held, Duration::from_secs(1), &tx);
            assert!(held.link.is_none());
            match rx.try_recv().unwrap() {
                Msg::Guest(Report::Event {
                    run: 1,
                    step: Step::Closed { is_fault: true },
                    line,
                }) => assert_eq!(line, words::HOST_LOST),
                other => panic!("expected Closed event, got {other:?}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::{init, update};
    use ratatui::crossterm::event::KeyModifiers;
    use ratatui::layout::Size;
    use std::time::{Duration, Instant};

    const URL: &str = "http://127.0.0.1:9/g/ABCDEFGHIJKLMNOPQRSTUVWXYZ#secret";
    const FLAGS: &str = "--page http://127.0.0.1:9 --splice ws://127.0.0.1:9 --plan plan.bin";

    fn state() -> State {
        init(Instant::now(), Size::new(100, 30)).0
    }

    fn chord(state: &mut State, code: KeyCode, modifiers: KeyModifiers) -> Vec<Effect> {
        let key = KeyEvent::new(code, modifiers);
        let at = state.now;
        update(state, Msg::Key { key, at })
    }

    fn key(state: &mut State, code: KeyCode) -> Vec<Effect> {
        chord(state, code, KeyModifiers::NONE)
    }

    /// Types `input` into the palette and runs it; only what it asks of the guest worker.
    fn palette(state: &mut State, input: &str) -> Vec<Effect> {
        key(state, KeyCode::Char('/'));
        for letter in input.chars() {
            key(state, KeyCode::Char(letter));
        }
        let mut effects = key(state, KeyCode::Enter);
        effects.retain(|effect| matches!(effect, Effect::Guest(_)));
        effects
    }

    fn report(state: &mut State, report: Report) -> Vec<Effect> {
        let mut effects = update(state, Msg::Guest(report));
        effects.retain(|effect| matches!(effect, Effect::Guest(_)));
        effects
    }

    fn event(state: &mut State, step: Step, line: &str) {
        let line = line.to_owned();
        report(state, Report::Event { run: 1, step, line });
    }

    /// The worker's word that the host took link 1, from a worker that holds a host of its
    /// own (Linux) unless `holds_host` says otherwise (a Mac, whose RDX Host serves the link).
    fn minted_by(state: &mut State, holds_host: bool) {
        let may = words::GuestMay::default();
        let run = 1;
        report(
            state,
            Report::Minted {
                run,
                may,
                holds_host,
            },
        );
    }

    fn minted(state: &mut State) {
        minted_by(state, true);
    }

    /// The host sends the link's address once it waits at the splice.
    fn waited(state: &mut State) {
        event(state, Step::Waiting, &words::waiting("ABCD"));
        let url = SecretUrl(Zeroizing::new(URL.to_owned()));
        report(state, Report::Ready { run: 1, url });
    }

    fn tick(state: &mut State, after: Duration) {
        let now = state.now + after;
        update(state, Msg::Tick(now));
    }

    fn notice(state: &State) -> Option<&str> {
        state.notice.as_ref().map(|notice| notice.text.as_str())
    }

    fn shown_url(state: &State) -> Option<&str> {
        let is_open = state.overlay == Some(Overlay::Guest);
        is_open
            .then(|| state.guest.card().map(|card| card.url))
            .flatten()
    }

    /// A state with link 1 minted and waiting at the splice, its card closed.
    fn waiting_link() -> State {
        let mut state = state();
        palette(&mut state, &format!("host guest {FLAGS}"));
        minted(&mut state);
        waited(&mut state);
        key(&mut state, KeyCode::Esc);
        state
    }

    /// The link is the host's to give: the card opens only once the host says it waits at
    /// the splice, outlasts every notice, and forgets the link when it is closed.
    #[test]
    fn the_card_shows_the_link_once_the_host_waits_and_until_it_is_closed() {
        let mut state = state();
        let asked = palette(&mut state, &format!("host guest {FLAGS}"));
        assert!(
            matches!(&asked[..], [Effect::Guest(Job::Mint { run: 1, .. })]),
            "one mint: {asked:?}"
        );
        assert!(palette(&mut state, &format!("host guest {FLAGS}")).is_empty());
        assert_eq!(notice(&state), Some(words::TUI_ONE_LINK));

        minted(&mut state);
        event(&mut state, Step::Other, &words::dialing("ABCD"));
        assert_eq!(shown_url(&state), None);
        event(&mut state, Step::Waiting, &words::waiting("ABCD"));
        assert_eq!(shown_url(&state), None, "not before the host sends it");
        let url = SecretUrl(Zeroizing::new(URL.to_owned()));
        report(&mut state, Report::Ready { run: 1, url });
        assert_eq!(shown_url(&state), Some(URL));

        key(&mut state, KeyCode::Char('j'));
        state.notify("Something else happened.", Tone::Good);
        tick(&mut state, Duration::from_secs(3600));
        assert_eq!(shown_url(&state), Some(URL));

        key(&mut state, KeyCode::Esc);
        assert_eq!(
            (state.overlay.as_ref(), state.guest.card().is_some()),
            (None, false)
        );
        event(&mut state, Step::Waiting, &words::waiting("ABCD"));
        tick(&mut state, Duration::from_secs(1));
        assert_eq!(state.overlay, None);
        assert!(state.guest.is_live());
        let logged = state.log.iter().flat_map(|entry| &entry.lines);
        assert!(logged.into_iter().all(|line| !line.contains("secret")));
    }

    /// `x` in the card and `/host guest off` ask the worker to turn the link off; the link
    /// and its card go only when the host says the link is off.
    #[test]
    fn a_link_is_turned_off_by_its_card_or_the_palette_and_goes_at_the_hosts_word() {
        let mut state = state();
        palette(&mut state, &format!("host guest {FLAGS}"));
        minted(&mut state);
        waited(&mut state);
        assert_eq!(
            key(&mut state, KeyCode::Char('x'))
                .into_iter()
                .filter(|effect| matches!(effect, Effect::Guest(_)))
                .collect::<Vec<_>>(),
            [Effect::Guest(Job::TurnOff { run: 1 })]
        );
        assert_eq!(state.overlay, Some(Overlay::Guest));
        assert!(state.guest.is_live());
        event(
            &mut state,
            Step::Closed { is_fault: false },
            &words::closed_off("ABCD"),
        );
        assert_eq!(
            (state.overlay.as_ref(), state.guest.is_live()),
            (None, false)
        );
        assert_eq!(notice(&state), Some(words::closed_off("ABCD").as_str()));
        assert_eq!(
            state.log.front().map(|entry| entry.label.as_str()),
            Some(LABEL)
        );

        assert!(palette(&mut state, "host guest off").is_empty());
        assert_eq!(notice(&state), Some(words::TUI_NO_LINK));
        let asked = palette(&mut state, &format!("host guest {FLAGS}"));
        assert!(matches!(
            &asked[..],
            [Effect::Guest(Job::Mint { run: 2, .. })]
        ));
        let off = palette(&mut state, "host guest off");
        assert_eq!(off, [Effect::Guest(Job::TurnOff { run: 2 })]);
    }

    /// A host that would not start or mint says why in its own sentence and holds no link, so
    /// the next `/host guest` is asked of it again.
    #[test]
    fn a_refused_link_says_why_and_leaves_the_interface_free_for_the_next() {
        let mut state = state();
        palette(&mut state, &format!("host guest {FLAGS}"));
        let text = words::HOST_NOT_SERVED.to_owned();
        let holds_host = false;
        report(
            &mut state,
            Report::Refused {
                run: 1,
                text,
                holds_host,
            },
        );
        assert_eq!(notice(&state), Some(words::HOST_NOT_SERVED));
        assert!(!state.guest.is_live());
        let asked = palette(&mut state, &format!("host guest {FLAGS}"));
        assert!(matches!(
            &asked[..],
            [Effect::Guest(Job::Mint { run: 2, .. })]
        ));
    }

    /// A `Step::Closed` event arriving while still in `Link::Minting` clears the link cleanly
    /// so `/host guest` and `/host guest off` can never wedge.
    #[test]
    fn a_closed_event_while_minting_returns_to_idle() {
        let mut state = state();
        palette(&mut state, &format!("host guest {FLAGS}"));
        assert!(state.guest.is_live());
        event(
            &mut state,
            Step::Closed { is_fault: true },
            words::HOST_LOST,
        );
        assert!(!state.guest.is_live());
        assert_eq!(notice(&state), Some(words::HOST_LOST));
        assert!(palette(&mut state, "host guest off").is_empty());
        assert_eq!(notice(&state), Some(words::TUI_NO_LINK));
        let asked = palette(&mut state, &format!("host guest {FLAGS}"));
        assert!(matches!(
            &asked[..],
            [Effect::Guest(Job::Mint { run: 2, .. })]
        ));
    }

    /// A link asked off before the worker minted it never shows its card.
    #[test]
    fn a_link_turned_off_while_it_is_minted_is_never_shown() {
        let mut state = state();
        palette(&mut state, &format!("host guest {FLAGS}"));
        assert_eq!(
            palette(&mut state, "host guest off"),
            [Effect::Guest(Job::TurnOff { run: 1 })]
        );
        minted(&mut state);
        waited(&mut state);
        tick(&mut state, Duration::from_secs(1));
        assert_eq!(
            (state.overlay.as_ref(), state.guest.card().is_some()),
            (None, false)
        );
    }

    /// Quitting with a link live asks first, and leaving stops the host and waits for it,
    /// also once the link has closed and the host still holds the screen.
    #[test]
    fn quitting_with_a_link_live_asks_first_and_waits_for_the_host_to_stop() {
        let mut state = waiting_link();
        chord(&mut state, KeyCode::Char('q'), KeyModifiers::CONTROL);
        assert!(matches!(state.overlay, Some(Overlay::QuitGuest(_))));
        key(&mut state, KeyCode::Enter);
        assert!(!state.is_shutting_down() && state.overlay.is_none());

        chord(&mut state, KeyCode::Char('q'), KeyModifiers::CONTROL);
        key(&mut state, KeyCode::Up);
        let mut effects = key(&mut state, KeyCode::Enter);
        effects.retain(|effect| matches!(effect, Effect::Guest(_)));
        assert_eq!(effects, [Effect::Guest(Job::Stop)]);
        assert!(state.is_shutting_down() && !state.should_quit);
        report(&mut state, Report::Stopped);
        assert!(state.should_quit);

        // Once the link has closed, leaving waits only for a host the worker holds itself.
        for holds_host in [true, false] {
            let mut leaving = self::state();
            palette(&mut leaving, &format!("host guest {FLAGS}"));
            minted_by(&mut leaving, holds_host);
            waited(&mut leaving);
            event(
                &mut leaving,
                Step::Closed { is_fault: false },
                &words::closed_expired("ABCD"),
            );
            chord(&mut leaving, KeyCode::Char('q'), KeyModifiers::CONTROL);
            let mut effects = chord(&mut leaving, KeyCode::Char('q'), KeyModifiers::CONTROL);
            effects.retain(|effect| matches!(effect, Effect::Guest(_)));
            let stops = if holds_host {
                vec![Effect::Guest(Job::Stop)]
            } else {
                Vec::new()
            };
            assert_eq!(effects, stops, "holds_host={holds_host}");
            assert_eq!(leaving.should_quit, !holds_host, "holds_host={holds_host}");
        }
    }
}
