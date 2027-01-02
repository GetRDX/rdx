//! `rdx update` and `rdx update --check`: compare this build with the newest one its channel
//! publishes, and with `update` alone put that one in this one's place.
//!
//! A development build reads `https://dl-dev.getrdx.io/development/latest.json` and takes a
//! build of a later commit than its own (by committer time; another commit of the same second
//! is not newer, and a build that does not know its own commit's time takes any other
//! revision); a release reads `https://dl.getrdx.io/latest.json` and takes only a
//! higher version. A build may name another https base with `RDX_UPDATE_BASE_URL` when it is
//! compiled; nothing at run time changes where it looks. `latest.json` only names the newest
//! build: that build's own manifest is taken only with the Ed25519 signature of the key
//! compiled in for the channel (`publisher`), on every platform and before it is read, and the
//! comparison is made on what it says. `--check` changes nothing, and both forms end with
//! status 0 whether or not there is a newer build. A local update then removes the older
//! copies of the RDX app that rdx installed, judged by the pins of the `rdx` now installed, and
//! installs none (`clients`): the next join does. `--check`, the update at launch, an update
//! of another computer and the hidden host stages do not.
//!
//! One update of a folder runs at a time (`install`), and a process that installed one says
//! so in place of downloading again: it still runs the build it started with. In a build made
//! for distribution (`RDX_AUTO_UPDATE=1`) `rdx tui` makes the same update as it opens
//! (`at_launch`); `rdx update` works in every build.
//!
//! A running host that a peer asks to update hands the update to two hidden stages of its
//! own (`remote`): `rdx update --for-host <instance>` and the updater it starts.
//!
//! `rdx update <machine>` asks another computer's host to do that, and `rdx update <machine>
//! --check` asks which build it runs (`machine`). A machine that is this computer is
//! updated here, as `rdx update` alone does.
#[cfg(all(
    feature = "in-app",
    any(target_os = "macos", target_os = "windows", target_os = "linux")
))]
mod app_swap;
mod archive;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod clients;
pub mod dir_swap;
mod fetch;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod handover;
mod install;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod interface;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod machine;
mod manifest;
mod publisher;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod remote;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod reopen;

#[cfg(windows)]
pub use dir_swap::create_windows_private_folder;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub use machine::{
    explain_failed_join, look, Finding, Following, Look, FIRST_LOOK, LOOK_EVERY, LOOK_FOR,
};
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub use remote::note_cli;

use archive::Format;
use manifest::{Build, Decision, Manifest, Source};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock, PoisonError};

/// Prefix of per-update stage directories created beside an app directory; `cleanup_stage`
/// refuses to remove anything else.
pub(crate) const STAGE_DIR_PREFIX: &str = ".rdx-app-update-";

/// Prefix of copied Windows updater helper binaries stored in `%LOCALAPPDATA%\RDX\<channel>\`.
#[cfg(any(target_os = "windows", test))]
pub(crate) const WINDOWS_UPDATER_HELPER_PREFIX: &str = ".rdx-updater-";

/// The https base a build was compiled to read, in place of its channel's own.
const BASE_URL: Option<&str> = option_env!("RDX_UPDATE_BASE_URL");
/// When this development build's revision was committed, in Unix seconds; empty in a release
/// and where the build could not tell.
const COMMITTED: &str = env!("RDX_SOURCE_COMMITTED");
/// How long leaving waits for the updates under way in this process to stop and remove
/// their files.
const STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// What `rdx update` answers to any words but the ones it takes.
pub const USAGE: &str = "Run rdx update to install the newest rdx of this build's channel, or rdx update --check to only see whether there is one. Give a computer after update (rdx update <machine> [--check]) to update another computer's host, or to see which build it runs. Run rdx update --repair to put a fresh copy of the RDX app this rdx uses in place.";

/// The words after `rdx update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Install the newest build where it is newer.
    Install,
    /// Only say whether there is a newer build.
    Check,
    /// `<machine>`: ask the host of another computer to update itself. With `--check`, only
    /// ask which build it runs and say whether it is out of date. The machine is named as
    /// `rdx join` names one.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    Remote { machine: String, is_check: bool },
    /// `--for-host <instance> <version> <revision>`: the first stage of an update the running
    /// host hands over, which the host starts with its own build. Not in help.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    ForHost {
        instance: rdx_control::HostInstance,
        build: remote::HostBuild,
    },
    /// `--apply-for-host <instance> <detach|daemon> <same|other> <requested>`: the updater that
    /// stage starts. Not in help.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    ApplyForHost {
        instance: rdx_control::HostInstance,
        restart: remote::Restart,
        build: remote::HostBuild,
        /// When the host handed the update over, in Unix seconds.
        requested: u64,
    },
    /// `--move-host <requested>`: the move of this computer's running host onto this build,
    /// which `rdx update` starts in the signed-in desktop session (`handover`). Not in help.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    MoveHost {
        /// When `rdx update` handed the move over, in Unix seconds.
        requested: u64,
    },
    /// `update --clean-viewers`: remove the older copies of the viewers this build pins. Not
    /// in help. The `rdx` an update just installed is started with it.
    CleanViewers,
    /// `update --reopen-app <pid> [--update-failed <kind>]`: open the RDX app this build pins,
    /// by its interface where the app's tree holds one, once process `pid`, the app or
    /// interface that asked the bridge for the update, has ended (`reopen`). Not in help. The
    /// bridge starts the program at its own path with it once the update ended: the build just
    /// installed, or with `failure` the one in place after an update that did not go through,
    /// whose kind the interface it opens is given.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    ReopenApp {
        pid: u32,
        failure: Option<rdx_control::interface::UpdateFailure>,
    },
    /// `update --repair [--for-app <pid>]`: put a fresh copy of the RDX app this build uses in
    /// place, for the app (process `pid`) whose window did not open (issue #722), which goes on
    /// running from the copy it replaces ([`repair`]).
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    Repair { for_app: Option<u32> },
    /// `update --apply-app-update --app-dir <app> --stage <stage> [--wait-pid <pid>]`: detached
    /// Windows whole-app swap helper invoked after staging and verification. Not in help.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    ApplyAppUpdate {
        app_dir: PathBuf,
        stage_dir: PathBuf,
        wait_pid: Option<u32>,
    },
    /// `update --cleanup-stage <stage>`: removes a leftover `.rdx-app-update-*` stage directory.
    /// Not in help.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    CleanupStage { stage_dir: PathBuf },
}

/// The word of [`Command::ReopenApp`].
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub const REOPEN_APP: &str = "--reopen-app";

/// The word of [`Command::Repair`].
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub const REPAIR: &str = "--repair";

