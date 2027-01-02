//! The join behind a row's Connect: the app bridge's typed join (binding design D-3,
//! `rdx_control::app_bridge::Request::Join`), on macOS, Linux and Windows alike. The row's
//! target goes to the trusted `rdx` as a typed [`JoinTarget`], never as text it would read; the
//! join's steps come back typed, and each end is worded here from `rdx-words`
//! ([`super::failure`]). Nothing `rdx` prints is read, no `rdx join` is started, and no
//! console is opened: `rdx_app::bridge::Client` starts `rdx app-bridge` without one on
//! Windows, and the bridge never prompts (`crates/rdx/src/app_bridge/join.rs`).
//!
//! Each attempt runs on a thread of its own ([`Workers::run`]), which finds the trusted `rdx`
//! (on macOS that checks code signatures, so never on the main thread), follows the bridge to
//! its last step and lets go of it there: letting go waits for the bridge to end
//! (`JoinStream`'s drop). The worker then lets go of the join's hold on the directory, tells
//! the row's last state, and tells that the join ended, in that order, on one channel that a
//! task on the main thread reads ([`listen`]). That task counts the joins pending into the
//! interface's slot, which is kept while one is, and clears a row's "opened" line a few
//! seconds after it appeared.

use super::failure::{End, failed, failure};
use super::target::join_target;
use super::{ConnectRequest, ConnectUpdate, Connector};
use crate::faults::Faults;
use crate::slot;
use gpui::{App, AsyncApp};
use rdx_app_chrome::connect::ConnectState;
use rdx_control::app_bridge::{AppId, Fault, JoinEvent as Step, JoinFailure, JoinTarget};
use rdx_ops::ops_client::{DetailedJoinEvent, JoinFailureDetail, JoinStop, JoinStream, OpsClient};
use rdx_viewer_core::facade::{PlatformServices, SavedLanHost, SavedLanHostsError, Target};
use rdx_words::interface as words;
use std::collections::BTreeMap;
use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How long a row says its join opened in a new window before the line clears.
const OPENED_FOR: Duration = Duration::from_secs(4);

/// The `Launching` step, as a [`Timeline`] notes it.
const LAUNCHING: &str = "launching";

/// What starts a join (`rdx_app::bridge::Client`).
pub trait Bridge {
    type Stream: Stream;
    fn join(
        &self,
        target: &JoinTarget,
        display: Option<u8>,
        app: Option<&AppId>,
    ) -> Result<Self::Stream, Fault>;
}

/// One join's steps as the bridge says them (`rdx_app::bridge::JoinStream`). Letting go of it
/// lets go of the bridge, waiting for it to end.
pub trait Stream {
    type Stop: Stop;
    fn next_event(&mut self) -> Result<Step, Fault>;
    fn next_detailed_event(&mut self) -> Result<DetailedJoinEvent, Fault> {
        Ok(match self.next_event()? {
            Step::Preparing => DetailedJoinEvent::Preparing,
            Step::Launching => DetailedJoinEvent::Launching,
            Step::HandedOver => DetailedJoinEvent::HandedOver,
            Step::Failed { kind } => DetailedJoinEvent::Failed(JoinFailureDetail {
                kind,
                tailscale: None,
            }),
        })
    }
    /// What cancels the join from another thread. It holds the bridge's input, so dropping it
    /// unused cancels too: it is taken only to be kept for the interface's Quit.
    fn stopper(&mut self) -> Option<Self::Stop>;
}

/// What cancels a join from another thread (`rdx_app::bridge::JoinStop`).
pub trait Stop: Send + 'static {
    fn stop(self);
}

/// What starts a join in production (`OpsClient`), or a development fault's in-process stand-in.
enum LiveJoin {
    Ops(OpsClient),
    #[cfg(feature = "development")]
    FailStart,
    #[cfg(feature = "development")]
    FailUnsaid,
}

enum LiveJoinStream {
    Ops(JoinStream),
    #[cfg(feature = "development")]
    Unsaid,
}

enum LiveJoinStop {
    Ops(JoinStop),
    #[cfg(feature = "development")]
    Noop,
}

impl Bridge for LiveJoin {
    type Stream = LiveJoinStream;
    fn join(
        &self,
        target: &JoinTarget,
        display: Option<u8>,
        app: Option<&AppId>,
    ) -> Result<LiveJoinStream, Fault> {
        match self {
            Self::Ops(client) => OpsClient::join(client, target, display, app)
                .map(LiveJoinStream::Ops)
                .map_err(|_| Fault::Failed),
            #[cfg(feature = "development")]
            Self::FailStart => Err(Fault::Failed),
            #[cfg(feature = "development")]
            Self::FailUnsaid => Ok(LiveJoinStream::Unsaid),
        }
    }
}

