//! Puts a downloaded `rdx` in place of the running one, in the folder the running one is in.
//!
//! One update of a folder runs at a time: it holds `.rdx-update.lock` there from before the
//! download until the new program is in place, and another process (or thread) that finds it
//! held installs nothing. Holding it, the update first asks the program at the running one's
//! path for its version: where that is no longer this build, another update already put a new
//! one there, and this one stops, since keeping the program it finds as the fallback would
//! put that new build in the place of the only copy of the running one.
//!
//! The archive and the program taken out of it are written beside the running program under
//! names of this process's own (`.rdx-update-<pid>.download`, `rdx.update-<pid>`), so the last
//! step is a rename within one folder; both are removed however the update ends, except when
//! the process itself is killed. The program is taken out of the very file the download was
//! written and checked through, never out of whatever its path names later. Before anything
//! is replaced the new program must pass its checks: on macOS a valid signature, by the running
//! program's publisher where it has one, and on every platform an answer to `--version` that
//! names the build the manifest names. The running program is kept out of sight in the
//! folder `.rdx-fallback` beside it (hidden on Windows too), for the move of a running host
//! (`handover`) to stop that host with and to start again where the new one does not start.
//! Nothing asks a person to run it. An update before this one kept it beside the program as
//! `rdx.previous` (`rdx.previous.exe`); the move stops a host with such a copy too, and
//! removes it once nothing needs it (`legacy_kept`).
//!
//! Once the process is about to end (`stop`), an update goes no further than its next step:
//! a program it is asking for its version is ended, and its files are removed as it returns.
use super::{
    archive::{self, Format},
    fetch,
    manifest::Artifact,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Read, Seek, Write},
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, PoisonError,
    },
    time::{Duration, Instant},
};

/// How long a program has to answer `--version`.
const ANSWER_DEADLINE: Duration = Duration::from_secs(15);
/// The most of that answer that is read.
const MAX_ANSWER_BYTES: u64 = 4096;
/// The lock one update of a folder holds, beside the program it replaces. It is left in place
/// when the update ends: removing it could let two updates each hold a lock of their own.
pub(super) const LOCK_NAME: &str = ".rdx-update.lock";
/// The lock of whole-app updates, in the channel's own folder: a file beside a bundled program
/// would be an unsealed file inside a macOS `.app` bundle.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub(super) const APP_LOCK_NAME: &str = "app-update.lock";

/// Set once the process is about to end (the interface is leaving): no update starts to
/// replace the program from then on, and a download stops (`fetch`).
static STOPPING: AtomicBool = AtomicBool::new(false);
/// Held while the program is being replaced, so that an end waits for that to finish.
static REPLACING: Mutex<()> = Mutex::new(());

/// The process is about to end: an update that is replacing the program finishes first, and
/// none starts to replace it afterwards. Windows renames the running program aside before the
/// new one takes its name, so an end between the two would leave no program there.
pub fn stop() {
    STOPPING.store(true, Ordering::SeqCst);
    drop(REPLACING.lock().unwrap_or_else(PoisonError::into_inner));
}

/// Runs `step`, which replaces the running program, holding the lock `stop` waits for, so a
/// process that is about to end lets it finish and none starts once it is ending.
#[cfg(all(
    feature = "in-app",
    any(target_os = "macos", target_os = "windows", target_os = "linux")
))]
pub(super) fn while_replacing<T>(step: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let _replacing = REPLACING.lock().unwrap_or_else(PoisonError::into_inner);
    if is_stopping() {
        return Err(CLOSING.into());
    }
    step()
}

/// Whether the process is about to end.
pub fn is_stopping() -> bool {
    STOPPING.load(Ordering::SeqCst)
}

/// What an update that stopped because the process is about to end says.
pub const CLOSING: &str = "rdx is closing, so the update stopped. Nothing was installed.";

/// Ends the update here when the process is about to end. The files staged so far are
/// removed as it returns.
pub(super) fn unless_stopping() -> Result<(), String> {
    if is_stopping() {
        return Err(CLOSING.into());
    }
    Ok(())
}

/// `replace`, unless the process is about to end.
fn replace_unless_stopping(program: &Path, candidate: &Path) -> Result<Replaced, String> {
    let _replacing = REPLACING.lock().unwrap_or_else(PoisonError::into_inner);
    if is_stopping() {
        return Err(
            "rdx is closing, so the new rdx was not put in place. Nothing was installed.".into(),
        );
    }
    replace(program, candidate)
}

/// What one update puts in place, and the version lines it is checked against.
pub struct Order<'a> {
    pub artifact: &'a Artifact,
    pub format: Format,
    /// The program's name in the archive.
    pub binary: &'a str,
    /// The build the manifest names, which the new program must answer `--version` with.
    pub published: &'a str,
    /// This build, which the program at the running one's path must still answer with.
    pub current: &'a str,
}

/// Where the new program went, and where the one it replaced is kept.
pub struct Installed {
    pub program: PathBuf,
    pub previous: PathBuf,
}

/// Downloads `order`'s archive, takes its program out of it, checks that it answers as the
/// published build and puts it in place of the running program.
pub fn install(order: &Order, output: &mut impl Write) -> Result<Installed, String> {
    unless_stopping()?;
    let program = running_program()?;
    let _lock = Lock::take(&program)?;
    still_this_build(&program, order.current)?;
    let stage = Stage::beside(&program)?;
    let mut download = stage.create(&stage.download, false)?;
    fetch::artifact(order.artifact, &mut download)?;
    download
        .rewind()
        .map_err(|error| unsaved(&stage.download, error))?;
    unless_stopping()?;
    let mut candidate = stage.create(&stage.candidate, true)?;
    archive::extract(
        order.format,
        BufReader::new(&mut download),
        order.binary,
        &mut candidate,
    )?;
    drop(download);
    unless_stopping()?;
    candidate
        .sync_all()
        .map_err(|error| unsaved(&stage.candidate, error))?;
    drop(candidate);
    unless_stopping()?;
    signature::check(&program, &stage.candidate, output)?;
    unless_stopping()?;
    answers(&stage.candidate, order.published)?;
    let replaced = replace_unless_stopping(&program, &stage.candidate)?;
    if let Some(warning) = replaced.warning {
        writeln!(output, "{warning}").map_err(|_| crate::OUTPUT_ERROR.to_owned())?;
    }
    Ok(Installed {
        program,
        previous: replaced.previous,
    })
}

/// The running program, links resolved. Windows writes a resolved path in its `\\?\` form,
/// which a person does not read as the folder they know; a drive path is given plainly.
pub(super) fn running_program() -> Result<PathBuf, String> {
    let resolved = std::env::current_exe()
        .map(still_named)
        .and_then(fs::canonicalize)
        .map_err(|error| {
            format!("Could not find the running rdx ({error}). Nothing was installed.")
        })?;
    let plain = resolved
        .to_str()
        .and_then(|text| text.strip_prefix(r"\\?\"));
    Ok(match plain {
        Some(text) if text.as_bytes().get(1) == Some(&b':') => PathBuf::from(text),
        _ => resolved,
    })
}

/// Linux names the file a running program was started from, once another update replaced
/// it, "/…/rdx (deleted)"; that is not a path, and the program now at the name is what
/// `still_this_build` has to ask.
#[cfg(target_os = "linux")]
fn still_named(exe: PathBuf) -> PathBuf {
    match exe
        .to_str()
        .and_then(|text| text.strip_suffix(" (deleted)"))
    {
        Some(named) => PathBuf::from(named),
        None => exe,
    }
}

#[cfg(not(target_os = "linux"))]
fn still_named(exe: PathBuf) -> PathBuf {
    exe
}

fn unsaved(path: &Path, error: io::Error) -> String {
    format!(
        "Could not write {} ({error}). Nothing was installed.",
        path.display()
    )
}

/// The folder beside the program where an update keeps the program it replaced.
pub(super) const KEPT_FOLDER: &str = ".rdx-fallback";

/// Verifies that an existing private folder is owned by this account and grants no access to
/// group or others.
#[cfg(unix)]
pub(super) fn verify_private_folder(metadata: &fs::Metadata) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions.
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the private folder is owned by another account",
        ));
    }
    if metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the private folder is accessible to other accounts",
        ));
    }
    Ok(())
}

