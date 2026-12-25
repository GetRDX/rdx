//! `rdx update <machine>` and `rdx update <machine> --check`: ask the host of another computer
//! which build it runs, and for the update, to update itself
//! (`docs/superpowers/specs/2026-10-19-remote-update-design.md`, §7).
//!
//! The computer is named as `rdx join` names one: the id of a saved host, an address on this
//! network (asked through the saved pairing at that address) or a Tailscale name or address.
//! A host answers only a computer it lets in, as for a desktop session, so a computer that
//! this one is refused by is told so in the words every command says it in. Every sentence is
//! in `rdx_words::update`; what is decided here is which one.
//!
//! The same question explains a join that failed: a host of another session protocol ends
//! the connection before it says anything, and the build it reports says which of the two
//! computers is older (`explain_failed_join`). A host that reports this computer's protocol
//! numbers but another build is explained too, since a build can change what it answers
//! without moving them.
use super::manifest::{self, Build, Channel, Decision, Manifest, Source};
use super::{fetch, say, BASE_URL, COMMITTED};
use crate::installed_viewer::Machine;
use rdx_session::lan::{
    ExperimentalLanHelper, PendingHandle, SavedPairing, SavedPairingState, StoreError,
};
use rdx_session::{
    BuildAnswer, BuildReport, Error as SessionError, Session, UpdateAnswer, UpdateRefusal,
};
use rdx_words::update::{self as words, Apart, Cause, Older, Standing};
use std::{future::Future, io::Write, net::SocketAddr, time::Duration};

/// How long a build question may take, a little more than the library's own wait.
const BUILD_WAIT: Duration = Duration::from_secs(12);
/// How long the update request may take, a little more than the library's own wait.
const UPDATE_WAIT: Duration = Duration::from_secs(22);
/// How long this computer's saved pairings may take to open: a running viewer holds them.
const PAIRINGS_WAIT: Duration = Duration::from_millis(1500);

/// How long a question waits for the saved pairings and for its answer.
#[derive(Debug, Clone, Copy)]
struct Waits {
    pairings: Duration,
    answer: Duration,
}

/// A question that a command asks.
const ASKED: Waits = Waits {
    pairings: PAIRINGS_WAIT,
    answer: BUILD_WAIT,
};

/// The build question after a join over this network failed. The join's viewer owner holds
/// the saved pairings for a few seconds after its connection closed, and the question is
/// skipped then rather than waited out: a held store ends it within `pairings`. A host on
/// this network answers within a second, so the answer is waited for briefly. At most about
/// 6 s is added to the failed join by the question (both waits for the pairings, then the
/// answer's); reading the manifest after it takes at most `MANIFEST_WAIT` more.
const AFTER_LAN_JOIN: Waits = Waits {
    pairings: Duration::from_millis(500),
    answer: Duration::from_secs(5),
};
/// How soon after the host started its updater it is asked for its build: the updater waits
/// a few seconds before it stops the host, and a download comes before that.
pub const FIRST_LOOK: Duration = Duration::from_secs(20);
/// How often it is asked again after that.
pub const LOOK_EVERY: Duration = Duration::from_secs(10);
/// How long in all it is waited for. An update that takes longer is not given up on: the
/// words say how to ask again.
pub const LOOK_FOR: Duration = Duration::from_secs(150);
/// How long the newest published manifest is waited for when a failed join is explained.
const MANIFEST_WAIT: Duration = Duration::from_secs(5);
/// How often a blocking wait looks whether it should go on.
const POLL: Duration = Duration::from_millis(50);

/// What `update::run` goes on with.
pub(super) enum Next {
    /// The question was asked and its answer said.
    Done,
    /// The computer named is this one: the update is the local one.
    ThisComputer,
}

/// An update a host began, which its later build reports show the end of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Following {
    /// The computer as the person named it, which every sentence calls it.
    pub name: String,
    /// The host's report from before the request.
    pub before: Box<BuildReport>,
}

impl Following {
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// How the question was left once it was asked.
pub(super) enum Begun {
    /// Its answer was said.
    Done,
    /// The computer named is this one: the update is the local one.
    ThisComputer,
    /// The host began the update, and `found` reaches it for the build reports to come.
    Following {
        following: Following,
        found: Machine,
    },
}

pub(super) fn run(machine: &str, is_check: bool, output: &mut impl Write) -> Result<Next, String> {
    match begin(machine, is_check, output)? {
        Begun::Done => Ok(Next::Done),
        Begun::ThisComputer => Ok(Next::ThisComputer),
        Begun::Following { following, found } => {
            follow(&following, &found, output).map(|()| Next::Done)
        }
    }
}

/// Asks the host `machine` names which build it runs, or to update itself, and says its
/// answer. An update it began is not followed here.
pub(super) fn begin(
    machine: &str,
    is_check: bool,
    output: &mut impl Write,
) -> Result<Begun, String> {
    let Some(found) =
        crate::installed_viewer::machine(machine).map_err(|error| error.to_string())?
    else {
        return Ok(Begun::ThisComputer);
    };
    if matches!(found, Machine::Lan { .. }) && crate::discovery::state_dir_override().is_some() {
        return Err(words::ISOLATED.to_owned());
    }
    if is_check {
        return check(machine, &found, output).map(|()| Begun::Done);
    }
    Ok(match request(machine, &found, output)? {
        Some(before) => Begun::Following {
            following: Following {
                name: machine.to_owned(),
                before: Box::new(before),
            },
            found,
        },
        None => Begun::Done,
    })
}

/// A build, as the computer that runs it names it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Stamp {
    channel: String,
    version: String,
    revision: Option<String>,
    committed: Option<u64>,
}