impl Stream for LiveJoinStream {
    type Stop = LiveJoinStop;
    fn next_event(&mut self) -> Result<Step, Fault> {
        match self {
            Self::Ops(stream) => JoinStream::next_event(stream).ok_or(Fault::Failed),
            #[cfg(feature = "development")]
            Self::Unsaid => Err(Fault::Failed),
        }
    }
    fn next_detailed_event(&mut self) -> Result<DetailedJoinEvent, Fault> {
        match self {
            Self::Ops(stream) => JoinStream::next_detailed_event(stream).ok_or(Fault::Failed),
            #[cfg(feature = "development")]
            Self::Unsaid => Err(Fault::Failed),
        }
    }
    fn stopper(&mut self) -> Option<LiveJoinStop> {
        match self {
            Self::Ops(stream) => JoinStream::stopper(stream).map(LiveJoinStop::Ops),
            #[cfg(feature = "development")]
            Self::Unsaid => Some(LiveJoinStop::Noop),
        }
    }
}

impl Stop for LiveJoinStop {
    fn stop(self) {
        match self {
            Self::Ops(stop) => JoinStop::stop(stop),
            #[cfg(feature = "development")]
            Self::Noop => {}
        }
    }
}

/// What a join's worker tells the main thread, in the order it happened.
#[derive(Debug, PartialEq, Eq)]
enum Word {
    /// The row's last state for the attempt.
    Update(ConnectUpdate),
    /// The join has ended: it is pending no more.
    Ended,
}

/// How a worker gets the `rdx` it asks: `Client::find`, or a development fault's program.
type Find<B> = Box<dyn Fn() -> Result<B, Fault> + Send + Sync>;

/// The saved LAN hosts, read without the pairing store's outbound role.
type Saved = Box<dyn Fn() -> Result<Vec<SavedLanHost>, SavedLanHostsError> + Send + Sync>;

/// What every join's worker shares.
struct Workers<B> {
    find: Find<B>,
    saved: Saved,
    cancels: Cancels,
    words: async_channel::Sender<Word>,
}

/// One attempt, as its worker takes it. `app` is the one application it shows alone, if any;
/// `hold` is what the join holds of the directory.
struct Job<H> {
    row_id: String,
    attempt: u64,
    target: Target,
    app: Option<AppId>,
    hold: H,
}

impl<B: Bridge> Workers<B> {
    /// One attempt from its target to its end, on the join's own thread. The join's hold is
    /// let go of once the bridge has been, before the row's last state is told; that the join
    /// ended is told last, also when the join panicked. A join that panicked after the bridge
    /// said `Launching` is unconfirmed, as one that ended unsaid then ([`super::failure`]).
    fn run<H>(&self, job: Job<H>) {
        let _ended = Ending(&self.words);
        let Job {
            row_id,
            attempt,
            target,
            app,
            hold,
        } = job;
        let mut timeline = Timeline::new(attempt);
        let joined = catch_unwind(AssertUnwindSafe(|| {
            self.join(&row_id, attempt, target, app.as_ref(), hold, &mut timeline)
        }));
        let state = joined.unwrap_or_else(|_| {
            timeline.end("Panic");
            if timeline.has_launched() {
                failed(words::JOIN_UNCONFIRMED, false)
            } else {
                failed(words::JOIN_FAILED, true)
            }
        });
        // Closed only once the app has ended; nothing is left to tell then.
        let _ = self.words.try_send(Word::Update(ConnectUpdate {
            row_id,
            attempt,
            state,
        }));
        // Standard error may be closed; the line is evidence, never a reason to fail.
        let _ = writeln!(std::io::stderr(), "{}", timeline.line());
    }

    /// The join to its end. `hold` is let go of after the bridge, before this returns.
    fn join<H>(
        &self,
        row_id: &str,
        attempt: u64,
        target: Target,
        app: Option<&AppId>,
        hold: H,
        timeline: &mut Timeline,
    ) -> ConnectState {
        let state = match join_target(target, &*self.saved) {
            Ok(target) => self.hand_off(row_id, attempt, &target, app, timeline),
            Err(state) => {
                timeline.end("TargetRefused");
                state
            }
        };
        drop(hold);
        state
    }

