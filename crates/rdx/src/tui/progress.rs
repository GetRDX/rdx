//! What a join is doing right now. The worker says which step it is about to take before every
//! call that can block, and passes on what the viewer owner reports; the reducer keeps the
//! current step, when it and the join began, the try a lost connection is on, and the steps
//! that finished with how long each took. The progress line is drawn from this and not from a
//! notice, so it stays for as long as the step does, and when the join ends its steps become
//! one entry of the activity log, which is kept in memory only. A join the interface closes
//! loses its line at once and keeps its record until the worker reports the end, because the
//! end that was asked for is not always the one that happens.
//!
//! A viewer owner that knows them also reports steps inside its phases. Each is a step of its
//! own on the line and in the log, with its own seconds; its limit is what its phase has left,
//! because the owner's limit is the phase's and does not start again with each step. They are
//! best effort: the owner may leave one out, and nothing here waits for one.
use super::model::Tone;
use super::state::{LogEntry, Session, State};
use super::target;
use super::ui::layout;
use crate::component::InstallStage;
use crate::discovery::safe_text;
use crate::installed_viewer::{messages, policy, progress_message};
use crate::refusal;
use rdx_control::client_owner::wire::AttemptStep;
use rdx_control::client_owner::{AttemptPhase, TRANSFER_DEADLINE};
use std::borrow::Cow;
use std::time::{Duration, Instant};

/// Finished steps kept for the activity log. A join that is asked for again and again drops
/// its oldest steps and says how many.
const HISTORY_LIMIT: usize = 32;
/// How long the viewer owner lets a host take to authenticate and admit the desktop, and then
/// the desktop to show. These are the owner's own values (`rdx-client-owner`, `owner.rs`),
/// repeated here because the owner reports a phase without its limit.
const AUTHENTICATING_LIMIT: Duration = Duration::from_secs(15);
const DESKTOP_LIMIT: Duration = Duration::from_secs(45);

/// One step of a join, as the progress line and the activity log name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The join waits for the worker, which may still be starting the viewer for something
    /// else.
    Preparing,
    /// A window replaces a session closed a moment ago, and the host is given time to notice.
    WaitingForHost,
    /// A typed name is looked up in Tailscale.
    LookingUp,
    /// A typed Tailscale name or address is looked up and asked which hosting instance runs
    /// there.
    CheckingTarget,
    /// A typed private address is asked which hosting instance runs there: the same words,
    /// and a shorter limit, because that question ends itself.
    CheckingAddress,
    /// The viewer owner ended the join for a reason it also gives when the host does not
    /// allow this device, so the host is asked itself (`crate::refusal`).
    CheckingAccess,
    CheckingViewer,
    Installing(InstallStage),
    StartingViewer,
    StartingDiscovery,
    /// The viewer owner is asked which saved pairing answers at a typed address.
    ReadingPairings,
    /// The request is on its way to the viewer owner, which has not accepted it yet.
    Sending,
    /// The viewer owner accepted the request and bound an attempt to it.
    Accepted,
    WaitingForCode,
    SendingCode,
    /// A phase the viewer owner reported, in the words `rdx join` prints for it.
    Owner(AttemptPhase),
    /// A step inside the phase the viewer owner last reported.
    Inside(AttemptStep),
    HandingOff,
    /// A lost connection is asked for again: which try this is, and whether the desktop was
    /// shown before it was lost.
    Retry {
        number: u8,
        is_reconnect: bool,
    },
}

impl Step {
    /// The step for a phase the viewer owner reported, when `rdx join` has words for it.
    pub fn of_phase(phase: AttemptPhase) -> Option<Self> {
        progress_message(phase).map(|_| Self::Owner(phase))
    }

    /// The step for one the viewer owner reported inside a phase, when there are words for it.
    pub fn of_step(step: AttemptStep) -> Option<Self> {
        inside_words(step).map(|_| Self::Inside(step))
    }