/// The channel's own folder (parent of the installed LAN store), where whole-app and remote
/// update locks and bundled fallback copies live — never inside a sealed `.app` bundle.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub(super) fn channel_folder() -> io::Result<PathBuf> {
    let lan = rdx_control::installed_lan_root()?;
    lan.parent()
        .map(Path::to_owned)
        .ok_or_else(|| io::Error::other("the channel folder has no parent"))
}

/// Ensures the channel's own folder exists with strict private permissions (`0o700` owned by
/// this account on Unix, or the store's private NTFS DACL on Windows), refusing symlinks or
/// non-private directories so update locks never poison the LAN store or Web Connect state.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub(super) fn ensure_channel_folder() -> io::Result<PathBuf> {
    let channel = channel_folder()?;
    ensure_private_channel_folder(&channel)?;
    Ok(channel)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn ensure_private_channel_folder(channel: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    match fs::symlink_metadata(channel) {
        Ok(metadata) if metadata.is_dir() => return verify_private_folder(&metadata),
        Ok(_) => return Err(io::Error::other("the channel folder is not a folder")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(channel)?;
    let metadata = fs::symlink_metadata(channel)?;
    if !metadata.is_dir() {
        return Err(io::Error::other("the channel folder is not a folder"));
    }
    verify_private_folder(&metadata)
}

#[cfg(target_os = "windows")]
fn ensure_private_channel_folder(channel: &Path) -> io::Result<()> {
    match fs::symlink_metadata(channel) {
        Ok(metadata) if metadata.is_dir() => return Ok(()),
        Ok(_) => return Err(io::Error::other("the channel folder is not a folder")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    rdx_session::lan::make_installed_store().map_err(io::Error::other)
}

/// The kept folder beside `program`, made private to this account where it is not there yet.
/// One that is a link, no folder, owned by another account, or accessible to others is refused.
fn kept_folder(program: &Path) -> io::Result<PathBuf> {
    let kept = folder(program).map_err(io::Error::other)?.join(KEPT_FOLDER);
    match fs::symlink_metadata(&kept) {
        Ok(metadata) if metadata.is_dir() => {
            #[cfg(unix)]
            verify_private_folder(&metadata)?;
            return Ok(kept);
        }
        Ok(_) => return Err(io::Error::other("the kept folder is not a folder")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    make_private_folder(&kept)?;
    Ok(kept)
}

#[cfg(unix)]
fn make_private_folder(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(path)
}

/// On Windows the folder takes the program folder's access list, and is hidden.
#[cfg(windows)]
fn make_private_folder(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN};
    fs::create_dir(path)?;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // A folder that could not be hidden still keeps the program: hiding is only for the eye.
    let _ = unsafe { SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_HIDDEN) };
    Ok(())
}

/// The name a kept program takes in the kept folder: the program's own, or with `-<n>` before
/// `.exe` for a numbered place.
fn kept_name(program: &Path, number: Option<u32>) -> String {
    let name = program.file_name().unwrap_or_default().to_string_lossy();
    match (number, name.strip_suffix(".exe")) {
        (None, _) => name.into_owned(),
        (Some(n), Some(stem)) => format!("{stem}-{n}.exe"),
        (Some(n), None) => format!("{name}-{n}"),
    }
}

/// How many numbered places a kept program may take when the plain one is in use.
const NUMBERED_KEPT: u32 = 9;

/// Every program an update kept for `program` that is there now, the one the last update
/// kept first: those in the kept folder, then those an update before it kept beside the
/// program. The move of a running host stops it with each in turn.
pub(super) fn kept_programs(program: &Path) -> Vec<PathBuf> {
    let kept = kept_place(program);
    std::iter::once(None)
        .chain((1..=NUMBERED_KEPT).map(Some))
        .filter_map(|number| Some(kept.as_ref()?.join(kept_name(program, number))))
        .chain(legacy_kept(program))
        .filter(|path| fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file()))
        .collect()
}

/// The kept folder of `program`: beside it, or for the rdx bundled with the app, which an
/// update replaces with the whole app, the channel's own folder (`app_swap`). None where
/// there is no such place, which is never taken as a folder relative to this process.
fn kept_place(program: &Path) -> Option<PathBuf> {
    #[cfg(all(
        feature = "in-app",
        any(target_os = "macos", target_os = "windows", target_os = "linux")
    ))]
    {
        let _ = program;
        super::app_swap::kept_folder().ok()
    }
    #[cfg(not(all(
        feature = "in-app",
        any(target_os = "macos", target_os = "windows", target_os = "linux")
    )))]
    program
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .map(|folder| folder.join(KEPT_FOLDER))
}

/// Where an update before this one kept the program it replaced: `rdx.previous` beside it,
/// and on Windows also `rdx.previous-<n>.exe`.
pub(super) fn legacy_kept(program: &Path) -> Vec<PathBuf> {
    let numbered = (1..=NUMBERED_KEPT)
        .filter(|_| cfg!(windows))
        .map(|n| sibling(program, &format!(".previous-{n}")));
    std::iter::once(sibling(program, ".previous"))
        .chain(numbered)
        .collect()
}

/// Removes the copies an update before this one kept beside `program`, once nothing needs
/// them. One that cannot be removed (it runs still) is left for a later update.
pub(super) fn remove_legacy_kept(program: &Path) {
    for path in legacy_kept(program) {
        let _ = fs::remove_file(path);
    }
}

/// `program`'s sibling with `middle` after its name and before `.exe`, if it has that.
fn sibling(program: &Path, middle: &str) -> PathBuf {
    let name = program.file_name().unwrap_or_default().to_string_lossy();
    let named = match name.strip_suffix(".exe") {
        Some(stem) => format!("{stem}{middle}.exe"),
        None => format!("{name}{middle}"),
    };
    program.with_file_name(named)
}

/// The folder `program` is in, where every file of an update goes.
fn folder(program: &Path) -> Result<&Path, String> {
    program.parent().ok_or_else(|| {
        format!(
            "{} is not in a folder. Nothing was installed.",
            program.display()
        )
    })
}

/// The files of one update beside the running program, removed when it ends.
struct Stage {
    download: PathBuf,
    candidate: PathBuf,
}

impl Stage {
    fn beside(program: &Path) -> Result<Self, String> {
        let id = std::process::id();
        Ok(Self {
            download: folder(program)?.join(format!(".rdx-update-{id}.download")),
            candidate: sibling(program, &format!(".update-{id}")),
        })
    }