    /// Finds the `rdx` to ask, starts its bridge for `target` (showing `app` alone, if any) and
    /// follows it to its last step. The bridge is let go of before this returns: it has ended,
    /// or is ended past its grace (`JoinStream`'s drop).
    fn hand_off(
        &self,
        row_id: &str,
        attempt: u64,
        target: &JoinTarget,
        app: Option<&AppId>,
        timeline: &mut Timeline,
    ) -> ConnectState {
        let bridge = match (self.find)() {
            Ok(bridge) => bridge,
            Err(fault) => return timeline.ended(End::NotFound(fault)),
        };
        // Nothing is started once the interface quits; `Cancels::keep` stops a join that
        // begins as it does.
        if self.cancels.is_quitting() {
            timeline.end("Quitting");
            return failure(&End::failed(JoinFailure::Canceled));
        }
        let mut stream = match bridge.join(target, None, app) {
            Ok(stream) => stream,
            Err(fault) => return timeline.ended(End::NotStarted(fault)),
        };
        let Some(stop) = stream.stopper() else {
            return timeline.ended(End::NotStarted(Fault::Failed));
        };
        // Declared after the stream, so an unwind lets go of the stop (closing the bridge's
        // input) before the stream waits for the bridge to end.
        let kept = self
            .cancels
            .keep(row_id.to_owned(), attempt, Box::new(move || stop.stop()));
        let mut on_stage = |state: ConnectState| {
            let _ = self.words.try_send(Word::Update(ConnectUpdate {
                row_id: row_id.to_owned(),
                attempt,
                state,
            }));
        };
        let followed = follow(&mut stream, timeline, &mut on_stage);
        drop(kept);
        drop(stream);
        timeline.let_go();
        match followed {
            Ok(()) => ConnectState::Opened,
            Err(end) => failure(&end),
        }
    }
}

/// Reads the join's steps to its last: `Ok` once the app took the session over.
fn follow<S: Stream>(
    stream: &mut S,
    timeline: &mut Timeline,
    on_stage: &mut dyn FnMut(ConnectState),
) -> Result<(), End> {
    let mut has_launched = false;
    loop {
        match stream.next_detailed_event() {
            Ok(DetailedJoinEvent::Preparing) => {
                timeline.step("preparing");
                on_stage(ConnectState::Preparing);
            }
            Ok(DetailedJoinEvent::Launching) => {
                has_launched = true;
                timeline.step(LAUNCHING);
                on_stage(ConnectState::Launching);
            }
            Ok(DetailedJoinEvent::HandedOver) => {
                timeline.end("HandedOver");
                return Ok(());
            }
            Ok(DetailedJoinEvent::Failed(detail)) => {
                match detail.tailscale {
                    Some(ts) => timeline.end(&format!("Failed({:?}/{ts:?})", detail.kind)),
                    None => timeline.end(&format!("Failed({:?})", detail.kind)),
                }
                return Err(End::Failed(detail));
            }
            // The bridge ended unsaid, said something unreadable, or is another version.
            Err(fault) => {
                timeline.end(&format!("Unsaid({fault:?})"));
                return Err(End::Unsaid {
                    fault,
                    has_launched,
                });
            }
        }
    }
}

/// Tells the main thread a join ended as it is dropped, however the worker ends.
struct Ending<'a>(&'a async_channel::Sender<Word>);

impl Drop for Ending<'_> {
    fn drop(&mut self) {
        let _ = self.0.try_send(Word::Ended);
    }
}

/// When each step of one attempt was seen, in milliseconds from its worker's start, for the
/// one line said on standard error as it ends. It names no device, address or sentence: only
/// the steps, the bridge's fault or failure kind, and the moments.
struct Timeline {
    attempt: u64,
    started: Instant,
    /// The first moment of each step the bridge said; a step said again is not noted again.
    steps: Vec<(&'static str, u128)>,
    end: Option<(String, u128)>,
    let_go: Option<u128>,
}

impl Timeline {
    fn new(attempt: u64) -> Self {
        Self {
            attempt,
            started: Instant::now(),
            steps: Vec::new(),
            end: None,
            let_go: None,
        }
    }

    fn now(&self) -> u128 {
        self.started.elapsed().as_millis()
    }

    fn step(&mut self, step: &'static str) {
        if !self.steps.iter().any(|(seen, _)| *seen == step) {
            self.steps.push((step, self.now()));
        }
    }

    /// The bridge said `Launching`: the app may hold the session.
    fn has_launched(&self) -> bool {
        self.steps.iter().any(|(step, _)| *step == LAUNCHING)
    }

    fn end(&mut self, end: &str) {
        self.end = Some((end.to_owned(), self.now()));
    }

    /// Notes `end` and gives the row's state for it.
    fn ended(&mut self, end: End) -> ConnectState {
        let words = match &end {
            End::NotFound(fault) => format!("NotFound({fault:?})"),
            End::NotStarted(fault) => format!("NotStarted({fault:?})"),
            End::Unsaid { fault, .. } => format!("Unsaid({fault:?})"),
            End::Failed(kind) => format!("Failed({kind:?})"),
        };
        self.end(&words);
        failure(&end)
    }

