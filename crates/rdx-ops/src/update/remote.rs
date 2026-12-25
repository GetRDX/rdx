//! The two hidden stages of an update that the running host hands over
//! (`docs/superpowers/specs/2026-10-19-remote-update-design.md`). Neither is in help.
//!
//! `rdx update --for-host <instance> <version> <revision>` is what the host starts, from the
//! path the last background host start saved (`note_cli`), with its own build (`-` for no
//! commit). It checks that the host running here is the one that asked and how that host was
//! started, by the host's own records and not by sign-in startup alone, starts the updater
//! apart from it, and prints one line for the host to pass on: `started`, or `refused <word>`
//! with the word of an `UpdateRefusal`. It installs nothing itself, so it answers within the
//! host's wait.
//!
//! `rdx update --apply-for-host <instance> <detach|daemon> <same|other> <requested>` is that
//! updater: `same` where the host runs this CLI's build, and `requested` the time of the
//! hand-over, which every receipt of the update carries. It saves a `started` receipt first,
//! then installs the newest build as `rdx update` does. Where one was installed, or the host
//! runs another build than this CLI, it stops the host (`host down`, first with the rdx that
//! was installed before this update, which speaks the control protocol of a host it started)
//! and starts it again the way it was started (`host --detach` or `host --daemon`), which
//! installs the components the new `rdx` pins, as every host start does. A daemon on macOS is
//! stopped with `host --daemon-remove` instead, which also removes its sign-in registration:
//! a start that replaces the host component refuses while it is registered, and
//! `host --daemon` registers it again. Where that start fails after an install it starts the
//! rdx installed before once the same way (on macOS after removing a daemon's registration
//! again), so that a failed update leaves a host running where it can. It saves how it ended in
//! `remote-update.json`: words and times, nothing that names a person, a computer or an
//! address. One updater runs at a time (`.rdx-remote-update.lock` in the channel's own folder,
//! never inside a sealed `.app` bundle), and one
//! that finds another host running than the one that asked does nothing.
use super::{install, plan, this_platform, Plan, PlanError, Source, BASE_URL};
use crate::own_host::{Detail, Elevation, Keeper, SignIn, Start};
use rdx_control::HostInstance;
use rdx_session::{maintenance_files, LastUpdate, UpdateRefusal};
use std::{
    io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// The updater's lock, in the channel's own folder so no unsealed file ever lands inside a
/// macOS `.app` bundle.
const LOCK_NAME: &str = ".rdx-remote-update.lock";
/// The word that starts the updater.
pub const APPLY: &str = "--apply-for-host";
/// The word that starts the first stage.
pub const FOR_HOST: &str = "--for-host";
/// The word that starts the move of this computer's running host onto this build, which
/// `rdx update` hands to the signed-in desktop session (`handover`).
pub const MOVE: &str = "--move-host";
/// What the host gives for a commit its build was not made from.
const NO_REVISION: &str = "-";
/// The words of `rdx` that stop the host, however it was started. They leave sign-in startup
/// as it is, so on Linux and Windows a daemon's is not removed and set up again.
const STOP: [&str; 2] = ["host", "down"];
/// The words of `rdx` that stop the host and remove its sign-in registration. On macOS a
/// daemon host is stopped with these instead of `STOP`: a start that replaces the host
/// component refuses while the one installed is registered (`installed::require_no_sign_in`),
/// and `host --daemon` registers it again. Linux and Windows have no such refusal.
const STOP_AND_REMOVE: [&str; 2] = ["host", "--daemon-remove"];
/// How long the updater leaves the host running after it starts. The host passes the first
/// stage's line on as soon as it reads it, which takes far less than this; the host is not
/// stopped before its answer has gone.
const ANSWER_GRACE: Duration = Duration::from_secs(5);
/// How long the host's stop may take.
const STOP_LIMIT: Duration = Duration::from_secs(60);
/// How long its start may take, a first start of new components included.
const START_LIMIT: Duration = Duration::from_secs(120);
/// How long the first stage may take before it starts the updater. The host waits 8 s for
/// its line from the moment it started it; what is left covers the start of the updater, the
/// line and the start of this process.
const FIRST_STAGE_LIMIT: Duration = Duration::from_secs(5);
/// How often a command the updater runs is looked at while it runs.
const POLL: Duration = Duration::from_millis(100);
const ISOLATED: &str =
    "An update a host hands over, or a move of this computer's host, is not run while RDX_STATE_DIR is set. Nothing was changed.";

/// How the host was started, and so how the updater starts it again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restart {
    /// `rdx host --detach`: until sign-out.
    Detach,
    /// `rdx host --daemon`: now and at every sign-in.
    Daemon,
}

impl Restart {
    pub fn from_word(word: &str) -> Option<Self> {
        [Self::Detach, Self::Daemon]
            .into_iter()
            .find(|restart| restart.word() == word)
    }

    fn word(self) -> &'static str {
        match self {
            Self::Detach => "detach",
            Self::Daemon => "daemon",
        }
    }

    /// The words of `rdx` that start it again.
    fn start(self) -> [&'static str; 2] {
        match self {
            Self::Detach => ["host", "--detach"],
            Self::Daemon => ["host", "--daemon"],
        }
    }

    /// Whether the host's stop also removes its sign-in registration, so that the start
    /// after it can replace the host component: a daemon on macOS.
    fn removes_sign_in(self) -> bool {
        cfg!(target_os = "macos") && self == Self::Daemon
    }

    /// The words of `rdx` that stop it.
    fn stop(self) -> [&'static str; 2] {
        if self.removes_sign_in() {
            STOP_AND_REMOVE
        } else {
            STOP
        }
    }
}

/// Whether the host that asked runs this CLI's own build. One that does not is started again
/// with this build even where the channel has nothing newer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostBuild {
    Same,
    Other,
}

impl HostBuild {
    pub fn from_word(word: &str) -> Option<Self> {
        [Self::Same, Self::Other]
            .into_iter()
            .find(|build| build.word() == word)
    }

    fn word(self) -> &'static str {
        match self {
            Self::Same => "same",
            Self::Other => "other",
        }
    }

    /// The build the host names by `version` and `revision` (`-` for none), set against this
    /// CLI's own.
    pub fn of_host(version: &str, revision: &str) -> Self {
        Self::compared(
            (version, revision),
            (env!("CARGO_PKG_VERSION"), crate::SOURCE_REVISION),
        )
    }

    fn compared((version, revision): (&str, &str), ours: (&str, &str)) -> Self {
        let revision = if revision == NO_REVISION {
            ""
        } else {
            revision
        };
        if (version, revision) == ours {
            Self::Same
        } else {
            Self::Other
        }
    }
}

/// Saves this program as the CLI that the host it is about to start hands its updates to,
/// and this build as the one that started it, which `rdx update` reads to tell whether the
/// host runs another build than the CLI it installed (`own_build`). A run that
/// `RDX_STATE_DIR` isolates saves nothing of the installed RDX's. A path that cannot be found
/// or saved does not stop the start: the host then answers an update with `no_cli`, which says
/// what is missing.
pub fn note_cli() {
    if crate::discovery::state_dir_override().is_some() {
        return;
    }
    if let Ok(program) = install::running_program() {
        let _ = maintenance_files::save_cli(&program);
    }
    let _ = maintenance_files::save_host_build(&own_build());
}

