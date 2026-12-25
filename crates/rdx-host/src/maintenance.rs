//! The host's half of the maintenance exchange (`docs/superpowers/specs/2026-10-19-remote-update-design.md`):
//! which build this host runs, and a request that it update itself, which it hands to the CLI
//! that started it.
//!
//! Admission let the peer in before it asked, exactly as for a desktop session, so nothing
//! here decides who may ask. Every answer is worked out off the loop that serves connections:
//! the receipt is read and the CLI is started on a blocking thread, each within its own
//! bound.
//!
//! The update itself is the CLI's: the host starts `rdx update --for-host <instance>
//! <version> <revision>` from the path the last host start saved (never from the environment
//! or `PATH`), with this build's own version and commit (`-` for none), reads the one line it
//! answers, and passes that on. Those words and that line are fixed: a host of this build
//! hands its updates to whatever later CLI is saved by then. That first stage checks the
//! running host, starts the updater detached so that it outlives this host, and exits. The
//! updater installs the new CLI, stops this host and starts it again the way it was started,
//! also where nothing newer is published but this host's build is not the CLI's.
//!
//! On macOS the first stage is started apart from this host's privacy grants ([`macos`]): the
//! saved CLI is a file this user may change, and a process the host starts would otherwise use
//! the host's Screen Recording and Accessibility.
#[cfg(target_os = "macos")]
mod macos;

use rdx_session::{
    maintenance_files, BuildReport, HostInstance, LastUpdate, MaintenanceAsk, PendingRequest,
    UpdateAnswer, UpdateRefusal,
};
#[cfg(not(target_os = "macos"))]
use std::process::{Child, ChildStdout, Command, Stdio};
use std::{
    io::{self, BufRead, BufReader, Read},
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

/// The words the first stage is started with: `rdx update --for-host <instance> <version>
/// <revision>`.
const FIRST_STAGE: [&str; 2] = ["update", "--for-host"];
/// What stands for a commit that a build was not made from.
const NO_REVISION: &str = "-";
/// How long the host waits for the first stage's line. The request has fifteen seconds from
/// its connection, and the asking side waits twenty.
const VERDICT_WAIT: Duration = Duration::from_secs(8);
/// How long the first stage then has to exit before the host ends it. The updater it started
/// does not depend on it.
const EXIT_WAIT: Duration = Duration::from_secs(2);
/// The most of the first stage's output that is read.
const MAX_VERDICT: u64 = 128;
/// What a hand-over can take before its answer is sent: the wait for the line and for the
/// exit.
const HAND_OVER: Duration = Duration::from_secs(10);
/// What is kept beyond that for the answer to be written and to reach the asking side.
const ANSWER_MARGIN: Duration = Duration::from_secs(2);

/// Whether a request with `remaining` before its admission deadline can be handed over and
/// still be answered. One with less is answered at once and nothing is started.
fn has_time_for_hand_over(remaining: Duration) -> bool {
    remaining >= HAND_OVER + ANSWER_MARGIN
}

/// Whether this host is handing an update over now. One at a time: another request meanwhile
/// is refused as one that is running.
static HANDING_OVER: AtomicBool = AtomicBool::new(false);

/// The one hand-over under way, for as long as this value lives.
struct HandingOver;

impl HandingOver {
    fn take() -> Option<Self> {
        let was_taken = HANDING_OVER.swap(true, Ordering::AcqRel);
        (!was_taken).then_some(Self)
    }
}

impl Drop for HandingOver {
    fn drop(&mut self) {
        HANDING_OVER.store(false, Ordering::Release);
    }
}

/// How many maintenance responses may run off the admission loop at once. One more is closed
/// unanswered so a slow admitted peer cannot pile up detached tasks or saturate the blocking pool.
const MAX_MAINTENANCE_ANSWERS: usize = 2;
static MAINTENANCE_ANSWERS: AtomicUsize = AtomicUsize::new(0);

/// One in-flight maintenance response task, of [`MAX_MAINTENANCE_ANSWERS`].
struct Answering;

impl Answering {
    fn take() -> Option<Self> {
        let mut count = MAINTENANCE_ANSWERS.load(Ordering::Acquire);
        loop {
            if count >= MAX_MAINTENANCE_ANSWERS {
                return None;
            }
            match MAINTENANCE_ANSWERS.compare_exchange_weak(
                count,
                count + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self),
                Err(actual) => count = actual,
            }
        }
    }
}

