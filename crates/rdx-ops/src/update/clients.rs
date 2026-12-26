//! What a local `rdx update` does to the RDX app of this channel after the `rdx` step: it
//! removes older copies of the app that rdx installed, and installs and downloads nothing.
//! Copies of the retired Electron viewer are no longer judged: no pin names one. The next
//! `rdx join` installs the copy the `rdx` now installed pins, as it installs any that is
//! missing.
//!
//! A copy that matches the pin is left alone, running or not, and so is one the pin would not
//! replace (another publisher's, a newer one, or one that cannot be read), which is said. On
//! macOS and Linux the app has one install path, judged as `ensure` judges it
//! (`crate::component::installed_copy`): a copy `ensure` would replace is removed once an app
//! running from it has been asked to end (SIGTERM, to a process id read again just before,
//! while the path still holds the directory that was judged) and nothing runs from it. On
//! Windows each pin installs in a directory of its own in rdx's private component root, and
//! the others are judged by their manifests with the same rule: an older app running from
//! one is asked to quit by starting its own file with `--rdx-quit`, which an app from before
//! quit requests does not understand, and only while nothing runs from the pin's own
//! directory; the older directories nothing runs from are then removed.
//!
//! The GPUI interface travels in the app's tree (`rdx_control::interface`), so it is a program
//! of the copy too, and is closed before the app's own: it is asked to quit through its own
//! slot by starting the copy's own interface file with `--ask-quit` (`interface`), which only
//! that build's interface honours, and only while no join it started is pending in it. On
//! macOS and Linux an interface that gave way and still runs from the copy is then sent
//! SIGTERM, re-checked as the app's processes are, and its window is said to be closing. One
//! that kept running (a join it started is pending in it, or no answer said it would end) is
//! never signalled, and neither is the app beside it, since the copy stays anyway: nothing was
//! asked to end, so the copy is said to be still running at once, without a wait. On Windows
//! the interface is asked before the app's `--rdx-quit`, which that copy then does not get
//! either, under the same rule, and the window is said to be closing once one gave way. That a
//! session ends is said only when an app is asked to end. A copy without an interface is
//! closed as before.

use super::interface::{self, Asked};
use super::say;
use rdx_words::update::{self as words, Client};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(target_os = "windows")]
use crate::component::Component;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::component::{Component, CopyState, Removal, StaleCopy};

/// How long an app asked to end is given before it is said to be still running: past the
/// app's own Quit, whose sessions close within five seconds and whose owner drains within ten.
pub(super) const CLOSE_WAIT: Duration = Duration::from_secs(20);

/// How long the `rdx` an update installed is given to clear older copies: the app's wait, the
/// install lock's, and their removal.
const CLEAN_LIMIT: Duration = Duration::from_secs(5 * 60);

/// How long the streams of a clean that has ended are read before they are left.
const STREAM_GRACE: Duration = Duration::from_secs(2);

const CLIENTS: [(Component, Client); 1] = [(Component::App, Client::App)];

/// Clears the older copies of each client, each on its own: a failure with one is said, and
/// the others are still cleared.
pub(super) fn clean(output: &mut impl Write) -> Result<(), String> {
    // The rdx bundled with the app has no copies of its own to clear: its app is the one it
    // ships in, which the person put where it is.
    if crate::app_tree::BUNDLED {
        return Ok(());
    }
    for (component, client) in CLIENTS {
        let line = match clean_one(component, client, output) {
            Ok(()) => continue,
            Err(Stop::Output(error)) => return Err(error),
            Err(Stop::Unchecked(reason)) => words::not_checked(client, &reason),
            Err(Stop::NotRemoved(reason)) => words::not_removed(client, &reason),
        };
        say(output, &line)?;
    }
    Ok(())
}

/// Why clearing one client stopped.
enum Stop {
    /// This command's own output failed.
    Output(String),
    /// What is installed could not be judged, so no older copy is known.
    Unchecked(String),
    /// An older copy was found and could not be removed.
    NotRemoved(String),
}

fn unchecked(error: std::io::Error) -> Stop {
    Stop::Unchecked(error.to_string())
}

fn not_removed(error: std::io::Error) -> Stop {
    Stop::NotRemoved(error.to_string())
}

fn tell(output: &mut impl Write, line: &str) -> Result<(), Stop> {
    say(output, line).map_err(Stop::Output)
}

/// How many times what is installed is judged when it changes while an older copy is being
/// removed, as it does when a join installs there.
#[cfg(any(target_os = "macos", target_os = "linux"))]
const JUDGEMENTS: usize = 3;

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn clean_one(component: Component, client: Client, output: &mut impl Write) -> Result<(), Stop> {
    for _ in 0..JUDGEMENTS {
        let copy = match crate::component::installed_copy(component).map_err(unchecked)? {
            CopyState::NoPin | CopyState::Absent | CopyState::Current => return Ok(()),
            CopyState::Kept => return tell(output, &words::left_as_it_is(client)),
            CopyState::Stale(copy) => copy,
        };
        let tree = Tree::at(copy.path.clone());
        match make_room(
            &copy,
            &tree,
            client,
            &mut interface::ask_to_quit,
            CLOSE_WAIT,
            output,
        )? {
            Room::Clear => {}
            Room::StillRunning => return tell(output, &words::still_running(client)),
            Room::Changed => continue,
        }
        let removal =
            crate::component::remove_stale(component, &copy, &mut |path| path_occupied(path))
                .map_err(not_removed)?;
        return match removal {
            Removal::Removed => tell(output, &words::removed(client)),
            Removal::RemovedLeavingFiles => tell(output, &words::removed_leaving_files(client)),
            Removal::InUse => tell(output, &words::still_running(client)),
            Removal::Changed => continue,
        };
    }
    tell(output, &words::changed_meanwhile(client))
}

/// Whether nothing runs from a stale copy now.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Debug, PartialEq, Eq)]
enum Room {
    Clear,
    StillRunning,
    /// The copy at its path is no longer the one that was judged, so nothing was asked to end.
    Changed,
}