    pub fn text(self) -> Cow<'static, str> {
        Cow::Borrowed(match self {
            Self::Preparing => messages::PREPARING,
            Self::WaitingForHost => "Waiting for the closed session to end…",
            Self::LookingUp => "Looking up the target in Tailscale…",
            Self::CheckingTarget | Self::CheckingAddress => "Checking the target's status…",
            Self::CheckingAccess => "Checking access to the host…",
            Self::CheckingViewer => "Checking the installed viewer…",
            Self::Installing(InstallStage::Downloading) => "Downloading the viewer…",
            Self::Installing(InstallStage::Verifying) => "Verifying the viewer archive…",
            Self::Installing(InstallStage::Extracting) => "Unpacking the viewer…",
            Self::Installing(InstallStage::Publishing) => "Installing the viewer…",
            Self::StartingViewer => "Starting the viewer…",
            Self::StartingDiscovery => "Starting LAN discovery…",
            Self::ReadingPairings => "Reading saved pairings…",
            Self::Sending => "Sending the request…",
            Self::Accepted => "The viewer accepted the request…",
            Self::WaitingForCode => "Waiting for the pairing code…",
            Self::SendingCode => "Sending the pairing code…",
            Self::Owner(phase) => progress_message(phase).unwrap_or_default(),
            Self::Inside(step) => inside_words(step).unwrap_or_default(),
            Self::HandingOff => "Handing the session to the viewer…",
            Self::Retry {
                number,
                is_reconnect,
            } => return Cow::Owned(retry_text(number, is_reconnect)),
        })
    }

    /// The longest this step can take by a limit of its own, where a real one is known. The
    /// owner gives a new attempt, a pairing and a release each `TRANSFER_DEADLINE`. A step
    /// inside a phase has none of its own: the phase's limit ends it (`Progress::own_limit`).
    fn limit(self) -> Option<Duration> {
        use AttemptPhase::{Connecting, Negotiating, Pairing, Starting, TransferPending};
        match self {
            Self::WaitingForHost => Some(policy::RETRY_DELAY),
            Self::CheckingTarget => Some(target::STATUS_WAIT),
            Self::CheckingAddress => Some(target::ADDRESS_WAIT),
            Self::CheckingAccess => Some(refusal::WAIT),
            Self::Owner(Starting | Pairing | TransferPending) => Some(TRANSFER_DEADLINE),
            Self::Owner(Connecting) => Some(AUTHENTICATING_LIMIT),
            Self::Owner(Negotiating) => Some(DESKTOP_LIMIT),
            _ => None,
        }
    }
}

/// The words for a step inside a phase. They are the interface's own: the owner sends a name.
/// None for a name this build does not know. The desktop request is not said to follow a
/// verified host: the connection it makes authenticates the host again and can still fail.
fn inside_words(step: AttemptStep) -> Option<&'static str> {
    Some(match step {
        AttemptStep::OpeningPairingStore => "Opening saved pairings…",
        AttemptStep::CheckingSavedPairings => "Checking saved pairings…",
        AttemptStep::CheckingStatus => "Checking the host's status…",
        AttemptStep::RequestingDesktop => "Asking the host for its desktop…",
        AttemptStep::WindowLoaded => "Viewer window ready…",
        AttemptStep::OfferSent => "Offering video to the host…",
        AttemptStep::AnswerReceived => "The host answered; connecting media…",
        AttemptStep::MediaConnected => "Media connected; awaiting first frame…",
        AttemptStep::Unknown => return None,
    })
}

fn retry_text(number: u8, is_reconnect: bool) -> String {
    let verb = if is_reconnect {
        "Reconnecting"
    } else {
        "Retrying"
    };
    format!("{verb} (try {number} of {})…", policy::MAX_RETRIES)
}

/// Which kind of join the steps belong to: the word its log entry begins with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A session the interface manages.
    Join,
    /// A window of its own, which the viewer takes over.
    Open,
    /// A session that showed its desktop, lost the connection and is asked for again.
    Reconnect,
}

impl Kind {
    fn verb(self) -> &'static str {
        match self {
            Self::Join => "join",
            Self::Open => "open",
            Self::Reconnect => "reconnect",
        }
    }
}