    /// The bridge has been let go of: it ended, or was ended past its grace.
    fn let_go(&mut self) {
        self.let_go = Some(self.now());
    }

    /// `[interface join] attempt 3: preparing 16 ms, launching 1097 ms, ended HandedOver at
    /// 2107 ms, let go at 2109 ms`.
    fn line(&self) -> String {
        let mut parts: Vec<String> = self
            .steps
            .iter()
            .map(|(step, ms)| format!("{step} {ms} ms"))
            .collect();
        if let Some((end, ms)) = &self.end {
            parts.push(format!("ended {end} at {ms} ms"));
        }
        if let Some(ms) = self.let_go {
            parts.push(format!("let go at {ms} ms"));
        }
        format!(
            "[interface join] attempt {}: {}",
            self.attempt,
            parts.join(", ")
        )
    }
}

/// The connector the app runs with: the app bridge's typed join. `faults` may point it at a
/// program that cannot start (`connect-spawn`) or at one that starts and says nothing
/// (`connect-bridge`), so the real path's failures can be seen.
///
/// It counts its pending joins into the slot as each starts and ends, and stops every join
/// under way when the app quits.
pub fn connector(
    faults: Faults,
    services: Option<Arc<dyn PlatformServices>>,
    updates: async_channel::Sender<ConnectUpdate>,
    cx: &mut App,
) -> Box<dyn Connector> {
    let (words, heard) = async_channel::unbounded();
    let workers = Arc::new(Workers {
        find: finder(faults),
        saved: saved_hosts(services),
        cancels: Cancels::new(),
        words,
    });
    listen(heard, updates.clone(), cx);
    let quitting = Arc::clone(&workers);
    cx.on_app_quit(move |_| {
        // Each closes a bridge's input; nothing is waited for.
        quitting.cancels.cancel_all();
        async {}
    })
    .detach();
    Box::new(Joins { workers, updates })
}

/// The connector, on the main thread.
struct Joins<B> {
    workers: Arc<Workers<B>>,
    updates: async_channel::Sender<ConnectUpdate>,
}

impl<B: Bridge + 'static> Connector for Joins<B> {
    fn connect(&self, request: ConnectRequest, cx: &mut App) {
        // Counted before anything starts, so the interface is kept from the join's start.
        slot::adjust_pending_joins(1, cx);
        let ConnectRequest {
            row_id,
            attempt,
            target,
            app,
            hold,
        } = request;
        let job = Job {
            row_id: row_id.clone(),
            attempt,
            target,
            app,
            hold,
        };
        let workers = Arc::clone(&self.workers);
        let started = std::thread::Builder::new()
            .name("rdx-interface-join".into())
            .spawn(move || workers.run(job));
        if started.is_err() {
            // The job, its hold with it, went with the thread that was not made.
            let _ = self.updates.try_send(ConnectUpdate {
                row_id,
                attempt,
                state: failed(words::JOIN_FAILED, true),
            });
            slot::adjust_pending_joins(-1, cx);
        }
    }

    fn cancel(&self, row_id: &str, attempt: u64) {
        self.workers.cancels.cancel_attempt(row_id, attempt);
    }
}

/// Reads what the workers tell on the main thread, for the app's life: each row's last state
/// goes to the home window (closed once the window is gone, when nothing is left to tell), an
/// "opened" line is cleared [`OPENED_FOR`] later, and each join that ended is counted out of
/// the slot. The clearing keeps nothing alive: the join was counted out as it ended.
fn listen(
    heard: async_channel::Receiver<Word>,
    updates: async_channel::Sender<ConnectUpdate>,
    cx: &mut App,
) {
    cx.spawn(async move |cx: &mut AsyncApp| {
        while let Ok(word) = heard.recv().await {
            match word {
                Word::Update(update) => {
                    if update.state == ConnectState::Opened {
                        clear_later(&update, &updates, cx);
                    }
                    let _ = updates.try_send(update);
                }
                Word::Ended => cx.update(|cx| slot::adjust_pending_joins(-1, cx)),
            }
        }
    })
    .detach();
}

/// Tells the row idle [`OPENED_FOR`] after its join opened; a later attempt of the row is
/// not touched (`Connects::apply`).
fn clear_later(
    opened: &ConnectUpdate,
    updates: &async_channel::Sender<ConnectUpdate>,
    cx: &AsyncApp,
) {
    let idle = ConnectUpdate {
        row_id: opened.row_id.clone(),
        attempt: opened.attempt,
        state: ConnectState::Idle,
    };
    let updates = updates.clone();
    cx.spawn(async move |cx: &mut AsyncApp| {
        cx.background_executor().timer(OPENED_FOR).await;
        let _ = updates.try_send(idle);
    })
    .detach();
}