/// Asks an app that runs from the stale `copy` to end, and waits until nothing runs from it.
/// A join that installs the pin puts a new directory at the same path, so the copy must still
/// be the directory that was judged before the processes are read and before each is asked;
/// otherwise nothing more is asked. The line that a session ends is said only when one is
/// asked.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn make_room(
    copy: &StaleCopy,
    tree: &Tree,
    client: Client,
    ask: &mut dyn FnMut(&Path) -> Asked,
    wait: Duration,
    output: &mut impl Write,
) -> Result<Room, Stop> {
    if !copy.is_unchanged() {
        return Ok(Room::Changed);
    }
    let images = images().map_err(not_removed)?;
    match classify(tree, &images) {
        TreeUse::Idle => return Ok(Room::Clear),
        TreeUse::Running(running) => {
            let (interfaces, apps): (Vec<Main>, Vec<Main>) = running
                .into_iter()
                .partition(|main| main.role == Role::Interface);
            let mut is_same_copy = || copy.is_unchanged();
            match close_interface(tree, &interfaces, ask, &mut is_same_copy).map_err(not_removed)? {
                InterfaceClose::Changed => return Ok(Room::Changed),
                // The copy stays while its interface runs, so its app is left running too:
                // closing it would end its sessions for nothing. Nothing was asked to end, so
                // nothing is waited for.
                InterfaceClose::Kept => return Ok(Room::StillRunning),
                InterfaceClose::GaveWay => tell(output, &words::closing_window(client))?,
                InterfaceClose::NoneRan => {}
            }
            if !apps.is_empty() {
                tell(output, &words::closing(client))?;
                if !close_mains(&apps, &mut is_same_copy).map_err(not_removed)? {
                    return Ok(Room::Changed);
                }
            }
        }
        TreeUse::HelpersOnly => {}
    }
    Ok(
        match wait_until_clear(std::slice::from_ref(&tree.path), wait, &mut || {
            !copy.is_unchanged()
        }) {
            Wait::Clear => Room::Clear,
            Wait::TimedOut => Room::StillRunning,
            Wait::Moot => Room::Changed,
        },
    )
}

#[cfg(target_os = "windows")]
fn clean_one(component: Component, client: Client, output: &mut impl Write) -> Result<(), Stop> {
    use crate::windows_component_publish::{lock_install, retire_older};
    let place = match component {
        Component::App => crate::windows_app_install::pinned_place(),
    }
    .map_err(unchecked)?;
    let Some(place) = place else {
        return Ok(());
    };
    let installed = place.installed().map_err(unchecked)?;
    if !installed.older.is_empty() {
        let tree = |path: PathBuf| {
            let main = path.join(place.executable);
            Tree::with_main(path, main)
        };
        let pin = installed.pin.map(tree);
        let older = installed.older.into_iter().map(tree).collect::<Vec<_>>();
        ask_older_to_quit(&older, pin.as_ref(), client, output)?;
        let _lock = lock_install(&place.components).map_err(not_removed)?;
        let retired = retire_older(&place, &mut |path| path_occupied(path)).map_err(not_removed)?;
        if retired.left {
            tell(output, &words::still_running(client))?;
        } else if retired.removed {
            tell(output, &words::removed(client))?;
        }
    }
    if installed.is_any_kept {
        tell(output, &words::left_as_it_is(client))?;
    }
    Ok(())
}

/// Asks the apps and interfaces that run from the older `stale` directories to quit, and waits
/// until nothing runs from those. A quit goes to whichever app (or interface) holds the
/// channel's single instance, so none is sent while anything runs from the pin's own
/// directory, which is read again just before; and each is sent through the older program's
/// own file, which only a program of that build honours.
#[cfg(target_os = "windows")]
fn ask_older_to_quit(
    stale: &[Tree],
    pin: Option<&Tree>,
    client: Client,
    output: &mut impl Write,
) -> Result<(), Stop> {
    let running = images().map_err(not_removed)?;
    let uses = stale
        .iter()
        .map(|tree| classify(tree, &running))
        .collect::<Vec<_>>();
    if quit_targets(&uses, None).is_empty() {
        return Ok(());
    }
    let pin_use = match pin {
        Some(pin) => Some(classify(pin, &images().map_err(not_removed)?)),
        None => None,
    };
    let targets = quit_targets(&uses, pin_use.as_ref());
    send_quits(
        &targets,
        &mut interface::ask_to_quit,
        &mut |executable| request_quit(executable).map_err(not_removed),
        &mut |said| {
            let line = match said {
                Announce::Window => words::closing_window(client),
                Announce::Apps => words::asking_to_quit(client),
            };
            tell(output, &line)
        },
    )?;
    let occupied = stale
        .iter()
        .zip(&uses)
        .filter(|(_, tree_use)| !matches!(tree_use, TreeUse::Idle))
        .map(|(tree, _)| tree.path.clone())
        .collect::<Vec<_>>();
    wait_until_clear(&occupied, CLOSE_WAIT, &mut || false);
    Ok(())
}

/// What is asked to quit in one older copy: the file its interface runs, where one runs, and
/// each file its app runs, once.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, PartialEq, Eq)]
struct Quits {
    interface: Option<PathBuf>,
    apps: Vec<PathBuf>,
}

/// What to ask to quit in each older copy something asked to end runs from, and nothing while
/// anything runs from the pin's own copy.
#[cfg(any(target_os = "windows", test))]
fn quit_targets(stale: &[TreeUse], pin: Option<&TreeUse>) -> Vec<Quits> {
    if pin.is_some_and(|pin| !matches!(pin, TreeUse::Idle)) {
        return Vec::new();
    }
    stale
        .iter()
        .filter_map(|tree_use| match tree_use {
            TreeUse::Running(mains) => {
                let files = |role: Role| {
                    let mut files = mains
                        .iter()
                        .filter(|main| main.role == role)
                        .map(|main| main.exe.clone())
                        .collect::<Vec<_>>();
                    files.sort();
                    files.dedup();
                    files
                };
                Some(Quits {
                    interface: files(Role::Interface).into_iter().next(),
                    apps: files(Role::App),
                })
            }
            TreeUse::Idle | TreeUse::HelpersOnly => None,
        })
        .collect()
}

/// What [`send_quits`] says as it goes, each once.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Announce {
    /// An older copy's interface gave way, so its window is closing.
    Window,
    /// An older copy's app is about to be asked to quit, which may end a session.
    Apps,
}