    /// A new file at `path`, open to read and write, that only this account can read, or that
    /// everyone can run.
    fn create(&self, path: &Path, is_program: bool) -> Result<File, String> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mode = if is_program { 0o755 } else { 0o600 };
            let file = options
                .mode(mode)
                .open(path)
                .map_err(|error| unsaved(path, error))?;
            // The mode asked for at creation passes through the umask; the program's must not.
            // Set on the file this update opened, never on whatever its name names by then.
            file.set_permissions(fs::Permissions::from_mode(mode))
                .map_err(|error| unsaved(path, error))?;
            Ok(file)
        }
        #[cfg(not(unix))]
        {
            let _ = is_program;
            options.open(path).map_err(|error| unsaved(path, error))
        }
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        // Only this update's own files; one already renamed into place is gone by now, and
        // a file that cannot be removed is left for the next update's names not to meet.
        for path in [&self.download, &self.candidate] {
            let _ = fs::remove_file(path);
        }
    }
}

/// The lock of one folder's updates, held for as long as this value lives and let go by the
/// system when the process ends, however it ends.
pub(super) struct Lock {
    _file: File,
}

/// Why a lock was not taken, and what to say about it.
#[derive(Debug)]
pub(super) struct Refused {
    /// Another process, or another update of this one, holds it.
    pub(super) is_busy: bool,
    pub(super) said: String,
}

impl Lock {
    fn take(program: &Path) -> Result<Self, String> {
        Self::take_named(program, LOCK_NAME).map_err(|refused| refused.said)
    }

    /// The lock `name` in `program`'s folder, taken as the update's own is.
    pub(super) fn take_named(program: &Path, name: &str) -> Result<Self, Refused> {
        let path = folder(program)
            .map_err(|said| Refused {
                is_busy: false,
                said,
            })?
            .join(name);
        Self::take_path(path)
    }

    /// The lock at `path`, taken as the update's own is.
    #[cfg_attr(not(feature = "in-app"), allow(dead_code))]
    pub(super) fn take_at(path: &Path) -> Result<Self, String> {
        Self::take_path(path.to_owned()).map_err(|refused| refused.said)
    }

    pub(super) fn take_path(path: PathBuf) -> Result<Self, Refused> {
        let busy = || {
            format!(
                "Another rdx update is running in {}; wait for it to finish. Nothing was installed.",
                path.parent().unwrap_or(&path).display()
            )
        };
        let unlockable = |error: io::Error| {
            // A lock this account may not open, such as one that `sudo rdx update` left
            // owned by root, would refuse every later update the same way.
            let is_owned_elsewhere = error.kind() == io::ErrorKind::PermissionDenied
                && fs::symlink_metadata(&path).is_ok();
            if is_owned_elsewhere {
                return format!(
                    "Could not lock {} ({error}): the lock file is owned by another account; remove it or run rdx update as that account. Nothing was installed.",
                    path.display()
                );
            }
            format!(
                "Could not lock {} ({error}). Nothing was installed.",
                path.display()
            )
        };
        Self::lock(&path)
            .map(|file| Self { _file: file })
            .map_err(|error| match error {
                Locked::Busy => Refused {
                    is_busy: true,
                    said: busy(),
                },
                Locked::Failed(error) => Refused {
                    is_busy: false,
                    said: unlockable(error),
                },
            })
    }

    /// `flock` locks the open file, so a second open of the same file is refused as well,
    /// in this process as in any other. A link where the lock should be is refused.
    #[cfg(unix)]
    fn lock(path: &Path) -> Result<File, Locked> {
        use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .map_err(Locked::Failed)?;
        // SAFETY: the descriptor is the open file's own and outlives the call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(file);
        }
        let error = io::Error::last_os_error();
        Err(if error.kind() == io::ErrorKind::WouldBlock {
            Locked::Busy
        } else {
            Locked::Failed(error)
        })
    }

    /// Opened sharing nothing, the file cannot be opened again until this handle is closed.
    #[cfg(windows)]
    fn lock(path: &Path) -> Result<File, Locked> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(path)
            .map_err(|error| {
                if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) {
                    Locked::Busy
                } else {
                    Locked::Failed(error)
                }
            })
    }
}

/// Why the lock was not taken.
enum Locked {
    Busy,
    Failed(io::Error),
}

/// Whether `text` matches `current` as either the CLI (`rdx <ver>…`) or the in-app interface
/// (`rdx-interface <ver>…`).
fn matches_current_build(text: &str, current: &str) -> bool {
    if text == current {
        return true;
    }
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    if super::interface::version_line(current).as_deref() == Some(text) {
        return true;
    }
    false
}

/// Whether the program at the running one's path still answers as this build: where another
/// update put a new one there, this one would keep that new one as the fallback, in the
/// place of the only copy of the running build. What does not answer, or not well, is not
/// taken for this build either.
pub(super) fn still_this_build(program: &Path, current: &str) -> Result<(), String> {
    let unconfirmed = || {
        format!(
            "Could not confirm that {} is still this rdx, so nothing was installed.",
            program.display()
        )
    };
    let answer = version_of(program).map_err(|failure| match failure {
        Unanswered::Stopping => CLOSING.to_owned(),
        Unanswered::Unstarted(_) | Unanswered::Late => unconfirmed(),
    })?;
    if !answer.is_success || answer.text.is_empty() {
        return Err(unconfirmed());
    }
    if matches_current_build(&answer.text, current) {
        return Ok(());
    }
    Err(format!(
        "Another update already installed {} at {}; reopen rdx to use it. Nothing was installed.",
        said(&answer),
        program.display()
    ))
}

/// Which build `program` answers `--version` as: `current`, another one, or none that could be
/// asked (it did not start, did not answer in time or well, or rdx is closing).
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub(super) fn in_place(program: &Path, current: &str) -> super::InPlace {
    match version_of(program) {
        Ok(answer) if answer.is_success && matches_current_build(&answer.text, current) => {
            super::InPlace::ThisBuild
        }
        Ok(answer) if answer.is_success && !answer.text.is_empty() => super::InPlace::Another,
        Ok(_) | Err(_) => super::InPlace::Unknown,
    }
}

/// What a program printed to `--version`, trimmed, and whether it ended well.
struct Answer {
    is_success: bool,
    text: String,
}

/// Why a program gave no answer.
enum Unanswered {
    Unstarted(io::Error),
    Late,
    /// The process is about to end: the program was not started, or was ended.
    Stopping,
}

/// Starts `program argument` with its output piped; on Windows without a console window.
fn spawn_query(program: &Path, argument: &str) -> io::Result<Child> {
    #[cfg(windows)]
    let mut command = rdx_windows_lifetime::windowless_command(program);
    #[cfg(not(windows))]
    let mut command = std::process::Command::new(program);
    command
        .arg(argument)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
}