impl Stamp {
    fn of(report: &BuildReport) -> Self {
        Self {
            channel: report.channel.clone(),
            version: report.version.clone(),
            revision: report.revision.clone(),
            committed: report.committed.filter(|&seconds| seconds > 0),
        }
    }

    fn as_build(&self) -> Build<'_> {
        Build {
            version: &self.version,
            revision: self.revision.as_deref().unwrap_or_default(),
            committed: self.committed,
        }
    }

    fn full(&self) -> String {
        words::build(&self.version, self.revision.as_deref(), self.committed)
    }

    fn brief(&self) -> String {
        words::brief(&self.version, self.revision.as_deref(), self.committed)
    }
}

/// This computer's build and what it is held against.
struct This {
    stamp: Stamp,
    /// The channel it orders its builds by, where it has one that publishes.
    channel: Option<Channel>,
    /// Session, control and media numbers, in the order a build reports them.
    protocols: (u32, u32, u32),
}

impl This {
    fn here() -> Self {
        let revision = crate::SOURCE_REVISION;
        let channel = match rdx_control::CHANNEL {
            "development" => Some(Channel::Development),
            "release" => Some(Channel::Release),
            _ => None,
        };
        Self {
            stamp: Stamp {
                channel: rdx_control::CHANNEL.to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                revision: (!revision.is_empty()).then(|| revision.to_owned()),
                committed: COMMITTED.parse().ok().filter(|&seconds| seconds > 0),
            },
            channel,
            protocols: (
                rdx_control::SESSION_PROTOCOL.into(),
                rdx_control::CONTROL_PROTOCOL.into(),
                rdx_control::MEDIA_ABI.into(),
            ),
        }
    }
}

/// Why a question could not be put to a host at all, or got no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trouble {
    Session(SessionError),
    PairingsBusy,
    PairingsUnavailable,
    NoPairing,
    SeveralPairings,
}

/// What a person is told of `trouble`. A host that does not let this device in is told so in
/// the words every command says that in.
fn trouble_words(machine: &str, trouble: Trouble) -> String {
    match trouble {
        Trouble::Session(SessionError::NotPermitted) => rdx_words::NOT_ALLOWED.to_owned(),
        Trouble::Session(SessionError::PairingNotAccepted) => words::pairing_not_accepted(machine),
        Trouble::Session(SessionError::Io) => rdx_words::join::nothing_accepted(machine),
        Trouble::Session(SessionError::Closed) => rdx_words::join::not_answered_as_saved(machine),
        Trouble::Session(SessionError::ConnectionTimeout) => {
            rdx_words::join::no_answer(machine, rdx_session::PUBLIC_PORT)
        }
        Trouble::Session(SessionError::Timeout | SessionError::HandshakeTimeout) => {
            words::no_answer_in_time(machine)
        }
        Trouble::Session(error) => words::could_not_ask(machine, &error.to_string()),
        Trouble::PairingsBusy => words::PAIRINGS_BUSY.to_owned(),
        Trouble::PairingsUnavailable => words::PAIRINGS_UNAVAILABLE.to_owned(),
        Trouble::NoPairing => words::no_pairing(machine),
        Trouble::SeveralPairings => words::several_pairings(machine),
    }
}

/// `trouble` of a host on this network as it is said: a connection nothing answered is a
/// host that did not answer in time, since the words of an unanswered connection name
/// Tailscale, its tailnet policy and its port.
fn on_this_network(trouble: Trouble) -> Trouble {
    match trouble {
        Trouble::Session(SessionError::ConnectionTimeout) => {
            Trouble::Session(SessionError::Timeout)
        }
        trouble => trouble,
    }
}

/// Ends `question` as the session library's timeout where it takes longer than `wait`.
async fn within<T>(
    wait: Duration,
    question: impl Future<Output = Result<T, SessionError>>,
) -> Result<T, Trouble> {
    match tokio::time::timeout(wait, question).await {
        Ok(answer) => answer.map_err(Trouble::Session),
        Err(_) => Err(Trouble::Session(SessionError::Timeout)),
    }
}

/// The saved pairing that reaches a host on this network, with the store that holds it: the
/// one the id named, or the only approved one saved at `route`.
async fn lan_pairing(
    route: SocketAddr,
    saved: Option<[u8; 16]>,
    wait: Duration,
) -> Result<(ExperimentalLanHelper, PendingHandle), Trouble> {
    let until = tokio::time::Instant::now() + wait;
    let helper =
        ExperimentalLanHelper::open_installed(until)
            .await
            .map_err(|error| match error {
                StoreError::Timeout | StoreError::Busy => Trouble::PairingsBusy,
                _ => Trouble::PairingsUnavailable,
            })?;
    let until = tokio::time::Instant::now() + wait;
    let records = helper
        .saved_pairings(until)
        .await
        .map_err(|_| Trouble::PairingsUnavailable)?;
    let names_it = |record: &SavedPairing| match saved {
        Some(handle) => *record.handle().bytes() == handle,
        None => record.route_hint() == route,
    };
    let mut approved = records
        .into_iter()
        .filter(|record| record.state() == SavedPairingState::Approved && names_it(record));
    let first = approved.next().ok_or(Trouble::NoPairing)?;
    if saved.is_none() && approved.next().is_some() {
        return Err(Trouble::SeveralPairings);
    }
    Ok((helper, first.handle()))
}