/// Asks each copy of `targets` to quit: its interface first, through its own file (`ask`,
/// bounded and waited for), then its apps (`quit_app`, `--rdx-quit`), only where the interface
/// gave way or none runs. That a window closes is said (`announce`) once, after the first
/// interface gave way, and that a session may end once, before the first app is asked.
/// Nothing is signalled on Windows: a program that kept running keeps its copy occupied, which
/// the wait and the removal judge.
#[cfg(any(target_os = "windows", test))]
fn send_quits(
    targets: &[Quits],
    ask: &mut dyn FnMut(&Path) -> Asked,
    quit_app: &mut dyn FnMut(&Path) -> Result<(), Stop>,
    announce: &mut dyn FnMut(Announce) -> Result<(), Stop>,
) -> Result<(), Stop> {
    let mut is_window_announced = false;
    let mut is_announced = false;
    for quits in targets {
        // A copy whose interface keeps running stays, so its app is left running too: asking
        // it to quit would end its sessions for nothing.
        if let Some(interface) = &quits.interface {
            if ask(interface) == Asked::Kept {
                continue;
            }
            if !is_window_announced {
                announce(Announce::Window)?;
                is_window_announced = true;
            }
        }
        for app in &quits.apps {
            if !is_announced {
                announce(Announce::Apps)?;
                is_announced = true;
            }
            quit_app(app)?;
        }
    }
    Ok(())
}

