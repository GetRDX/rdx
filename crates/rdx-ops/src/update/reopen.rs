//! `rdx update --reopen-app <pid>`: opens the RDX app once the update that the app asked for
//! through the bridge closed it (`docs/superpowers/specs/2026-10-28-app-updater-design.md`).
//! The bridge starts the `rdx` it just installed with it (the one still in place where the
//! update did not go through), so the app opened is the one that
//! `rdx` pins, installed as the next join would install it. What opens is the GPUI interface
//! at its place in that app's tree (`rdx_control::interface`), which is what a plain launch of
//! the app hands over to, and nothing where the tree holds no interface: the command then
//! fails and opens no window of the app's own. The
//! process id may be the interface's own, which the same command relaunches after it updates
//! itself. After an update that did not go through (`--update-failed <kind>`) the interface is
//! given that kind, so the window that opens again on the build in place says so. Nothing is printed: nobody reads it.

use rdx_control::interface::UpdateFailure;
use std::io;
use std::time::{Duration, Instant};

/// How long the app that asked is given to end. The update has already asked it to quit and
/// waited for it before removing its copy, so this covers only the last moments of its exit.
const END_WAIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(100);

pub(super) fn run(pid: u32, failure: Option<UpdateFailure>) -> Result<(), String> {
    reopen(pid, END_WAIT, &mut is_running, &mut || open_app(failure))
}

/// Waits up to `wait` for process `pid` to end and opens the app's interface once it has. An app still
/// running was current and was not closed: nothing is opened beside it. A process id reused
/// meanwhile can only keep the app from opening.
fn reopen(
    pid: u32,
    wait: Duration,
    is_running: &mut dyn FnMut(u32) -> bool,
    open: &mut dyn FnMut() -> io::Result<()>,
) -> Result<(), String> {
    let deadline = Instant::now() + wait;
    while is_running(pid) {
        if Instant::now() >= deadline {
            return Ok(());
        }
        std::thread::sleep(POLL);
    }
    open().map_err(|error| error.to_string())
}

#[cfg(unix)]
pub(super) fn is_running(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // Signal 0 only asks whether the process exists; EPERM means it does, as another user's.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(windows)]
pub(super) fn is_running(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if process.is_null() {
        return false;
    }
    let state = unsafe { WaitForSingleObject(process, 0) };
    unsafe { CloseHandle(process) };
    state == WAIT_TIMEOUT
}

/// The interface to open for the app tree `app` (the `.app` on macOS, the app's folder
/// elsewhere): its place in that tree when `exists` finds it there, else `None`, and nothing is
/// opened (`open_app` refuses).
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn interface_in(
    app: &std::path::Path,
    exists: impl Fn(&std::path::Path) -> bool,
) -> Option<std::path::PathBuf> {
    rdx_control::interface::place_in_app(app).filter(|place| exists(place))
}

/// What a reopen starts: a program and the words it is given.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[derive(Debug, PartialEq, Eq)]
struct Opening {
    program: std::path::PathBuf,
    args: Vec<std::ffi::OsString>,
}

/// The words the interface is given: after an update that did not go through, its kind
/// (`rdx_control::interface::UPDATE_FAILED_ARG`), so that the window that opens again on the
/// build in place says so; nothing after one that did.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn interface_words(failure: Option<UpdateFailure>) -> Vec<std::ffi::OsString> {
    failure
        .into_iter()
        .flat_map(|failure| [rdx_control::interface::UPDATE_FAILED_ARG, failure.word()])
        .map(std::ffi::OsString::from)
        .collect()
}

/// On macOS, through `open`: a new instance of the interface (`-n`) with its words after
/// `--args`. A new instance is asked for because the interface's own single-instance slot
/// raises a copy that runs and ends the extra process, where `open -a` would only activate
/// whichever copy is there.
#[cfg(any(target_os = "macos", test))]
fn mac_opening(interface: std::path::PathBuf, failure: Option<UpdateFailure>) -> Opening {
    let words = interface_words(failure);
    let mut args = vec!["-n".into(), "-a".into(), interface.into_os_string()];
    if !words.is_empty() {
        args.push("--args".into());
        args.extend(words);
    }
    Opening {
        program: "/usr/bin/open".into(),
        args,
    }
}

/// On Windows and Linux, the interface program itself with its words.
#[cfg(any(target_os = "linux", target_os = "windows", test))]
fn direct_opening(interface: std::path::PathBuf, failure: Option<UpdateFailure>) -> Opening {
    Opening {
        program: interface,
        args: interface_words(failure),
    }
}

/// The error of an app whose tree holds no interface: the app shows no window of its own, so
/// there is nothing to open.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn no_interface() -> io::Error {
    rdx_control::invalid("the RDX app holds no interface")
}