async fn ask_build(machine: &Machine, waits: Waits) -> Result<BuildAnswer, Trouble> {
    match machine {
        Machine::Tailscale(target) => within(waits.answer, Session::query_build(target)).await,
        Machine::Lan { route, saved } => {
            let (helper, handle) = lan_pairing(*route, *saved, waits.pairings).await?;
            let until = tokio::time::Instant::now() + waits.answer;
            let asked = within(waits.answer, helper.query_build(handle, *route, until)).await;
            asked.map_err(on_this_network)
        }
    }
}

async fn ask_update(machine: &Machine) -> Result<UpdateAnswer, Trouble> {
    match machine {
        Machine::Tailscale(target) => within(UPDATE_WAIT, Session::request_update(target)).await,
        Machine::Lan { route, saved } => {
            let (helper, handle) = lan_pairing(*route, *saved, PAIRINGS_WAIT).await?;
            let until = tokio::time::Instant::now() + UPDATE_WAIT;
            let asked = within(UPDATE_WAIT, helper.request_update(handle, *route, until)).await;
            asked.map_err(on_this_network)
        }
    }
}

/// Runs `question` to its end on a runtime of its own.
fn block_on<T>(question: impl Future<Output = T>) -> Result<T, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("Could not start to ask: {error}."))?;
    Ok(runtime.block_on(question))
}

/// [`block_on`] for a caller that can be told to stop: `goes_on` is asked every `POLL`
/// meanwhile, and false ends the wait with nothing.
fn block_on_polling<T>(
    question: impl Future<Output = T>,
    goes_on: &mut dyn FnMut() -> bool,
) -> Option<T> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    runtime.block_on(async {
        let mut question = std::pin::pin!(question);
        loop {
            match tokio::time::timeout(POLL, &mut question).await {
                Ok(answer) => return Some(answer),
                Err(_) if !goes_on() => return None,
                Err(_) => {}
            }
        }
    })
}

/// The channel's newest manifest, as `rdx update --check` reads it and with its signature
/// checked as there. Its fetch makes a runtime of its own, so this is not called from inside
/// one.
fn published() -> Result<Manifest, String> {
    let source = Source::for_channel(rdx_control::CHANNEL, BASE_URL)?;
    fetch::published(&source).map_err(String::from)
}

/// The channel's newest manifest, given up on (None) once `goes_on` says to stop or it could
/// not be read. The fetch has a runtime of its own and runs on a thread, so that the wait can
/// end sooner than the fetch's own limits.
fn newest_published(goes_on: &mut dyn FnMut() -> bool) -> Option<Manifest> {
    read_within(MANIFEST_WAIT, goes_on, || published().ok())
}

/// `read`'s result, given up on (None) once `wait` has passed or `goes_on` says to stop.
fn read_within(
    wait: Duration,
    goes_on: &mut dyn FnMut() -> bool,
    read: impl FnOnce() -> Option<Manifest> + Send + 'static,
) -> Option<Manifest> {
    let deadline = std::time::Instant::now() + wait;
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("update-manifest".into())
        .spawn(move || {
            let _ = send.send(read());
        })
        .ok()?;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return None;
        }
        match receive.recv_timeout(left.min(POLL)) {
            Ok(manifest) => return manifest,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if goes_on() => {}
            Err(_) => return None,
        }
    }
}

/// How `stamp` stands to the newest published build. A build of another channel is not held
/// against this channel's manifest.
fn standing(channel: Channel, stamp: &Stamp, published: &Manifest) -> Standing {
    if stamp.channel != channel.name() {
        return Standing::Unknown;
    }
    match manifest::decide(channel, stamp.as_build(), published) {
        Ok(Decision::Newer) => Standing::Behind,
        Ok(_) => Standing::NotBehind,
        Err(_) => Standing::Unknown,
    }
}

/// What `rdx update <machine> --check` prints for a host that reported `report`: the host's
/// build, this computer's, the newest published one (or why it is not known), and which is
/// out of date.
fn check_lines(
    machine: &str,
    this: &This,
    report: &BuildReport,
    published: Result<&Manifest, &str>,
) -> Vec<String> {
    let host = Stamp::of(report);
    let mut lines = vec![
        words::host_runs(machine, &host.full()),
        words::this_runs(&this.stamp.full()),
    ];
    let published = match published {
        Ok(published) => published,
        Err(reason) => {
            lines.push(words::published_unread(
                reason.trim_end_matches(" Nothing was installed."),
            ));
            return lines;
        }
    };
    lines.push(words::published_is(&words::build(
        &published.version,
        published.revision.as_deref(),
        published.committed,
    )));
    let Some(channel) = this.channel else {
        return lines;
    };
    if host.channel != this.stamp.channel {
        lines.push(words::other_channel(
            machine,
            &host.channel,
            &this.stamp.channel,
        ));
    }
    let host_standing = standing(channel, &host, published);
    let this_standing = standing(channel, &this.stamp, published);
    lines.extend(words::verdict(
        machine,
        machine,
        host_standing,
        this_standing,
    ));
    lines
}

fn check(machine: &str, found: &Machine, output: &mut impl Write) -> Result<(), String> {
    let published = published();
    let answer =
        block_on(ask_build(found, ASKED))?.map_err(|trouble| trouble_words(machine, trouble))?;
    let report = match answer {
        BuildAnswer::Unsupported => return say(output, &words::before_remote_updates(machine)),
        BuildAnswer::Reported(report) => report,
    };
    let lines = check_lines(
        machine,
        &This::here(),
        &report,
        published.as_ref().map_err(String::as_str),
    );
    lines.iter().try_for_each(|line| say(output, line))
}