/// Starts `exe` with `--rdx-quit`, which hands the quit to the app that holds the channel's
/// single instance and ends.
#[cfg(target_os = "windows")]
pub(super) fn request_quit(exe: &Path) -> std::io::Result<()> {
    let mut child = rdx_windows_lifetime::windowless_command(exe)
        .arg("--rdx-quit")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Clears older copies in the `rdx` an update just installed, whose pins are the ones to
/// match. Its output, standard error included, becomes this command's as it is said. On macOS
/// and Linux it stays in this process's group, so an interrupt reaches it too. On Windows it
/// runs with a console of its own that has no window, which an interrupt does not reach: once
/// this process has gone it ends at the next line it says, whose pipe has closed, or when its
/// waits end.
pub(super) fn clean_in(program: &Path, output: &mut impl Write) -> Result<(), String> {
    let mut command = plain_command(program);
    command
        .args(["update", "--clean-viewers"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let Ok(mut child) = command.spawn() else {
        return say(output, words::CLEAN_FAILED);
    };
    let (sender, said) = std::sync::mpsc::channel();
    if let Some(stream) = child.stdout.take() {
        forward(stream, sender.clone());
    }
    if let Some(stream) = child.stderr.take() {
        forward(stream, sender);
    }
    let status = relay(&mut child, &said, output, CLEAN_LIMIT)?;
    for chunk in said.try_iter() {
        write_chunk(output, &chunk)?;
    }
    if status.is_some_and(|status| status.success()) {
        Ok(())
    } else {
        say(output, words::CLEAN_FAILED)
    }
}

/// Sends what `stream` says, a piece at a time, until it closes. The reader is not waited for:
/// a program the child started may hold the stream open after the child has ended.
fn forward(
    mut stream: impl std::io::Read + Send + 'static,
    said: std::sync::mpsc::Sender<Vec<u8>>,
) {
    std::thread::spawn(move || {
        let mut buffer = [0u8; 4096];
        while let Ok(count) = stream.read(&mut buffer) {
            if count == 0 || said.send(buffer[..count].to_vec()).is_err() {
                return;
            }
        }
    });
}

fn write_chunk(output: &mut impl Write, chunk: &[u8]) -> Result<(), String> {
    output
        .write_all(chunk)
        .and_then(|()| output.flush())
        .map_err(|_| crate::OUTPUT_ERROR.to_owned())
}

/// Writes what the child says as it says it, until it has ended and its streams have closed, or
/// `limit` has passed: its exit status, or none when it did not end in time (it is then ended).
/// Once it has ended, its streams are given `STREAM_GRACE` to close, since a program it started
/// may have kept them.
fn relay(
    child: &mut std::process::Child,
    said: &std::sync::mpsc::Receiver<Vec<u8>>,
    output: &mut impl Write,
    limit: Duration,
) -> Result<Option<std::process::ExitStatus>, String> {
    use std::sync::mpsc::RecvTimeoutError;
    let mut deadline = std::time::Instant::now() + limit;
    let mut status = None;
    let mut is_closed = false;
    loop {
        match said.recv_timeout(Duration::from_millis(100)) {
            Ok(chunk) => write_chunk(output, &chunk)?,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                is_closed = true;
                // Nothing more can arrive, so the wait for the child's end is paced here.
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        if status.is_none() {
            status = child.try_wait().ok().flatten();
            if status.is_some() {
                deadline = deadline.min(std::time::Instant::now() + STREAM_GRACE);
            }
        }
        let is_late = std::time::Instant::now() >= deadline;
        if status.is_some() && (is_closed || is_late) {
            return Ok(status);
        }
        if is_late {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
    }
}

/// An installed copy of the app, the executable its main process runs and the interface
/// program its tree holds a place for (`rdx_control::interface`), whether or not one is there.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Tree {
    path: PathBuf,
    main: PathBuf,
    interface: Option<PathBuf>,
}

impl Tree {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn at(path: PathBuf) -> Self {
        let main = main_executable(&path);
        Self::with_main(path, main)
    }

    fn with_main(path: PathBuf, main: PathBuf) -> Self {
        let interface = rdx_control::interface::program_in_app(&path);
        Self {
            path,
            main,
            interface,
        }
    }
}

/// The main executable of a copy at `path`: on macOS the bundle's, named as the bundle is, and
/// on Linux the RDX app's.
#[cfg(target_os = "macos")]
fn main_executable(path: &Path) -> PathBuf {
    let name = path.file_stem().unwrap_or_default();
    path.join("Contents/MacOS").join(name)
}

#[cfg(target_os = "linux")]
fn main_executable(path: &Path) -> PathBuf {
    path.join(crate::component::LINUX_APP_EXECUTABLE)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TreeUse {
    Idle,
    /// Only helpers run from it, such as the app's clipboard worker.
    HelpersOnly,
    Running(Vec<Main>),
}

/// A process of a copy that is asked to end: its id, the executable it was seen running and
/// which of the copy's programs that is.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Main {
    pid: u32,
    exe: PathBuf,
    role: Role,
}

/// Which program of a copy a process runs, in the order they are asked to end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Role {
    /// The interface the app's tree carries.
    Interface,
    /// The app's main executable.
    App,
}

struct Image {
    pid: u32,
    exe: PathBuf,
    /// The command line, where it could be read.
    args: Option<Vec<String>>,
}

fn classify(tree: &Tree, images: &[Image]) -> TreeUse {
    let mut mains = Vec::new();
    let mut helpers = false;
    for image in images {
        if !inside(&tree.path, &image.exe) {
            continue;
        }
        let role = if same_file(&image.exe, &tree.main) && counts_as_main(image.args.as_deref()) {
            Role::App
        } else if tree
            .interface
            .as_deref()
            .is_some_and(|interface| same_file(&image.exe, interface))
        {
            Role::Interface
        } else {
            helpers = true;
            continue;
        };
        mains.push(Main {
            pid: image.pid,
            exe: image.exe.clone(),
            role,
        });
    }
    if !mains.is_empty() {
        TreeUse::Running(mains)
    } else if helpers {
        TreeUse::HelpersOnly
    } else {
        TreeUse::Idle
    }
}

/// The app runs its own executable as its clipboard worker too. A command line that could not
/// be read counts as a main, so nothing that may be one is overlooked.
fn counts_as_main(args: Option<&[String]>) -> bool {
    args.is_none_or(|args| args.get(1).is_none_or(|arg| arg != "clipboard-worker"))
}

fn inside(tree: &Path, exe: &Path) -> bool {
    let tree = std::fs::canonicalize(tree).unwrap_or_else(|_| tree.to_path_buf());
    let exe = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    exe.starts_with(tree)
}

fn same_file(left: &Path, right: &Path) -> bool {
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

/// Whether any process of this user runs an executable inside `path`.
pub(super) fn path_occupied(path: &Path) -> std::io::Result<bool> {
    path_occupied_except(path, None)
}

/// Whether any process of this user runs an executable inside `path`, but those a repair for
/// `spared`, the app that asked, passes over (`process_chain::passed_over`: this process, that
/// app and the processes between them, such as the app's bridge).
pub(super) fn path_occupied_except(path: &Path, spared: Option<u32>) -> std::io::Result<bool> {
    path_occupied_except_programs(path, spared, &|_| false)
}

/// `path_occupied_except`, passing over as well every process whose executable `is_passed`
/// takes (it is given the executable's path as the process list reads it).
pub(super) fn path_occupied_except_programs(
    path: &Path,
    spared: Option<u32>,
    is_passed: &dyn Fn(&Path) -> bool,
) -> std::io::Result<bool> {
    let passed_over = crate::process_chain::passed_over(spared);
    Ok(images()?.iter().any(|image| {
        !passed_over.contains(&image.pid) && inside(path, &image.exe) && !is_passed(&image.exe)
    }))
}

/// How a wait for a tree to be left ended.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Wait {
    Clear,
    TimedOut,
    /// What was being waited on is no longer the thing judged: a join put a new copy at the
    /// same path, whose viewer is not one that was asked to end.
    Moot,
}

/// Waits up to `wait` (`CLOSE_WAIT`) until nothing runs from `trees`, or until `is_moot` says
/// the wait no longer concerns the tree, which is asked on each pass.
pub(super) fn wait_until_clear(
    trees: &[PathBuf],
    wait: Duration,
    is_moot: &mut dyn FnMut() -> bool,
) -> Wait {
    let deadline = std::time::Instant::now() + wait;
    loop {
        let is_clear = images().is_ok_and(|images| {
            !images
                .iter()
                .any(|image| trees.iter().any(|tree| inside(tree, &image.exe)))
        });
        if is_moot() {
            return Wait::Moot;
        }
        if is_clear {
            return Wait::Clear;
        }
        if std::time::Instant::now() >= deadline {
            return Wait::TimedOut;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(target_os = "linux")]
use crate::linux_processes::image_path;

/// This user's processes, as the CLI's own install reads them before it replaces anything.
#[cfg(target_os = "linux")]
fn images() -> std::io::Result<Vec<Image>> {
    let images = crate::linux_processes::images()?;
    Ok(images
        .into_iter()
        .map(|image| Image {
            pid: image.pid,
            exe: image.exe,
            args: image.args,
        })
        .collect())
}

#[cfg(target_os = "macos")]
fn images() -> std::io::Result<Vec<Image>> {
    const PROC_UID_ONLY: u32 = 4;
    let uid = unsafe { libc::geteuid() };
    let mut pids = vec![0i32; 1024];
    let count = loop {
        let bytes = unsafe {
            libc::proc_listpids(
                PROC_UID_ONLY,
                uid,
                pids.as_mut_ptr().cast(),
                (pids.len() * std::mem::size_of::<libc::pid_t>()) as i32,
            )
        };
        if bytes <= 0 {
            return Err(std::io::Error::last_os_error());
        }
        let count = bytes as usize / std::mem::size_of::<libc::pid_t>();
        if count < pids.len() {
            break count;
        }
        pids.resize(pids.len() * 2, 0);
    };
    let mut found = Vec::new();
    for &pid in &pids[..count] {
        let Ok(id) = u32::try_from(pid) else {
            continue;
        };
        if id == 0 {
            continue;
        }
        let Some(exe) = image_path(id)? else {
            continue;
        };
        found.push(Image {
            pid: id,
            exe,
            args: macos_args(pid),
        });
    }
    Ok(found)
}

/// The executable process `pid` runs now, or none for a process that is gone.
#[cfg(target_os = "macos")]
fn image_path(pid: u32) -> std::io::Result<Option<PathBuf>> {
    use std::os::unix::ffi::OsStrExt;
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return Ok(None);
    };
    let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let length =
        unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    if length <= 0 {
        let error = std::io::Error::last_os_error();
        if matches!(error.raw_os_error(), Some(libc::ESRCH | libc::ENOENT)) {
            return Ok(None);
        }
        return Err(error);
    }
    Ok(Some(PathBuf::from(std::ffi::OsStr::from_bytes(
        &buffer[..length as usize],
    ))))
}

#[cfg(target_os = "macos")]
fn macos_args(pid: i32) -> Option<Vec<String>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    let failed = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if failed != 0 || !(4..=1_048_576).contains(&size) {
        return None;
    }
    let mut buf = vec![0u8; size];
    let failed = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if failed != 0 {
        return None;
    }
    buf.truncate(size);
    // After the argument count: the executable's path, its padding, then argv itself.
    let argc = i32::from_ne_bytes(buf[..4].try_into().ok()?);
    let argc = usize::try_from(argc).ok()?;
    let mut parts = buf[4..]
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty());
    parts.next()?;
    let args = parts
        .take(argc)
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect::<Vec<_>>();
    (args.len() == argc).then_some(args)
}

#[cfg(target_os = "windows")]
fn images() -> std::io::Result<Vec<Image>> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..unsafe { std::mem::zeroed() }
    };
    let mut found = Vec::new();
    if unsafe { Process32FirstW(snap, &mut entry) } != 0 {
        loop {
            let pid = entry.th32ProcessID;
            if let Some(exe) = windows_image(pid) {
                found.push(Image {
                    pid,
                    exe,
                    args: None,
                });
            }
            if unsafe { Process32NextW(snap, &mut entry) } == 0 {
                break;
            }
        }
    }
    unsafe { CloseHandle(snap) };
    Ok(found)
}