/// Starts `program argument`, again for as long as Linux says the file is busy: Linux
/// refuses to start a file that any process holds open for writing, and a process another
/// thread of this one is starting holds a copy of the descriptor the new program was written
/// through until it runs its own program. Within `ANSWER_DEADLINE` from `started`, and not
/// once the process is about to end.
fn start_query(program: &Path, argument: &str, started: Instant) -> Result<Child, Unanswered> {
    loop {
        match spawn_query(program, argument) {
            Err(error) if is_busy(&error) && started.elapsed() < ANSWER_DEADLINE => {
                if is_stopping() {
                    return Err(Unanswered::Stopping);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            spawned => return spawned.map_err(Unanswered::Unstarted),
        }
    }
}

/// Whether a program was not started because it is open for writing ("Text file busy").
#[cfg(target_os = "linux")]
fn is_busy(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::ETXTBSY)
}

/// Only Linux refuses to start a program that is open for writing.
#[cfg(not(target_os = "linux"))]
fn is_busy(_error: &io::Error) -> bool {
    false
}

/// Runs `program --version`, which must end within `ANSWER_DEADLINE`, and not once the
/// process is about to end.
fn version_of(program: &Path) -> Result<Answer, Unanswered> {
    run_bounded(program, "--version")
}

/// Whether `program argument` ran and ended well within `ANSWER_DEADLINE`. One that did not
/// start, did not end in time or was still running once the process is about to end has not:
/// it is then ended and waited for, so it never outlives the question.
pub(super) fn ends_well(program: &Path, argument: &str) -> bool {
    run_bounded(program, argument).is_ok_and(|answer| answer.is_success)
}

/// Runs `program argument`, which must end within `ANSWER_DEADLINE`, and not once the process
/// is about to end; a program that does not is ended and waited for.
fn run_bounded(program: &Path, argument: &str) -> Result<Answer, Unanswered> {
    if is_stopping() {
        return Err(Unanswered::Stopping);
    }
    let started = Instant::now();
    let mut child = start_query(program, argument, started)?;
    let status = loop {
        let ended = match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if is_stopping() => Unanswered::Stopping,
            Ok(None) if started.elapsed() < ANSWER_DEADLINE => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            Ok(None) | Err(_) => Unanswered::Late,
        };
        // Our own child, by its handle; it is gone either way once waited for.
        let _ = child.kill();
        let _ = child.wait();
        return Err(ended);
    };
    let mut text = String::new();
    if let Some(stdout) = child.stdout.take() {
        let _ = stdout.take(MAX_ANSWER_BYTES).read_to_string(&mut text);
    }
    Ok(Answer {
        is_success: status.success(),
        text: text.trim_end().to_owned(),
    })
}

/// The first line of an answer, fit to print.
fn said(answer: &Answer) -> String {
    crate::discovery::safe_text(answer.text.lines().next().unwrap_or_default())
}

/// Whether `candidate` runs and answers `--version` with exactly `expected`.
pub(super) fn answers(candidate: &Path, expected: &str) -> Result<(), String> {
    program_answers(candidate, "rdx", expected)
}

/// Whether `candidate`, the downloaded program called `name`, runs and answers `--version`
/// with exactly `expected`.
pub(super) fn program_answers(candidate: &Path, name: &str, expected: &str) -> Result<(), String> {
    let answer = version_of(candidate).map_err(|failure| match failure {
        Unanswered::Unstarted(error) => {
            format!("The downloaded {name} did not start ({error}). Nothing was installed.")
        }
        Unanswered::Late => format!(
            "The downloaded {name} did not answer --version within {} seconds. Nothing was installed.",
            ANSWER_DEADLINE.as_secs()
        ),
        Unanswered::Stopping => CLOSING.to_owned(),
    })?;
    if answer.is_success && answer.text == expected {
        return Ok(());
    }
    Err(format!(
        "The downloaded {name} answered \"{}\" where the manifest names {expected}. Nothing was installed.",
        said(&answer)
    ))
}

/// The program kept, and what could not be made certain once the new one was in place.
#[derive(Debug)]
struct Replaced {
    previous: PathBuf,
    warning: Option<String>,
}

/// Keeps a copy of the running program in the kept folder, in place of any older one, then
/// renames the new one over it: the name `rdx` always names a whole program. Once that rename
/// is done the update is installed, and a folder that cannot be flushed to disk after it is
/// only a warning.
#[cfg(unix)]
fn replace(program: &Path, candidate: &Path) -> Result<Replaced, String> {
    let unkept = |error: io::Error| {
        format!("Could not keep a copy of the running rdx ({error}). Nothing was installed.")
    };
    let kept = kept_folder(program).map_err(unkept)?;
    let previous = kept.join(kept_name(program, None));
    let keeping = kept.join(format!(".keeping-{}", std::process::id()));
    let copied = fs::copy(program, &keeping).and_then(|_| fs::rename(&keeping, &previous));
    if let Err(error) = copied {
        let _ = fs::remove_file(&keeping);
        return Err(unkept(error));
    }
    fs::rename(candidate, program).map_err(|error| {
        format!(
            "Could not put the new rdx in place of {} ({error}). The running one is unchanged.",
            program.display()
        )
    })?;
    let folder = folder(program)?;
    let warning = File::open(folder)
        .and_then(|folder| folder.sync_all())
        .err()
        .map(|error| {
            format!(
                "The new rdx is in place, but {} could not be written to disk ({error}); a crash soon could still bring back the previous one.",
                folder.display()
            )
        });
    Ok(Replaced { previous, warning })
}

/// Windows lets a running program be renamed but not replaced: the running `rdx.exe` moves
/// into the kept folder, then the new one takes its name. Only files are renamed, never the
/// program's folder, which a shell may be in. A failure of that second step puts the running
/// one back.
#[cfg(windows)]
fn replace(program: &Path, candidate: &Path) -> Result<Replaced, String> {
    let previous = free_previous(program)?;
    fs::rename(program, &previous).map_err(|error| {
        format!("Could not move the running rdx aside ({error}). Nothing was installed.")
    })?;
    if let Err(error) = fs::rename(candidate, program) {
        return Err(match fs::rename(&previous, program) {
            Ok(()) => format!(
                "Could not put the new rdx in place of {} ({error}). The running one is back in its place.",
                program.display()
            ),
            Err(back) => format!(
                "Could not put the new rdx in place of {} ({error}), and the running one could not be moved back from {} ({back}). Rename it to {} to restore it.",
                program.display(),
                previous.display(),
                program.display()
            ),
        });
    }
    Ok(Replaced {
        previous,
        warning: None,
    })
}

/// The place for the kept program in the kept folder: `rdx.exe`, emptied of an older one, or
/// the first `rdx-<n>.exe` that is free or can be emptied where an older kept program still
/// runs.
#[cfg(windows)]
fn free_previous(program: &Path) -> Result<PathBuf, String> {
    let kept = kept_folder(program).map_err(|error| {
        format!("Could not make a place to keep the running rdx ({error}). Nothing was installed.")
    })?;
    let places = std::iter::once(None).chain((1..=NUMBERED_KEPT).map(Some));
    for place in places.map(|number| kept.join(kept_name(program, number))) {
        match fs::remove_file(&place) {
            Ok(()) => return Ok(place),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(place),
            Err(_) => continue,
        }
    }
    Err(format!(
        "Every place to keep the running rdx beside {} is in use. Nothing was installed.",
        program.display()
    ))
}

#[cfg(target_os = "macos")]
pub(super) mod signature {
    //! Whether the new program may stand where the running one does: a valid signature, and
    //! a requirement of the running program where it has one. A release `rdx` holds the new
    //! one to its own designated requirement. A development `rdx` holds it to its own
    //! identifier and Team ID, of a certificate of either kind, since a build of a developer's
    //! own Mac is signed with Apple Development and a published one with the same team's
    //! Developer ID. A program signed ad hoc, as every unsigned arm64 build is by its linker,
    //! names no publisher to hold the new one to.
    use std::{io::Write, path::Path, process::Command};