/// The word before the process id of the app that asked for [`Command::Repair`].
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub const FOR_APP: &str = "--for-app";

/// The word of [`Command::ApplyAppUpdate`].
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub const APPLY_APP_UPDATE: &str = "--apply-app-update";

/// Argument flags for [`Command::ApplyAppUpdate`].
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub const APP_DIR_ARG: &str = "--app-dir";
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub const STAGE_ARG: &str = "--stage";
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub const WAIT_PID_ARG: &str = "--wait-pid";

/// The word of [`Command::CleanupStage`].
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub const CLEANUP_STAGE: &str = "--cleanup-stage";

/// Whether this app installation can self-update in place: `true` on macOS and Windows; on Linux
/// `true` when the enclosing app directory and its parent are writable (tarball installs) and
/// `false` for read-only system packages such as `/usr/lib/rdx` (`.deb`).
pub fn can_update_app() -> bool {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        true
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(app) = crate::app_tree::enclosing_app() else {
            return false;
        };
        can_update_app_at(&app)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        false
    }
}

/// Writable check behind [`can_update_app`] on Unix, factored out so tests can verify writable
/// tarball directories vs read-only system package directories without mutating the install.
#[cfg(any(target_os = "linux", all(unix, test)))]
pub(crate) fn can_update_app_at(app: &Path) -> bool {
    #[cfg(unix)]
    {
        let is_writable = |path: &Path| {
            use std::os::unix::ffi::OsStrExt;
            let Ok(text) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
                return false;
            };
            // SAFETY: NUL-terminated path outlives the call.
            unsafe { libc::access(text.as_ptr(), libc::W_OK) == 0 }
        };
        let Some(parent) = app.parent() else {
            return false;
        };
        is_writable(app) && is_writable(parent)
    }
    #[cfg(not(unix))]
    {
        let _ = app;
        true
    }
}

/// Removes stale `.rdx-updater-*.exe` helper copies left in `%LOCALAPPDATA%\RDX\<channel>\` by
/// earlier Windows self-updates. Safe to call on every GUI startup; no-op on non-Windows.
pub fn cleanup_stale_updater_helpers() {
    #[cfg(target_os = "windows")]
    if let Ok(channel) = install::channel_folder() {
        cleanup_stale_updater_helpers_in(&channel);
    }
}

/// Removes files matching `.rdx-updater-*.exe` inside `dir` (ignoring files that are in use or
/// directories).
#[cfg(any(target_os = "windows", test))]
pub(crate) fn cleanup_stale_updater_helpers_in(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(WINDOWS_UPDATER_HELPER_PREFIX)
            && name.ends_with(".exe")
            && entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Safely removes a leftover `.rdx-app-update-*` stage directory; refuses any path whose final
/// component does not start with `.rdx-app-update-`.
pub fn cleanup_stage(stage: &Path) -> std::io::Result<()> {
    let valid_name = stage
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(STAGE_DIR_PREFIX));
    if !valid_name {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to remove path outside .rdx-app-update-* stage prefix",
        ));
    }
    match std::fs::symlink_metadata(stage) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(stage),
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "stage path is not a directory",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// `rdx update --repair`: puts a fresh copy of the RDX app this `rdx` uses in place, for the
/// app (process `for_app`) that asked, which goes on running from the copy it replaces; every
/// other process that runs from that copy refuses it. The standalone `rdx` reinstalls the app it
/// pins from the cache or the pin's source (`component::repair_app`). The `rdx` bundled with the
/// app puts the channel's published build of this version, or a newer one, in place of the app
/// it ships in, as an update does (`app_swap`), and refuses an older one; where the standalone
/// `rdx` installed that app (macOS), it hands the repair to that `rdx`
/// (`app_swap::hand_repair_to_owner`). Either way the new copy
/// passes every check an install makes before anything is replaced, and a failure leaves what
/// was there.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn repair(for_app: Option<u32>, output: &mut impl Write) -> Result<(), String> {
    #[cfg(feature = "in-app")]
    return repair_bundled(for_app, output);
    #[cfg(not(feature = "in-app"))]
    {
        let app = repair_pinned(for_app)
            .map_err(|error| format!("The RDX app was not reinstalled: {error}"))?;
        say(
            output,
            &format!("Reinstalled the RDX app at {}.", app.display()),
        )
    }
}

/// The standalone `rdx`'s repair of the app it pins, and where that app now is.
#[cfg(all(not(feature = "in-app"), any(target_os = "macos", target_os = "linux")))]
fn repair_pinned(for_app: Option<u32>) -> std::io::Result<std::path::PathBuf> {
    crate::component::repair_app(for_app).map(|app| app.path().to_owned())
}

/// The standalone `rdx`'s repair of the app it pins on Windows, and its program's path.
#[cfg(all(not(feature = "in-app"), target_os = "windows"))]
fn repair_pinned(for_app: Option<u32>) -> std::io::Result<std::path::PathBuf> {
    crate::component::repair_app(
        &mut |path| clients::path_occupied_except(path, for_app),
        &mut clients::path_occupied,
    )
}

/// The in-app repair: the channel's newest build, where it is this one or newer, put in place
/// of the app this build runs inside.
#[cfg(all(
    feature = "in-app",
    any(target_os = "macos", target_os = "windows", target_os = "linux")
))]
fn repair_bundled(for_app: Option<u32>, output: &mut impl Write) -> Result<(), String> {
    if let Some(published) = INSTALLED.get() {
        return say(output, &installed_already(published));
    }
    let source = Source::for_channel(rdx_control::CHANNEL, BASE_URL)?;
    let platform = this_platform().ok_or(UNSUPPORTED)?;
    let _running = Running::start()?;
    let manifest = fetch::published(&source)?;
    let (decision, compared) = compare(&manifest, &source, platform)?;
    repair_takes(decision, &compared.current, &compared.published)?;
    let build = build_to_install(&manifest, &source, platform, compared)?;
    say(output, &format!("Reinstalling {}", build.published))?;
    let installed = match build.install(Purpose::Repair { spared: for_app }, output)? {
        InstallStep::Installed(installed) => installed,
        InstallStep::HandoffStarted { .. } => return Ok(()),
    };
    say(
        output,
        &format!(
            "Reinstalled {} at {}.",
            build.published,
            installed.program.display()
        ),
    )?;
    // A newer build leaves this computer as `rdx update` would have; this very build put in
    // place again changes nothing a host or another copy runs.
    if decision == Decision::Newer {
        after_newer_installed(&installed, output)?;
    }
    Ok(())
}