/// How a worker gets the in-process join client, or a development fault's failure mode.
fn finder(faults: Faults) -> Find<LiveJoin> {
    #[cfg(feature = "development")]
    {
        if faults.is_connect_spawn() {
            return Box::new(|| Ok(LiveJoin::FailStart));
        }
        if faults.is_connect_bridge() {
            return Box::new(|| Ok(LiveJoin::FailUnsaid));
        }
    }
    let _ = faults;
    Box::new(|| Ok(LiveJoin::Ops(OpsClient::new())))
}

/// The saved LAN hosts, for a saved pairing's id, read without the pairing store's outbound
/// role (binding design D-2: the viewer owns the role, the interface borrows it), so a viewer
/// whose LAN session holds it does not hold up a LAN Connect. It reads the disk, on the
/// join's own thread.
fn saved_hosts(services: Option<Arc<dyn PlatformServices>>) -> Saved {
    let services = services.or_else(|| {
        rdx_app::platform(Arc::new(crate::directory::StderrLog))
            .inspect_err(|error| eprintln!("The saved pairings could not be read: {error}"))
            .ok()
    });
    Box::new(move || {
        let services = services.as_ref().ok_or(SavedLanHostsError::Internal)?;
        let keyed = rdx_viewer_core::facade::saved_lan_hosts_unlocked(Arc::clone(services))?;
        Ok(keyed.into_iter().map(|keyed| keyed.host).collect())
    })
}

type Cancel = Box<dyn FnOnce() + Send>;

/// The joins under way, by what cancels each, until the interface quits.
struct Cancels(Mutex<Cancelling>);

struct Cancelling {
    is_quitting: bool,
    next: u64,
    cancels: BTreeMap<u64, (String, u64, Cancel)>,
}

impl Cancels {
    fn new() -> Self {
        Self(Mutex::new(Cancelling {
            is_quitting: false,
            next: 0,
            cancels: BTreeMap::new(),
        }))
    }

    /// The interface quits: every join under way is cancelled, and so is every join that
    /// begins from now on.
    fn cancel_all(&self) {
        let cancels = {
            let mut state = self.state();
            state.is_quitting = true;
            std::mem::take(&mut state.cancels)
        };
        // Called with no lock held: each closes a bridge's input.
        for (_, _, cancel) in cancels.into_values() {
            cancel();
        }
    }

    /// Cancels the in-flight join matching `(row_id, attempt)`, if still running.
    fn cancel_attempt(&self, row_id: &str, attempt: u64) {
        let found = {
            let mut state = self.state();
            let key = state
                .cancels
                .iter()
                .find(|(_, (r, a, _))| r == row_id && *a == attempt)
                .map(|(k, _)| *k);
            key.and_then(|k| state.cancels.remove(&k))
        };
        if let Some((_, _, cancel)) = found {
            cancel();
        }
    }

    fn is_quitting(&self) -> bool {
        self.state().is_quitting
    }

    /// Keeps `cancel` until the answer is dropped, or, once the interface quits, calls it at
    /// once (a join that began as the interface quit).
    fn keep(&self, row_id: String, attempt: u64, cancel: Cancel) -> Kept<'_> {
        let refused = {
            let mut state = self.state();
            if !state.is_quitting {
                let ticket = state.next;
                state.next = state.next.wrapping_add(1);
                state.cancels.insert(ticket, (row_id, attempt, cancel));
                return Kept {
                    cancels: self,
                    ticket: Some(ticket),
                };
            }
            cancel
        };
        refused();
        Kept {
            cancels: self,
            ticket: None,
        }
    }

    /// Lets go of a join's cancel; it is dropped with no lock held.
    fn forget(&self, ticket: u64) {
        let cancel = self.state().cancels.remove(&ticket);
        drop(cancel);
    }

    fn state(&self) -> MutexGuard<'_, Cancelling> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A join's cancel, kept while this lives: dropping it lets go of the cancel, which closes the
/// bridge's input, however the join ends, an unwind included.
struct Kept<'a> {
    cancels: &'a Cancels,
    ticket: Option<u64>,
}

impl Drop for Kept<'_> {
    fn drop(&mut self) {
        if let Some(ticket) = self.ticket.take() {
            self.cancels.forget(ticket);
        }
    }
}

#[cfg(test)]
mod tests;