/// This build as `note_cli` saves it: its version, and its commit where it has one.
pub fn own_build() -> String {
    let version = env!("CARGO_PKG_VERSION");
    match crate::SOURCE_REVISION {
        "" => version.to_owned(),
        revision => format!("{version} {revision}"),
    }
}

/// The first stage: prints the one line the host passes on.
pub fn first_stage(
    instance: &HostInstance,
    build: HostBuild,
    output: &mut impl io::Write,
) -> Result<(), String> {
    super::say(output, &verdict(hand_on(instance, build)))
}

/// The line the host reads for what the first stage did.
fn verdict(handed: Result<(), UpdateRefusal>) -> String {
    match handed {
        Ok(()) => "started".to_owned(),
        Err(refusal) => format!("refused {}", refusal.word()),
    }
}

/// Checks the host that asked and starts the updater apart from it.
fn hand_on(instance: &HostInstance, build: HostBuild) -> Result<(), UpdateRefusal> {
    let since = Instant::now();
    if crate::discovery::state_dir_override().is_some() {
        return Err(UpdateRefusal::Failed);
    }
    let running = crate::own_host::running();
    let restart = restart_of(
        instance,
        running.as_ref(),
        || crate::own_host::keeper(instance.as_str()),
        crate::own_host::sign_in,
        rdx_control::earlier_build_host_runs,
    )?;
    let program = install::running_program().map_err(|_| UpdateRefusal::Failed)?;
    is_free(&program)?;
    let requested = seconds_now().ok_or(UpdateRefusal::Failed)?.to_string();
    // The reads above can take seconds (a Linux host's socket is waited on for up to 5 s):
    // an updater is never started for a host that may have stopped waiting for this line.
    in_time(since.elapsed())?;
    let args = [
        "update",
        APPLY,
        instance.as_str(),
        restart.word(),
        build.word(),
        &requested,
    ];
    start_apart(&program, &args).map_err(|_| UpdateRefusal::Failed)
}

/// How the host running here was started, where it is the host `asked` names and an updater
/// can stop it and start it again the same way. `running` is that host's instance and what it
/// says of itself; `keeper` reads what the host's own records say started it, and `sign_in`
/// whether sign-in startup is on. A host that sign-in startup started is one only while that
/// startup is on still: where the two disagree, or either cannot be read, it is not guessed.
/// `earlier_host` says whether a host of an earlier build runs, which keeps its sockets where
/// this build does not look (`crate::earlier_host`, transitional): where the host that asked
/// is not seen and one does, it was most likely that host.
fn restart_of(
    asked: &HostInstance,
    running: Option<&(String, Detail)>,
    keeper: impl FnOnce() -> Keeper,
    sign_in: impl FnOnce() -> SignIn,
    earlier_host: impl FnOnce() -> bool,
) -> Result<Restart, UpdateRefusal> {
    let Some((_, detail)) = running.filter(|(instance, _)| instance == asked.as_str()) else {
        return Err(if earlier_host() {
            UpdateRefusal::UnknownStart
        } else {
            UpdateRefusal::Failed
        });
    };
    // A host whose rights cannot be read is taken for one with administrator rights.
    if matches!(
        detail.elevation,
        Some(Elevation::Elevated | Elevation::Unread)
    ) {
        return Err(UpdateRefusal::Elevated);
    }
    match detail.start {
        Start::Foreground => return Err(UpdateRefusal::Foreground),
        Start::Stopping | Start::Unknown => return Err(UpdateRefusal::UnknownStart),
        Start::Background => {}
    }
    match keeper() {
        Keeper::Detached => Ok(Restart::Detach),
        Keeper::AtSignIn => match sign_in() {
            SignIn::On => Ok(Restart::Daemon),
            SignIn::Off | SignIn::NeedsApproval | SignIn::Unread | SignIn::NotRead => {
                Err(UpdateRefusal::UnknownStart)
            }
        },
        Keeper::Unknown => Err(UpdateRefusal::UnknownStart),
    }
}

/// Whether the first stage, `elapsed` into its run, may still start the updater.
fn in_time(elapsed: Duration) -> Result<(), UpdateRefusal> {
    if elapsed <= FIRST_STAGE_LIMIT {
        Ok(())
    } else {
        Err(UpdateRefusal::Failed)
    }
}

/// The lock files checked before starting an updater. Bundled apps (and any program inside a
/// macOS `.app` bundle) never touch `program`'s parent directory because adding a lock file
/// inside `RDX.app/Contents/Helpers/` breaks the bundle's sealed code signature.
fn free_lock_paths(program: &Path, channel: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::with_capacity(3);
    let inside_macos_app =
        cfg!(target_os = "macos") && crate::app_tree::enclosing_app_of(program).is_some();
    if !crate::app_tree::BUNDLED && !inside_macos_app {
        if let Some(folder) = program.parent().filter(|p| !p.as_os_str().is_empty()) {
            paths.push(folder.join(install::LOCK_NAME));
        }
    }
    paths.push(channel.join(install::APP_LOCK_NAME));
    paths.push(channel.join(LOCK_NAME));
    paths
}

/// Whether no update runs now: neither `rdx update`'s (standalone or whole-app) nor an
/// updater's. Each lock is let go as soon as it is taken; the updater takes its own again.
fn is_free(program: &Path) -> Result<(), UpdateRefusal> {
    let channel = install::ensure_channel_folder().map_err(|_| UpdateRefusal::Failed)?;
    is_free_at(program, &channel)
}

fn is_free_at(program: &Path, channel: &Path) -> Result<(), UpdateRefusal> {
    for path in free_lock_paths(program, channel) {
        match install::Lock::take_path(path) {
            Ok(_taken) => {}
            Err(refused) if refused.is_busy => return Err(UpdateRefusal::Running),
            Err(_) => return Err(UpdateRefusal::Failed),
        }
    }
    Ok(())
}

/// Takes the remote-updater / host-move lock in `channel`. Returns `Ok(None)` when another
/// updater already holds it (and owns the receipt), and `Err(said)` on non-busy errors (such
/// as read-only or permission denied) so callers fail loudly rather than returning `Ok(())`
/// without writing a receipt.
fn take_remote_lock(channel: &Path) -> Result<Option<install::Lock>, String> {
    match install::Lock::take_path(channel.join(LOCK_NAME)) {
        Ok(lock) => Ok(Some(lock)),
        Err(refused) if refused.is_busy => Ok(None),
        Err(refused) => Err(refused.said),
    }
}

/// Prepares the channel folder and takes the remote-updater / host-move lock, recording a failed
/// receipt at `failure_step` on non-busy errors so failures are never swallowed without a receipt.
fn acquire_remote_lock(
    requested: u64,
    failure_step: Step,
) -> Result<Option<install::Lock>, String> {
    let fail = |error| {
        let _ = maintenance_files::save_receipt(
            &Ended::Failed(failure_step).receipt(seconds_now(), requested),
        );
        error
    };
    let channel = install::ensure_channel_folder().map_err(|error| {
        fail(format!(
            "Could not prepare this account's RDX folder ({error})."
        ))
    })?;
    take_remote_lock(&channel).map_err(fail)
}