#[cfg(target_os = "windows")]
fn windows_image(pid: u32) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut buffer = vec![0u16; 32_768];
    let mut len = buffer.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut len) };
    unsafe { CloseHandle(handle) };
    if ok == 0 {
        return None;
    }
    Some(PathBuf::from(std::ffi::OsString::from_wide(
        &buffer[..len as usize],
    )))
}

/// How asking an older copy's interface to end came out.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Debug, PartialEq, Eq)]
enum InterfaceClose {
    /// No interface runs from the copy, so nothing was asked.
    NoneRan,
    /// It gave way and was sent SIGTERM where it still ran.
    GaveWay,
    /// It keeps running: a pending join keeps it, or it gave no answer that it would end.
    Kept,
    /// The copy is no longer the one judged, so nothing more was asked.
    Changed,
}

/// Asks the `interfaces` that run from `tree` to end: through the interface's own slot (`ask`,
/// given the tree's own interface file), then with SIGTERM to each that still runs, only once it
/// gave way, so an interface a pending join keeps is never signalled. Nothing is asked once
/// `is_same_copy` no longer holds.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn close_interface(
    tree: &Tree,
    interfaces: &[Main],
    ask: &mut dyn FnMut(&Path) -> Asked,
    is_same_copy: &mut dyn FnMut() -> bool,
) -> std::io::Result<InterfaceClose> {
    let Some(program) = tree.interface.as_deref().filter(|_| !interfaces.is_empty()) else {
        return Ok(InterfaceClose::NoneRan);
    };
    if !is_same_copy() {
        return Ok(InterfaceClose::Changed);
    }
    if ask(program) == Asked::Kept {
        return Ok(InterfaceClose::Kept);
    }
    Ok(if close_mains(interfaces, is_same_copy)? {
        InterfaceClose::GaveWay
    } else {
        InterfaceClose::Changed
    })
}

/// Asks each main to end with SIGTERM, which the RDX app takes as its Quit: whether all were
/// asked. Before each, `is_same_copy` must still hold, or none more is asked; and each id is
/// read again, since an app that ended since may have left it to
/// another program, which is never signalled, nor is an id that cannot be read.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn close_mains(mains: &[Main], is_same_copy: &mut dyn FnMut() -> bool) -> std::io::Result<bool> {
    for main in mains {
        if !is_same_copy() {
            return Ok(false);
        }
        let Ok(pid) = libc::pid_t::try_from(main.pid) else {
            continue;
        };
        let runs_the_viewer =
            matches!(image_path(main.pid), Ok(Some(exe)) if same_file(&exe, &main.exe));
        if pid <= 0 || !runs_the_viewer {
            continue;
        }
        if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error);
            }
        }
    }
    Ok(true)
}