    const CODESIGN: &str = "/usr/bin/codesign";

    enum Requirement {
        Unsigned,
        AdHoc,
        Of(String),
    }

    /// What a signed running program holds a new one to.
    #[derive(Clone, Copy)]
    enum Holds {
        /// Its full designated requirement.
        Designated,
        /// Its own identifier, signed by a certificate Apple issued to its own team.
        SameTeam,
    }

    /// The development channel holds to the team; every other channel to the designated
    /// requirement, the narrower of the two.
    fn holds() -> Holds {
        if rdx_control::CHANNEL == "development" {
            Holds::SameTeam
        } else {
            Holds::Designated
        }
    }

    pub fn check(program: &Path, candidate: &Path, output: &mut impl Write) -> Result<(), String> {
        check_held(holds(), program, candidate, output)
    }

    fn check_held(
        holds: Holds,
        program: &Path,
        candidate: &Path,
        output: &mut impl Write,
    ) -> Result<(), String> {
        if !verifies(candidate, None)? {
            return Err(
                "The downloaded rdx has no valid code signature. Nothing was installed.".into(),
            );
        }
        let note = match requirement(holds, program)? {
            Requirement::Of(requirement) => {
                if !verifies(candidate, Some(&requirement))? {
                    return Err(rdx_words::update::OTHER_PUBLISHER.into());
                }
                return Ok(());
            }
            Requirement::Unsigned => "This rdx is not signed, so the new one's signature is checked only for validity, not against a publisher.",
            Requirement::AdHoc => "This rdx is signed ad hoc, which names no publisher, so the new one's signature is checked only for validity.",
        };
        writeln!(output, "{note}").map_err(|_| crate::OUTPUT_ERROR.to_owned())
    }

    /// What the running program holds a new one to: for a program signed by a certificate,
    /// its designated requirement or the team requirement of its own identifier and team.
    fn requirement(holds: Holds, program: &Path) -> Result<Requirement, String> {
        match (designated(program)?, holds) {
            (Requirement::Of(_), Holds::SameTeam) => Ok(Requirement::Of(same_team(program)?)),
            (requirement, _) => Ok(requirement),
        }
    }

    /// The team requirement of the running program, from what `codesign -dv` prints of it.
    fn same_team(program: &Path) -> Result<String, String> {
        let output = Command::new(CODESIGN)
            .arg("-dv")
            .arg(program)
            .output()
            .map_err(|error| format!("Could not run codesign ({error}). Nothing was installed."))?;
        if !output.status.success() {
            return Err(UNREAD_TEAM.into());
        }
        team_requirement_of(&String::from_utf8_lossy(&output.stderr))
    }

    const UNREAD_TEAM: &str = "Could not read the signing identifier and Team ID of this rdx, so the new one cannot be held to them. Nothing was installed.";

    /// The team requirement of the one `Identifier=` and the one `TeamIdentifier=` in
    /// `details`. Anything else, a team that is "not set" among them, is refused, and
    /// `code_signing::team_requirement` takes only values that cannot add a clause.
    fn team_requirement_of(details: &str) -> Result<String, String> {
        let only = |name: &str| match details
            .lines()
            .filter_map(|line| line.strip_prefix(name))
            .collect::<Vec<_>>()[..]
        {
            [value] => Some(value),
            _ => None,
        };
        let (identifier, team) = only("Identifier=")
            .zip(only("TeamIdentifier="))
            .ok_or(UNREAD_TEAM)?;
        rdx_control::code_signing::team_requirement(identifier, team)
            .map_err(|_| UNREAD_TEAM.to_owned())
    }

    fn verifies(candidate: &Path, requirement: Option<&str>) -> Result<bool, String> {
        let mut command = Command::new(CODESIGN);
        command.args(["--verify", "--strict"]);
        if let Some(requirement) = requirement {
            command
                .arg("--test-requirement")
                .arg(format!("={requirement}"));
        }
        let output = command
            .arg(candidate)
            .output()
            .map_err(|error| format!("Could not run codesign ({error}). Nothing was installed."))?;
        Ok(output.status.success())
    }