/// The updater, started by the first stage for the host `instance` names at `requested`.
pub fn updater(
    instance: &HostInstance,
    restart: Restart,
    build: HostBuild,
    requested: u64,
) -> Result<(), String> {
    let since = Instant::now();
    if crate::discovery::state_dir_override().is_some() {
        return Err(ISOLATED.into());
    }
    let program = install::running_program()?;
    // Another updater runs, and it saves how it ends. Non-busy lock failures must not be
    // swallowed as Ok(()) without a receipt.
    let Some(_updating) = acquire_remote_lock(requested, Step::Install)? else {
        return Ok(());
    };
    // The host that asked has stopped, or was started again since: this request is over.
    let is_asking_host =
        crate::own_host::running().is_some_and(|(running, _)| running == instance.as_str());
    if !is_asking_host {
        return Ok(());
    }
    let unsaved = |error| format!("Could not save how the update stands ({error}).");
    // Nothing is changed that a receipt of this request could not be saved for.
    maintenance_files::save_receipt(&begun(requested)).map_err(unsaved)?;
    let ended = apply(&program, restart, build, since);
    maintenance_files::save_receipt(&ended.receipt(seconds_now(), requested)).map_err(unsaved)
}

/// What the move found running here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Moving {
    /// A host runs in the background, and is started again this way.
    Restart(Restart),
    /// No host runs, for certain: there is nothing to move.
    Nothing,
    /// A host runs that a move leaves as it is: one in a terminal, one with administrator
    /// rights, or one whose start cannot be told.
    Left,
}

/// How the host running here is started again by a move. `running` is the host this build
/// reaches, `keeper` what its own records say started it, `sign_in` whether sign-in startup is
/// on, `earlier_host` whether a host of an earlier build runs, which keeps its endpoints
/// where this build does not look (`crate::earlier_host`), and `is_absent` whether no host
/// runs for certain: a host that runs but does not answer is left, never taken for none.
/// Unlike an update a host handed over,
/// a move is not asked by the host: where its records do not name its start, sign-in startup
/// does, since a background host runs either until sign-out or from sign-in startup.
fn restart_for_move(
    running: Option<&(String, Detail)>,
    keeper: impl FnOnce(&str) -> Keeper,
    sign_in: impl FnOnce() -> SignIn,
    earlier_host: impl FnOnce() -> bool,
    is_absent: impl FnOnce() -> bool,
) -> Moving {
    let by_sign_in = |sign_in: SignIn| match sign_in {
        SignIn::On => Moving::Restart(Restart::Daemon),
        SignIn::Off | SignIn::NeedsApproval => Moving::Restart(Restart::Detach),
        SignIn::Unread | SignIn::NotRead => Moving::Left,
    };
    // A background host whose sign-in startup cannot be read is still moved: an update must
    // not leave a host of the older build running (RC.4 left one, "could not be stopped").
    // One its records say sign-in started is a daemon. Any other is stopped and started until
    // sign-out, and that start puts back a sign-in registration it had to take off to replace
    // the host (`installed_host::detach`), so whether sign-in startup was on is not lost.
    let of_background = |keeper: Keeper, sign_in: SignIn| match (keeper, by_sign_in(sign_in)) {
        (Keeper::AtSignIn, Moving::Left) => Moving::Restart(Restart::Daemon),
        (_, Moving::Left) => Moving::Restart(Restart::Detach),
        (_, moving) => moving,
    };
    let Some((instance, detail)) = running else {
        return if earlier_host() {
            by_sign_in(sign_in())
        } else if is_absent() {
            Moving::Nothing
        } else {
            Moving::Left
        };
    };
    if matches!(
        detail.elevation,
        Some(Elevation::Elevated | Elevation::Unread)
    ) || detail.start != Start::Background
    {
        return Moving::Left;
    }
    match keeper(instance) {
        Keeper::Detached => Moving::Restart(Restart::Detach),
        keeper => of_background(keeper, sign_in()),
    }
}

/// The move `rdx update` hands to the signed-in desktop session, where the host runs and
/// where a host can be stopped and started (`handover`), once an update has put this program
/// in place: it stops the host running here, however an earlier build started it, and starts
/// it again with this program the way it was started, falling back to the copy kept last.
/// `requested` is when `rdx update` handed it over, which its receipts carry, so that
/// `rdx update` can read how it ended. One move of a folder runs at a time, and an update a
/// host handed over takes the same lock.
pub fn move_host(requested: u64) -> Result<(), String> {
    if crate::discovery::state_dir_override().is_some() {
        return Err(ISOLATED.into());
    }
    let program = install::running_program()?;
    let Some(_updating) = acquire_remote_lock(requested, Step::StopWithoutInstall)? else {
        return Ok(());
    };
    let unsaved = |error| format!("Could not save how the update stands ({error}).");
    maintenance_files::save_receipt(&begun(requested)).map_err(unsaved)?;
    let running = crate::own_host::running();
    let moving = restart_for_move(
        running.as_ref(),
        crate::own_host::keeper,
        crate::own_host::sign_in,
        rdx_control::earlier_build_host_runs,
        crate::own_host::is_absent,
    );
    let ended = match moving {
        Moving::Nothing => Ended::UpToDate,
        Moving::Left => Ended::Failed(Step::StopWithoutInstall),
        Moving::Restart(restart) => restart_with(
            restart,
            &Programs::moving(&program, trusted_kept(&program)),
            runs_within,
            Probes {
                is_hosting: || crate::own_host::running().is_some(),
                is_absent: || {
                    crate::own_host::is_absent() && !rdx_control::earlier_build_host_runs()
                },
            },
            maintenance_files::is_trusted_cli,
            |path| {
                let _ = maintenance_files::save_cli(path);
            },
        ),
    };
    if ended == Ended::Updated {
        install::remove_legacy_kept(&program);
    }
    maintenance_files::save_receipt(&ended.receipt(seconds_now(), requested)).map_err(unsaved)
}

/// The copies kept beside `program` that a move may run: only those a host could start too.
fn trusted_kept(program: &Path) -> Vec<PathBuf> {
    install::kept_programs(program)
        .into_iter()
        .filter(|kept| maintenance_files::is_trusted_cli(kept))
        .collect()
}

/// The receipt an updater saves as it begins, before it changes anything.
fn begun(requested: u64) -> LastUpdate {
    LastUpdate {
        outcome: "started".to_owned(),
        step: None,
        finished: None,
        requested: Some(requested),
    }
}

/// How an update a host handed over ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    /// The host was started again with this build or a newer one.
    Updated,
    /// There was nothing newer and the host ran this build; it was left as it was.
    UpToDate,
    /// The step that failed. Up to the stop the host runs as it did; after a failed start
    /// no host runs, and after a failed `Restart` the rdx installed before runs.
    Failed(Step),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Reading the channel's newest build failed for a reason not told apart.
    Check,
    /// The channel's manifest could not be fetched.
    CheckUnreachable,
    /// What the channel published was refused.
    CheckRefused,
    Install,
    /// After an install, the host could not be stopped and still runs.
    Stop,
    /// After an install, the host was stopped and started neither with the new rdx nor with
    /// the one installed before it (also where that one was no longer trusted to be run).
    Start,
    /// After an install, the host did not start with the new rdx, and the rdx installed
    /// before it was started instead.
    Restart,
    /// Nothing was installed (the host ran another build than this CLI's), and the host
    /// could not be stopped to be started with this CLI. It still runs.
    StopWithoutInstall,
    /// Nothing was installed, the host was stopped and this CLI could not start it. There
    /// was no other rdx to fall back to.
    StartWithoutInstall,
}