/// How a join ended, for its entry in the activity log.
#[derive(Debug, Clone, Copy)]
pub enum Outcome<'a> {
    Connected,
    Reconnected,
    HandedOff,
    Cancelled,
    Failed(&'a str),
    /// Whether the viewer stopped, or took the window over, could not be confirmed.
    Unconfirmed(&'a str),
}

impl Outcome<'_> {
    /// Whether this is how the join ended whatever it was being closed for: the viewer took
    /// the window before a cancel reached it, or never confirmed what became of it.
    fn is_last_word(self) -> bool {
        matches!(self, Self::HandedOff | Self::Unconfirmed(_))
    }

    fn has_succeeded(self) -> bool {
        !matches!(self, Self::Failed(_) | Self::Unconfirmed(_))
    }

    /// The last lines of the entry. A failure's reason goes under its line, wrapped to the
    /// columns the log has at its smallest, so that it is the same lines at every size.
    fn lines(self, total: &str) -> Vec<String> {
        let reason = match self {
            Self::Connected => return vec![format!("Connected after {total}.")],
            Self::Reconnected => return vec![format!("Reconnected after {total}.")],
            Self::HandedOff => return vec![format!("Handed to the viewer after {total}.")],
            Self::Cancelled => return vec![format!("Cancelled after {total}.")],
            Self::Failed(reason) | Self::Unconfirmed(reason) => reason,
        };
        let mut lines = vec![format!("Failed after {total}:")];
        lines.extend(layout::log_lines(reason));
        lines
    }
}

/// What a join is being closed for, from when the interface asks the worker to stop the
/// viewer until the worker reports how the join did end.
#[derive(Debug)]
enum Closing {
    Cancelled,
    Failed(String),
}

impl Closing {
    fn outcome(&self) -> Outcome<'_> {
        match self {
            Self::Cancelled => Outcome::Cancelled,
            Self::Failed(reason) => Outcome::Failed(reason),
        }
    }
}

/// The join in progress: where it is, since when, and how it got there.
#[derive(Debug)]
pub struct Progress {
    kind: Kind,
    started: Instant,
    step: Step,
    step_started: Instant,
    /// The phase the viewer owner last reported and when the join entered it, while the step
    /// is that phase or one inside it.
    phase: Option<(Step, Instant)>,
    /// The try a lost connection is on, as its last retry step named it.
    retry: Option<Step>,
    /// The steps that finished, oldest first, with how long each took.
    history: Vec<(Step, Duration)>,
    /// Steps dropped from the front of `history` to keep it short.
    dropped: usize,
    /// What the join is being closed for, once it is. The line is gone from then on, and the
    /// record stays until the worker reports the end, which is not always the one asked for.
    closing: Option<Closing>,
}

impl Progress {
    fn begin(kind: Kind, step: Step, now: Instant) -> Self {
        Self {
            kind,
            started: now,
            step,
            step_started: now,
            phase: None,
            retry: matches!(step, Step::Retry { .. }).then_some(step),
            history: Vec::new(),
            dropped: 0,
            closing: None,
        }
    }

    /// Whether the progress line is drawn for this join: until it is being closed, when the
    /// session's chip says so instead.
    pub fn is_shown(&self) -> bool {
        self.closing.is_none()
    }

    /// Moves to `step`. The owner repeats a phase it is still in, also while a step inside it
    /// shows, which is not a new step. A step inside a phase is one only while the join is in
    /// a phase the owner reported.
    fn enter(&mut self, step: Step, now: Instant) {
        let is_inside = matches!(step, Step::Inside(_));
        let is_repeated = step == self.step || self.phase.is_some_and(|(phase, _)| phase == step);
        if is_repeated || (is_inside && self.phase.is_none()) {
            return;
        }
        if self.history.len() == HISTORY_LIMIT {
            self.history.remove(0);
            self.dropped += 1;
        }
        let took = now.saturating_duration_since(self.step_started);
        self.history.push((self.step, took));
        self.step = step;
        self.step_started = now;
        if !is_inside {
            self.phase = matches!(step, Step::Owner(_)).then_some((step, now));
        }
        if matches!(step, Step::Retry { .. }) {
            self.retry = Some(step);
        }
    }

    /// The longest the step can take by a limit of its own, from its start. A step inside a
    /// phase has what the phase had left when the step began.
    fn own_limit(&self) -> Option<Duration> {
        let Step::Inside(_) = self.step else {
            return self.step.limit();
        };
        let (phase, since) = self.phase?;
        let ends = since + phase.limit()?;
        let left = ends.checked_duration_since(self.step_started)?;
        (!left.is_zero()).then_some(left)
    }