/// What the host's build report shows of an update it was asked for, set against the report
/// it gave before.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    /// It reports a build other than the one before. This is the only thing that says the
    /// host was updated.
    Updated(Box<BuildReport>),
    /// Its updater found nothing newer and left the host running.
    NothingNewer(Box<BuildReport>),
    /// Its updater ended in failure, at this step where it said, and the host reports
    /// another build than before where `now_runs` holds it.
    Failed {
        step: Option<String>,
        now_runs: Option<Box<BuildReport>>,
    },
    /// Nothing yet shows how it ended.
    Waiting,
}

/// This request's receipt is read first: a host that runs another build after its new one
/// failed to start (the rdx installed before runs instead) has both said. Otherwise another
/// build is the update seen.
fn after_update(before: &BuildReport, now: &BuildReport) -> Seen {
    let is_new_build = (&now.version, &now.revision) != (&before.version, &before.revision);
    // A receipt is this update's when it carries a hand-over time other than the one the
    // report had before the request: every receipt of one update carries the same, and the
    // host's clock gave both, so the two computers' clocks are never compared. A receipt with
    // no such time is no updater's of this build's.
    let earlier = before.last_update.as_ref().and_then(|last| last.requested);
    let new_receipt = now
        .last_update
        .as_ref()
        .filter(|last| last.requested.is_some() && last.requested != earlier);
    match new_receipt {
        Some(last) if last.outcome == "failed" => Seen::Failed {
            step: last.step.clone(),
            now_runs: is_new_build.then(|| Box::new(now.clone())),
        },
        _ if is_new_build => Seen::Updated(Box::new(now.clone())),
        Some(last) if last.outcome == "up_to_date" => Seen::NothingNewer(Box::new(now.clone())),
        _ => Seen::Waiting,
    }
}

fn refusal_of(refusal: UpdateRefusal) -> words::Refusal {
    match refusal {
        UpdateRefusal::Elevated => words::Refusal::Elevated,
        UpdateRefusal::Foreground => words::Refusal::Foreground,
        UpdateRefusal::NoCli => words::Refusal::NoCli,
        UpdateRefusal::Running => words::Refusal::Running,
        UpdateRefusal::UnknownStart => words::Refusal::UnknownStart,
        UpdateRefusal::Failed => words::Refusal::Failed,
        UpdateRefusal::Other => words::Refusal::Other,
    }
}

/// The host's report of its build, asked once, or why it was not had. A host that does not
/// answer the question is not a report.
fn report_of(machine: &Machine) -> Option<BuildReport> {
    match block_on(ask_build(machine, ASKED)) {
        Ok(Ok(BuildAnswer::Reported(report))) => Some(*report),
        _ => None,
    }
}

/// Asks the host to update itself and says its answer. The host's report from before the
/// request where it began the update, which its later reports are held against.
fn request(
    name: &str,
    found: &Machine,
    output: &mut impl Write,
) -> Result<Option<BuildReport>, String> {
    let asked = |trouble| trouble_words(name, trouble);
    // The build before the request is what the build after it is compared with: the two
    // computers' clocks are not.
    let before = match block_on(ask_build(found, ASKED))?.map_err(asked)? {
        BuildAnswer::Reported(report) => report,
        BuildAnswer::Unsupported => return Err(words::before_remote_updates(name)),
    };
    match block_on(ask_update(found))?.map_err(asked)? {
        UpdateAnswer::Unsupported => Err(words::before_remote_updates(name)),
        UpdateAnswer::UpToDate => say(output, &words::up_to_date(name)).map(|()| None),
        UpdateAnswer::Refused(refusal) => {
            let refusal = refusal_of(refusal);
            let report = (refusal == words::Refusal::Failed)
                .then(|| report_of(found))
                .flatten();
            let last = report
                .as_ref()
                .and_then(|report| report.last_update.as_ref())
                .map(|last| (last.outcome.as_str(), last.step.as_deref()));
            Err(words::refused(refusal, name, name, last))
        }
        UpdateAnswer::Started => {
            say(output, &words::started(name))?;
            Ok(Some(*before))
        }
    }
}

/// Says how the update ended where `seen` shows it, and None while nothing does yet. Nothing
/// is said of the update's outcome that the host's report does not.
fn say_seen(name: &str, seen: Seen, output: &mut impl Write) -> Option<Result<(), String>> {
    Some(match seen {
        Seen::Updated(now) => say(output, &words::now_runs(name, &Stamp::of(&now).full())),
        Seen::NothingNewer(now) => say(
            output,
            &words::found_nothing_newer(name, &Stamp::of(&now).full()),
        ),
        Seen::Failed { step, now_runs } => now_runs
            .map_or(Ok(()), |now| {
                say(output, &words::now_runs(name, &Stamp::of(&now).full()))
            })
            .and_then(|()| Err(words::failed_at(name, step.as_deref()))),
        Seen::Waiting => return None,
    })
}