fn plain_command(program: &Path) -> std::process::Command {
    #[cfg(target_os = "windows")]
    {
        rdx_windows_lifetime::windowless_command(program)
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::process::Command::new(program)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn main_at(pid: u32, exe: &str) -> Main {
        Main {
            pid,
            exe: PathBuf::from(exe),
            role: Role::App,
        }
    }

    fn interface_at(pid: u32, exe: &str) -> Main {
        Main {
            role: Role::Interface,
            ..main_at(pid, exe)
        }
    }

    /// On Windows a quit reaches whichever app or interface holds the channel's single
    /// instance, so none is sent while anything runs from the pin's own copy, which may be that
    /// one; else each older program's own file is started once, the interfaces first, and an
    /// older copy that only helpers or nothing runs from gets none.
    #[test]
    fn a_quit_is_never_sent_while_the_pins_own_copy_runs() {
        let old = TreeUse::Running(vec![
            main_at(7, "/viewers/old/rdx-viewer.exe"),
            main_at(8, "/viewers/old/rdx-viewer.exe"),
            interface_at(10, "/viewers/old/rdx-interface.exe"),
        ]);
        let older = TreeUse::Running(vec![main_at(9, "/viewers/older/rdx-viewer.exe")]);
        let both = [old.clone(), older, TreeUse::Idle, TreeUse::HelpersOnly];
        let expected = vec![
            Quits {
                interface: Some(PathBuf::from("/viewers/old/rdx-interface.exe")),
                apps: vec![PathBuf::from("/viewers/old/rdx-viewer.exe")],
            },
            Quits {
                interface: None,
                apps: vec![PathBuf::from("/viewers/older/rdx-viewer.exe")],
            },
        ];
        assert_eq!(quit_targets(&both, None), expected);
        assert_eq!(quit_targets(&both, Some(&TreeUse::Idle)), expected);
        let pin_interface =
            TreeUse::Running(vec![interface_at(11, "/viewers/pin/rdx-interface.exe")]);
        for pin in [old.clone(), TreeUse::HelpersOnly, pin_interface] {
            assert_eq!(quit_targets(&both, Some(&pin)), Vec::new(), "{pin:?}");
        }
        let idle = [TreeUse::Idle, TreeUse::HelpersOnly];
        assert_eq!(quit_targets(&idle, None), Vec::new());
    }

    /// On Windows each older copy's interface is asked first, and a copy whose interface keeps
    /// running (a pending join keeps it) gets no `--rdx-quit` for its app either, since it stays
    /// anyway. That the window closes is said once one gave way, and that a session may end
    /// only before an app is asked to quit; each once.
    #[test]
    fn an_app_is_asked_to_quit_only_where_its_copys_interface_gave_way() {
        let quits = |interface: Option<&str>, apps: &[&str]| Quits {
            interface: interface.map(PathBuf::from),
            apps: apps.iter().map(PathBuf::from).collect(),
        };
        let kept = quits(Some("/a/rdx-interface.exe"), &["/a/rdx-app-windows.exe"]);
        let gave_way = quits(Some("/b/rdx-interface.exe"), &["/b/rdx-app-windows.exe"]);
        let alone = quits(Some("/d/rdx-interface.exe"), &[]);
        let no_interface = quits(None, &["/c/rdx-app-windows.exe"]);
        let sent = |targets: &[Quits]| {
            let events = std::cell::RefCell::new(Vec::new());
            send_quits(
                targets,
                &mut |interface| {
                    events
                        .borrow_mut()
                        .push(format!("ask {}", interface.display()));
                    if interface.starts_with("/a") {
                        Asked::Kept
                    } else {
                        Asked::GaveWay
                    }
                },
                &mut |app| {
                    events.borrow_mut().push(format!("quit {}", app.display()));
                    Ok(())
                },
                &mut |said| {
                    events.borrow_mut().push(format!("announce {said:?}"));
                    Ok(())
                },
            )
            .ok()
            .unwrap();
            events.into_inner()
        };
        assert_eq!(
            sent(&[kept, gave_way, no_interface]),
            [
                "ask /a/rdx-interface.exe",
                "ask /b/rdx-interface.exe",
                "announce Window",
                "announce Apps",
                "quit /b/rdx-app-windows.exe",
                "quit /c/rdx-app-windows.exe",
            ]
        );
        let kept = quits(Some("/a/rdx-interface.exe"), &["/a/rdx-app-windows.exe"]);
        let also_alone = quits(Some("/e/rdx-interface.exe"), &[]);
        assert_eq!(
            sent(&[kept, alone, also_alone]),
            [
                "ask /a/rdx-interface.exe",
                "ask /d/rdx-interface.exe",
                "announce Window",
                "ask /e/rdx-interface.exe",
            ]
        );
    }

    /// A process that runs the app's executable is its main unless it says it is a helper: the
    /// app's clipboard worker is not asked to end on its own, and one whose command line could
    /// not be read is counted, so that an app is never overlooked.
    #[test]
    fn an_unread_command_line_counts_as_a_main_and_a_helper_does_not() {
        let args = |words: &[&str]| {
            words
                .iter()
                .map(|word| (*word).to_owned())
                .collect::<Vec<_>>()
        };
        assert!(counts_as_main(None));
        assert!(counts_as_main(Some(&args(&["RDX Development"]))));
        assert!(counts_as_main(Some(&args(&[
            "RDX Development",
            "--rdx-public",
            "x",
            "y"
        ]))));
        let helper = args(&["RDX Development", "clipboard-worker"]);
        assert!(!counts_as_main(Some(&helper)), "{helper:?}");
    }

    /// What a stand-in runs: this test program, waiting until its standard input closes.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    #[ignore = "started by the tests below as a process that runs from a viewer tree"]
    fn a_stand_in_that_waits() {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            let mut ready = std::io::stderr();
            std::io::Write::write_all(&mut ready, &[0]).unwrap();
            std::io::Write::flush(&mut ready).unwrap();
        }
        let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut Vec::new());
    }

    /// A copy of this test program at `exe`, running `a_stand_in_that_waits`. The copy sits
    /// beside this program, which runs, so no temporary folder needs to allow running programs.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    struct StandIn {
        child: std::process::Child,
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    impl StandIn {
        fn stage(exe: &Path) {
            std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
            std::fs::copy(std::env::current_exe().unwrap(), exe).unwrap();
        }

        fn start(exe: &Path) -> StandIn {
            StandIn::stage(exe);
            StandIn::run(exe)
        }

        /// Runs the copy already at `exe`.
        fn run(exe: &Path) -> StandIn {
            let child = std::process::Command::new(exe)
                .args([
                    "--exact",
                    "update::clients::tests::a_stand_in_that_waits",
                    "--ignored",
                    "--quiet",
                ])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            StandIn { child }
        }

        fn pid(&self) -> u32 {
            self.child.id()
        }

        fn has_ended(&mut self, within: Duration) -> bool {
            let deadline = std::time::Instant::now() + within;
            while std::time::Instant::now() < deadline {
                if self.child.try_wait().unwrap().is_some() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            false
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    impl Drop for StandIn {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// The app main a stand-in is taken for, said to run `exe`.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn main_of(stand_in: &StandIn, exe: &Path) -> Main {
        Main {
            pid: stand_in.pid(),
            exe: exe.to_owned(),
            role: Role::App,
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn scratch_beside_this_program(label: &str) -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        exe.parent()
            .unwrap()
            .join(format!("rdx-{label}-{}", rdx_control::nonce().unwrap()))
    }

    /// The installed `rdx`'s clean is shown as it is said, not once it has ended: the line that
    /// a session ends comes before the session does. The stand-in says one line on standard
    /// error, waits until that line has reached this command's output, then says another and
    /// ends.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn the_installed_rdx_clean_is_shown_as_it_runs() {
        use std::os::unix::fs::PermissionsExt;
        struct Seen {
            text: Vec<u8>,
            marker: PathBuf,
        }
        impl Write for Seen {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.text.extend_from_slice(bytes);
                if String::from_utf8_lossy(&self.text).contains("first") {
                    std::fs::write(&self.marker, b"seen")?;
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let root = scratch_beside_this_program("clean-streams");
        std::fs::create_dir_all(&root).unwrap();
        let marker = root.join("seen");
        let program = root.join("rdx");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\n[ \"$*\" = 'update --clean-viewers' ] || exit 1\necho first >&2\ni=0\nwhile [ ! -f '{}' ]; do\n  i=$((i + 1))\n  [ $i -gt 100 ] && exit 1\n  sleep 0.05\ndone\necho second\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut seen = Seen {
            text: Vec::new(),
            marker,
        };
        let result = clean_in(&program, &mut seen);
        let _ = std::fs::remove_dir_all(&root);
        result.unwrap();
        assert_eq!(String::from_utf8(seen.text).unwrap(), "first\nsecond\n");
    }

    /// The installed `rdx`'s clean is said to have failed, after what it said, when it ends in
    /// failure, and also when it cannot be started at all.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_clean_that_fails_or_cannot_start_is_said_to_have_failed() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch_beside_this_program("clean-fails");
        std::fs::create_dir_all(&root).unwrap();
        let program = root.join("rdx");
        std::fs::write(&program, "#!/bin/sh\necho partial\nexit 3\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut failed = Vec::new();
        let failed_result = clean_in(&program, &mut failed);
        let mut missing = Vec::new();
        let missing_result = clean_in(&root.join("missing"), &mut missing);
        let _ = std::fs::remove_dir_all(&root);
        failed_result.unwrap();
        missing_result.unwrap();
        assert_eq!(
            String::from_utf8(failed).unwrap(),
            format!("partial\n{}\n", words::CLEAN_FAILED)
        );
        assert_eq!(
            String::from_utf8(missing).unwrap(),
            format!("{}\n", words::CLEAN_FAILED)
        );
    }

    /// A clean that has not ended within its limit is ended, and has no status to call a
    /// success.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_clean_that_outlasts_its_limit_is_ended() {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exec sleep 30"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let (sender, said) = std::sync::mpsc::channel();
        forward(child.stdout.take().unwrap(), sender);
        let status = relay(
            &mut child,
            &said,
            &mut Vec::new(),
            Duration::from_millis(300),
        );
        let has_ended = child.try_wait().unwrap().is_some();
        if !has_ended {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert_eq!(status.unwrap(), None);
        assert!(has_ended, "a clean past its limit was left running");
    }

    /// A viewer tree is occupied by the viewer that runs from it, and not by a program in a
    /// sibling folder whose name begins with the tree's own.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_process_inside_a_viewer_tree_occupies_that_tree_only() {
        let root = scratch_beside_this_program("viewer-occupy");
        let viewer = Tree::at(root.join("viewer.app"));
        let sibling = Tree::at(root.join("viewer.app-old"));
        let beside = StandIn::start(&sibling.main);
        let alone = images().map(|images| classify(&viewer, &images));
        let running = StandIn::start(&viewer.main);
        let viewer_pid = running.pid();
        let uses = images().map(|images| classify(&viewer, &images));
        let occupied = path_occupied(&viewer.path);
        drop(running);
        drop(beside);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(alone.unwrap(), TreeUse::Idle);
        let TreeUse::Running(mains) = uses.unwrap() else {
            panic!("the viewer tree is not running");
        };
        assert_eq!(
            mains.iter().map(|main| main.pid).collect::<Vec<_>>(),
            vec![viewer_pid]
        );
        assert!(
            occupied.unwrap(),
            "a running viewer did not occupy its tree"
        );
    }

    /// A repair's look for a running app passes over the app that asked, which runs from the
    /// tree, and over nothing else: another program of the tree still occupies it.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn only_the_app_that_asked_for_a_repair_is_passed_over_in_its_tree() {
        let root = scratch_beside_this_program("repair-occupy");
        let app = Tree::at(root.join("viewer.app"));
        let asking = StandIn::start(&app.main);
        let spared = Some(asking.pid());
        let asking_alone = path_occupied_except(&app.path, spared);
        let other = StandIn::run(&app.main);
        let beside_another = path_occupied_except(&app.path, spared);
        drop(other);
        drop(asking);
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            !asking_alone.unwrap(),
            "the app that asked occupied its own tree"
        );
        assert!(
            beside_another.unwrap(),
            "another program of the tree was passed over"
        );
    }

    /// The RDX app's tree runs one program, `rdx-app-linux`, the name scripts/package_linux_app.py
    /// stages: an older app running it is the tree's main, asked to quit, and never a helper
    /// left to run while its tree is removed.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_running_linux_app_is_its_trees_main() {
        let root = scratch_beside_this_program("app-occupy");
        let app = Tree::at(root.join("rdx-app-development-linux"));
        let running = StandIn::start(&app.path.join("rdx-app-linux"));
        let app_pid = running.pid();
        let uses = images().map(|images| classify(&app, &images));
        drop(running);
        let _ = std::fs::remove_dir_all(&root);
        let TreeUse::Running(mains) = uses.unwrap() else {
            panic!("the running app is not its tree's main");
        };
        assert_eq!(
            mains.iter().map(|main| main.pid).collect::<Vec<_>>(),
            vec![app_pid]
        );
    }

    /// A main is signalled only while its id still runs the viewer it was seen running: an id
    /// that another program took since is left alone.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_main_is_signalled_only_while_its_id_still_runs_the_viewer() {
        let root = scratch_beside_this_program("viewer-close");
        let viewer_exe = Tree::at(root.join("viewer.app")).main;
        let mut other = StandIn::start(&root.join("other").join("program"));
        let mut viewer = StandIn::start(&viewer_exe);
        let reused = close_mains(&[main_of(&other, &viewer_exe)], &mut || true);
        let closed = close_mains(&[main_of(&viewer, &viewer_exe)], &mut || true);
        // Asked in this order, the other program would have ended by the time the viewer has.
        let viewer_ended = viewer.has_ended(Duration::from_secs(10));
        let other_ended = other.has_ended(Duration::from_millis(500));
        drop(other);
        drop(viewer);
        let _ = std::fs::remove_dir_all(&root);
        assert!(reused.unwrap());
        assert!(closed.unwrap());
        assert!(
            !other_ended,
            "a process that is not the viewer was signalled"
        );
        assert!(viewer_ended, "the viewer was not asked to end");
    }

    /// A join that installs the pin while an older copy is being cleared puts a new directory
    /// at the same path, and the viewer it starts runs the same file name there: it is never
    /// asked to end, and nothing is said of closing.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_viewer_installed_in_place_meanwhile_is_never_asked_to_end() {
        let root = scratch_beside_this_program("viewer-swap");
        let tree = Tree::at(root.join("viewer.app"));
        std::fs::create_dir_all(tree.main.parent().unwrap()).unwrap();
        let copy = StaleCopy {
            identity: crate::component::CopyIdentity::of(&tree.path).unwrap(),
            path: tree.path.clone(),
        };
        std::fs::rename(&tree.path, root.join("viewer.app-earlier")).unwrap();
        let mut current = StandIn::start(&tree.main);
        let mut said = Vec::new();
        let room = make_room(
            &copy,
            &tree,
            Client::App,
            &mut never_asked,
            CLOSE_WAIT,
            &mut said,
        );
        let current_ended = current.has_ended(Duration::from_millis(500));
        drop(current);
        let _ = std::fs::remove_dir_all(&root);
        assert!(matches!(room, Ok(Room::Changed)), "{:?}", room.ok());
        assert!(
            !current_ended,
            "the viewer installed meanwhile was asked to end"
        );
        assert_eq!(String::from_utf8(said).unwrap(), "");
    }

    /// A join that installs the pin once the older viewer has ended puts a new directory at the
    /// same path, and its viewer runs from there: the clean never says an older viewer is still
    /// running, never asks the new viewer to end and leaves the new copy in place. Whether the
    /// wait sees the path clear before or after the swap depends on timing, and either answer is
    /// right: the removal that follows judges the copy again under the install lock.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_viewer_installed_where_the_older_one_ended_is_not_an_older_viewer_still_running() {
        let root = scratch_beside_this_program("viewer-replaced");
        let tree = Tree::at(root.join("viewer.app"));
        let mut older = StandIn::start(&tree.main);
        let copy = StaleCopy {
            identity: crate::component::CopyIdentity::of(&tree.path).unwrap(),
            path: tree.path.clone(),
        };
        let next = Tree::at(root.join("viewer.app-next"));
        std::fs::create_dir_all(next.main.parent().unwrap()).unwrap();
        std::fs::copy(std::env::current_exe().unwrap(), &next.main).unwrap();
        let main = tree.main.clone();
        let path = tree.path.clone();
        let earlier = root.join("viewer.app-earlier");
        let join = std::thread::spawn(move || {
            older.child.wait().unwrap();
            std::fs::rename(&path, &earlier).unwrap();
            std::fs::rename(&next.path, &path).unwrap();
            StandIn::run(&main)
        });
        let mut said = Vec::new();
        let room = make_room(
            &copy,
            &tree,
            Client::App,
            &mut never_asked,
            CLOSE_WAIT,
            &mut said,
        );
        let mut replacement = join.join().unwrap();
        let replacement_ended = replacement.has_ended(Duration::from_millis(300));
        let new_copy_kept = tree.main.is_file();
        drop(replacement);
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            matches!(room, Ok(Room::Clear | Room::Changed)),
            "{:?}",
            room.ok()
        );
        assert!(
            !replacement_ended,
            "the viewer installed meanwhile was asked to end"
        );
        assert!(new_copy_kept, "the viewer installed meanwhile was removed");
        assert!(
            !String::from_utf8(said)
                .unwrap()
                .contains(&words::still_running(Client::App)),
            "an older viewer was said to be still running"
        );
    }

    /// An ask a test does not expect.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn never_asked(program: &Path) -> Asked {
        panic!("{} was asked to quit", program.display())
    }

    /// Reaps `stand_in` as soon as it ends, so that it is never seen running as a zombie, and
    /// says whether it ended within `within`.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn reaper(mut stand_in: StandIn, within: Duration) -> std::thread::JoinHandle<bool> {
        std::thread::spawn(move || stand_in.has_ended(within))
    }

    /// An older copy's interface is asked to quit first, through its own file. One that keeps
    /// running (a pending join keeps it) is never signalled, and neither is the app beside it,
    /// since the copy stays anyway: nothing is said of closing, and the copy is said to be
    /// still running at once, without waiting for programs nothing asked to end. One that gave
    /// way is sent SIGTERM, and so is the app; each is said to be closing only where it ran.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn an_older_copy_is_closed_only_where_its_interface_gave_way() {
        for (answer, with_app) in [
            (Some(Asked::Kept), true),
            (Some(Asked::GaveWay), true),
            (Some(Asked::GaveWay), false),
            (None, true),
        ] {
            let label = format!("interface: {answer:?}, app running: {with_app}");
            let root = scratch_beside_this_program("interface-close");
            let tree = Tree::at(root.join("viewer.app"));
            let program = tree.interface.clone().unwrap();
            let gave_way = answer != Some(Asked::Kept);
            // Each stand-in is ended once this has passed: a copy that is waited for is then
            // seen clear well before the wait below ends.
            let within = if gave_way {
                Duration::from_secs(10)
            } else {
                Duration::from_secs(1)
            };
            if with_app {
                StandIn::stage(&tree.main);
            }
            if answer.is_some() {
                StandIn::stage(&program);
            }
            let app = with_app.then(|| reaper(StandIn::run(&tree.main), within));
            let window = answer.map(|_| reaper(StandIn::run(&program), within));
            let copy = StaleCopy {
                identity: crate::component::CopyIdentity::of(&tree.path).unwrap(),
                path: tree.path.clone(),
            };
            let mut asked = Vec::new();
            let mut said = Vec::new();
            let room = make_room(
                &copy,
                &tree,
                Client::App,
                &mut |path| {
                    asked.push(path.to_owned());
                    answer.unwrap_or_else(|| panic!("{} was asked to quit", path.display()))
                },
                Duration::from_secs(10),
                &mut said,
            );
            let app_ended = app.map(|app| app.join().unwrap());
            let window_ended = window.map(|window| window.join().unwrap());
            let _ = std::fs::remove_dir_all(&root);
            let expected_room = if gave_way {
                Room::Clear
            } else {
                Room::StillRunning
            };
            assert_eq!(room.ok(), Some(expected_room), "{label}");
            let expected_asked = answer.map(|_| program).into_iter().collect::<Vec<_>>();
            assert_eq!(asked, expected_asked, "{label}");
            assert_eq!(
                window_ended,
                answer.map(|_| gave_way),
                "{label}: the interface"
            );
            assert_eq!(app_ended, with_app.then_some(gave_way), "{label}: the app");
            let mut closing = String::new();
            if answer == Some(Asked::GaveWay) {
                closing += &format!("{}\n", words::closing_window(Client::App));
            }
            if gave_way && with_app {
                closing += &format!("{}\n", words::closing(Client::App));
            }
            assert_eq!(String::from_utf8(said).unwrap(), closing, "{label}");
        }
    }

    /// Once the copy is no longer the one judged, no further main is asked to end, though its
    /// id still runs the file that was seen.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_main_is_not_asked_to_end_once_its_copy_has_changed() {
        let root = scratch_beside_this_program("viewer-changed");
        let viewer_exe = Tree::at(root.join("viewer.app")).main;
        let mut viewer = StandIn::start(&viewer_exe);
        let asked = close_mains(&[main_of(&viewer, &viewer_exe)], &mut || false);
        let viewer_ended = viewer.has_ended(Duration::from_millis(500));
        drop(viewer);
        let _ = std::fs::remove_dir_all(&root);
        assert!(!asked.unwrap(), "a changed copy was said to be asked");
        assert!(!viewer_ended, "a main of a changed copy was asked to end");
    }
}