impl Step {
    /// The step a check that failed with `error` is reported as.
    fn of_check(error: &PlanError) -> Self {
        match error {
            PlanError::Unreachable(_) => Self::CheckUnreachable,
            PlanError::Refused(_) => Self::CheckRefused,
        }
    }

    fn word(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::CheckUnreachable => "check_unreachable",
            Self::CheckRefused => "check_refused",
            Self::Install => "install",
            Self::Stop => "stop",
            Self::Start => "start",
            Self::Restart => "restart",
            Self::StopWithoutInstall => "stop_without_install",
            Self::StartWithoutInstall => "start_without_install",
        }
    }
}

impl Ended {
    fn receipt(self, finished: Option<u64>, requested: u64) -> LastUpdate {
        let (outcome, step) = match self {
            Self::Updated => ("updated", None),
            Self::UpToDate => ("up_to_date", None),
            Self::Failed(step) => ("failed", Some(step.word())),
        };
        LastUpdate {
            outcome: outcome.to_owned(),
            step: step.map(str::to_owned),
            finished,
            requested: Some(requested),
        }
    }
}

/// The programs a restart runs: those to stop the host with, each in turn until one stops
/// it, the one to start it with, and the rdx installed before, to start where that start
/// fails.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Programs {
    stop: Vec<PathBuf>,
    start: PathBuf,
    earlier: Option<PathBuf>,
}

impl Programs {
    /// After an install: the rdx installed before stops the host first. Where the host runs
    /// that rdx's build, that rdx started it and speaks its control protocol, which a later
    /// build need not; where the host runs an older build still, the new rdx is tried next.
    fn installed(installed: install::Installed) -> Self {
        Self {
            stop: vec![installed.previous.clone(), installed.program.clone()],
            start: installed.program,
            earlier: Some(installed.previous),
        }
    }

    /// A move of the host that runs here onto `program`, which an update has already put in
    /// place: the copies earlier updates kept stop it first, the one kept last before the
    /// others (the host most likely runs that build, and speaks only its control protocol),
    /// then `program`. The copy kept last is what a failed start falls back to.
    fn moving(program: &Path, kept: Vec<PathBuf>) -> Self {
        let earlier = kept.first().cloned();
        let mut stop = kept;
        stop.push(program.to_owned());
        Self {
            stop,
            start: program.to_owned(),
            earlier,
        }
    }

    /// Nothing was installed: this program stops the host and starts it, and there is no
    /// other rdx to fall back to.
    fn unchanged(program: &Path) -> Self {
        Self {
            stop: vec![program.to_owned()],
            start: program.to_owned(),
            earlier: None,
        }
    }
}

/// Installs the newest build, and where there was one, or the host runs another build than
/// this one, starts the host again with it.
fn apply(program: &Path, restart: Restart, build: HostBuild, since: Instant) -> Ended {
    let (Some(platform), Ok(source)) = (
        this_platform(),
        Source::for_channel(rdx_control::CHANNEL, BASE_URL),
    ) else {
        return Ended::Failed(Step::Check);
    };
    let programs = match plan(&source, platform) {
        Ok(Plan::Newer(newer)) => match newer.install(
            super::Purpose::Update { handoff_pid: None },
            &mut io::sink(),
        ) {
            Ok(super::InstallStep::Installed(installed)) => Programs::installed(installed),
            Ok(super::InstallStep::HandoffStarted { .. }) | Err(_) => {
                return Ended::Failed(Step::Install);
            }
        },
        Ok(Plan::Unchanged(_)) if build == HostBuild::Same => return Ended::UpToDate,
        Ok(Plan::Unchanged(_)) => Programs::unchanged(program),
        Err(error) => return Ended::Failed(Step::of_check(&error)),
    };
    std::thread::sleep(ANSWER_GRACE.saturating_sub(since.elapsed()));
    restart_with(
        restart,
        &programs,
        runs_within,
        Probes {
            is_hosting: || crate::own_host::running().is_some(),
            is_absent: crate::own_host::is_absent,
        },
        maintenance_files::is_trusted_cli,
        |path| {
            let _ = maintenance_files::save_cli(path);
        },
    )
}

/// Stops the host and starts it again as `restart` says, each by `run`, which says whether
/// the program and words it ran succeeded within the limit it is given. After every stop
/// failed, the host is started only where `is_absent` says for certain that none runs: one
/// that runs, or cannot be read, is not started a second time beside it, and a stop counts only
/// where `is_absent` finds no host after it. A start that failed
/// counts as one where `is_hosting` finds a host running after it: on macOS `host --daemon`
/// ends in an error while Login Items waits for approval, and the host it started runs on
/// detached meanwhile. The rdx installed before is started only where `is_trusted` still
/// takes it as a saved CLI, and `restore_cli` runs with `programs.start` afterwards so future
/// updates still hand over to the new CLI rather than the fallback copy. Where the stop
/// removes sign-in startup (a daemon on macOS), it is removed again before that start, since
/// the failed start may have registered the new build.
fn restart_with(
    restart: Restart,
    programs: &Programs,
    mut run: impl FnMut(&Path, &[&str], Duration) -> bool,
    host: Probes<impl FnMut() -> bool, impl FnMut() -> bool>,
    is_trusted: impl Fn(&Path) -> bool,
    restore_cli: impl FnOnce(&Path),
) -> Ended {
    let Probes {
        mut is_hosting,
        mut is_absent,
    } = host;
    let is_installed = programs.earlier.is_some();
    let (failed_stop, failed_start) = if is_installed {
        (Step::Stop, Step::Start)
    } else {
        (Step::StopWithoutInstall, Step::StartWithoutInstall)
    };
    // A stop counts once no host is left: a program of one build can find no host of its own
    // and succeed beside the host of another build, which it does not reach.
    let stops = |run: &mut dyn FnMut(&Path, &[&str], Duration) -> bool,
                 is_absent: &mut dyn FnMut() -> bool| {
        programs
            .stop
            .iter()
            .any(|program| run(program, &restart.stop(), STOP_LIMIT) && is_absent())
    };
    if !stops(&mut run, &mut is_absent) && !is_absent() {
        return Ended::Failed(failed_stop);
    }
    let mut starts = |run: &mut dyn FnMut(&Path, &[&str], Duration) -> bool, program: &Path| {
        run(program, &restart.start(), START_LIMIT) || is_hosting()
    };
    if starts(&mut run, &programs.start) {
        return Ended::Updated;
    }
    let Some(earlier) = programs.earlier.as_deref().filter(|path| is_trusted(path)) else {
        return Ended::Failed(failed_start);
    };
    if restart.removes_sign_in() {
        // No host runs after a failed start, so this only removes what that start may have
        // registered. Whether it did is not needed: the start below says how it ended.
        stops(&mut run, &mut is_absent);
    }
    let started_earlier = starts(&mut run, earlier);
    // A start of the rdx installed before saved that copy as the CLI that the host hands
    // its updates to; the next update is the new rdx's to make.
    restore_cli(&programs.start);
    if started_earlier {
        Ended::Failed(Step::Restart)
    } else {
        Ended::Failed(failed_start)
    }
}

/// What the updater asks of the host here between its steps.
struct Probes<H, A> {
    /// Whether a host runs and answers.
    is_hosting: H,
    /// Whether no host runs, for certain.
    is_absent: A,
}