/// Asks the host for its build now and then, for a bounded time, until its own report shows
/// how the update ended.
fn follow(following: &Following, found: &Machine, output: &mut impl Write) -> Result<(), String> {
    let name = following.name();
    let start = std::time::Instant::now();
    std::thread::sleep(FIRST_LOOK);
    loop {
        let seen =
            report_of(found).map_or(Seen::Waiting, |now| after_update(&following.before, &now));
        if let Some(said) = say_seen(name, seen, output) {
            return said;
        }
        if start.elapsed() + LOOK_EVERY > LOOK_FOR {
            return say(output, &words::not_seen_yet(name, name));
        }
        std::thread::sleep(LOOK_EVERY);
    }
}

/// What one look at the host's build report found of the update `following` names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Look {
    /// It shows how the update ended; what it shows is said in the output, and an update
    /// that failed is the error.
    Ended(Result<(), String>),
    /// It shows nothing yet.
    Waiting,
    /// The host could not be asked, for this reason.
    Unasked(String),
}

/// Asks the host once for its build, for the interface, which looks again by itself.
pub fn look(following: &Following, output: &mut impl Write) -> Look {
    let name = following.name();
    let found = match crate::installed_viewer::machine(name) {
        Ok(Some(found)) => found,
        Ok(None) => return Look::Unasked(words::this_computer(name)),
        Err(error) => return Look::Unasked(error.to_string()),
    };
    let answer = match block_on(ask_build(&found, ASKED)) {
        Ok(answer) => answer,
        Err(error) => return Look::Unasked(error),
    };
    match answer {
        Ok(BuildAnswer::Reported(now)) => {
            let seen = after_update(&following.before, &now);
            say_seen(name, seen, output).map_or(Look::Waiting, Look::Ended)
        }
        Ok(BuildAnswer::Unsupported) => Look::Waiting,
        Err(trouble) => Look::Unasked(trouble_words(name, trouble)),
    }
}

/// What a join that failed over another build is told, and how to say it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub cause: Cause,
    /// The host's build in a few words, empty for a host that reported none.
    pub host: String,
    /// This computer's.
    pub this: String,
}

impl Finding {
    /// The sentence that replaces a join's generic failure. `machine` is what the join
    /// called the host and `target` what `rdx update` is given to reach it.
    pub fn sentence(&self, machine: &str, target: &str) -> String {
        words::join_cause(self.cause, machine, target, &self.host, &self.this)
    }

    /// What a join that failed with `error` ends with. Builds that report other protocol
    /// numbers are the whole reason for the failure, and their sentence replaces `error`.
    /// Builds that report this computer's numbers may not be why it failed, so their sentence
    /// follows `error` and does not hide it.
    pub fn sentence_after(&self, error: &str, machine: &str, target: &str) -> String {
        let sentence = self.sentence(machine, target);
        match self.cause {
            Cause::Older(_) => sentence,
            Cause::Apart(_) if error.is_empty() => sentence,
            Cause::Apart(_) => format!("{error} {sentence}"),
        }
    }
}

/// What the host's answer to which build it runs says about a join that failed, held against
/// `this`. The older build is the one the channel's order puts first (a development build's
/// commit time, a release's version), and where that cannot be told, for protocol numbers that
/// differ, the one with the lower number. A host that reports the very build of this computer
/// did not fail the join over its build, and nothing is said of it. One that reports another
/// build with the very protocol numbers of this computer is still said to differ, since the
/// numbers do not move with every change that stops two builds connecting (`apart`).
/// `newest` reads the channel's newest manifest, and only where it is needed.
fn finding(
    this: &This,
    answer: &BuildAnswer,
    newest: impl FnOnce() -> Option<Manifest>,
) -> Option<Finding> {
    let report = match answer {
        BuildAnswer::Unsupported => {
            return Some(Finding {
                cause: Cause::Older(Older::HostBeforeRemoteUpdates),
                host: String::new(),
                this: this.stamp.brief(),
            })
        }
        BuildAnswer::Reported(report) => report,
    };
    let theirs = (
        report.session_protocol,
        report.control_protocol,
        report.media_abi,
    );
    let host = Stamp::of(report);
    let order = this
        .channel
        .filter(|_| host.channel == this.stamp.channel)
        .and_then(|channel| manifest::order(channel, host.as_build(), this.stamp.as_build()));
    let cause = if theirs == this.protocols {
        Cause::Apart(apart(this, order, newest)?)
    } else {
        Cause::Older(match order {
            // This computer's build is the newer one.
            Some(Decision::Newer) => Older::Host,
            Some(Decision::Older) => Older::This,
            Some(Decision::Same | Decision::SameTime) => return None,
            None if theirs < this.protocols => Older::Host,
            None => Older::This,
        })
    };
    Some(Finding {
        cause,
        host: host.brief(),
        this: this.stamp.brief(),
    })
}

/// How two builds that report the same protocol numbers stand, from `order` (this computer's
/// build against the host's). None where they are the same build. Where the host's build is
/// the newer, the fault is this computer's only if the channel publishes a build newer than
/// it, which `newest` reads; one not read (or not comparable) is said as that.
fn apart(
    this: &This,
    order: Option<Decision>,
    newest: impl FnOnce() -> Option<Manifest>,
) -> Option<Apart> {
    match (order, this.channel) {
        (Some(Decision::Same), _) => None,
        (Some(Decision::Newer), _) => Some(Apart::HostOlder),
        (Some(Decision::Older), Some(channel)) => {
            // A manifest that was not read or cannot be compared says nothing of whether a
            // newer build is published, so this computer is not told to update.
            let decision = newest().and_then(|published| {
                manifest::decide(channel, this.stamp.as_build(), &published).ok()
            });
            Some(match decision {
                None => Apart::ThisOlderUnread,
                Some(Decision::Newer) => Apart::ThisOlder,
                Some(Decision::Same | Decision::Older | Decision::SameTime) => {
                    Apart::HostUnpublished
                }
            })
        }
        _ => Some(Apart::Unordered),
    }
}