/// Whether `--repair` of the bundled `rdx` takes the channel's newest build, which stands to
/// this one as `decision`: this very build is put in place again, and so is a newer one, which
/// a plain update would install too, and which is followed by what follows that update
/// (`after_newer_installed`). An older one, or another commit of the same second, is refused,
/// and nothing is changed.
#[cfg_attr(not(feature = "in-app"), allow(dead_code))]
fn repair_takes(decision: Decision, current: &str, published: &str) -> Result<(), String> {
    match decision {
        Decision::Newer | Decision::Same => Ok(()),
        Decision::Older => Err(format!(
            "The published {published} is older than {current}, so the RDX app was not reinstalled. Nothing was changed."
        )),
        Decision::SameTime => Err(format!(
            "The published {published} was committed in the same second as {current} and is another build, so the RDX app was not reinstalled. Nothing was changed."
        )),
    }
}

/// Removes the older copies of the viewers this `rdx` pins (`clients`).
fn clean_viewers(output: &mut impl Write) -> Result<(), String> {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    return clients::clean(output);
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = output;
        Ok(())
    }
}

pub fn parse(words: &[&str]) -> Result<Command, &'static str> {
    match words {
        [] => Ok(Command::Install),
        ["--check"] => Ok(Command::Check),
        ["--clean-viewers"] => Ok(Command::CleanViewers),
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        [REOPEN_APP, pid] => parse_pid(pid)
            .map(|pid| Command::ReopenApp { pid, failure: None })
            .ok_or(USAGE),
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        [REOPEN_APP, pid, rdx_control::interface::UPDATE_FAILED_ARG, kind] => parse_pid(pid)
            .zip(rdx_control::interface::UpdateFailure::from_word(kind))
            .map(|(pid, failure)| Command::ReopenApp {
                pid,
                failure: Some(failure),
            })
            .ok_or(USAGE),
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        [REPAIR] => Ok(Command::Repair { for_app: None }),
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        [REPAIR, FOR_APP, pid] => parse_pid(pid)
            .map(|pid| Command::Repair { for_app: Some(pid) })
            .ok_or(USAGE),
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        [APPLY_APP_UPDATE, APP_DIR_ARG, app_dir, STAGE_ARG, stage_dir] => {
            Ok(Command::ApplyAppUpdate {
                app_dir: PathBuf::from(app_dir),
                stage_dir: PathBuf::from(stage_dir),
                wait_pid: None,
            })
        }
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        [APPLY_APP_UPDATE, APP_DIR_ARG, app_dir, STAGE_ARG, stage_dir, WAIT_PID_ARG, pid] => {
            parse_pid(pid)
                .map(|pid| Command::ApplyAppUpdate {
                    app_dir: PathBuf::from(app_dir),
                    stage_dir: PathBuf::from(stage_dir),
                    wait_pid: Some(pid),
                })
                .ok_or(USAGE)
        }
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        [CLEANUP_STAGE, stage_dir] => Ok(Command::CleanupStage {
            stage_dir: PathBuf::from(stage_dir),
        }),
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        [remote::FOR_HOST, instance, version, revision] => instance
            .parse()
            .map(|instance| Command::ForHost {
                instance,
                build: remote::HostBuild::of_host(version, revision),
            })
            .map_err(|_| USAGE),
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        [remote::APPLY, instance, restart, build, requested] => match (
            instance.parse::<rdx_control::HostInstance>(),
            remote::Restart::from_word(restart),
            remote::HostBuild::from_word(build),
            requested.parse::<u64>(),
        ) {
            (Ok(instance), Some(restart), Some(build), Ok(requested)) => {
                Ok(Command::ApplyForHost {
                    instance,
                    restart,
                    build,
                    requested,
                })
            }
            _ => Err(USAGE),
        },
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        [remote::MOVE, requested] => requested
            .parse::<u64>()
            .map(|requested| Command::MoveHost { requested })
            .map_err(|_| USAGE),
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        [machine] if is_machine(machine) => Ok(Command::Remote {
            machine: (*machine).to_owned(),
            is_check: false,
        }),
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        [machine, "--check"] | ["--check", machine] if is_machine(machine) => Ok(Command::Remote {
            machine: (*machine).to_owned(),
            is_check: true,
        }),
        _ => Err(USAGE),
    }
}

/// Parses `update` arguments from raw [`OsString`] slices so internal commands carrying
/// filesystem paths (`--apply-app-update`, `--cleanup-stage`) handle arbitrary non-UTF-8 paths.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn parse_os(words: &[OsString]) -> Result<Command, &'static str> {
    if words.first().and_then(|w| w.to_str()) == Some(APPLY_APP_UPDATE) {
        return match words {
            [_, a, app_dir, s, stage_dir]
                if a.to_str() == Some(APP_DIR_ARG) && s.to_str() == Some(STAGE_ARG) =>
            {
                Ok(Command::ApplyAppUpdate {
                    app_dir: PathBuf::from(app_dir),
                    stage_dir: PathBuf::from(stage_dir),
                    wait_pid: None,
                })
            }
            [_, a, app_dir, s, stage_dir, w, pid]
                if a.to_str() == Some(APP_DIR_ARG)
                    && s.to_str() == Some(STAGE_ARG)
                    && w.to_str() == Some(WAIT_PID_ARG) =>
            {
                pid.to_str()
                    .and_then(parse_pid)
                    .map(|pid| Command::ApplyAppUpdate {
                        app_dir: PathBuf::from(app_dir),
                        stage_dir: PathBuf::from(stage_dir),
                        wait_pid: Some(pid),
                    })
                    .ok_or(USAGE)
            }
            _ => Err(USAGE),
        };
    }
    if words.first().and_then(|w| w.to_str()) == Some(CLEANUP_STAGE) {
        return match words {
            [_, stage_dir] => Ok(Command::CleanupStage {
                stage_dir: PathBuf::from(stage_dir),
            }),
            _ => Err(USAGE),
        };
    }
    let strs: Option<Vec<&str>> = words.iter().map(|w| w.to_str()).collect();
    let strs = strs.ok_or(USAGE)?;
    parse(&strs)
}

/// A process id in plain decimal digits, from 1 to the largest a Unix `pid_t` holds, which
/// Windows' ids also stay under.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn parse_pid(word: &str) -> Option<u32> {
    if word.is_empty() || !word.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    word.parse()
        .ok()
        .filter(|pid| (1..=i32::MAX as u32).contains(pid))
}

/// The `rdx` this process runs from, at the path an update replaces.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn running_program() -> Result<std::path::PathBuf, String> {
    install::running_program()
}

/// Whether process `pid` has ended (`reopen`).
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn has_ended(pid: u32) -> bool {
    !reopen::is_running(pid)
}