/// Runs `program` with `words`, and says whether it succeeded within `limit`. One that has not
/// ended by then is ended, and counts as failed.
fn runs_within(program: &Path, words: &[&str], limit: Duration) -> bool {
    let mut command = plain_command(program);
    command
        .args(words)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let until = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < until => std::thread::sleep(POLL),
            _ => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

#[cfg(target_os = "windows")]
fn plain_command(program: &Path) -> Command {
    rdx_windows_lifetime::windowless_command(program)
}

#[cfg(not(target_os = "windows"))]
fn plain_command(program: &Path) -> Command {
    Command::new(program)
}

fn seconds_now() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|elapsed| elapsed.as_secs())
}

/// Starts the updater so that stopping the host does not end it: in a process group of its
/// own, which launchd's end of the host's job does not reach. It is not waited for: the first
/// stage exits at once, and the system reaps the updater.
#[cfg(target_os = "macos")]
pub(super) fn start_apart(program: &Path, args: &[&str]) -> io::Result<()> {
    spawn_in_own_group(program, args).map(|_updater| ())
}

#[cfg(target_os = "macos")]
fn spawn_in_own_group(program: &Path, args: &[&str]) -> io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
}

/// Starts the updater as a user unit of its own: stopping the host's unit ends every process
/// in it, however they were started.
#[cfg(target_os = "linux")]
pub(super) fn start_apart(program: &Path, args: &[&str]) -> io::Result<()> {
    crate::linux_startup::start_apart(program, args)
}

/// Starts the updater outside every job the host runs in, without a window. Where a job
/// refuses that, the updater is not started at all: inside the host's job it would end with
/// the host it stops, half-way through the update.
#[cfg(target_os = "windows")]
pub(super) fn start_apart(program: &Path, args: &[&str]) -> io::Result<()> {
    use rdx_windows_lifetime::{spawn_outside, Launch};
    use std::ffi::OsString;
    use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let launch = Launch {
        program,
        args: &args,
        env: &[],
    };
    spawn_outside(&launch, CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP).map(|_updater| ())
}

#[cfg(test)]
mod tests {
    use super::super::{manifest, plan_of};
    use super::*;

    const ASKED: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const ANOTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn host(instance: &str, start: Start, elevation: Option<Elevation>) -> (String, Detail) {
        let detail = Detail {
            instance: instance.to_owned(),
            start,
            occupancy: "idle".into(),
            session: None,
            permissions: None,
            elevation,
            guest_links: None,
        };
        (instance.to_owned(), detail)
    }

    fn restart(
        running: Option<(String, Detail)>,
        keeper: Keeper,
        sign_in: SignIn,
    ) -> Result<Restart, UpdateRefusal> {
        restart_of(
            &ASKED.parse().unwrap(),
            running.as_ref(),
            || keeper,
            || sign_in,
            || false,
        )
    }

    fn background() -> (String, Detail) {
        host(ASKED, Start::Background, None)
    }

    /// The updater starts the host again the way the host's own records say it was started,
    /// whatever sign-in startup says on its own: a detached host is started detached again
    /// with sign-in startup on, and only a host that sign-in startup started, while it is on,
    /// is started as a daemon.
    #[test]
    fn a_host_is_started_again_the_way_its_own_records_say_it_was_started() {
        for sign_in in [
            SignIn::On,
            SignIn::Off,
            SignIn::NeedsApproval,
            SignIn::Unread,
            SignIn::NotRead,
        ] {
            assert_eq!(
                restart(Some(background()), Keeper::Detached, sign_in),
                Ok(Restart::Detach),
                "{sign_in:?}"
            );
        }
        assert_eq!(
            restart(Some(background()), Keeper::AtSignIn, SignIn::On),
            Ok(Restart::Daemon)
        );
    }

    /// Where the records name no start, or sign-in startup is not on for a host they say it
    /// started, or cannot be read, the host is not handed to an updater that would guess.
    #[test]
    fn a_host_whose_start_is_unknown_or_disputed_is_not_updated() {
        for sign_in in [
            SignIn::Off,
            SignIn::NeedsApproval,
            SignIn::Unread,
            SignIn::NotRead,
        ] {
            assert_eq!(
                restart(Some(background()), Keeper::AtSignIn, sign_in),
                Err(UpdateRefusal::UnknownStart),
                "{sign_in:?}"
            );
        }
        assert_eq!(
            restart(Some(background()), Keeper::Unknown, SignIn::On),
            Err(UpdateRefusal::UnknownStart)
        );
        for start in [Start::Stopping, Start::Unknown] {
            assert_eq!(
                restart(Some(host(ASKED, start, None)), Keeper::Detached, SignIn::On),
                Err(UpdateRefusal::UnknownStart)
            );
        }
        let foreground = host(ASKED, Start::Foreground, None);
        assert_eq!(
            restart(Some(foreground), Keeper::Detached, SignIn::On),
            Err(UpdateRefusal::Foreground)
        );
    }

    /// Only the host that asked is updated: no host, or another one than asked, refuses.
    #[test]
    fn only_the_host_that_asked_is_handed_on() {
        assert_eq!(
            restart(None, Keeper::Detached, SignIn::On),
            Err(UpdateRefusal::Failed)
        );
        let another = host(ANOTHER, Start::Background, None);
        assert_eq!(
            restart(Some(another), Keeper::Detached, SignIn::On),
            Err(UpdateRefusal::Failed)
        );
    }

    /// A host started by an earlier build keeps its sockets where this rdx does not look, so a
    /// host that asked and is not seen, where such a host runs, was most likely that one. It is
    /// told that it could not be started again from here, whose words say to stop it and start
    /// it again; this rdx's `host down` then names the earlier rdx that stops it.
    #[test]
    fn an_unseen_host_that_asked_beside_a_host_of_an_earlier_build_is_told_to_start_again() {
        let asked = ASKED.parse().unwrap();
        let another = host(ANOTHER, Start::Background, None);
        for running in [None, Some(&another)] {
            assert_eq!(
                restart_of(&asked, running, || Keeper::Detached, || SignIn::On, || true),
                Err(UpdateRefusal::UnknownStart),
                "{running:?}"
            );
        }
        let seen = background();
        assert_eq!(
            restart_of(
                &asked,
                Some(&seen),
                || Keeper::Detached,
                || SignIn::On,
                || true
            ),
            Ok(Restart::Detach)
        );
    }

    /// A Windows host with administrator rights, or whose rights cannot be read, would have its
    /// updater and its new start elevated too.
    #[test]
    fn a_host_with_administrator_rights_or_unread_ones_is_not_updated() {
        for elevation in [Elevation::Elevated, Elevation::Unread] {
            let elevated = host(ASKED, Start::Background, Some(elevation));
            assert_eq!(
                restart(Some(elevated), Keeper::Detached, SignIn::On),
                Err(UpdateRefusal::Elevated)
            );
        }
        let plain = host(ASKED, Start::Background, Some(Elevation::NotElevated));
        assert_eq!(
            restart(Some(plain), Keeper::Detached, SignIn::Off),
            Ok(Restart::Detach)
        );
    }

    /// The host is started again where it runs another build than this CLI, even with nothing
    /// newer published: its version or its commit differing is enough, and a release's `-`
    /// is no commit.
    #[test]
    fn a_host_of_another_build_than_this_cli_is_told_apart() {
        let ours = ("0.2.0", "0123456789ab");
        assert_eq!(
            HostBuild::compared(("0.2.0", "0123456789ab"), ours),
            HostBuild::Same
        );
        assert_eq!(
            HostBuild::compared(("0.2.0", "ba9876543210"), ours),
            HostBuild::Other
        );
        assert_eq!(
            HostBuild::compared(("0.1.9", "0123456789ab"), ours),
            HostBuild::Other
        );
        assert_eq!(HostBuild::compared(("0.2.0", "-"), ours), HostBuild::Other);
        assert_eq!(
            HostBuild::compared(("1.0.0", "-"), ("1.0.0", "")),
            HostBuild::Same
        );
    }

