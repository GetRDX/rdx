//! The move of this computer's running host onto the `rdx` a local `rdx update` put in place,
//! so that an update leaves hosting set up as it was: a host that runs in the background, at
//! sign-in or until sign-out, is stopped with the build that started it and started again the
//! same way with the new one, and where that start fails the build before is started again.
//! The move itself is `rdx update --move-host <requested>` (`remote::move_host`), started from
//! the new program.
//!
//! A background host lives in the account's signed-in desktop session, and only there can a
//! host be stopped and started again (a Windows sign-in host only by its own logon, a Linux
//! host only from the desktop session it captures, a macOS host only by its own Aqua
//! session's records). `rdx update` often runs elsewhere, over SSH. So the move is started in
//! that session ([`desktop`]): directly where this process runs there, and otherwise on
//! Windows as a task of this account run once in its active session (no trigger, the
//! account's own standard rights, removed once the move reported back), on macOS as a job of
//! the account's Aqua domain (`launchctl bootstrap gui/<uid>`, removed the same way), and on
//! Linux as a transient user unit with the desktop session's display. `rdx update` waits for
//! the move's receipt, which carries the time it handed the move over, and says how it ended.
//!
//! A host is moved where one runs in the background and either an update was just installed,
//! or this build is the newest and the host was started by another build: the build the last
//! host start saved (`remote::note_cli`) is not this one, or nothing says, or it is a host of
//! a build from before the per-account endpoints, which this build cannot reach
//! (`crate::earlier_host`). Only a host that was started from this program is moved: one the
//! last background start saved another `rdx` for (`host-cli.json`) is left, so that an update
//! of a copy elsewhere, a throwaway folder of a test say, never takes the host over. A host
//! in a terminal, one with administrator rights on Windows, or
//! one whose start cannot be read is left as it is, and the command says so.
use super::{install, remote};
use crate::own_host::{Detail, Elevation, Start};
use rdx_session::{maintenance_files, LastUpdate};
use rdx_words::update::moving as words;
use std::{
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// How long `rdx update` waits for the move to say that it began: a desktop session starts it
/// within seconds.
const BEGIN_WAIT: Duration = Duration::from_secs(30);
/// How long it waits for the move to end: one stop and two starts at their own limits, and
/// time for the programs to start.
const END_WAIT: Duration = Duration::from_secs(60 + 2 * 120 + 30);
/// How often the receipt is read meanwhile.
const POLL: Duration = Duration::from_millis(500);

/// What came before the move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum After {
    /// A newer build was just put in place: any background host runs an older one.
    Installed,
    /// Nothing newer was published: a host is moved only where another build started it.
    Unchanged,
}

/// What `rdx update` does about the host here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Need {
    /// No host runs, or it runs this build already.
    Nothing,
    /// A host runs that is moved onto this build.
    Move,
    /// A host runs that is left as it is, and the line says why.
    Left(&'static str),
}

/// What to do about the host here. `running` is the host this build reaches, with what it says
/// of itself; `earlier_host` whether a host of a build from before the per-account endpoints
/// runs; `earlier_elevated` whether the sign-in task that would have started it runs with
/// administrator rights (Windows only); `started_by` the build the last host start saved,
/// `own` this one; `is_absent` whether no host runs, for certain.
fn need_of(
    after: After,
    running: Option<&(String, Detail)>,
    earlier_host: impl FnOnce() -> bool,
    earlier_elevated: impl FnOnce() -> bool,
    started_by: impl FnOnce() -> Option<String>,
    own: &str,
    is_absent: impl FnOnce() -> bool,
) -> Need {
    let Some((_, detail)) = running else {
        return if earlier_host() {
            if earlier_elevated() {
                Need::Left(words::ELEVATED)
            } else {
                Need::Move
            }
        } else if is_absent() {
            Need::Nothing
        } else {
            Need::Left(words::UNKNOWN)
        };
    };
    if matches!(
        detail.elevation,
        Some(Elevation::Elevated | Elevation::Unread)
    ) {
        return Need::Left(words::ELEVATED);
    }
    match detail.start {
        Start::Foreground => Need::Left(words::FOREGROUND),
        Start::Stopping | Start::Unknown => Need::Left(words::UNKNOWN),
        Start::Background if after == After::Unchanged && started_by().as_deref() == Some(own) => {
            Need::Nothing
        }
        Start::Background => Need::Move,
    }
}