/// Which build answers at the path an update replaces, once the update has ended.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InPlace {
    /// This very build: the update did not replace it.
    ThisBuild,
    /// Another build: the update installed it.
    Another,
    /// None could be asked: the program did not start, did not answer `--version` within its
    /// bound, answered badly, or rdx is closing.
    Unknown,
}

/// Which build the program at `program` answers `--version` as, within the bound every such
/// question has (`install`).
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn in_place(program: &std::path::Path) -> InPlace {
    install::in_place(
        program,
        &crate::version_line(env!("CARGO_PKG_VERSION"), crate::SOURCE_REVISION),
    )
}

/// Whether a word after `update` names a computer: any word that is not a flag, so that a
/// flag this command does not take is turned away as it was before computers could be named.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn is_machine(word: &str) -> bool {
    !word.is_empty() && !word.starts_with('-')
}

/// A platform `rdx update` serves: its key in the manifest, its archive and the program in it.
struct Platform {
    key: &'static str,
    format: Format,
    binary: &'static str,
}

static PLATFORMS: [Platform; 4] = [
    Platform {
        key: "macos-arm64",
        format: Format::TarGz,
        binary: "rdx",
    },
    Platform {
        key: "windows-x64",
        format: Format::Zip,
        binary: "rdx.exe",
    },
    Platform {
        key: "linux-x64",
        format: Format::TarGz,
        binary: "rdx",
    },
    Platform {
        key: "linux-arm64",
        format: Format::TarGz,
        binary: "rdx",
    },
];

/// The platform this build runs on, where `rdx update` serves it.
fn this_platform() -> Option<&'static Platform> {
    let key = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "macos-arm64"
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "windows-x64"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "linux-x64"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "linux-arm64"
    } else {
        return None;
    };
    PLATFORMS.iter().find(|platform| platform.key == key)
}

const UNSUPPORTED: &str = "rdx update serves macOS on Apple silicon, Windows on x64 and Linux on x64 and arm64; this build is for another platform. Nothing was changed.";

fn say(output: &mut impl Write, line: &str) -> Result<(), String> {
    writeln!(output, "{line}").map_err(|_| crate::OUTPUT_ERROR.to_owned())
}

/// The build an update of this process put in place, by its version line. Once it is set
/// nothing more is downloaded: the program in place is already newer than the running one,
/// and a second update would keep that new one as `rdx.previous`, in the place of the only
/// copy of the running build.
static INSTALLED: OnceLock<String> = OnceLock::new();

fn installed_already(published: &str) -> String {
    format!("{published} is installed; reopen rdx to use it.")
}

/// What is said where the published build is not installed: it is this build, older, or of
/// a commit made in the same second. None where it is newer.
fn unchanged(decision: Decision, current: &str, published: &str) -> Option<String> {
    match decision {
        Decision::Newer => None,
        Decision::Same => Some(format!("{current} is already up to date.")),
        Decision::Older => Some(format!(
            "{current} is newer than the published {published}. Nothing to install."
        )),
        Decision::SameTime => Some(format!(
            "The published {published} was committed in the same second as {current}, so it is not newer. Nothing to install."
        )),
    }
}

/// How many updates are under way in this process (`rdx update`, `/update` in the
/// interface and the update at launch), so that leaving can wait for them (`stop`).
static RUNNING: Mutex<usize> = Mutex::new(0);
/// Told whenever one of them ends.
static ENDED: Condvar = Condvar::new();

/// One update under way, counted for as long as this value lives.
struct Running;

impl Running {
    /// Counts an update as under way, unless rdx is closing: then none starts.
    fn start() -> Result<Self, String> {
        let mut running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
        // Under the count's lock: `stop` says it is closing before it reads the count, so an
        // update either sees that here or is counted before `stop` reads.
        if install::is_stopping() {
            return Err(install::CLOSING.into());
        }
        *running += 1;
        Ok(Self)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
        *running -= 1;
        ENDED.notify_all();
    }
}

/// How the channel's newest build stands to this one.
enum Plan {
    /// Nothing to install, and what to say about it.
    Unchanged(String),
    Newer(Newer),
}

/// A newer build of this platform, and how to install it.
struct Newer {
    current: String,
    published: String,
    artifact: manifest::Artifact,
    platform: &'static Platform,
    /// The whole app, for the rdx bundled with it, which updates as the app (`app_swap`).
    #[cfg_attr(not(feature = "in-app"), allow(dead_code))]
    app: Option<Box<(manifest::Artifact, String)>>,
}

/// What an install of the channel's newest build is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    /// `rdx update`, the update at launch, the GUI self-update (`handoff_pid`), or a host update.
    Update {
        #[cfg_attr(not(feature = "in-app"), allow(dead_code))]
        handoff_pid: Option<u32>,
    },
    /// `rdx update --repair` of an in-app build, for `spared`, the app that asked where it gave
    /// its process id (`--for-app`), which goes on running from the app it replaces.
    #[cfg_attr(not(feature = "in-app"), allow(dead_code))]
    Repair { spared: Option<u32> },
}

/// Outcome of a single [`Newer::install`] step.
enum InstallStep {
    /// The new build is now on disk at `installed.program`.
    Installed(install::Installed),
    /// On Windows in-app GUI update: the verified detached updater helper was spawned; the
    /// calling GUI must exit immediately so the helper can swap `<app>` and relaunch it.
    #[cfg_attr(not(all(feature = "in-app", target_os = "windows")), allow(dead_code))]
    HandoffStarted { program: PathBuf },
}

impl Newer {
    /// Installs it, for `purpose`: a whole-app repair refuses while a program of the app it
    /// replaces runs that it does not pass over (`app_swap`).
    fn install(&self, purpose: Purpose, output: &mut impl Write) -> Result<InstallStep, String> {
        #[cfg(all(
            feature = "in-app",
            any(target_os = "macos", target_os = "windows", target_os = "linux")
        ))]
        if let Some(app) = &self.app {
            let (artifact, version) = app.as_ref();
            let order = app_swap::AppOrder {
                artifact,
                version,
                published: &self.published,
                current: &self.current,
                purpose,
            };
            return match app_swap::install(&order, output)? {
                app_swap::AppSwapResult::Swapped(installed) => {
                    let _ = INSTALLED.set(self.published.clone());
                    Ok(InstallStep::Installed(installed))
                }
                app_swap::AppSwapResult::HandoffStarted { program } => {
                    let _ = INSTALLED.set(self.published.clone());
                    Ok(InstallStep::HandoffStarted { program })
                }
            };
        }
        if crate::app_tree::BUNDLED {
            return Err(crate::app_tree::NOT_IN_APP.into());
        }
        let _ = purpose;
        let order = install::Order {
            artifact: &self.artifact,
            format: self.platform.format,
            binary: self.platform.binary,
            published: &self.published,
            current: &self.current,
        };
        let installed = install::install(&order, output)?;
        let _ = INSTALLED.set(self.published.clone());
        Ok(InstallStep::Installed(installed))
    }
}