/// Installs the app this `rdx` pins where it is not, as a join does, and opens the interface in
/// its tree (`mac_opening`); refuses where the tree holds none.
#[cfg(target_os = "macos")]
fn open_app(failure: Option<UpdateFailure>) -> io::Result<()> {
    use crate::component::{ensure, Component};
    let app = ensure(Component::App, &mut || Ok(false))?;
    let tree = app.viewer_path()?;
    let interface = interface_in(tree, std::path::Path::exists).ok_or_else(no_interface)?;
    let opening = mac_opening(interface, failure);
    let status = std::process::Command::new(&opening.program)
        .args(&opening.args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(rdx_control::invalid("the RDX app could not be opened"))
    }
}

/// As on macOS: the interface in the app's folder.
#[cfg(target_os = "linux")]
fn open_app(failure: Option<UpdateFailure>) -> io::Result<()> {
    use crate::component::{ensure, Component};
    let app = ensure(Component::App, &mut || Ok(false))?;
    let tree = app.viewer_path()?;
    let interface = interface_in(tree, std::path::Path::exists).ok_or_else(no_interface)?;
    spawn(direct_opening(interface, failure))
}

/// As on macOS: the interface in the folder of the app program `ensure` gives.
#[cfg(target_os = "windows")]
fn open_app(failure: Option<UpdateFailure>) -> io::Result<()> {
    use crate::component::{ensure, Component};
    let app = ensure(Component::App, &mut || Ok(false))?;
    let interface = app
        .parent()
        .and_then(|tree| interface_in(tree, std::path::Path::exists))
        .ok_or_else(no_interface)?;
    spawn(direct_opening(interface, failure))
}

/// Starts `opening` to outlive this one: the program is the point of the command.
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn spawn(opening: Opening) -> io::Result<()> {
    // On Windows without a console window of its own.
    #[cfg(target_os = "windows")]
    let mut command = rdx_windows_lifetime::windowless_command(&opening.program);
    #[cfg(target_os = "linux")]
    let mut command = std::process::Command::new(&opening.program);
    command
        .args(&opening.args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn the_app_opens_only_after_the_one_that_asked_ended() {
        let asks = Cell::new(0);
        let opened = Cell::new(false);
        let result = reopen(
            7,
            Duration::from_secs(5),
            &mut |pid| {
                assert_eq!(pid, 7);
                assert!(!opened.get(), "opened while it still ran");
                asks.set(asks.get() + 1);
                asks.get() < 3
            },
            &mut || {
                opened.set(true);
                Ok(())
            },
        );
        assert_eq!(result, Ok(()));
        assert!(opened.get());
        assert_eq!(asks.get(), 3);
    }

    #[test]
    fn an_app_that_goes_on_running_was_current_and_nothing_is_opened() {
        let result = reopen(7, Duration::ZERO, &mut |_| true, &mut || {
            panic!("opened beside a running app")
        });
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn an_app_that_cannot_be_opened_says_why() {
        let result = reopen(7, Duration::ZERO, &mut |_| false, &mut || {
            Err(rdx_control::invalid("no app"))
        });
        assert_eq!(result, Err("no app".to_owned()));
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn the_interface_is_found_only_where_the_app_tree_holds_one() {
        let tree = std::path::Path::new("/app-tree");
        let place =
            rdx_control::interface::place_in_app(tree).expect("a channel with an interface");
        assert_eq!(
            interface_in(tree, |path| path == place),
            Some(place.clone())
        );
        assert_eq!(interface_in(tree, |_| false), None);
    }

    /// The interface that opens again after an update that did not go through is given the
    /// failure's kind, on macOS after `open`'s `--args`, and nothing after one that did.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn the_interface_is_told_how_the_update_failed() {
        use std::ffi::OsString;
        use std::path::PathBuf;
        let interface = PathBuf::from("/Applications/RDX.app/Contents/Helpers/RDX Interface.app");
        let words = |words: &[&str]| words.iter().map(OsString::from).collect::<Vec<_>>();
        for (failure, given) in [
            (None, words(&[])),
            (
                Some(UpdateFailure::Failed),
                words(&["--update-failed", "failed"]),
            ),
            (
                Some(UpdateFailure::FolderLocked),
                words(&["--update-failed", "folder-locked"]),
            ),
            (
                Some(UpdateFailure::WindowBusy),
                words(&["--update-failed", "window-busy"]),
            ),
        ] {
            let mut through_open = words(&["-n", "-a", interface.to_str().unwrap()]);
            if !given.is_empty() {
                through_open.push("--args".into());
                through_open.extend(given.clone());
            }
            assert_eq!(
                mac_opening(interface.clone(), failure),
                Opening {
                    program: "/usr/bin/open".into(),
                    args: through_open,
                },
                "{failure:?}"
            );
            assert_eq!(
                direct_opening(interface.clone(), failure),
                Opening {
                    program: interface.clone(),
                    args: given,
                },
                "{failure:?}"
            );
        }
    }

    #[test]
    fn this_process_is_running_and_an_ended_child_is_not() {
        assert!(is_running(std::process::id()));
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!is_running(pid));
    }
}