/// Asks the host a join failed against which build it runs, once, and says what that shows
/// of the failure. None where it did not answer within its wait or `goes_on` said to stop,
/// the saved pairings a host on this network is asked through are still held
/// (`AFTER_LAN_JOIN`), or its answer does not explain the failure.
pub fn explain_failed_join(
    machine: &Machine,
    goes_on: &mut dyn FnMut() -> bool,
) -> Option<Finding> {
    let waits = match machine {
        Machine::Lan { .. } => AFTER_LAN_JOIN,
        Machine::Tailscale(_) => ASKED,
    };
    let answer = block_on_polling(ask_build(machine, waits), goes_on)?.ok()?;
    finding(&This::here(), &answer, || newest_published(goes_on))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_session::LastUpdate;

    const AT: u64 = 1_760_000_000;
    const OLD: &str = "0123456789ab";
    const NEW: &str = "ba9876543210";

    fn report(revision: &str, committed: u64, protocols: (u32, u32, u32)) -> BuildReport {
        BuildReport {
            channel: "development".into(),
            version: "0.2.0-rc.1".into(),
            revision: Some(revision.into()),
            committed: Some(committed),
            platform: "macos".into(),
            architecture: "aarch64".into(),
            session_protocol: protocols.0,
            control_protocol: protocols.1,
            media_abi: protocols.2,
            last_update: None,
        }
    }

    fn this(revision: &str, committed: u64) -> This {
        This {
            stamp: Stamp::of(&report(revision, committed, (4, 4, 6))),
            channel: Some(Channel::Development),
            protocols: (4, 4, 6),
        }
    }

    fn published(revision: &str, committed: u64) -> Manifest {
        let json = format!(
            r#"{{"schema":1,"version":"0.2.0-rc.1","channel":"development","revision":"{revision}","committed":{committed},"artifacts":{{}}}}"#
        );
        manifest::parse(json.as_bytes(), Channel::Development).unwrap()
    }

    /// `--check` says each computer's build and the published one, then which is behind:
    /// the host, this computer, both, or neither, by the order `rdx update` itself uses, and
    /// a host on another channel is not held against this channel's build.
    #[test]
    fn check_says_which_computer_is_out_of_date() {
        let line = |lines: &[String], start: &str| lines.iter().any(|line| line.starts_with(start));
        let host = report(OLD, AT, (4, 4, 6));
        let latest = published(NEW, AT + 100);
        let lines = check_lines("studio", &this(NEW, AT + 100), &host, Ok(&latest));
        assert!(line(
            &lines,
            "studio runs rdx 0.2.0-rc.1 (development 0123456789ab"
        ));
        assert!(line(
            &lines,
            "This computer runs rdx 0.2.0-rc.1 (development ba9876543210"
        ));
        assert!(line(&lines, "The newest published build is rdx 0.2.0-rc.1"));
        assert!(line(
            &lines,
            "studio is out of date. Update it with `rdx update studio`."
        ));
        assert!(!line(&lines, "This computer is out of date"));

        let lines = check_lines(
            "studio",
            &this(OLD, AT),
            &report(NEW, AT + 100, (4, 4, 6)),
            Ok(&latest),
        );
        assert!(line(&lines, "This computer is out of date."));
        assert!(!line(&lines, "studio is out of date"));

        let lines = check_lines("studio", &this(OLD, AT), &host, Ok(&latest));
        assert!(
            line(&lines, "studio is out of date") && line(&lines, "This computer is out of date")
        );

        let lines = check_lines(
            "studio",
            &this(NEW, AT + 100),
            &report(NEW, AT + 100, (4, 4, 6)),
            Ok(&latest),
        );
        assert!(line(&lines, "Neither is behind"));

        let mut other = report(OLD, AT, (4, 4, 6));
        other.channel = "release".into();
        let lines = check_lines("studio", &this(NEW, AT + 100), &other, Ok(&latest));
        assert!(line(&lines, "studio is on the release channel"));
        assert!(!line(&lines, "studio is out of date"));

        let lines = check_lines(
            "studio",
            &this(NEW, AT),
            &host,
            Err("It was not reachable. Nothing was installed."),
        );
        assert!(line(
            &lines,
            "The newest published build could not be read: It was not reachable."
        ));
        assert!(!lines.iter().any(|line| line.contains("out of date")));
    }

    /// A failed join is explained by the host's own report: the host is older, this computer
    /// is, or the host does not answer the question at all, and a host that reports this
    /// computer's own protocol numbers is not blamed for a join that failed some other way.
    #[test]
    fn a_failed_join_names_the_older_side_from_the_hosts_own_report() {
        let here = this(NEW, AT + 100);
        let said = |answer: BuildAnswer| {
            finding(&here, &answer, || None).map(|found| found.sentence("studio", "studio"))
        };
        let older_host = report(OLD, AT, (3, 4, 6));
        assert_eq!(
            said(BuildAnswer::Reported(Box::new(older_host))),
            Some("studio runs an older RDX build (0123456789ab, 2025-10-09 08:53 UTC) than this computer (ba9876543210, 2025-10-09 08:55 UTC). Update it with `rdx update studio`.".to_owned())
        );
        let newer_host = report("aaaaaaaaaaaa", AT + 500, (5, 4, 6));
        let said_newer = said(BuildAnswer::Reported(Box::new(newer_host))).unwrap();
        assert!(
            said_newer.starts_with("This computer runs an older RDX build"),
            "{said_newer}"
        );
        assert!(said_newer.ends_with("Run `rdx update`."), "{said_newer}");
        let unsupported = said(BuildAnswer::Unsupported).unwrap();
        assert!(
            unsupported.contains("from before remote updates"),
            "{unsupported}"
        );
        assert!(
            unsupported.contains("once on that computer"),
            "{unsupported}"
        );
        // The very build of this computer: the join did not fail over the build.
        assert_eq!(
            said(BuildAnswer::Reported(Box::new(report(
                NEW,
                AT + 100,
                (4, 4, 6)
            )))),
            None
        );
    }

    /// A host that reports this computer's protocol numbers but another build is still
    /// explained, as a join over a build whose answers changed with the numbers unmoved
    /// fails: the older side is the one the channel's order puts first, the host's newer build
    /// is blamed on this computer only where a newer one is published, and what cannot be
    /// ordered is said as that. The channel is asked only where the host is the newer.
    #[test]
    fn a_failed_join_over_the_same_protocol_numbers_still_names_the_builds() {
        let same_numbers = (4, 4, 6);
        let cause = |here: &This, host: BuildReport, newest: Option<Manifest>| {
            let mut asked = false;
            let found = finding(here, &BuildAnswer::Reported(Box::new(host)), || {
                asked = true;
                newest
            });
            (found.map(|found| found.cause), asked)
        };
        let host_older = cause(
            &this(NEW, AT + 100),
            report(OLD, AT, same_numbers),
            Some(published("cccccccccccc", AT + 900)),
        );
        assert_eq!(host_older, (Some(Cause::Apart(Apart::HostOlder)), false));

        let this_older = cause(
            &this(OLD, AT),
            report(NEW, AT + 100, same_numbers),
            Some(published("cccccccccccc", AT + 900)),
        );
        assert_eq!(this_older, (Some(Cause::Apart(Apart::ThisOlder)), true));
        // A manifest that was not read, or that cannot be compared (it names no commit
        // time), shows no newer published build, so this computer is not told to update.
        let unread = cause(&this(OLD, AT), report(NEW, AT + 100, same_numbers), None);
        assert_eq!(unread, (Some(Cause::Apart(Apart::ThisOlderUnread)), true));
        let undecidable = manifest::parse(
            br#"{"schema":1,"version":"0.2.0-rc.1","channel":"development","revision":"cccccccccccc","artifacts":{}}"#,
            Channel::Development,
        )
        .unwrap();
        let uncomparable = cause(
            &this(OLD, AT),
            report(NEW, AT + 100, same_numbers),
            Some(undecidable),
        );
        assert_eq!(
            uncomparable,
            (Some(Cause::Apart(Apart::ThisOlderUnread)), true)
        );

        let unpublished = cause(
            &this(OLD, AT),
            report(NEW, AT + 100, same_numbers),
            Some(published(OLD, AT)),
        );
        assert_eq!(
            unpublished,
            (Some(Cause::Apart(Apart::HostUnpublished)), true)
        );

        let same_second = cause(&this(OLD, AT), report(NEW, AT, same_numbers), None);
        assert_eq!(same_second, (Some(Cause::Apart(Apart::Unordered)), false));
        let mut other_channel = report(NEW, AT + 100, same_numbers);
        other_channel.channel = "release".into();
        let other = cause(&this(OLD, AT), other_channel, None);
        assert_eq!(other, (Some(Cause::Apart(Apart::Unordered)), false));

        // The same revision is the same build, however the rest of the report reads.
        let same_build = cause(&this(OLD, AT), report(OLD, AT + 100, same_numbers), None);
        assert_eq!(same_build, (None, false));
    }

    /// A finding over other protocol numbers replaces the join's error, and one over the same
    /// numbers follows it.
    #[test]
    fn a_finding_over_the_same_protocol_numbers_keeps_the_joins_error() {
        let found = |cause| Finding {
            cause,
            host: "abc".into(),
            this: "def".into(),
        };
        let older = found(Cause::Older(Older::Host));
        assert_eq!(
            older.sentence_after("It failed.", "studio", "studio"),
            older.sentence("studio", "studio")
        );
        let apart = found(Cause::Apart(Apart::HostOlder));
        let said = apart.sentence_after("It failed.", "studio", "studio");
        assert_eq!(
            said,
            format!("It failed. {}", apart.sentence("studio", "studio"))
        );
        assert_eq!(
            apart.sentence_after("", "studio", "studio"),
            apart.sentence("studio", "studio")
        );
    }

    /// The manifest wait ends at its deadline, and a manifest that arrives after it is
    /// not waited for.
    #[test]
    fn a_manifest_that_takes_longer_than_its_wait_is_given_up_on() {
        let slow = || {
            std::thread::sleep(Duration::from_secs(2));
            Some(published(NEW, AT))
        };
        let started = std::time::Instant::now();
        let read = read_within(Duration::from_millis(100), &mut || true, slow);
        assert!(read.is_none());
        assert!(started.elapsed() < Duration::from_secs(1));
        let quick = read_within(Duration::from_secs(5), &mut || true, || {
            Some(published(NEW, AT))
        });
        assert!(quick.is_some());
    }

    /// Where the channel cannot order two builds (a host that does not know its commit's
    /// time, or another channel) the lower protocol number decides.
    #[test]
    fn without_a_build_order_the_lower_protocol_number_is_the_older_side() {
        let here = this(NEW, AT);
        let mut unknown_time = report(OLD, AT, (3, 4, 6));
        unknown_time.committed = None;
        let found = finding(
            &here,
            &BuildAnswer::Reported(Box::new(unknown_time)),
            || None,
        )
        .unwrap();
        assert_eq!(found.cause, Cause::Older(Older::Host));
        let mut other_channel = report(OLD, AT, (5, 4, 6));
        other_channel.channel = "release".into();
        let found = finding(
            &here,
            &BuildAnswer::Reported(Box::new(other_channel)),
            || None,
        )
        .unwrap();
        assert_eq!(found.cause, Cause::Older(Older::This));
    }

    /// An update is shown to have happened only by the host's own build report: a different
    /// build is an update, a receipt of this request's failure or of nothing newer is that,
    /// and a receipt of an earlier request, one that says the update began, or one that says
    /// "updated" over the same build, shows nothing.
    #[test]
    fn an_update_is_seen_only_in_the_hosts_own_build_report() {
        const ASKED_AT: u64 = AT + 50;
        let before = report(OLD, AT, (4, 4, 6));
        let last = |outcome: &str, step: Option<&str>| LastUpdate {
            outcome: outcome.into(),
            step: step.map(Into::into),
            finished: Some(AT),
            requested: Some(ASKED_AT),
        };
        let with = |last: Option<LastUpdate>| BuildReport {
            last_update: last,
            ..before.clone()
        };
        let mut after = report(NEW, AT + 100, (4, 4, 6));
        assert!(matches!(after_update(&before, &after), Seen::Updated(_)));
        // Another build, and this request's receipt says its new build did not start: the
        // build the host runs now is the one installed before, and both are said.
        after.last_update = Some(last("failed", Some("restart")));
        match after_update(&before, &after) {
            Seen::Failed {
                step,
                now_runs: Some(now),
            } => {
                assert_eq!(step.as_deref(), Some("restart"));
                assert_eq!(now.revision.as_deref(), Some(NEW));
            }
            seen => panic!("{seen:?}"),
        }
        // Another build with an earlier request's failure is this update's success.
        let mut earlier_failure = after.clone();
        earlier_failure.last_update = Some(LastUpdate {
            requested: Some(AT),
            ..last("failed", Some("restart"))
        });
        let before_failure = BuildReport {
            last_update: earlier_failure.last_update.clone(),
            ..before.clone()
        };
        assert!(matches!(
            after_update(&before_failure, &earlier_failure),
            Seen::Updated(_)
        ));
        assert_eq!(after_update(&before, &before), Seen::Waiting);
        assert_eq!(
            after_update(&before, &with(Some(last("failed", Some("install"))))),
            Seen::Failed {
                step: Some("install".into()),
                now_runs: None
            }
        );
        assert!(matches!(
            after_update(&before, &with(Some(last("up_to_date", None)))),
            Seen::NothingNewer(_)
        ));
        // The same receipt as before the request is an earlier update's.
        let earlier = with(Some(last("failed", Some("stop"))));
        assert_eq!(after_update(&earlier, &earlier), Seen::Waiting);
        // "Updated" over the same build is not an update seen.
        assert_eq!(
            after_update(&before, &with(Some(last("updated", None)))),
            Seen::Waiting
        );
        // The updater has begun and not ended.
        assert_eq!(
            after_update(&before, &with(Some(last("started", None)))),
            Seen::Waiting
        );
        // An earlier request's receipt, one step on since this request was made, is not this
        // request's: it carries the earlier hand-over time.
        let began = with(Some(last("started", None)));
        assert_eq!(
            after_update(&began, &with(Some(last("failed", Some("start"))))),
            Seen::Waiting
        );
        // A receipt that carries no hand-over time is no receipt of this request.
        let unasked = LastUpdate {
            requested: None,
            ..last("failed", Some("install"))
        };
        assert_eq!(after_update(&before, &with(Some(unasked))), Seen::Waiting);
    }

    /// Each refusal of the host is worded as its own: the mapping from the library's refusals
    /// keeps them apart, and a host that does not let this device in is told so in the words
    /// every command says that in.
    #[test]
    fn each_refusal_and_a_refused_device_have_their_own_words() {
        let said = |refusal| words::refused(refusal_of(refusal), "studio", "studio", None);
        let all = [
            (UpdateRefusal::Elevated, "administrator"),
            (UpdateRefusal::Foreground, "in a terminal"),
            (UpdateRefusal::NoCli, "which rdx started it"),
            (UpdateRefusal::Running, "already running"),
            (UpdateRefusal::UnknownStart, "how it was started"),
            (UpdateRefusal::Failed, "could not start its updater"),
            (UpdateRefusal::Other, "reason this rdx does not know"),
        ];
        for (refusal, needle) in all {
            let sentence = said(refusal);
            assert!(sentence.contains(needle), "{refusal:?}: {sentence}");
        }
        assert_eq!(
            trouble_words("studio", Trouble::Session(SessionError::NotPermitted)),
            rdx_words::NOT_ALLOWED
        );
        // A host whose key this computer saved closed the connection before any answer, which
        // a host that stops or a cut connection does too: no key is said to have changed.
        assert_eq!(
            trouble_words("studio", Trouble::Session(SessionError::Closed)),
            "studio did not answer as the host whose key this computer saved (or the connection was cut). Try again in a moment."
        );
    }
}