/// Why the channel's newest build could not be planned for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PlanError {
    /// The manifest could not be fetched (`latest.json`, the build's manifest or its
    /// signature): no connection, no answer in time, a status other than 200, or a fetch that
    /// was stopped. A manifest that arrived but is too large or cannot be parsed is `Refused`,
    /// and so is a build whose signature was not found: that build is unsigned.
    Unreachable(String),
    /// What the channel published was refused: a manifest this build does not accept (one
    /// without its channel publisher's signature over its exact bytes among them), or one
    /// that names no build to install here.
    Refused(String),
}

impl From<PlanError> for String {
    fn from(error: PlanError) -> Self {
        match error {
            PlanError::Unreachable(text) | PlanError::Refused(text) => text,
        }
    }
}

/// Reads the channel's newest manifest and compares it with this build.
fn plan(source: &Source, platform: &'static Platform) -> Result<Plan, PlanError> {
    plan_of(&fetch::published(source)?, source, platform)
}

/// `manifest`, the channel's newest with its publisher's signature already checked
/// (`fetch::published`), compared with this build.
fn plan_of(
    manifest: &Manifest,
    source: &Source,
    platform: &'static Platform,
) -> Result<Plan, PlanError> {
    let (decision, compared) = compare(manifest, source, platform)?;
    Ok(
        match unchanged(decision, &compared.current, &compared.published) {
            Some(said) => Plan::Unchanged(said),
            None => Plan::Newer(build_to_install(manifest, source, platform, compared)?),
        },
    )
}

/// The channel's newest build of this platform, beside this one.
struct Compared {
    current: String,
    published: String,
    artifact: manifest::Artifact,
}

/// How `manifest`'s build stands to this one, and the archive of this platform it names.
fn compare(
    manifest: &Manifest,
    source: &Source,
    platform: &'static Platform,
) -> Result<(Decision, Compared), PlanError> {
    let refused = PlanError::Refused;
    let artifact = manifest.artifact(platform.key, source).map_err(refused)?;
    let ours = Build {
        version: env!("CARGO_PKG_VERSION"),
        revision: crate::SOURCE_REVISION,
        committed: COMMITTED.parse().ok().filter(|&seconds| seconds > 0),
    };
    let current = crate::version_line(ours.version, ours.revision);
    let published = crate::version_line(
        &manifest.version,
        manifest.revision.as_deref().unwrap_or_default(),
    );
    let decision = manifest::decide(source.channel, ours, manifest).map_err(refused)?;
    let compared = Compared {
        current,
        published,
        artifact,
    };
    Ok((decision, compared))
}

/// The compared build as one to install, with the whole app for the `rdx` bundled with it.
fn build_to_install(
    manifest: &Manifest,
    source: &Source,
    platform: &'static Platform,
    compared: Compared,
) -> Result<Newer, PlanError> {
    let refused = PlanError::Refused;
    Ok(Newer {
        current: compared.current,
        published: compared.published,
        artifact: compared.artifact,
        platform,
        app: match crate::app_tree::BUNDLED {
            true => Some(Box::new((
                manifest.app(platform.key, source).map_err(refused)?,
                manifest.version.clone(),
            ))),
            false => None,
        },
    })
}

pub fn run(command: Command, output: &mut impl Write) -> Result<(), String> {
    if let Command::CleanViewers = command {
        return clean_viewers(output);
    }
    let command = match command {
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        Command::ForHost { instance, build } => {
            return remote::first_stage(&instance, build, output);
        }
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        Command::ApplyForHost {
            instance,
            restart,
            build,
            requested,
        } => return remote::updater(&instance, restart, build, requested),
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        Command::MoveHost { requested } => return remote::move_host(requested),
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        Command::ReopenApp { pid, failure } => return reopen::run(pid, failure),
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        Command::Repair { for_app } => return repair(for_app, output),
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        Command::ApplyAppUpdate {
            app_dir,
            stage_dir,
            wait_pid,
        } => {
            #[cfg(feature = "in-app")]
            return app_swap::apply_app_update(&app_dir, &stage_dir, wait_pid);
            #[cfg(not(feature = "in-app"))]
            {
                let _ = (app_dir, stage_dir, wait_pid);
                return Err(crate::app_tree::NOT_IN_APP.to_owned());
            }
        }
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        Command::CleanupStage { stage_dir } => {
            return cleanup_stage(&stage_dir).map_err(|error| error.to_string());
        }
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        Command::Remote {
            machine: name,
            is_check,
        } => match machine::run(&name, is_check, output)? {
            machine::Next::Done => return Ok(()),
            machine::Next::ThisComputer => {
                say(output, &rdx_words::update::this_computer(&name))?;
                if is_check {
                    Command::Check
                } else {
                    Command::Install
                }
            }
        },
        command => command,
    };
    run_here(command, output)
}

/// `rdx update <machine> [--check]` for the interface, which follows an update the host began
/// by itself (`machine::look`) and so is handed it, where the CLI asks the host until it ends.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn begin_remote(
    machine: &str,
    is_check: bool,
    output: &mut impl Write,
) -> Result<Option<Following>, String> {
    match machine::begin(machine, is_check, output)? {
        machine::Begun::Done => Ok(None),
        machine::Begun::Following { following, .. } => Ok(Some(following)),
        machine::Begun::ThisComputer => {
            say(output, &rdx_words::update::this_computer(machine))?;
            let here = if is_check {
                Command::Check
            } else {
                Command::Install
            };
            run_here(here, output).map(|()| None)
        }
    }
}

/// Structured outcome of an in-process GUI app update ([`run_for_app`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppUpdateRun {
    /// Whether the calling GUI should immediately quit because a new build was swapped in place
    /// (with `--reopen-app <pid>` spawned on macOS/Linux) or handed off to the detached Windows
    /// updater helper (`--apply-app-update`).
    pub should_exit: bool,
    /// Where a new build was installed or handed off to, if any.
    pub installed_program: Option<PathBuf>,
}

/// Runs a local update on behalf of the GUI (`app_pid`), writing CLI-style status lines to
/// `output` so callers can map them into GUI sentences.
pub fn run_for_app(app_pid: Option<u32>, output: &mut impl Write) -> Result<AppUpdateRun, String> {
    run_here_inner(Command::Install, app_pid, output)
}

/// `rdx update` and `rdx update --check` on this computer.
fn run_here(command: Command, output: &mut impl Write) -> Result<(), String> {
    run_here_inner(command, None, output).map(|_| ())
}