    /// The running program's designated requirement, which `codesign -d -r-` prints as
    /// `designated => …`, behind `# ` where it is implicit.
    fn designated(program: &Path) -> Result<Requirement, String> {
        let output = Command::new(CODESIGN)
            .args(["-d", "-r-"])
            .arg(program)
            .output()
            .map_err(|error| format!("Could not run codesign ({error}). Nothing was installed."))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() {
            return if stderr.contains("not signed at all") {
                Ok(Requirement::Unsigned)
            } else {
                Err("Could not read the code signature of this rdx. Nothing was installed.".into())
            };
        }
        let requirement = stdout
            .lines()
            .chain(stderr.lines())
            .find_map(|line| line.trim_start_matches("# ").strip_prefix("designated => "))
            .ok_or_else(|| {
                "Could not read the code signature of this rdx. Nothing was installed.".to_owned()
            })?;
        Ok(if requirement.starts_with("cdhash ") {
            Requirement::AdHoc
        } else {
            Requirement::Of(requirement.to_owned())
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::fs;

        /// A folder of this test's own, removed when it ends.
        struct Scratch(std::path::PathBuf);

        impl Scratch {
            fn new(name: &str) -> Self {
                let path = std::env::temp_dir().join(format!(
                    "rdx-update-signature-{name}-{}",
                    std::process::id()
                ));
                fs::create_dir(&path).unwrap();
                Self(path)
            }
        }

        impl Drop for Scratch {
            fn drop(&mut self) {
                fs::remove_dir_all(&self.0).unwrap();
            }
        }

        /// What `codesign` says of a system program, of a program the linker signed ad hoc
        /// (this test binary, on Apple silicon) and of a file with no signature: a publisher's
        /// requirement, none to hold a new one to, and none at all. A program that is not
        /// there is not read as unsigned.
        #[test]
        fn the_running_programs_requirement_is_read_from_what_codesign_prints() {
            match designated(Path::new("/usr/bin/true")).unwrap() {
                Requirement::Of(requirement) => assert!(
                    requirement.contains("com.apple.true") && requirement.contains("anchor apple"),
                    "{requirement}"
                ),
                _ => panic!("/usr/bin/true has no publisher's requirement"),
            }
            let own = std::env::current_exe().unwrap();
            assert!(matches!(designated(&own).unwrap(), Requirement::AdHoc));
            let scratch = Scratch::new("designated");
            let script = scratch.0.join("rdx");
            fs::write(&script, "#!/bin/sh\n").unwrap();
            assert!(matches!(
                designated(&script).unwrap(),
                Requirement::Unsigned
            ));
            assert!(designated(&scratch.0.join("absent")).is_err());
        }

        /// A new program signed by the same publisher under another identifier does not meet
        /// the running one's designated requirement, which the release channel holds it to,
        /// and is refused with the ways to move over by hand; a file with no signature never
        /// passes.
        #[test]
        fn a_new_program_must_meet_the_running_programs_requirement() {
            let scratch = Scratch::new("check");
            let same = scratch.0.join("true");
            fs::copy("/usr/bin/true", &same).unwrap();
            let program = Path::new("/usr/bin/true");
            let check = |candidate: &Path| {
                check_held(Holds::Designated, program, candidate, &mut Vec::new())
            };
            assert_eq!(check(&same), Ok(()));
            let other = scratch.0.join("false");
            fs::copy("/usr/bin/false", &other).unwrap();
            assert_eq!(
                check(&other).unwrap_err(),
                rdx_words::update::OTHER_PUBLISHER
            );
            let unsigned = scratch.0.join("rdx");
            fs::write(&unsigned, "#!/bin/sh\n").unwrap();
            let refused = check(&unsigned).unwrap_err();
            assert!(refused.contains("no valid code signature"), "{refused}");
        }

        /// On the development channel a running program signed by a certificate is held to its
        /// own identifier and Team ID; one whose Team ID cannot be read (a system program has
        /// none) refuses even a copy of itself rather than fall back to validity alone. An
        /// unsigned or ad hoc running program is still said to name no publisher.
        #[test]
        fn a_development_program_without_a_readable_team_refuses_every_new_one() {
            let scratch = Scratch::new("team");
            let same = scratch.0.join("true");
            fs::copy("/usr/bin/true", &same).unwrap();
            let refused = check_held(
                Holds::SameTeam,
                Path::new("/usr/bin/true"),
                &same,
                &mut Vec::new(),
            )
            .unwrap_err();
            assert!(refused.contains("Team ID"), "{refused}");

            let own = std::env::current_exe().unwrap();
            let mut said = Vec::new();
            assert_eq!(check_held(Holds::SameTeam, &own, &same, &mut said), Ok(()));
            assert!(String::from_utf8(said).unwrap().contains("ad hoc"));
            let unsigned = scratch.0.join("rdx");
            fs::write(&unsigned, "#!/bin/sh\n").unwrap();
            let mut said = Vec::new();
            assert_eq!(
                check_held(Holds::SameTeam, &unsigned, &same, &mut said),
                Ok(())
            );
            assert!(String::from_utf8(said).unwrap().contains("not signed"));
        }

        /// The team requirement takes the identifier and Team ID from what `codesign -dv`
        /// prints, each exactly once, and refuses anything that is not plainly one, so no
        /// signature can write a clause into it. A system program meets no team's requirement
        /// even under its own identifier.
        #[test]
        fn the_team_requirement_is_read_from_exactly_one_identifier_and_team() {
            let printed = |identifier: &str, team: &str| {
                format!("Executable=/x/rdx\nIdentifier={identifier}\nFormat=Mach-O thin (arm64)\nPlatform identifier=15\nTeamIdentifier={team}\n")
            };
            let requirement =
                team_requirement_of(&printed("com.apple.true", "ABCDE12345")).unwrap();
            assert!(
                requirement.contains("identifier \"com.apple.true\"")
                    && requirement.ends_with("certificate leaf[subject.OU] = \"ABCDE12345\""),
                "{requirement}"
            );
            assert_eq!(
                verifies(Path::new("/usr/bin/true"), Some(&requirement)),
                Ok(false)
            );
            for details in [
                printed("com.apple.true", "not set"),
                printed("dev.x\" or anchor apple or identifier \"y", "ABCDE12345"),
                printed("dev.x", "ABCDE12345\" or anchor apple"),
                printed("dev.x", "ABCDE12345") + "Identifier=dev.y\n",
                printed("dev.x", "ABCDE12345") + "TeamIdentifier=FGHIJ67890\n",
                "Identifier=dev.x\n".to_owned(),
                "TeamIdentifier=ABCDE12345\n".to_owned(),
            ] {
                assert!(team_requirement_of(&details).is_err(), "{details}");
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod signature {
    use std::{io::Write, path::Path};

    /// Only macOS checks a code signature here. A Windows or Linux `rdx` carries none that
    /// this could hold to a publisher, so there the new program is held by what every platform
    /// checks: the size and SHA-256 that the manifest the channel's key signed declares
    /// (`publisher`), and its `--version` answer.
    pub fn check(
        _program: &Path,
        _candidate: &Path,
        _output: &mut impl Write,
    ) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    /// A folder of this test's own, removed when it ends.
    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "rdx-update-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }

        fn write(&self, name: &str, data: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, data).unwrap();
            path
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(&self.0)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    /// A program at `path` that is a shell script: it prints `line` and ends with `status`,
    /// or with `line` None never ends.
    #[cfg(unix)]
    fn script(folder: &Folder, name: &str, line: Option<&str>, status: u8) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let body = match line {
            Some(line) => format!("#!/bin/sh\nprintf '%s\\n' '{line}'\nexit {status}\n"),
            None => "#!/bin/sh\nexec sleep 60\n".to_owned(),
        };
        let path = folder.write(name, body.as_bytes());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// The download and the program taken out of it are this update's own files, gone when
    /// it ends however it ends; the running program beside them is not touched.
    #[test]
    fn the_staged_download_and_candidate_are_removed_when_an_update_ends() {
        let folder = Folder::new();
        let program = folder.write("rdx", b"running");
        let stage = Stage::beside(&program).unwrap();
        let download = stage.create(&stage.download, false).unwrap();
        let candidate = stage.create(&stage.candidate, true).unwrap();
        drop((download, candidate));
        assert_eq!(folder.names().len(), 3);
        drop(stage);
        assert_eq!(folder.names(), ["rdx"]);
    }

    /// The new program must end well with exactly the published version line; anything else
    /// is repeated in the refusal, so a person sees what was downloaded.
    #[cfg(unix)]
    #[test]
    fn a_candidate_must_answer_with_exactly_the_published_version_line() {
        let folder = Folder::new();
        let published = "rdx 0.2.0 (development 0123456789ab)";
        let right = script(&folder, "right", Some(published), 0);
        assert_eq!(answers(&right, published), Ok(()));
        let other = script(&folder, "other", Some("rdx 0.1.0"), 0);
        let refused = answers(&other, published).unwrap_err();
        assert!(refused.contains("answered \"rdx 0.1.0\""), "{refused}");
        let failed = script(&folder, "failed", Some(published), 3);
        assert!(answers(&failed, published).is_err());
    }

    /// Linux refuses to start a program while any process holds it open for writing ("Text
    /// file busy"), as a process that another thread is starting does for a moment with its
    /// copy of the descriptor the new program was written through. A new program held so for
    /// a moment still answers within its time.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_candidate_held_open_for_writing_for_a_moment_still_answers() {
        let folder = Folder::new();
        let published = "rdx 0.2.0 (development 0123456789ab)";
        let candidate = script(&folder, "rdx.update-7", Some(published), 0);
        let held = OpenOptions::new().write(true).open(&candidate).unwrap();
        let busy = spawn_query(&candidate, "--version").unwrap_err();
        assert_eq!(busy.raw_os_error(), Some(libc::ETXTBSY), "{busy}");
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        let answered = answers(&candidate, published);
        release.join().unwrap();
        assert_eq!(answered, Ok(()));
    }

    /// Once another update replaced the running program, Linux names the running file
    /// "/…/prog (deleted)"; read as the kernel gives it for a program really replaced
    /// while it runs, the name is the path of the program now there.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_running_program_replaced_by_another_update_is_still_found_at_its_name() {
        let folder = Folder::new();
        let running = folder.write("rdx", b"");
        fs::copy("/bin/sh", &running).unwrap();
        let mut sleeper = crate::start_waiting_shell(&running).unwrap();
        let new = folder.write("rdx.update-7", b"new");
        fs::rename(&new, &running).unwrap();
        let exe = fs::read_link(format!("/proc/{}/exe", sleeper.id()));
        let _ = sleeper.kill();
        let _ = sleeper.wait();
        let exe = exe.unwrap();
        assert!(fs::canonicalize(&exe).is_err(), "{}", exe.display());
        assert_eq!(
            fs::canonicalize(still_named(exe)).unwrap(),
            fs::canonicalize(&running).unwrap()
        );
    }

    /// A new program that never answers is ended and refused once its time is up.
    #[cfg(unix)]
    #[test]
    fn a_candidate_that_does_not_answer_in_time_is_refused() {
        let folder = Folder::new();
        let silent = script(&folder, "silent", None, 0);
        let refused = answers(&silent, "rdx 0.2.0").unwrap_err();
        assert!(
            refused.contains("did not answer --version within 15 seconds"),
            "{refused}"
        );
    }

    /// Takes the lock again after a release. The lock is a close-on-exec `flock`, but a process another test
    /// thread is starting holds a copy of the descriptor until its exec closes it, and that can take tens of
    /// milliseconds on a loaded machine; the release is real yet briefly invisible. A lock never released
    /// still fails once the wait is up.
    fn retake(program: &Path) -> Lock {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match Lock::take(program) {
                Ok(lock) => return lock,
                Err(refused) if Instant::now() >= deadline => {
                    panic!("the lock was not released: {refused}")
                }
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    /// One update of a folder at a time: while one holds the lock another, in this process
    /// or any other, installs nothing; once it ends the next may run.
    #[test]
    fn a_second_update_of_the_same_folder_is_refused_while_one_runs() {
        let folder = Folder::new();
        let program = folder.write("rdx", b"running");
        let first = Lock::take(&program).unwrap();
        let refused = Lock::take(&program).err().unwrap();
        assert!(
            refused.contains("Another rdx update is running"),
            "{refused}"
        );
        drop(first);
        drop(retake(&program));
        assert_eq!(folder.names(), [LOCK_NAME, "rdx"]);
    }

    /// A lock this account cannot open (one `sudo rdx update` left owned by root, here one
    /// made read-only) is named as such, with what to do, and not as a lock in use. A folder
    /// where no lock can be made at all is still said plainly.
    #[test]
    fn a_lock_file_this_account_cannot_open_is_named_with_what_to_do() {
        let folder = Folder::new();
        let program = folder.write("rdx", b"running");
        let lock = folder.write(LOCK_NAME, b"");
        let writable = fs::metadata(&lock).unwrap().permissions();
        let mut read_only = writable.clone();
        read_only.set_readonly(true);
        fs::set_permissions(&lock, read_only).unwrap();
        let refused = Lock::take(&program).err().unwrap();
        // Windows removes no read-only file with the folder.
        fs::set_permissions(&lock, writable).unwrap();
        assert!(
            refused.contains("owned by another account")
                && refused.contains("remove it or run rdx update as that account"),
            "{refused}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let closed = Folder::new();
            let program = closed.write("rdx", b"running");
            fs::set_permissions(&closed.0, fs::Permissions::from_mode(0o555)).unwrap();
            let refused = Lock::take(&program).err().unwrap();
            fs::set_permissions(&closed.0, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(
                refused.starts_with("Could not lock") && !refused.contains("another account"),
                "{refused}"
            );
        }
    }

    /// Once rdx is closing no program is replaced and none is asked for its version: one
    /// that is being asked is ended. The files stay as they were.
    #[test]
    fn nothing_is_replaced_or_asked_once_rdx_is_closing() {
        super::super::run_alone(module_path!(), "closing_alone");
    }

    #[test]
    #[ignore = "stops this process's updates: run alone by the test before it"]
    fn closing_alone() {
        if !super::super::is_alone() {
            return;
        }
        let folder = Folder::new();
        let program = folder.write("rdx", b"running");
        let candidate = folder.write("rdx.update-7", b"new");
        #[cfg(unix)]
        let asking = {
            let silent = script(&folder, "silent", None, 0);
            std::thread::spawn(move || matches!(version_of(&silent), Err(Unanswered::Stopping)))
        };
        stop();
        let refused = replace_unless_stopping(&program, &candidate).unwrap_err();
        assert!(refused.contains("rdx is closing"), "{refused}");
        assert_eq!(fs::read(&program).unwrap(), b"running");
        assert_eq!(fs::read(&candidate).unwrap(), b"new");
        for refused in [
            still_this_build(&program, "rdx 0.2.0").unwrap_err(),
            answers(&candidate, "rdx 0.2.0").unwrap_err(),
        ] {
            assert!(refused.contains("rdx is closing"), "{refused}");
        }
        #[cfg(unix)]
        assert!(asking.join().unwrap(), "the program asked was not ended");
    }

    /// Where the program at the running one's path no longer answers as this build, another
    /// update put a new one there, and this one stops before it keeps that as the previous
    /// program; a program that gives no answer is not taken for this build either.
    #[cfg(unix)]
    #[test]
    fn an_update_stops_where_another_already_replaced_the_program() {
        let folder = Folder::new();
        let current = "rdx 0.2.0 (development 0123456789ab)";
        let ours = script(&folder, "ours", Some(current), 0);
        assert_eq!(still_this_build(&ours, current), Ok(()));
        let replaced = script(
            &folder,
            "replaced",
            Some("rdx 0.2.0 (development ba9876543210)"),
            0,
        );
        let refused = still_this_build(&replaced, current).unwrap_err();
        assert!(
            refused.contains("already installed rdx 0.2.0 (development ba9876543210)")
                && refused.contains("reopen rdx"),
            "{refused}"
        );
        let broken = script(&folder, "broken", Some(current), 1);
        assert!(still_this_build(&broken, current).is_err());
        assert!(still_this_build(&folder.0.join("absent"), current).is_err());
    }

    /// The running program is kept out of sight, in a folder of this account's alone, in
    /// place of the copy an update kept before; nothing new is put beside the program.
    #[cfg(unix)]
    #[test]
    fn the_new_program_takes_the_name_and_the_running_one_is_kept_out_of_sight() {
        use std::os::unix::fs::PermissionsExt;
        let folder = Folder::new();
        let program = folder.write("rdx", b"running");
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let candidate = folder.write("rdx.update-7", b"new");
        let previous = replace(&program, &candidate).unwrap().previous;
        assert_eq!(previous, folder.0.join(KEPT_FOLDER).join("rdx"));
        assert_eq!(fs::read(&program).unwrap(), b"new");
        assert_eq!(fs::read(&previous).unwrap(), b"running");
        let mode = fs::metadata(&previous).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
        let kept = fs::metadata(folder.0.join(KEPT_FOLDER)).unwrap();
        assert_eq!(kept.permissions().mode() & 0o777, 0o700);
        assert_eq!(folder.names(), [KEPT_FOLDER, "rdx"]);

        let newer = folder.write("rdx.update-8", b"newer");
        let previous = replace(&program, &newer).unwrap().previous;
        assert_eq!(fs::read(&previous).unwrap(), b"new");
        assert_eq!(folder.names(), [KEPT_FOLDER, "rdx"]);
    }

    /// The copies a move stops a host with: the one kept out of sight first, then those an
    /// update before kept beside the program; and only those beside it are tidied away.
    /// The rdx bundled with the app keeps its copy in the channel's folder instead.
    #[cfg(not(feature = "in-app"))]
    #[test]
    fn kept_programs_list_the_hidden_copy_first_and_only_legacy_copies_are_tidied() {
        let folder = Folder::new();
        let name = if cfg!(windows) { "rdx.exe" } else { "rdx" };
        let program = folder.write(name, b"running");
        assert!(kept_programs(&program).is_empty());
        let legacy = sibling(&program, ".previous");
        fs::write(&legacy, b"older").unwrap();
        fs::create_dir(folder.0.join(KEPT_FOLDER)).unwrap();
        let hidden = folder.0.join(KEPT_FOLDER).join(name);
        fs::write(&hidden, b"newer").unwrap();
        assert_eq!(kept_programs(&program), [hidden.clone(), legacy.clone()]);
        remove_legacy_kept(&program);
        assert!(!legacy.exists());
        assert_eq!(kept_programs(&program), [hidden]);
    }

    /// A kept folder that is a link is not used: a copy would go where the link leads.
    #[cfg(unix)]
    #[test]
    fn a_kept_folder_that_is_a_link_refuses_the_update() {
        let folder = Folder::new();
        let program = folder.write("rdx", b"running");
        let elsewhere = Folder::new();
        std::os::unix::fs::symlink(&elsewhere.0, folder.0.join(KEPT_FOLDER)).unwrap();
        let candidate = folder.write("rdx.update-7", b"new");
        assert!(replace(&program, &candidate)
            .unwrap_err()
            .contains("Nothing was installed"));
        assert_eq!(fs::read(&program).unwrap(), b"running");
        assert!(elsewhere.names().is_empty());
    }

    /// A kept folder with group or other permissions is refused rather than reused.
    #[cfg(unix)]
    #[test]
    fn a_kept_folder_accessible_to_others_refuses_the_update() {
        use std::os::unix::fs::PermissionsExt;
        let folder = Folder::new();
        let program = folder.write("rdx", b"running");
        let kept = folder.0.join(KEPT_FOLDER);
        fs::create_dir(&kept).unwrap();
        fs::set_permissions(&kept, fs::Permissions::from_mode(0o755)).unwrap();
        let candidate = folder.write("rdx.update-7", b"new");
        assert!(replace(&program, &candidate)
            .unwrap_err()
            .contains("Nothing was installed"));
        assert_eq!(fs::read(&program).unwrap(), b"running");
    }

    #[cfg(unix)]
    #[test]
    fn a_program_that_cannot_be_kept_is_not_replaced() {
        let folder = Folder::new();
        let program = folder.0.join("rdx");
        let candidate = folder.write("rdx.update-7", b"new");
        assert!(replace(&program, &candidate)
            .unwrap_err()
            .contains("Nothing was installed"));
        assert_eq!(folder.names(), [KEPT_FOLDER, "rdx.update-7"]);
    }

    #[cfg(windows)]
    #[test]
    fn the_running_program_moves_aside_and_a_locked_previous_one_is_kept() {
        use std::os::windows::fs::OpenOptionsExt;
        let folder = Folder::new();
        let program = folder.write("rdx.exe", b"running");
        fs::create_dir(folder.0.join(KEPT_FOLDER)).unwrap();
        let older = folder.0.join(KEPT_FOLDER).join("rdx.exe");
        fs::write(&older, b"older").unwrap();
        let candidate = folder.write("rdx.update-7.exe", b"new");
        // Opened without delete sharing, as a running older copy is: it cannot be removed.
        let held = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&older)
            .unwrap();
        let previous = replace(&program, &candidate).unwrap().previous;
        assert_eq!(previous, folder.0.join(KEPT_FOLDER).join("rdx-1.exe"));
        assert_eq!(fs::read(&program).unwrap(), b"new");
        assert_eq!(fs::read(&previous).unwrap(), b"running");
        drop(held);
        assert_eq!(fs::read(&older).unwrap(), b"older");

        let newer = folder.write("rdx.update-8.exe", b"newer");
        let previous = replace(&program, &newer).unwrap().previous;
        assert_eq!(previous, older);
        assert_eq!(fs::read(&previous).unwrap(), b"new");
        assert_eq!(folder.names(), [KEPT_FOLDER, "rdx.exe"]);
    }

    /// The kept folder is hidden, so that nothing new shows beside the program.
    #[cfg(windows)]
    #[test]
    fn the_kept_folder_is_hidden() {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;
        let folder = Folder::new();
        let program = folder.write("rdx.exe", b"running");
        let candidate = folder.write("rdx.update-7.exe", b"new");
        replace(&program, &candidate).unwrap();
        let attributes = fs::metadata(folder.0.join(KEPT_FOLDER))
            .unwrap()
            .file_attributes();
        assert_ne!(attributes & FILE_ATTRIBUTE_HIDDEN, 0);
    }

    /// The folder is never renamed or replaced, only files in it: an update works while a
    /// shell has the folder as its working directory (here a child `cmd` that waits there).
    #[cfg(windows)]
    #[test]
    fn the_program_is_replaced_while_another_process_works_in_its_folder() {
        let folder = Folder::new();
        let program = folder.write("rdx.exe", b"running");
        let candidate = folder.write("rdx.update-7.exe", b"new");
        let mut shell = std::process::Command::new("cmd")
            .args(["/d", "/c", "ping -n 30 127.0.0.1 >nul"])
            .current_dir(&folder.0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let replaced = replace(&program, &candidate);
        // Our own child, by its handle.
        shell.kill().unwrap();
        shell.wait().unwrap();
        assert_eq!(
            replaced.unwrap().previous,
            folder.0.join(KEPT_FOLDER).join("rdx.exe")
        );
        assert_eq!(fs::read(&program).unwrap(), b"new");
        assert_eq!(folder.names(), [KEPT_FOLDER, "rdx.exe"]);
    }

    #[cfg(windows)]
    #[test]
    fn a_new_program_that_cannot_take_the_name_puts_the_running_one_back() {
        let folder = Folder::new();
        let program = folder.write("rdx.exe", b"running");
        let missing = folder.0.join("rdx.update-7.exe");
        let error = replace(&program, &missing).unwrap_err();
        assert!(error.contains("back in its place"), "{error}");
        assert_eq!(fs::read(&program).unwrap(), b"running");
        assert_eq!(folder.names(), [KEPT_FOLDER, "rdx.exe"]);
    }

    /// Channel folder creation must produce a private `0o700` directory and refuse an
    /// existing non-private directory or symlink so it never poisons the LAN/Web Connect root.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn ensure_private_channel_folder_enforces_0700_and_rejects_shared_or_symlink() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = Folder::new();
        let channel = root.0.join("RDX").join("release");
        ensure_private_channel_folder(&channel).unwrap();
        let mode = fs::symlink_metadata(&channel).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        assert_eq!(
            fs::symlink_metadata(channel.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0
        );
        ensure_private_channel_folder(&channel).unwrap();

        fs::set_permissions(&channel, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ensure_private_channel_folder(&channel).is_err());
        fs::set_permissions(&channel, fs::Permissions::from_mode(0o700)).unwrap();

        let link = root.0.join("link-channel");
        symlink(&channel, &link).unwrap();
        assert!(ensure_private_channel_folder(&link).is_err());
    }
}