    /// The line is one the host reads (`rdx-host`'s `answer_of`): `started`, or `refused` and
    /// the refusal's own word.
    #[test]
    fn the_first_stages_line_is_one_the_host_reads() {
        assert_eq!(verdict(Ok(())), "started");
        assert_eq!(verdict(Err(UpdateRefusal::Running)), "refused running");
        assert_eq!(
            verdict(Err(UpdateRefusal::UnknownStart)),
            "refused unknown_start"
        );
    }

    /// The first stage is started with the words `rdx-host` gives it, and the updater with
    /// words its own parser takes back.
    #[test]
    fn each_stage_is_started_with_words_it_reads() {
        let first = [FOR_HOST, ASKED, "0.2.0", "-"];
        assert!(matches!(
            super::super::parse(&first),
            Ok(super::super::Command::ForHost {
                build: HostBuild::Other,
                ..
            })
        ));
        for restart in [Restart::Detach, Restart::Daemon] {
            for build in [HostBuild::Same, HostBuild::Other] {
                let words = [APPLY, ASKED, restart.word(), build.word(), "1700000000"];
                assert_eq!(
                    super::super::parse(&words),
                    Ok(super::super::Command::ApplyForHost {
                        instance: ASKED.parse().unwrap(),
                        restart,
                        build,
                        requested: 1_700_000_000,
                    })
                );
            }
        }
    }

    fn installed() -> Programs {
        Programs::installed(install::Installed {
            program: "/rdx/rdx".into(),
            previous: "/rdx/rdx.previous".into(),
        })
    }

    /// What `restart_with` ran, as `program words` lines, and how it ended. `succeeds` says
    /// which runs succeed, `hosting` whether a host is found after a failed stop or start.
    fn restarted(
        restart: Restart,
        programs: &Programs,
        succeeds: impl Fn(&str) -> bool,
        hosting: bool,
    ) -> (Ended, Vec<String>) {
        restarted_trusting(restart, programs, succeeds, hosting, |_| true)
    }

    /// [`restarted`], where `is_trusted` says which programs pass the check of a saved CLI.
    fn restarted_trusting(
        restart: Restart,
        programs: &Programs,
        succeeds: impl Fn(&str) -> bool,
        hosting: bool,
        is_trusted: impl Fn(&Path) -> bool,
    ) -> (Ended, Vec<String>) {
        let mut ran = Vec::new();
        let ended = restart_with(
            restart,
            programs,
            |program, words, _| {
                let line = format!("{} {}", program.display(), words.join(" "));
                let succeeded = succeeds(&line);
                ran.push(line);
                succeeded
            },
            Probes {
                is_hosting: || hosting,
                is_absent: || !hosting,
            },
            is_trusted,
            |_| {},
        );
        (ended, ran)
    }

    /// How a daemon host is stopped: on macOS with its sign-in registration removed, since a
    /// start that replaces the host component refuses while one is registered; elsewhere
    /// with `host down`, as a detached host is everywhere.
    const DAEMON_STOP: &str = if cfg!(target_os = "macos") {
        "host --daemon-remove"
    } else {
        "host down"
    };

    /// Whether `line` is a stop of either kind.
    fn is_stop(line: &str) -> bool {
        line.ends_with("host down") || line.ends_with("host --daemon-remove")
    }

    /// The host is stopped however it was started, by the rdx installed before first and then
    /// by the new one, and started again the way it was started. One that stopped by neither
    /// and still runs is not started a second time beside it, and the receipt says whether
    /// anything was installed.
    #[test]
    fn the_host_is_stopped_first_and_not_started_again_unless_it_stopped() {
        for (restart, stop, start) in [
            (Restart::Detach, "host down", "host --detach"),
            (Restart::Daemon, DAEMON_STOP, "host --daemon"),
        ] {
            let previous_stop = format!("/rdx/rdx.previous {stop}");
            let new_stop = format!("/rdx/rdx {stop}");
            let (ended, ran) = restarted(restart, &installed(), |_| true, false);
            assert_eq!(ended, Ended::Updated);
            assert_eq!(ran, [previous_stop.clone(), format!("/rdx/rdx {start}")]);

            let new_stops = |line: &str| line != previous_stop;
            let (ended, ran) = restarted(restart, &installed(), new_stops, false);
            assert_eq!(ended, Ended::Updated);
            assert_eq!(ran[..2], [previous_stop.clone(), new_stop.clone()]);

            let (ended, ran) = restarted(restart, &installed(), |_| false, true);
            assert_eq!(ended, Ended::Failed(Step::Stop));
            assert_eq!(ran, [previous_stop.clone(), new_stop.clone()]);

            let unchanged = Programs::unchanged(Path::new("/rdx/rdx"));
            let (ended, ran) = restarted(restart, &unchanged, |_| false, true);
            assert_eq!(ended, Ended::Failed(Step::StopWithoutInstall));
            assert_eq!(ran, [new_stop]);
        }
    }

    /// A stop that ended in an error while no host runs afterwards left nothing to stop: the
    /// host is started again rather than left down, and the fallback still follows.
    #[test]
    fn a_failed_stop_that_left_no_host_running_goes_on_to_the_start() {
        let starts_only = |line: &str| !line.ends_with("host down");
        let (ended, ran) = restarted(Restart::Detach, &installed(), starts_only, false);
        assert_eq!(ended, Ended::Updated);
        assert_eq!(
            ran,
            [
                "/rdx/rdx.previous host down",
                "/rdx/rdx host down",
                "/rdx/rdx host --detach"
            ]
        );
        let (ended, ran) = restarted(Restart::Daemon, &installed(), |_| false, false);
        assert_eq!(ended, Ended::Failed(Step::Start));
        assert_eq!(ran.last().unwrap(), "/rdx/rdx.previous host --daemon");
        // A host that cannot be read is not taken for none, and nothing is started beside it.
        let mut starts = 0;
        let unread = Probes {
            is_hosting: || false,
            is_absent: || false,
        };
        let run = |_: &Path, words: &[&str], _| {
            starts += usize::from(words != STOP);
            false
        };
        let ended = restart_with(Restart::Detach, &installed(), run, unread, |_| true, |_| {});
        assert_eq!((ended, starts), (Ended::Failed(Step::Stop), 0));
    }

    /// A stop that succeeded and left a host running reached no host of its own build: the
    /// next program is asked to stop it, and only then is the host started again. This is the
    /// copy of a later build beside the host of a build it does not reach.
    #[test]
    fn a_stop_counts_only_once_no_host_is_left() {
        let stopped_by = std::cell::RefCell::new(None::<String>);
        let mut ran = Vec::new();
        let programs = Programs::moving(
            Path::new("/rdx/rdx"),
            vec!["/rdx/.rdx-fallback/rdx".into(), "/rdx/rdx.previous".into()],
        );
        let ended = restart_with(
            Restart::Detach,
            &programs,
            |program, words, _| {
                let line = format!("{} {}", program.display(), words.join(" "));
                if line == "/rdx/rdx.previous host down" {
                    *stopped_by.borrow_mut() = Some(line.clone());
                }
                ran.push(line);
                true
            },
            Probes {
                is_hosting: || stopped_by.borrow().is_some(),
                is_absent: || stopped_by.borrow().is_some(),
            },
            |_| true,
            |_| {},
        );
        assert_eq!(ended, Ended::Updated);
        assert_eq!(
            ran,
            [
                "/rdx/.rdx-fallback/rdx host down",
                "/rdx/rdx.previous host down",
                "/rdx/rdx host --detach"
            ]
        );
    }