fn run_here_inner(
    command: Command,
    handoff_pid: Option<u32>,
    output: &mut impl Write,
) -> Result<AppUpdateRun, String> {
    if let Some(published) = INSTALLED.get() {
        say(output, &installed_already(published))?;
        return Ok(AppUpdateRun {
            should_exit: false,
            installed_program: None,
        });
    }
    let source = Source::for_channel(rdx_control::CHANNEL, BASE_URL)?;
    let platform = this_platform().ok_or(UNSUPPORTED)?;
    let _running = Running::start()?;
    let newer = match plan(&source, platform)? {
        Plan::Unchanged(said) => {
            say(output, &said)?;
            if command == Command::Check {
                return Ok(AppUpdateRun {
                    should_exit: false,
                    installed_program: None,
                });
            }
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            if let Ok(program) = install::running_program() {
                handover::move_running_host(&program, handover::After::Unchanged, output)?;
            }
            clean_viewers(output)?;
            return Ok(AppUpdateRun {
                should_exit: false,
                installed_program: None,
            });
        }
        Plan::Newer(newer) => newer,
    };
    let (current, published) = (&newer.current, &newer.published);
    if command == Command::Check {
        say(output, &format!("{current} → {published}"))?;
        say(output, "Run rdx update to install it.")?;
        return Ok(AppUpdateRun {
            should_exit: false,
            installed_program: None,
        });
    }
    say(output, &format!("Updating {current} → {published}"))?;
    match newer.install(Purpose::Update { handoff_pid }, output)? {
        InstallStep::HandoffStarted { program } => {
            say(
                output,
                &format!("Installed {published} at {}.", program.display()),
            )?;
            Ok(AppUpdateRun {
                should_exit: true,
                installed_program: Some(program),
            })
        }
        InstallStep::Installed(installed) => {
            say(
                output,
                &format!("Installed {published} at {}.", installed.program.display()),
            )?;
            after_newer_installed(&installed, output)?;
            let should_exit = handoff_pid == Some(std::process::id());
            Ok(AppUpdateRun {
                should_exit,
                installed_program: Some(installed.program),
            })
        }
    }
}

/// What follows the install of a newer build, whether `rdx update` or a repair of an in-app
/// build installed it, so that both leave this computer alike: a running host is moved onto
/// the build now installed by the binary now installed (`--move-host`), and for standalone CLI
/// builds older copies of the viewers are judged by that `rdx`'s pins.
fn after_newer_installed(
    installed: &install::Installed,
    output: &mut impl Write,
) -> Result<(), String> {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        handover::move_running_host(&installed.program, handover::After::Installed, output)?;
        if !crate::app_tree::IN_APP {
            clients::clean_in(&installed.program, output)?;
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (installed, output);
        Ok(())
    }
}

/// What `rdx update --check` finds, for the app bridge's [`Request::UpdateCheck`]
/// (`rdx_control::app_bridge`): this build's version line, the channel's newest where it is
/// newer, and the sentence the check says. An error is the CLI's sentence where the channel's
/// manifest could not be read or was refused.
///
/// [`Request::UpdateCheck`]: rdx_control::app_bridge::Request::UpdateCheck
pub fn check_for_app() -> Result<rdx_control::app_bridge::UpdateCheck, String> {
    use rdx_control::app_bridge::UpdateCheck;
    let source = Source::for_channel(rdx_control::CHANNEL, BASE_URL)?;
    let platform = this_platform().ok_or(UNSUPPORTED)?;
    let current = crate::version_line(env!("CARGO_PKG_VERSION"), crate::SOURCE_REVISION);
    Ok(match plan(&source, platform)? {
        Plan::Unchanged(sentence) => UpdateCheck {
            current,
            published: None,
            sentence,
        },
        Plan::Newer(newer) => UpdateCheck {
            sentence: format!("{} → {}", newer.current, newer.published),
            current: newer.current,
            published: Some(newer.published),
        },
    })
}

/// The update `rdx tui` makes as it opens: where the channel has a newer build of this
/// platform, it is installed as `rdx update` installs it, and its version line is the answer.
/// None where there is nothing to do: this build is the newest or newer, this process already
/// installed one, or this build's platform or channel has no updates. Nothing is printed.
pub fn at_launch() -> Result<Option<String>, String> {
    let (Some(platform), Ok(source)) = (
        this_platform(),
        Source::for_channel(rdx_control::CHANNEL, BASE_URL),
    ) else {
        return Ok(None);
    };
    if INSTALLED.get().is_some() {
        return Ok(None);
    }
    let _running = Running::start()?;
    match plan(&source, platform)? {
        Plan::Newer(newer) => {
            newer.install(Purpose::Update { handoff_pid: None }, &mut std::io::sink())?;
            Ok(Some(newer.published))
        }
        Plan::Unchanged(_) => Ok(None),
    }
}

/// This process is about to end: an update that is replacing the program finishes first,
/// none starts afterwards, and one that is downloading or checking stops and removes its
/// files, which is waited for at most `STOP_WAIT`. This covers every update of the process,
/// the update at launch and `/update` alike.
pub fn stop() {
    install::stop();
    let running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
    // What is still running when the wait is over ends with the process.
    drop(ENDED.wait_timeout_while(running, STOP_WAIT, |running| *running > 0));
}

/// What marks a test process started by `run_alone`.
#[cfg(test)]
const ALONE: &str = "RDX_UPDATE_TEST_ALONE";

/// Runs the ignored test `name` of `module` (as `module_path!()` gives it) alone in a test
/// process of its own, and fails unless it ran and passed. A test that stops this process's
/// updates runs this way: nothing starts them again, and every other test of the process
/// would then find them stopped.
#[cfg(test)]
fn run_alone(module: &str, name: &str) {
    let module = module.split_once("::").map_or("", |(_, rest)| rest);
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([&format!("{module}::{name}"), "--exact", "--ignored"])
        .env(ALONE, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains(" 1 passed"),
        "{stdout}{stderr}"
    );
}