/// Moves the background host here onto `program`, the `rdx` now installed, where one runs and
/// another build started it, and says how that ended. Nothing is moved, and nothing said, in a
/// run that `RDX_STATE_DIR` isolates. A move that fails leaves the update itself in place: the
/// error is only the line that says so.
pub fn move_running_host(
    program: &Path,
    after: After,
    output: &mut impl Write,
) -> Result<(), String> {
    if crate::discovery::state_dir_override().is_some() {
        return Ok(());
    }
    let running = crate::own_host::running();
    let need = need_of(
        after,
        running.as_ref(),
        rdx_control::earlier_build_host_runs,
        desktop::earlier_runs_elevated,
        maintenance_files::host_build,
        &remote::own_build(),
        crate::own_host::is_absent,
    );
    let need = match need {
        Need::Move if started_elsewhere(program, maintenance_files::cli) => {
            Need::Left(words::ANOTHER_COPY)
        }
        need => need,
    };
    match need {
        Need::Nothing => {
            install::remove_legacy_kept(program);
            Ok(())
        }
        Need::Left(line) => super::say(output, line),
        Need::Move => {
            super::say(output, words::MOVING)?;
            super::say(output, moved(program))
        }
    }
}

/// Whether the last background start saved an `rdx` other than `program` as the one that
/// started the host, read with `saved`. None saved is no other; a record that cannot be read
/// is taken for another, the narrower meaning.
fn started_elsewhere(
    program: &Path,
    saved: impl FnOnce() -> std::io::Result<Option<PathBuf>>,
) -> bool {
    let same = |saved: &Path| {
        saved == program
            || matches!(
                (saved.canonicalize(), program.canonicalize()),
                (Ok(saved), Ok(program)) if saved == program
            )
    };
    match saved() {
        Ok(None) => false,
        Ok(Some(saved)) => !same(&saved),
        Err(_) => true,
    }
}

/// Starts the move in the desktop session and waits for how it ended.
fn moved(program: &Path) -> &'static str {
    let Some(requested) = seconds_now() else {
        return words::NOT_BEGUN;
    };
    let requested_word = requested.to_string();
    let args = ["update", remote::MOVE, &requested_word];
    let started = match desktop::start(program, &args, requested) {
        Ok(started) => started,
        Err(desktop::Unstarted::NoDesktop) => return words::NO_DESKTOP,
        Err(desktop::Unstarted::Failed) => return words::NOT_BEGUN,
    };
    let ended = wait_for_receipt(requested, maintenance_files::receipt, std::thread::sleep);
    let line = line_of(ended.as_ref());
    if ended.is_some() {
        started.remove();
    }
    line
}

/// The receipt of the move handed over at `requested` once it ended, read with `receipt` and
/// waited for with `sleep`: None where it did not say within [`BEGIN_WAIT`] that it began,
/// or did not end within [`END_WAIT`].
fn wait_for_receipt(
    requested: u64,
    mut receipt: impl FnMut() -> Option<LastUpdate>,
    mut sleep: impl FnMut(Duration),
) -> Option<LastUpdate> {
    let mut waited = Duration::ZERO;
    let mut has_begun = false;
    loop {
        match receipt().filter(|last| last.requested == Some(requested)) {
            Some(last) if last.outcome != "started" => return Some(last),
            Some(_) => has_begun = true,
            None => {}
        }
        let limit = if has_begun { END_WAIT } else { BEGIN_WAIT };
        if waited >= limit {
            return None;
        }
        sleep(POLL);
        waited += POLL;
    }
}

/// The line for how the move ended, or for no word of its end.
fn line_of(ended: Option<&LastUpdate>) -> &'static str {
    let Some(ended) = ended else {
        return words::STILL_GOING;
    };
    match (ended.outcome.as_str(), ended.step.as_deref()) {
        ("updated", _) => words::MOVED,
        // No host ran any more by the time the move looked.
        ("up_to_date", _) => words::NOTHING_RUNNING,
        (_, Some("restart")) => words::STARTED_EARLIER,
        (_, Some("start" | "start_without_install")) => words::NOT_STARTED,
        _ => words::NOT_STOPPED,
    }
}

fn seconds_now() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|elapsed| elapsed.as_secs())
}

#[cfg(target_os = "windows")]
#[path = "handover/windows.rs"]
mod desktop;

#[cfg(target_os = "macos")]
#[path = "handover/macos.rs"]
mod desktop;

#[cfg(target_os = "linux")]
#[path = "handover/linux.rs"]
mod desktop;

#[cfg(test)]
mod tests;