    /// The try in front of the step, while a lost connection is asked for again and the step
    /// is one of that try's own.
    fn try_in_front(&self, is_recovering: bool) -> Option<String> {
        let retry = self.retry.filter(|retry| *retry != self.step)?;
        is_recovering.then(|| retry.text().into_owned())
    }

    /// The one log entry of this join: each step with how long it took, then how it ended.
    fn entry(&self, label: &str, outcome: Outcome<'_>, now: Instant) -> LogEntry {
        let last = (self.step, now.saturating_duration_since(self.step_started));
        let steps = self.history.iter().chain([&last]);
        let mut lines = Vec::new();
        if self.dropped > 0 {
            lines.push(format!("({} earlier steps are not kept)", self.dropped));
        }
        lines.extend(steps.map(|(step, took)| format!("{} {}", step.text(), seconds(*took))));
        lines.extend(outcome.lines(&seconds(now.saturating_duration_since(self.started))));
        LogEntry {
            label: format!("{} {label}", self.kind.verb()),
            has_succeeded: outcome.has_succeeded(),
            lines,
        }
    }
}

fn seconds(duration: Duration) -> String {
    format!("{:.1} s", duration.as_secs_f64())
}

/// Starts the record of a join that was just asked for.
pub fn begin(state: &mut State, kind: Kind) {
    state.clock.progress = Some(Progress::begin(kind, Step::Preparing, state.now));
}

/// Moves the join in progress to `step`. Without one nothing is kept: the worker also reports
/// the steps of a discovery start. A join that is being closed shows no line, and what is
/// still reported of it goes to its log entry.
pub fn enter(state: &mut State, step: Step) {
    let now = state.now;
    if let Some(progress) = &mut state.clock.progress {
        progress.enter(step, now);
    }
}

/// A lost connection is about to be asked for again. The try goes on in the record of a join
/// that never showed its desktop; for a session that did, a record of the reconnect begins.
pub fn retrying(state: &mut State) {
    let step = Step::Retry {
        number: state.clock.retries + 1,
        is_reconnect: state.clock.has_ever_displayed,
    };
    let now = state.now;
    match &mut state.clock.progress {
        Some(progress) => progress.enter(step, now),
        None => state.clock.progress = Some(Progress::begin(Kind::Reconnect, step, now)),
    }
}

/// The viewer said why the attempt is about to end. It is shown at once and kept for what is
/// said when the end arrives, for a join in progress and for a session that shows its desktop
/// alike. Without a session there is nothing it explains, and one that is being closed
/// already has the reason it is closed for.
pub fn reason(state: &mut State, text: &str) {
    if let Some(text) = keep_reason(state, text) {
        state.notify(text, Tone::Warn);
    }
}

/// Keeps the viewer's reason for what is said when the end arrives, without showing it. The
/// cleaned reason comes back when it was kept: not without a session, and not for one that is
/// being closed.
pub fn keep_reason(state: &mut State, text: &str) -> Option<String> {
    let is_closing = matches!(state.session, Session::Closing { .. });
    if is_closing || !state.session.is_active() {
        return None;
    }
    let text = safe_text(text);
    state.clock.reason = Some(text.clone());
    Some(text)
}

/// The viewer's reason for the end that just arrived, if it gave one.
pub fn take_reason(state: &mut State) -> Option<String> {
    state.clock.reason.take()
}

/// `text` with the viewer's reason for the end that just arrived after it, if it gave one.
pub fn with_reason(state: &mut State, text: &str) -> String {
    match take_reason(state) {
        Some(reason) => format!("{text} {reason}"),
        None => text.to_owned(),
    }
}

/// The person cancelled the join in progress, and the viewer is asked to stop. The line goes
/// at once. The entry is written by `finish`, when the worker has reported how the join did
/// end: a cancel does not reach a viewer that is taking the window, and a stop may never be
/// confirmed.
pub fn cancel(state: &mut State) {
    begin_closing(state, Closing::Cancelled);
}