    /// A move stops with every kept copy before the new program, the one kept last first, and
    /// falls back to that one; with none kept it is the new program's alone.
    #[test]
    fn a_move_stops_with_the_kept_copies_first_and_falls_back_to_the_last_kept() {
        let kept = vec![
            PathBuf::from("/rdx/.rdx-fallback/rdx"),
            "/rdx/rdx.previous".into(),
        ];
        let programs = Programs::moving(Path::new("/rdx/rdx"), kept.clone());
        assert_eq!(
            programs.stop,
            [kept[0].clone(), kept[1].clone(), "/rdx/rdx".into()]
        );
        assert_eq!(programs.start, Path::new("/rdx/rdx"));
        assert_eq!(programs.earlier, Some(kept[0].clone()));
        let alone = Programs::moving(Path::new("/rdx/rdx"), Vec::new());
        assert_eq!(alone, Programs::unchanged(Path::new("/rdx/rdx")));
    }

    /// A move restarts a background host the way its records say, and where they do not say,
    /// the way sign-in startup does; a host of an earlier build, which this build cannot ask,
    /// by sign-in startup alone. A host in a terminal, one with administrator rights or whose
    /// rights cannot be read, and a host of an earlier build whose sign-in startup cannot be
    /// read are left.
    #[test]
    fn a_move_restarts_a_background_host_the_way_it_was_started() {
        let background = background();
        fn moving(
            running: Option<&(String, Detail)>,
            keeper: Keeper,
            sign_in: SignIn,
            earlier: bool,
        ) -> Moving {
            restart_for_move(running, |_| keeper, || sign_in, || earlier, || true)
        }
        let daemon = Moving::Restart(Restart::Daemon);
        let detach = Moving::Restart(Restart::Detach);
        let running = Some(&background);
        assert_eq!(moving(running, Keeper::Detached, SignIn::On, false), detach);
        assert_eq!(moving(running, Keeper::AtSignIn, SignIn::On, false), daemon);
        assert_eq!(moving(running, Keeper::Unknown, SignIn::Off, false), detach);
        // A background host whose sign-in startup cannot be read, as an installed host of
        // the build before reads to a new rdx, is moved all the same: as a daemon where its
        // records say sign-in started it, and otherwise until sign-out.
        for unread in [SignIn::Unread, SignIn::NotRead] {
            assert_eq!(moving(running, Keeper::AtSignIn, unread, false), daemon);
            assert_eq!(moving(running, Keeper::Unknown, unread, false), detach);
        }
        // A host of an earlier build that this build cannot reach, whose sign-in startup
        // cannot be read either, is still left.
        assert_eq!(
            moving(None, Keeper::Unknown, SignIn::Unread, true),
            Moving::Left
        );
        assert_eq!(moving(None, Keeper::Unknown, SignIn::On, true), daemon);
        assert_eq!(moving(None, Keeper::Unknown, SignIn::Off, true), detach);
        assert_eq!(
            moving(None, Keeper::Unknown, SignIn::On, false),
            Moving::Nothing
        );
        // A host that runs but did not answer is not taken for none.
        assert_eq!(
            restart_for_move(None, |_| Keeper::Unknown, || SignIn::On, || false, || false),
            Moving::Left
        );
        for (start, elevation) in [
            (Start::Foreground, None),
            (Start::Stopping, None),
            (Start::Background, Some(Elevation::Elevated)),
            (Start::Background, Some(Elevation::Unread)),
        ] {
            let left = host(ASKED, start, elevation);
            assert_eq!(
                moving(Some(&left), Keeper::Detached, SignIn::On, false),
                Moving::Left
            );
        }
    }

    /// A failed start does not leave the computer without a host where it can be helped: the
    /// rdx installed before is started the same way, once. Only where that fails too is the start
    /// said to have failed, and that means no host runs. A start that ended in an error but
    /// left a host running is a start. On macOS a daemon's sign-in registration, which the
    /// failed start may have made, is removed again before the rdx installed before starts it.
    #[test]
    fn a_failed_start_falls_back_to_the_build_before_once() {
        let stops_only = is_stop;
        let (ended, ran) = restarted(Restart::Daemon, &installed(), stops_only, false);
        assert_eq!(ended, Ended::Failed(Step::Start));
        let previous_stop = format!("/rdx/rdx.previous {DAEMON_STOP}");
        let mut expected = vec![previous_stop.clone(), "/rdx/rdx host --daemon".to_owned()];
        if cfg!(target_os = "macos") {
            expected.push(previous_stop);
        }
        expected.push("/rdx/rdx.previous host --daemon".to_owned());
        assert_eq!(ran, expected);

        let earlier_starts = |line: &str| line != "/rdx/rdx host --detach";
        let (ended, ran) = restarted(Restart::Detach, &installed(), earlier_starts, false);
        assert_eq!(ended, Ended::Failed(Step::Restart));
        assert_eq!(ran.last().unwrap(), "/rdx/rdx.previous host --detach");

        // A start that ended in an error and left a host running: no host ran before it.
        let started = std::cell::Cell::new(false);
        let mut ran = 0;
        let ended = restart_with(
            Restart::Daemon,
            &installed(),
            |_, words, _| {
                ran += 1;
                if words == Restart::Daemon.start() {
                    started.set(true);
                    return false;
                }
                true
            },
            Probes {
                is_hosting: || started.get(),
                is_absent: || !started.get(),
            },
            |_| true,
            |_| {},
        );
        assert_eq!(ended, Ended::Updated);
        assert_eq!(ran, 2);

        // Moving onto a new binary restores `host-cli.json` to `programs.start` after falling
        // back to a kept copy (whether that fallback starts or fails), so future updates are
        // not hijacked onto the fallback copy.
        for fallback_succeeds in [true, false] {
            let moving = Programs::moving(
                Path::new("/rdx/rdx"),
                vec![PathBuf::from("/rdx/.rdx-fallback/rdx")],
            );
            let events = std::cell::RefCell::new(Vec::new());
            let ended = restart_with(
                Restart::Detach,
                &moving,
                |program, words, _| {
                    let line = format!("{} {}", program.display(), words.join(" "));
                    events.borrow_mut().push(line);
                    words == STOP || (fallback_succeeds && program != Path::new("/rdx/rdx"))
                },
                Probes {
                    is_hosting: || false,
                    is_absent: || true,
                },
                |_| true,
                |restored| {
                    events
                        .borrow_mut()
                        .push(format!("save_cli {}", restored.display()))
                },
            );
            let expected_end = if fallback_succeeds {
                Ended::Failed(Step::Restart)
            } else {
                Ended::Failed(Step::Start)
            };
            assert_eq!(ended, expected_end);
            assert_eq!(
                *events.borrow(),
                [
                    "/rdx/.rdx-fallback/rdx host down",
                    "/rdx/rdx host --detach",
                    "/rdx/.rdx-fallback/rdx host --detach",
                    "save_cli /rdx/rdx",
                ]
            );
        }

        let unchanged = Programs::unchanged(Path::new("/rdx/rdx"));
        let (ended, ran) = restarted(Restart::Detach, &unchanged, stops_only, false);
        assert_eq!(ended, Ended::Failed(Step::StartWithoutInstall));
        assert_eq!(ran, ["/rdx/rdx host down", "/rdx/rdx host --detach"]);
    }