/// Whether this is a process `run_alone` started; an ignored test that stops the process's
/// updates does nothing anywhere else.
#[cfg(test)]
fn is_alone() -> bool {
    std::env::var_os(ALONE).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn the_reopen_takes_one_process_id_in_plain_digits() {
        assert_eq!(
            parse(&[REOPEN_APP, "4242"]),
            Ok(Command::ReopenApp {
                pid: 4242,
                failure: None
            })
        );
        assert_eq!(
            parse(&[REOPEN_APP, "2147483647"]),
            Ok(Command::ReopenApp {
                pid: i32::MAX as u32,
                failure: None
            })
        );
        for refused in [
            &[REOPEN_APP][..],
            &[REOPEN_APP, "0"],
            &[REOPEN_APP, "+5"],
            &[REOPEN_APP, "-5"],
            &[REOPEN_APP, " 5"],
            &[REOPEN_APP, "5x"],
            &[REOPEN_APP, "99999999999"],
            &[REOPEN_APP, "2147483648"],
            &[REOPEN_APP, "3000000000"],
            &[REOPEN_APP, "5", "6"],
        ] {
            assert_eq!(parse(refused), Err(USAGE), "{refused:?}");
        }
    }

    /// `--repair` reinstalls the app this build pins, for the app that asked where it gives
    /// its process id after `--for-app`, in plain digits and only there.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn the_repair_takes_the_asking_apps_process_id_after_for_app() {
        assert_eq!(parse(&[REPAIR]), Ok(Command::Repair { for_app: None }));
        assert_eq!(
            parse(&[REPAIR, FOR_APP, "4242"]),
            Ok(Command::Repair {
                for_app: Some(4242)
            })
        );
        for refused in [
            &[REPAIR, FOR_APP][..],
            &[REPAIR, FOR_APP, "0"],
            &[REPAIR, FOR_APP, "-5"],
            &[REPAIR, FOR_APP, "5x"],
            &[REPAIR, FOR_APP, "2147483648"],
            &[REPAIR, "4242"],
            &[REPAIR, FOR_APP, "4242", "5"],
            &[FOR_APP, "4242", REPAIR],
            &[FOR_APP, "4242"],
            &[REPAIR, REPAIR],
            &[REPAIR, "--check"],
        ] {
            assert_eq!(parse(refused), Err(USAGE), "{refused:?}");
        }
    }

    /// After an update that did not go through the reopen also takes the failure's kind, once,
    /// after the process id and only by one of its three words: the interface it opens is
    /// given that kind and nothing else.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn the_reopen_takes_one_failure_kind_after_its_process_id() {
        use rdx_control::interface::{UpdateFailure, UPDATE_FAILED_ARG};
        for (word, failure) in [
            ("failed", UpdateFailure::Failed),
            ("folder-locked", UpdateFailure::FolderLocked),
            ("window-busy", UpdateFailure::WindowBusy),
        ] {
            assert_eq!(
                parse(&[REOPEN_APP, "4242", UPDATE_FAILED_ARG, word]),
                Ok(Command::ReopenApp {
                    pid: 4242,
                    failure: Some(failure)
                }),
                "{word}"
            );
        }
        for refused in [
            &[REOPEN_APP, "4242", UPDATE_FAILED_ARG][..],
            &[REOPEN_APP, "4242", UPDATE_FAILED_ARG, "updated"],
            &[REOPEN_APP, "4242", UPDATE_FAILED_ARG, ""],
            &[REOPEN_APP, "4242", UPDATE_FAILED_ARG, "Failed"],
            &[REOPEN_APP, "4242", "--failed", "failed"],
            &[REOPEN_APP, "0", UPDATE_FAILED_ARG, "failed"],
            &[REOPEN_APP, UPDATE_FAILED_ARG, "failed", "4242"],
            &[UPDATE_FAILED_ARG, "failed", REOPEN_APP, "4242"],
            &[UPDATE_FAILED_ARG, "failed"],
            &[
                REOPEN_APP,
                "4242",
                UPDATE_FAILED_ARG,
                "failed",
                UPDATE_FAILED_ARG,
                "failed",
            ],
            &[REOPEN_APP, "4242", UPDATE_FAILED_ARG, "failed", "5"],
        ] {
            assert_eq!(parse(refused), Err(USAGE), "{refused:?}");
        }
    }

    /// Leaving waits for an update that is under way to end and remove its files, whether
    /// the update at launch or `/update` runs it, and once rdx is closing none starts.
    #[test]
    fn leaving_waits_for_a_running_update_and_none_starts_after() {
        run_alone(module_path!(), "leaving_waits_alone");
    }

    #[test]
    #[ignore = "stops this process's updates: run alone by the test before it"]
    fn leaving_waits_alone() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        if !is_alone() {
            return;
        }
        let running = Running::start().unwrap();
        let has_ended = Arc::new(AtomicBool::new(false));
        let ended = has_ended.clone();
        let update = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            ended.store(true, Ordering::SeqCst);
            drop(running);
        });
        stop();
        assert!(has_ended.load(Ordering::SeqCst), "leaving did not wait");
        update.join().unwrap();
        let refused = Running::start().err().unwrap();
        assert!(refused.contains("rdx is closing"), "{refused}");
    }

    /// Each platform `rdx update` serves finds its own entry in a manifest that names every
    /// platform, under the key and archive name the publishers use (`rdx-<key>.tar.gz` on
    /// macOS and Linux, `rdx-windows-x64.zip` on Windows), and reads that archive in the
    /// format and for the program name the publishers pack (`rdx`, or `rdx.exe` on Windows).
    /// Linux has an entry for each of its two architectures.
    #[test]
    fn this_platform_takes_its_own_build_from_a_manifest_of_every_platform() {
        let expected = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            ("macos-arm64", "rdx-macos-arm64.tar.gz", "rdx")
        } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
            ("windows-x64", "rdx-windows-x64.zip", "rdx.exe")
        } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            ("linux-x64", "rdx-linux-x64.tar.gz", "rdx")
        } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
            ("linux-arm64", "rdx-linux-arm64.tar.gz", "rdx")
        } else {
            assert!(this_platform().is_none());
            return;
        };
        let (key, archive_name, program_name) = expected;
        let format = if archive_name.ends_with(".zip") {
            Format::Zip
        } else {
            Format::TarGz
        };
        let entries = [
            ("macos-arm64", "rdx-macos-arm64.tar.gz"),
            ("windows-x64", "rdx-windows-x64.zip"),
            ("linux-x64", "rdx-linux-x64.tar.gz"),
            ("linux-arm64", "rdx-linux-arm64.tar.gz"),
        ]
        .map(|(key, name)| {
            format!(
                r#""{key}":{{"url":"download/v1.0.0/{name}","sha256":"{}","size":10}}"#,
                "ab".repeat(32)
            )
        })
        .join(",");
        let json = format!(
            r#"{{"schema":1,"version":"1.0.0","channel":"release","artifacts":{{{entries}}}}}"#
        );
        let source = Source::for_channel("release", None).unwrap();
        let manifest = manifest::parse(json.as_bytes(), manifest::Channel::Release).unwrap();
        let platform = this_platform().expect("rdx update serves this platform");
        let artifact = manifest.artifact(platform.key, &source).unwrap();
        assert_eq!(artifact.key, key);
        assert_eq!(
            artifact.url.as_str(),
            format!("https://github.com/GetRDX/rdx/releases/download/v1.0.0/{archive_name}")
        );
        assert_eq!(platform.format, format);
        assert_eq!(platform.binary, program_name);
    }

    /// Where there is nothing to install the answer says how the published build stands to
    /// this one: the same build, older, or another commit made in the same second, which is
    /// not taken for newer.
    #[test]
    fn a_build_that_is_not_installed_is_said_to_be_the_same_older_or_of_the_same_time() {
        let current = "rdx 0.2.0 (development 0123456789ab)";
        let published = "rdx 0.2.0 (development ba9876543210)";
        let said = |decision| unchanged(decision, current, published).unwrap();
        assert_eq!(unchanged(Decision::Newer, current, published), None);
        assert_eq!(
            said(Decision::Same),
            format!("{current} is already up to date.")
        );
        assert_eq!(
            said(Decision::Older),
            format!("{current} is newer than the published {published}. Nothing to install.")
        );
        assert_eq!(
            said(Decision::SameTime),
            format!(
                "The published {published} was committed in the same second as {current}, so it is not newer. Nothing to install."
            )
        );
    }

    /// `--repair` of the `rdx` bundled with the app puts the channel's newest build in place
    /// where it is this very build, which a plain update leaves as up to date, or a newer one,
    /// which both install; an older build, or another commit of the same second, both leave.
    #[test]
    fn a_repair_takes_this_build_or_a_newer_one_and_an_update_only_a_newer_one() {
        let current = "rdx 0.2.0 (development 0123456789ab)";
        let published = "rdx 0.2.0 (development ba9876543210)";
        for (decision, is_updated, is_repaired) in [
            (Decision::Newer, true, true),
            (Decision::Same, false, true),
            (Decision::Older, false, false),
            (Decision::SameTime, false, false),
        ] {
            let updated = unchanged(decision, current, published).is_none();
            let repaired = repair_takes(decision, current, published);
            assert_eq!(updated, is_updated, "{decision:?}");
            assert_eq!(repaired.is_ok(), is_repaired, "{decision:?}");
            if let Err(said) = repaired {
                assert!(
                    said.contains(published) && said.ends_with("Nothing was changed."),
                    "{said}"
                );
            }
        }
    }

    /// After an update of this process put a build in place, another (`/update` in the
    /// interface after the update at its launch, say) only says so: it neither asks the
    /// channel nor downloads anything, whether it installs or checks.
    #[test]
    fn an_update_after_one_was_installed_says_so_and_asks_nothing() {
        let published = "rdx 9.9.9 (development ba9876543210)";
        let _ = INSTALLED.set(published.to_owned());
        let mut output = Vec::new();
        assert_eq!(run(Command::Check, &mut output), Ok(()));
        assert_eq!(
            String::from_utf8(output).unwrap(),
            format!(
                "{} is installed; reopen rdx to use it.\n",
                INSTALLED.get().unwrap()
            )
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn apply_app_update_and_cleanup_stage_parse_strictly() {
        assert_eq!(
            parse(&[
                APPLY_APP_UPDATE,
                APP_DIR_ARG,
                "/apps/RDX",
                STAGE_ARG,
                "/apps/.rdx-app-update-1",
                WAIT_PID_ARG,
                "4242"
            ]),
            Ok(Command::ApplyAppUpdate {
                app_dir: PathBuf::from("/apps/RDX"),
                stage_dir: PathBuf::from("/apps/.rdx-app-update-1"),
                wait_pid: Some(4242),
            })
        );
        assert_eq!(
            parse(&[
                APPLY_APP_UPDATE,
                APP_DIR_ARG,
                "/apps/RDX",
                STAGE_ARG,
                "/apps/.rdx-app-update-1",
            ]),
            Ok(Command::ApplyAppUpdate {
                app_dir: PathBuf::from("/apps/RDX"),
                stage_dir: PathBuf::from("/apps/.rdx-app-update-1"),
                wait_pid: None,
            })
        );
        assert_eq!(
            parse(&[CLEANUP_STAGE, "/apps/.rdx-app-update-1"]),
            Ok(Command::CleanupStage {
                stage_dir: PathBuf::from("/apps/.rdx-app-update-1"),
            })
        );
        for bad in [
            &[APPLY_APP_UPDATE][..],
            &[APPLY_APP_UPDATE, APP_DIR_ARG, "/apps/RDX"],
            &[
                APPLY_APP_UPDATE,
                APP_DIR_ARG,
                "/apps/RDX",
                STAGE_ARG,
                "/apps/stage",
                WAIT_PID_ARG,
                "0",
            ],
            &[CLEANUP_STAGE],
            &[CLEANUP_STAGE, "/a", "/b"],
        ] {
            assert_eq!(parse(bad), Err(USAGE), "{bad:?}");
        }
    }

    #[test]
    fn cleanup_stage_refuses_paths_outside_stage_prefix() {
        let root = std::env::temp_dir().join(format!(
            "rdx-cleanup-stage-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let stage = root.join(".rdx-app-update-123-abc");
        let other = root.join("RDX");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(stage.join("file"), b"x").unwrap();
        std::fs::write(other.join("keep"), b"y").unwrap();

        assert!(cleanup_stage(&other).is_err());
        assert!(other.is_dir(), "non-stage folder must never be deleted");
        assert!(cleanup_stage(&stage).is_ok());
        assert!(!stage.exists());
        // Already removed stage is idempotent.
        assert!(cleanup_stage(&stage).is_ok());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cleanup_stale_updater_helpers_deletes_only_matching_exe_files() {
        let root = std::env::temp_dir().join(format!(
            "rdx-updater-cleanup-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let stale = root.join(".rdx-updater-123-abcd.exe");
        let keep_file = root.join("host-cli.json");
        let keep_dir = root.join(".rdx-updater-dir.exe");
        std::fs::write(&stale, b"exe").unwrap();
        std::fs::write(&keep_file, b"{}").unwrap();
        std::fs::create_dir(&keep_dir).unwrap();

        cleanup_stale_updater_helpers_in(&root);

        assert!(!stale.exists());
        assert!(keep_file.is_file());
        assert!(keep_dir.is_dir());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn can_update_app_at_reflects_directory_writability() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let root = std::env::temp_dir().join(format!(
            "rdx-can-update-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let app = root.join("RDX");
        std::fs::create_dir_all(&app).unwrap();
        assert!(can_update_app_at(&app));

        std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o555)).unwrap();
        assert!(!can_update_app_at(&app));

        std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555)).unwrap();
        assert!(!can_update_app_at(&app));

        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }
}