/// The join in progress is closed for `reason`: a deadline of the interface's own passed, or
/// the viewer ended the attempt. Its line goes and its entry waits, as after a cancel.
pub fn fail(state: &mut State, reason: &str) {
    begin_closing(state, Closing::Failed(reason.to_owned()));
}

fn begin_closing(state: &mut State, closing: Closing) {
    if let Some(progress) = &mut state.clock.progress {
        // What it was first closed for is what ended the join.
        progress.closing.get_or_insert(closing);
    }
}

/// Ends the record of the join in progress, if there is one, and writes its entry to the
/// activity log. A join that was being closed (`cancel`, `fail`) is logged as that, whatever
/// `outcome` the worker's report of the end stands for, unless that report is the last word.
/// Called before the session's label is given up.
pub fn finish(state: &mut State, outcome: Outcome<'_>) {
    let Some(progress) = state.clock.progress.take() else {
        return;
    };
    let outcome = match &progress.closing {
        Some(closing) if !outcome.is_last_word() => closing.outcome(),
        _ => outcome,
    };
    let label = state.session.label().unwrap_or_default();
    let entry = progress.entry(label, outcome, state.now);
    state.record(entry);
}

/// What the progress line says now.
pub struct Shown<'a> {
    /// The try a lost connection is on, when the step is one of that try's own.
    pub retry: Option<String>,
    pub step: Cow<'static, str>,
    /// How long the step has taken so far.
    pub elapsed: Duration,
    /// The longest the step can take, where a real limit is known and has not passed.
    pub limit: Option<Duration>,
    /// What the person joined, as the session is labelled.
    pub label: &'a str,
}

pub fn shown(state: &State) -> Option<Shown<'_>> {
    let record = state.clock.progress.as_ref();
    let progress = record.filter(|progress| progress.is_shown())?;
    let elapsed = state.now.saturating_duration_since(progress.step_started);
    Some(Shown {
        retry: progress.try_in_front(is_recovering(state)),
        step: progress.step.text(),
        elapsed,
        limit: limit(state, progress).filter(|limit| *limit >= elapsed),
        label: state.session.label().unwrap_or_default(),
    })
}

/// The try a lost connection is on and how many there can be, while it is asked for again.
pub fn try_of(state: &State) -> Option<(u8, u8)> {
    match state.clock.progress.as_ref()?.retry {
        Some(Step::Retry { number, .. }) if is_recovering(state) => {
            Some((number, policy::MAX_RETRIES))
        }
        _ => None,
    }
}

/// Whether a lost connection is being asked for again.
fn is_recovering(state: &State) -> bool {
    matches!(state.session, Session::Recovering { .. })
}

/// The longest the current step can take, from its start. A code prompt has the code's expiry.
/// Any other step has its own limit, which for a step inside a phase is what the phase has
/// left, and in a managed join also the interface's deadline for the desktop to start
/// opening, whichever ends first. A window of its own has the time `rdx join` gives the
/// whole join instead of that deadline, which bounds no single step.
/// While a lost connection is asked for again, such a limit is cut to what is left of the
/// time all the tries have, which ends the step first. A step without a limit gets none
/// from that: it is the wait before a try, which the try ends a second later.
fn limit(state: &State, progress: &Progress) -> Option<Duration> {
    let from_start = |until: Instant| until.saturating_duration_since(progress.step_started);
    if let Session::NeedCode { expires, .. } = &state.session {
        // The worker stamps the expiry from its own clock, a moment after the tick the step
        // began at. That part of a second is dropped: shown, it would be rounded up to a
        // second the code does not have.
        return Some(Duration::from_secs(from_start(*expires).as_secs()));
    }
    let own = progress.own_limit();
    let opening = state.clock.opening_deadline.map(from_start);
    let opening = opening.filter(|_| !state.clock.is_hand_off);
    let limit = [own, opening].into_iter().flatten().min()?;
    let recovery = recovery_end(state).map(from_start);
    Some(recovery.map_or(limit, |left| limit.min(left)))
}

/// When the interface gives up asking again for a lost connection, while it is asking.
fn recovery_end(state: &State) -> Option<Instant> {
    let since = state.clock.recovery_since?;
    is_recovering(state).then_some(since + policy::RECOVERY_WINDOW)
}