impl Drop for Answering {
    fn drop(&mut self) {
        MAINTENANCE_ANSWERS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Answers the maintenance request `request`, which admission let in, off the loop that
/// serves connections. `instance` is this host's hosting instance.
pub fn answer(request: PendingRequest, instance: HostInstance) {
    let Some(ask) = request.maintenance() else {
        return;
    };
    let Some(answering) = Answering::take() else {
        return;
    };
    tokio::spawn(async move {
        let _answering = answering;
        let _ = match ask {
            MaintenanceAsk::Build => {
                let last = tokio::task::spawn_blocking(maintenance_files::receipt).await;
                request.build(report(last.ok().flatten())).await
            }
            MaintenanceAsk::Update => {
                let remaining = request.remaining();
                request.update(update(instance, remaining).await).await
            }
        };
    });
}

/// This build's report of itself, with how the last update it handed over ended.
fn report(last_update: Option<LastUpdate>) -> BuildReport {
    let revision = env!("RDX_SOURCE_REVISION");
    BuildReport {
        channel: rdx_control::CHANNEL.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        revision: (!revision.is_empty()).then(|| revision.to_owned()),
        committed: env!("RDX_SOURCE_COMMITTED")
            .parse()
            .ok()
            .filter(|&seconds| seconds > 0),
        platform: std::env::consts::OS.to_owned(),
        architecture: std::env::consts::ARCH.to_owned(),
        session_protocol: rdx_control::SESSION_PROTOCOL.into(),
        control_protocol: rdx_control::CONTROL_PROTOCOL.into(),
        media_abi: rdx_control::MEDIA_ABI.into(),
        last_update,
    }
}

/// Hands an update over to the saved CLI, and says what came of it, where `remaining` is
/// enough for a hand-over to be answered: a first stage that could not be answered in time
/// would start an updater that nobody was told of.
async fn update(instance: HostInstance, remaining: Duration) -> UpdateAnswer {
    if !has_time_for_hand_over(remaining) {
        return UpdateAnswer::Refused(UpdateRefusal::Failed);
    }
    if let Some(refusal) = elevation_refusal() {
        return UpdateAnswer::Refused(refusal);
    }
    let Some(handing_over) = HandingOver::take() else {
        return UpdateAnswer::Refused(UpdateRefusal::Running);
    };
    let handed = tokio::task::spawn_blocking(move || {
        let _handing_over = handing_over;
        hand_over(&instance)
    });
    handed
        .await
        .unwrap_or(UpdateAnswer::Refused(UpdateRefusal::Failed))
}

/// An elevated Windows host would start its updater elevated too, and the host it starts
/// again with it: a host whose elevation cannot be read is taken for one.
#[cfg(target_os = "windows")]
fn elevation_refusal() -> Option<UpdateRefusal> {
    match rdx_control::current_process_elevated() {
        Ok(false) => None,
        Ok(true) | Err(_) => Some(UpdateRefusal::Elevated),
    }
}

#[cfg(not(target_os = "windows"))]
fn elevation_refusal() -> Option<UpdateRefusal> {
    None
}

fn hand_over(instance: &HostInstance) -> UpdateAnswer {
    let cli = match maintenance_files::cli() {
        Ok(Some(cli)) if maintenance_files::is_trusted_cli(&cli) => cli,
        _ => return UpdateAnswer::Refused(UpdateRefusal::NoCli),
    };
    let built = report(None);
    let revision = built.revision.as_deref().unwrap_or(NO_REVISION);
    let [update, for_host] = FIRST_STAGE;
    let args = [
        update,
        for_host,
        instance.as_str(),
        &built.version,
        revision,
    ];
    first_stage(&cli, &args)
}

/// Starts `program`, the first stage, with `args`, and reads its one line within
/// [`VERDICT_WAIT`] of starting it, a wait that includes what the start itself takes (on a
/// release macOS host, the check of the program's signature). Then it is given [`EXIT_WAIT`] to
/// exit, and ended and waited for if it has not, so that nothing of it is left to this host.
fn first_stage(program: &Path, args: &[&str]) -> UpdateAnswer {
    let until = Instant::now() + VERDICT_WAIT;
    match start(program, args) {
        Ok((stage, output)) => {
            let answer = verdict(output, until);
            end(stage);
            answer
        }
        Err(refusal) => UpdateAnswer::Refused(refusal),
    }
}

/// A first stage that was started, which the host waits for and ends.
trait Started {
    /// Whether it has exited, which reaps it.
    fn has_exited(&mut self) -> io::Result<bool>;
    /// Ends it and reaps it.
    fn end_now(&mut self);
}

/// On macOS the first stage is started apart from this host's privacy grants, and on a release
/// host signed with a Team ID resumed from a suspended start only as a program of that Team.
#[cfg(target_os = "macos")]
fn start(program: &Path, args: &[&str]) -> Result<(macos::Stage, io::PipeReader), UpdateRefusal> {
    macos::start(program, args, macos::required_team()?.as_deref())
}

/// Elsewhere it is started with no input and no error output.
#[cfg(not(target_os = "macos"))]
fn start(program: &Path, args: &[&str]) -> Result<(Child, ChildStdout), UpdateRefusal> {
    let mut command = command(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().map_err(|_| UpdateRefusal::Failed)?;
    match child.stdout.take() {
        Some(output) => Ok((child, output)),
        None => {
            end(child);
            Err(UpdateRefusal::Failed)
        }
    }
}

#[cfg(target_os = "windows")]
fn command(program: &Path) -> Command {
    rdx_windows_lifetime::windowless_command(program)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn command(program: &Path) -> Command {
    Command::new(program)
}

#[cfg(not(target_os = "macos"))]
impl Started for Child {
    fn has_exited(&mut self) -> io::Result<bool> {
        Ok(self.try_wait()?.is_some())
    }

    fn end_now(&mut self) {
        let _ = self.kill();
        let _ = self.wait();
    }
}

fn verdict(output: impl Read + Send + 'static, until: Instant) -> UpdateAnswer {
    let failed = UpdateAnswer::Refused(UpdateRefusal::Failed);
    let (said, heard) = mpsc::sync_channel(1);
    // The reader ends when the line does, or when the child is ended and its pipe closes.
    std::thread::spawn(move || {
        let mut line = String::new();
        let read = BufReader::new(output.take(MAX_VERDICT)).read_line(&mut line);
        let _ = said.send(read.map(|_| line));
    });
    match heard.recv_timeout(until.saturating_duration_since(Instant::now())) {
        Ok(Ok(line)) => answer_of(line.trim_end()),
        _ => failed,
    }
}

/// Waits [`EXIT_WAIT`] for `child` to exit, and otherwise ends it, and reaps it either way.
fn end(mut child: impl Started) {
    let until = Instant::now() + EXIT_WAIT;
    while Instant::now() < until {
        match child.has_exited() {
            Ok(true) => return,
            Ok(false) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => break,
        }
    }
    child.end_now();
}

/// What the first stage's line says. Anything else, no line included, is a failure.
fn answer_of(line: &str) -> UpdateAnswer {
    match line.split_once(' ') {
        None if line == "started" => UpdateAnswer::Started,
        None if line == "up_to_date" => UpdateAnswer::UpToDate,
        Some(("refused", word)) if is_word(word) => {
            UpdateAnswer::Refused(UpdateRefusal::from_word(word))
        }
        _ => UpdateAnswer::Refused(UpdateRefusal::Failed),
    }
}

fn is_word(word: &str) -> bool {
    (1..=32).contains(&word.len())
        && word
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A peer that asks reads the host's report strictly, so the host's own must always be
    /// one it would read: in every channel and on every platform this crate builds for.
    #[test]
    fn this_hosts_report_is_one_the_asking_side_reads() {
        let reported = report(None);
        assert!(reported.is_carried(), "{reported:?}");
        let last = LastUpdate {
            outcome: "failed".into(),
            step: Some("install".into()),
            finished: Some(1_700_000_000),
            requested: Some(1_699_999_990),
        };
        assert_eq!(report(Some(last.clone())).last_update, Some(last));
    }

    /// A request is handed over only with time left for the first stage's line and exit and
    /// a margin for the answer to leave: the asking side would hear nothing of an updater
    /// started for it.
    #[test]
    fn a_request_is_handed_over_only_with_time_for_the_hand_over_and_its_answer() {
        assert!(!has_time_for_hand_over(Duration::ZERO));
        assert!(!has_time_for_hand_over(HAND_OVER));
        assert!(!has_time_for_hand_over(
            HAND_OVER + ANSWER_MARGIN - Duration::from_millis(1)
        ));
        assert!(has_time_for_hand_over(HAND_OVER + ANSWER_MARGIN));
    }

    /// The first stage's line is passed on only as one of its fixed words. A reason this
    /// build does not know is a refusal still.
    #[test]
    fn the_first_stages_line_is_read_by_its_words() {
        let refused = UpdateAnswer::Refused;
        for (line, expected) in [
            ("started", UpdateAnswer::Started),
            ("up_to_date", UpdateAnswer::UpToDate),
            ("refused foreground", refused(UpdateRefusal::Foreground)),
            (
                "refused unknown_start",
                refused(UpdateRefusal::UnknownStart),
            ),
            ("refused disk_full", refused(UpdateRefusal::Other)),
            ("", refused(UpdateRefusal::Failed)),
            ("Started", refused(UpdateRefusal::Failed)),
            ("refused", refused(UpdateRefusal::Failed)),
            ("refused Bell\u{7}", refused(UpdateRefusal::Failed)),
            ("started now", refused(UpdateRefusal::Failed)),
        ] {
            assert_eq!(answer_of(line), expected, "{line:?}");
        }
    }

    /// One hand-over at a time: a second while one is under way is refused.
    #[test]
    fn a_second_hand_over_waits_for_the_first_to_end() {
        let first = HandingOver::take().expect("no hand-over was under way");
        assert!(HandingOver::take().is_none());
        drop(first);
        assert!(HandingOver::take().is_some());
    }

    /// The first stage's own line is what the host answers, read from the real process (on
    /// macOS, one started apart from the host's privacy grants); one that says nothing, or
    /// cannot be started, is a failure.
    #[cfg(unix)]
    #[test]
    fn the_host_answers_with_what_its_first_stage_said() {
        let shell = |script| first_stage(Path::new("/bin/sh"), &["-c", script]);
        let refused = UpdateAnswer::Refused;
        for (script, expected) in [
            ("echo started", UpdateAnswer::Started),
            (
                "echo refused running; exit 1",
                refused(UpdateRefusal::Running),
            ),
            ("exit 0", refused(UpdateRefusal::Failed)),
        ] {
            assert_eq!(shell(script), expected, "{script}");
        }
        let missing = first_stage(Path::new("/nonexistent/rdx"), &[]);
        assert_eq!(missing, refused(UpdateRefusal::Failed));
    }
}