    /// The rdx installed before is started only where it still passes the check the host
    /// makes of a saved CLI: one that no longer does is not run, and no host runs.
    #[test]
    fn the_build_before_is_not_started_where_it_is_no_longer_trusted() {
        let stops_only = |line: &str| line.ends_with("host down");
        let is_new = |program: &Path| program == Path::new("/rdx/rdx");
        let (ended, ran) =
            restarted_trusting(Restart::Detach, &installed(), stops_only, false, is_new);
        assert_eq!(ended, Ended::Failed(Step::Start));
        assert_eq!(
            ran,
            ["/rdx/rdx.previous host down", "/rdx/rdx host --detach"]
        );
    }

    /// The first stage starts nothing once the host's wait for its line may be over: an
    /// updater whose `started` arrives too late would run unannounced.
    #[test]
    fn the_first_stage_starts_nothing_once_its_answer_may_come_too_late() {
        assert_eq!(in_time(Duration::ZERO), Ok(()));
        assert_eq!(in_time(FIRST_STAGE_LIMIT), Ok(()));
        assert_eq!(
            in_time(FIRST_STAGE_LIMIT + Duration::from_millis(1)),
            Err(UpdateRefusal::Failed)
        );
    }

    /// A check that failed is reported by its cause: a channel that could not be reached, and
    /// a manifest that names no build for this platform. What was published is refused,
    /// whatever it says, where nothing at all arrived is not. A manifest that is unreadable,
    /// of another channel or without its publisher's signature over its bytes is refused
    /// before it is compared, by `fetch::published`, as `PlanError::Refused` too.
    #[test]
    fn a_failed_check_is_reported_by_why_it_failed() {
        let source = Source::for_channel("development", None).unwrap();
        let platform = this_platform().unwrap();
        let no_build = r#"{"schema":1,"version":"0.2.0","channel":"development","revision":"0123456789ab","committed":1700000000,"artifacts":{}}"#;
        // As `fetch::published` hands it on once its signature has been checked.
        let manifest = manifest::parse(no_build.as_bytes(), source.channel).unwrap();
        let step = match plan_of(&manifest, &source, platform) {
            Err(error) => Step::of_check(&error).word(),
            Ok(_) => panic!("{no_build} was planned"),
        };
        assert_eq!(step, "check_refused");
        let unreachable = PlanError::Unreachable("no connection".into());
        assert_eq!(Step::of_check(&unreachable).word(), "check_unreachable");
    }

    /// Every receipt of one update carries the time it was handed over, the first of them
    /// saying it began, and each holds words a host carries in its report.
    #[test]
    fn each_receipt_carries_its_request_and_words_the_host_reports() {
        const REQUESTED: u64 = 1_699_999_990;
        let saved = |ended: Ended| ended.receipt(Some(1_700_000_000), REQUESTED);
        assert_eq!(saved(Ended::Updated).outcome, "updated");
        assert_eq!(saved(Ended::UpToDate).outcome, "up_to_date");
        for (step, word) in [
            (Step::Check, "check"),
            (Step::CheckUnreachable, "check_unreachable"),
            (Step::CheckRefused, "check_refused"),
            (Step::Install, "install"),
            (Step::Stop, "stop"),
            (Step::Start, "start"),
            (Step::Restart, "restart"),
            (Step::StopWithoutInstall, "stop_without_install"),
            (Step::StartWithoutInstall, "start_without_install"),
        ] {
            let receipt = saved(Ended::Failed(step));
            assert_eq!(
                (receipt.outcome.as_str(), receipt.step.as_deref()),
                ("failed", Some(word))
            );
        }
        let started = begun(REQUESTED);
        assert_eq!(
            (started.outcome.as_str(), started.finished),
            ("started", None)
        );
        for receipt in [
            started,
            saved(Ended::Updated),
            saved(Ended::Failed(Step::Restart)),
        ] {
            assert_eq!(receipt.requested, Some(REQUESTED));
            let report = rdx_session::BuildReport {
                channel: "development".into(),
                version: "0.2.0".into(),
                revision: None,
                committed: None,
                platform: "macos".into(),
                architecture: "aarch64".into(),
                session_protocol: 1,
                control_protocol: 1,
                media_abi: 1,
                last_update: Some(receipt.clone()),
            };
            assert!(report.is_carried(), "{receipt:?}");
        }
    }

    /// Update locks for a bundled app (or any macOS `.app/Contents/Helpers/rdx`) stay in the
    /// channel folder so no unsealed file lands inside `RDX.app`; `is_free_at` serializes
    /// against `app-update.lock` as well as `.rdx-remote-update.lock`; and non-busy lock errors
    /// (such as read-only / permission denied) return `Err` rather than silently succeeding.
    #[test]
    fn remote_update_locks_stay_in_channel_folder_and_surface_non_busy_errors() {
        let root = std::env::temp_dir().join(format!(
            "rdx-remote-lock-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let helpers = root.join("RDX.app/Contents/Helpers");
        let channel = root.join("channel");
        std::fs::create_dir_all(&helpers).unwrap();
        std::fs::create_dir_all(&channel).unwrap();
        let bundled_program = helpers.join("rdx");
        std::fs::write(&bundled_program, b"rdx").unwrap();

        // Serializes with app-update.lock in the channel folder, and never touches Helpers/.
        let app_lock = install::Lock::take_path(channel.join(install::APP_LOCK_NAME)).unwrap();
        assert_eq!(
            is_free_at(&bundled_program, &channel),
            Err(UpdateRefusal::Running)
        );
        drop(app_lock);
        // The lock is a close-on-exec `flock`, but a process another test thread is starting
        // holds a copy of the descriptor until its exec closes it; wait briefly for release.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match is_free_at(&bundled_program, &channel) {
                Ok(()) => break,
                Err(UpdateRefusal::Running) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                other => panic!("expected Ok(()) after dropping app_lock, got {other:?}"),
            }
        }
        #[cfg(target_os = "macos")]
        {
            assert!(!helpers.join(install::LOCK_NAME).exists());
            assert!(!helpers.join(LOCK_NAME).exists());
        }

        // Busy remote lock returns Ok(None); read-only lock returns Err.
        let held = take_remote_lock(&channel).unwrap().unwrap();
        assert!(take_remote_lock(&channel).unwrap().is_none());
        drop(held);

        let lock_file = channel.join(LOCK_NAME);
        let writable = std::fs::metadata(&lock_file).unwrap().permissions();
        let mut read_only = writable.clone();
        read_only.set_readonly(true);
        std::fs::set_permissions(&lock_file, read_only).unwrap();
        let err = take_remote_lock(&channel).err();
        std::fs::set_permissions(&lock_file, writable).unwrap();
        #[cfg(unix)]
        let is_root = unsafe { libc::geteuid() } == 0;
        #[cfg(not(unix))]
        let is_root = false;
        if !is_root {
            assert!(err.is_some(), "read-only lock must fail instead of Ok(())");
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
