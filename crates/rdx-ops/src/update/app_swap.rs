//! Whole-app self-update (feature `in-app`): replaces the entire RDX app bundle/folder with no
//! bundled `rdx` CLI dependency.
//!
//! - **macOS**: validates `RDX.app` + nested `RDX Interface.app` (manifest, codesign team check,
//!   and `rdx-interface --version`), keeps a fallback copy of the running executable in the
//!   channel folder, atomically swaps via `renamex_np(RENAME_SWAP)`, hands over any running
//!   background host, and spawns the new interface with `update --reopen-app <gui_pid>`.
//! - **Linux**: validates `rdx-app-linux` + `rdx-interface` + `rdx-component.json` (ELF arch,
//!   folder trust, and `rdx-interface --version`), atomically swaps via
//!   `renameat2(RENAME_EXCHANGE)`, hands over any running background host, and spawns the new
//!   interface with `update --reopen-app <gui_pid>`.
//! - **Windows**: downloads and extracts `RDX-App-windows-x64.zip` into a private-ACL stage
//!   directory (`create_windows_private_folder`), validates `rdx-component.json`,
//!   `rdx-app-windows.exe`, and `rdx-interface.exe` (including Authenticode verification via
//!   `WinVerifyTrust` whenever the current binary is validly signed, plus `rdx-interface.exe
//!   --version`), copies the verified `rdx-interface.exe` to
//!   `%LOCALAPPDATA%\RDX\<channel>\.rdx-updater-<pid>-<nonce>.exe`, spawns it detached and
//!   windowless with `update --apply-app-update --app-dir <app> --stage <stage> --wait-pid
//!   <gui_pid>`, and returns cleanly so the GUI immediately exits.
//!
//!   The detached helper waits for `<gui_pid>` via `WaitForSingleObject(handle, 15_000)`, asks
//!   `<app>\rdx-app-windows.exe` to quit if running, waits until `path_occupied(<app>)` clears,
//!   performs an atomic 2-rename directory swap (with bounded retry, rollback, and manifest-last
//!   file-swap fallback on persistent external locks), deletes the stage directory, moves any
//!   running background host onto the new build, and unconditionally relaunches
//!   `<app>\rdx-interface.exe` (passing `--update-failed <kind>` on rollback, surfacing any
//!   relaunch spawn error via `MessageBoxW`).

use super::{
    clients, fetch,
    install::{self, Installed},
    interface::{self, Asked},
    manifest::Artifact,
    Purpose,
};
use rdx_words::update::WINDOW_BUSY;
use std::{
    fs, io,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// What one whole-app update puts in place.
pub struct AppOrder<'a> {
    pub artifact: &'a Artifact,
    /// The version the manifest names, which the new app's manifest must name.
    pub version: &'a str,
    /// The build the manifest names (`rdx <ver>…`), which the new interface must answer
    /// `--version` with under its own name (`rdx-interface <ver>…`).
    pub published: &'a str,
    /// This build, which the program at the running one's path must still answer with.
    pub current: &'a str,
    /// An update (optionally carrying the calling GUI's PID for in-process / detached handoff),
    /// or a repair for a spared app PID.
    pub purpose: Purpose,
}

impl AppOrder<'_> {
    /// The app that asked for a repair, which goes on running from the app being replaced.
    fn spared(&self) -> Option<u32> {
        match self.purpose {
            Purpose::Repair { spared } => spared,
            Purpose::Update { .. } => None,
        }
    }

    /// Whether this update is running directly inside the asking GUI process itself.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn is_self_gui(&self) -> bool {
        matches!(
            self.purpose,
            Purpose::Update { handoff_pid: Some(pid) } if pid == std::process::id()
        )
    }

    /// The GUI PID that should be waited for by the Windows detached updater helper.
    #[cfg(target_os = "windows")]
    fn windows_handoff_pid(&self) -> Option<u32> {
        match self.purpose {
            Purpose::Update { handoff_pid } => handoff_pid,
            Purpose::Repair { .. } => None,
        }
    }
}

/// Result of `app_swap::install`.
pub enum AppSwapResult {
    /// The new app tree is now in place on disk.
    Swapped(Installed),
    /// Windows detached helper `.rdx-updater-*.exe` was spawned; the calling GUI must exit now so
    /// the helper can swap the directory and relaunch the new build.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    HandoffStarted { program: PathBuf },
}

/// What a repair says while a program of the app it does not pass over runs.
const RUNNING: &str =
    "The RDX app is running: quit it before it is reinstalled. Nothing was changed.";

/// A repair refuses while the app's own programs run from `app` (its shell, its interface, etc.)
/// other than those passed over (`clients::path_occupied_except`: this process, the spared app,
/// and the processes between them).
fn refuse_while_running(app: &Path, order: &AppOrder) -> Result<(), String> {
    let Purpose::Repair { spared } = order.purpose else {
        return Ok(());
    };
    match clients::path_occupied_except(app, spared) {
        Ok(false) => Ok(()),
        Ok(true) => Err(RUNNING.to_owned()),
        Err(error) => Err(format!(
            "Could not tell whether the RDX app is running ({error}). Nothing was changed."
        )),
    }
}

/// Where a whole-app update keeps the running executable it replaced: the channel's own folder.
pub(super) fn kept_folder() -> io::Result<PathBuf> {
    Ok(install::channel_folder()?.join(install::KEPT_FOLDER))
}

fn not_writable(app: &Path, error: &io::Error) -> String {
    format!(
        "RDX is in {}, which this account cannot change ({error}). Download the new RDX from getrdx.io and put it where you keep your apps. Nothing was changed.",
        app.parent().unwrap_or(app).display()
    )
}

/// Downloads the app `order` names, validates it, and either swaps it in place (macOS/Linux and
/// Windows headless/repair) or hands it off to a detached verified updater helper (Windows GUI).
pub fn install(order: &AppOrder, output: &mut impl Write) -> Result<AppSwapResult, String> {
    install::unless_stopping()?;
    let program = install::running_program()?;
    let app = crate::app_tree::enclosing_app_of(&program)
        .ok_or_else(|| crate::app_tree::NOT_IN_APP.to_owned())?;
    let channel = install::ensure_channel_folder().map_err(|error| {
        format!("Could not prepare this account's RDX folder ({error}). Nothing was installed.")
    })?;
    let lock = install::Lock::take_at(&channel.join(install::APP_LOCK_NAME))?;
    install::still_this_build(&program, order.current)?;
    platform::refuse_unless_ours(&app)?;
    // Asked before anything is downloaded, and again just before the swap.
    refuse_while_running(&app, order)?;
    let stage = Stage::beside(&app)?;
    let download = stage.path.join("download.zip");
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&download)
        .map_err(|error| saving(&download, error))?;
    fetch::artifact(order.artifact, &mut file)?;
    file.sync_all().map_err(|error| saving(&download, error))?;
    drop(file);
    install::unless_stopping()?;
    let unpacked = stage.path.join("new");
    create_private_folder(&unpacked).map_err(|error| saving(&unpacked, error))?;
    let new_app = platform::unpack(&download, &unpacked, &app)?;
    install::unless_stopping()?;

    #[cfg(target_os = "windows")]
    if let Some(gui_pid) = order.windows_handoff_pid() {
        platform::check(&program, &app, &new_app, order, output)?;
        #[cfg(rdx_update_test_feed)]
        test_fault(std::env::var_os(TEST_FAULT).as_deref())?;
        let _previous = keep(&program)?;
        let helper_path = platform::copy_verified_updater_helper(&new_app, &channel)?;
        let stage_path = stage.persist();
        // Release the lock BEFORE spawning the detached helper so it can take `app-update.lock`
        // as soon as this GUI exits.
        drop(lock);
        if let Err(error) =
            platform::spawn_detached_updater(&helper_path, &app, &stage_path, gui_pid)
        {
            let _ = fs::remove_dir_all(&stage_path);
            let _ = fs::remove_file(&helper_path);
            return Err(error);
        }
        return Ok(AppSwapResult::HandoffStarted { program });
    }

    let _lock = lock;
    let previous = put_in_place(
        || platform::check(&program, &app, &new_app, order, output),
        || {
            refuse_while_running(&app, order)?;
            // On macOS/Linux when updating in-process from the running GUI itself, do NOT ask
            // ourselves to quit before swapping: `renamex_np` / `renameat2` atomically replaces
            // the bundle while we run, then we spawn `--reopen-app <self_pid>` and return cleanly
            // so the GUI exits.
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            if order.is_self_gui() {
                return Ok(());
            }
            close_interface(
                &app,
                clients::CLOSE_WAIT,
                &mut |path| clients::path_occupied_except(path, order.spared()),
                &mut interface::ask_to_quit,
            )
        },
        || {
            let previous = keep(&program)?;
            platform::swap(&new_app, &app, &stage.path)?;
            Ok(previous)
        },
    )?;
    Ok(AppSwapResult::Swapped(Installed { program, previous }))
}

/// Detached helper entry point for `update --apply-app-update --app-dir <app> --stage <stage>
/// [--wait-pid <pid>]`.
#[cfg(target_os = "windows")]
pub(super) fn apply_app_update(
    app_dir: &Path,
    stage_dir: &Path,
    wait_pid: Option<u32>,
) -> Result<(), String> {
    platform::apply_app_update(app_dir, stage_dir, wait_pid)
}

#[cfg(not(target_os = "windows"))]
pub(super) fn apply_app_update(
    _app_dir: &Path,
    _stage_dir: &Path,
    _wait_pid: Option<u32>,
) -> Result<(), String> {
    Err("Applying a staged app update is only used by the Windows updater helper.".to_owned())
}

/// The last steps of a whole-app update, in their order: the new app's checks, then the close
/// of the interface of the app it replaces, then the swap. A refusal at any step ends the
/// update there, before the next. The close is outside `while_replacing`, which holds what an
/// end of the process waits for: only the swap holds it, never a wait for a window.
fn put_in_place<T>(
    check: impl FnOnce() -> Result<(), String>,
    close_interface: impl FnOnce() -> Result<(), String>,
    swap: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    check()?;
    close_interface()?;
    #[cfg(rdx_update_test_feed)]
    test_fault(std::env::var_os(TEST_FAULT).as_deref())?;
    // An end of the process must not fall between the copy and the last file of the swap.
    install::while_replacing(swap)
}

/// A test build's fault of the whole-app update (`build.rs`, `emit_update_test_feed`), read from
/// this process's environment: `swap-fails` ends the update after the interface closed and
/// before anything is kept or swapped, as a swap that fails ends it with the window gone. No
/// published build reads it: `build.rs` and `scripts/publish_dev_build.sh` keep test builds
/// unpublished (`fetch::TEST_BUILD_MARKER`).
#[cfg(rdx_update_test_feed)]
const TEST_FAULT: &str = "RDX_UPDATE_TEST_FAULT";

/// The update stops where [`TEST_FAULT`] asks it to; any other value changes nothing.
#[cfg(rdx_update_test_feed)]
fn test_fault(value: Option<&std::ffi::OsStr>) -> Result<(), String> {
    if value == Some(std::ffi::OsStr::new("swap-fails")) {
        return Err(format!(
            "The update stopped before the swap because this test build was asked to ({TEST_FAULT}=swap-fails). Nothing was installed."
        ));
    }
    Ok(())
}

/// How often the update looks again whether the interface it asked to quit still runs.
const POLL: Duration = Duration::from_millis(100);

/// Asks the interface of `app`, the app being replaced, to quit through its own file, and waits
/// up to `wait` until nothing runs from it (`runs_from` its place in the tree). An app without
/// an interface, or one whose interface does not run, has nothing to close. An interface that
/// did not give way (`ask`: a join is pending in it, or no answer said it would quit) or still
/// runs when the wait ends refuses the update with [`WINDOW_BUSY`]. A process list that cannot
/// be read refuses it too, saying so, since whether the window still runs is then unknown.
/// Once rdx is closing the wait ends with [`install::CLOSING`].
fn close_interface(
    app: &Path,
    wait: Duration,
    runs_from: &mut dyn FnMut(&Path) -> io::Result<bool>,
    ask: &mut dyn FnMut(&Path) -> Asked,
) -> Result<(), String> {
    let unknown = |error: io::Error| {
        format!("Could not tell whether the RDX window is still running ({error}). Nothing was installed.")
    };
    let (Some(place), Some(program)) = (
        rdx_control::interface::place_in_app(app),
        rdx_control::interface::program_in_app(app),
    ) else {
        return Ok(());
    };
    match fs::symlink_metadata(&place) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(unknown(error)),
        Ok(_) => {}
    }
    if !runs_from(&place).map_err(unknown)? {
        return Ok(());
    }
    if ask(&program) == Asked::Kept {
        return Err(WINDOW_BUSY.to_owned());
    }
    let deadline = Instant::now() + wait;
    loop {
        install::unless_stopping()?;
        if !runs_from(&place).map_err(unknown)? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(WINDOW_BUSY.to_owned());
        }
        std::thread::sleep(POLL);
    }
}

/// The required interface executable inside `new_app`.
fn required_new_interface(new_app: &Path) -> Result<PathBuf, String> {
    let (Some(place), Some(program)) = (
        rdx_control::interface::place_in_app(new_app),
        rdx_control::interface::program_in_app(new_app),
    ) else {
        return Err(
            "This channel has no RDX interface to verify. Nothing was installed.".to_owned(),
        );
    };
    match fs::symlink_metadata(&place) {
        Ok(_) => Ok(program),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Err("The downloaded app holds no RDX interface. Nothing was installed.".to_owned())
        }
        Err(error) => Err(format!(
            "The downloaded app could not be checked ({error}). Nothing was installed."
        )),
    }
}

/// Whether the new tree's interface answers `--version` with the line of the build the
/// manifest names, under its own name (`interface::version_line`).
fn interface_answers(program: &Path, published: &str) -> Result<(), String> {
    let expected = interface::version_line(published).ok_or_else(|| {
        format!(
            "The published build {published} names no interface to check. Nothing was installed."
        )
    })?;
    install::program_answers(program, "rdx-interface", &expected)
}

/// Whether this account may change `path`, asked of the system before anything is
/// downloaded; the swap itself still answers for the change.
pub(super) fn writable(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let text = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "the path holds a NUL"))?;
        // SAFETY: a NUL-terminated path that outlives the call.
        if unsafe { libc::access(text.as_ptr(), libc::W_OK) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let probe = path.join(format!(".rdx-probe-{}", std::process::id()));
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)?;
        fs::remove_file(&probe)
    }
}

fn saving(path: &Path, error: io::Error) -> String {
    format!(
        "Could not write {} ({error}). Nothing was installed.",
        path.display()
    )
}

/// Keeps a copy of the running program in the kept folder, in place of an older one.
fn keep(program: &Path) -> Result<PathBuf, String> {
    let unkept = |error: io::Error| {
        format!("Could not keep a copy of the running rdx ({error}). Nothing was installed.")
    };
    let kept = kept_folder().map_err(unkept)?;
    make_private_folder(&kept).map_err(unkept)?;
    let name = program.file_name().unwrap_or_default();
    let previous = kept.join(name);
    let keeping = kept.join(format!(".keeping-{}", std::process::id()));
    let _ = fs::remove_file(&keeping);
    let copied = fs::copy(program, &keeping).and_then(|_| {
        // Windows refuses to rename over a file; an older kept copy that still runs stays.
        if cfg!(windows) {
            let _ = fs::remove_file(&previous);
        }
        fs::rename(&keeping, &previous)
    });
    if let Err(error) = copied {
        let _ = fs::remove_file(&keeping);
        return Err(unkept(error));
    }
    Ok(previous)
}

fn create_private_folder(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(windows)]
    {
        super::dir_swap::create_windows_private_folder(path)
    }
    #[cfg(not(any(unix, windows)))]
    fs::create_dir(path)
}

fn make_private_folder(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            #[cfg(unix)]
            install::verify_private_folder(&metadata)?;
            return Ok(());
        }
        Ok(_) => return Err(io::Error::other("the kept folder is not a folder")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    create_private_folder(path)
}

/// This update's own folder beside the app, removed with whatever is left in it (the old
/// app, after a swap) however the update ends unless [`Stage::persist`] disarms cleanup for
/// the Windows detached updater helper.
struct Stage {
    path: PathBuf,
    cleanup_on_drop: bool,
}

impl Stage {
    fn beside(app: &Path) -> Result<Self, String> {
        let parent = app.parent().ok_or_else(|| {
            format!(
                "{} is not in a folder. Nothing was installed.",
                app.display()
            )
        })?;
        let nonce = rdx_control::nonce().map_err(|error| saving(parent, error))?;
        let path = parent.join(format!(
            "{}{}-{nonce}",
            super::STAGE_DIR_PREFIX,
            std::process::id()
        ));
        create_private_folder(&path).map_err(|error| match error.kind() {
            io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
                not_writable(app, &error)
            }
            _ => saving(&path, error),
        })?;
        Ok(Self {
            path,
            cleanup_on_drop: true,
        })
    }

    #[cfg(target_os = "windows")]
    fn persist(mut self) -> PathBuf {
        self.cleanup_on_drop = false;
        self.path.clone()
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if self.cleanup_on_drop {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// Pre-validates every entry of a macOS app zip before `/usr/bin/ditto` unpacks it: rejects
/// `..`, absolute paths, NULs, backslashes, symlinks, special file types, oversized archives,
/// and entries outside a single top-level `.app` bundle (plus optional `__MACOSX` metadata).
#[cfg(any(target_os = "macos", test))]
fn validate_macos_app_zip(archive: impl io::Read + io::Seek) -> Result<(), String> {
    const MAX_ENTRIES: usize = 10_000;
    const MAX_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;
    const UNSAFE: &str =
        "The downloaded app archive holds an unsafe or unexpected entry. Nothing was installed.";
    let mut archive = zip::ZipArchive::new(archive).map_err(|error| {
        format!("The downloaded app could not be unpacked ({error}). Nothing was installed.")
    })?;
    if archive.len() > MAX_ENTRIES {
        return Err(
            "The downloaded app archive holds too many entries. Nothing was installed.".into(),
        );
    }
    let mut app_root: Option<String> = None;
    let mut total_bytes = 0u64;
    for index in 0..archive.len() {
        let file = archive.by_index(index).map_err(|error| {
            format!("The downloaded app could not be unpacked ({error}). Nothing was installed.")
        })?;
        if file.is_symlink() {
            return Err(UNSAFE.into());
        }
        if let Some(mode) = file.unix_mode() {
            let file_type = mode & 0o170000;
            if file_type != 0 && file_type != 0o100000 && file_type != 0o040000 {
                return Err(UNSAFE.into());
            }
        }
        let name = std::str::from_utf8(file.name_raw()).map_err(|_| UNSAFE.to_owned())?;
        if name.is_empty() || name.starts_with('/') || name.contains('\0') || name.contains('\\') {
            return Err(UNSAFE.into());
        }
        let trimmed = name.strip_suffix('/').unwrap_or(name);
        if trimmed.is_empty() {
            return Err(UNSAFE.into());
        }
        let mut parts = trimmed.split('/');
        let first = parts.next().ok_or_else(|| UNSAFE.to_owned())?;
        for part in std::iter::once(first).chain(parts) {
            if part.is_empty() || part == "." || part == ".." {
                return Err(UNSAFE.into());
            }
        }
        if first == "__MACOSX" {
            // ditto -c -k emits AppleDouble metadata beside the bundle.
        } else if first.len() > ".app".len() && first.ends_with(".app") {
            match &app_root {
                Some(existing) if existing != first => return Err(UNSAFE.into()),
                None => app_root = Some(first.to_owned()),
                Some(_) => {}
            }
        } else {
            return Err(UNSAFE.into());
        }
        total_bytes = total_bytes.saturating_add(file.size());
        if total_bytes > MAX_TOTAL_BYTES {
            return Err(
                "The downloaded app archive is larger than rdx update takes. Nothing was installed."
                    .into(),
            );
        }
    }
    if app_root.is_none() {
        return Err(
            "The downloaded archive does not hold exactly one app. Nothing was installed.".into(),
        );
    }
    Ok(())
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    /// Refuses an app this account cannot change. Standalone `~/.local/bin/rdx` never blocks
    /// in-app self-updates.
    pub(super) fn refuse_unless_ours(app: &Path) -> Result<(), String> {
        for path in [Some(app), app.parent()].into_iter().flatten() {
            writable(path).map_err(|error| not_writable(app, &error))?;
        }
        Ok(())
    }

    /// Unpacks with the system's own `ditto`, which keeps a bundle's signature, attributes
    /// and links as Finder does, and returns the one app the archive holds. Every zip entry
    /// is validated before `ditto` is invoked.
    pub(super) fn unpack(download: &Path, into: &Path, app: &Path) -> Result<PathBuf, String> {
        let file = fs::File::open(download).map_err(|error| saving(download, error))?;
        validate_macos_app_zip(io::BufReader::new(file))?;
        let status = std::process::Command::new("/usr/bin/ditto")
            .args(["-x", "-k", "--noqtn"])
            .arg(download)
            .arg(into)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map_err(|error| {
                format!(
                    "The downloaded app could not be unpacked ({error}). Nothing was installed."
                )
            })?;
        if !status.success() {
            return Err("The downloaded app could not be unpacked. Nothing was installed.".into());
        }
        let apps: Vec<PathBuf> = fs::read_dir(into)
            .map_err(|error| saving(into, error))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "app"))
            .collect();
        match <[PathBuf; 1]>::try_from(apps) {
            Ok([found]) if fs::symlink_metadata(&found).is_ok_and(|meta| meta.is_dir()) => {
                let _ = app;
                Ok(found)
            }
            _ => Err(
                "The downloaded archive does not hold exactly one app. Nothing was installed."
                    .into(),
            ),
        }
    }

    pub(super) fn check(
        program: &Path,
        app: &Path,
        new_app: &Path,
        order: &AppOrder,
        output: &mut impl Write,
    ) -> Result<(), String> {
        let failed = |error: io::Error| {
            format!("The downloaded app did not pass its checks ({error}). Nothing was installed.")
        };
        crate::installed::validate_new_app(new_app, order.version).map_err(failed)?;
        let interface = required_new_interface(new_app)?;
        crate::installed::validate_new_interface(new_app).map_err(failed)?;
        // Hold the new counterpart of the currently running executable (e.g. `RDX Interface` or
        // `RDX`) to this running binary's code-signing requirement / team.
        let counterpart = program
            .strip_prefix(app)
            .ok()
            .map(|rel| new_app.join(rel))
            .filter(|path| path.is_file())
            .unwrap_or_else(|| interface.clone());
        install::signature::check(program, &counterpart, output)?;
        interface_answers(&interface, order.published)
    }

    /// Swaps the new bundle and the running one in one step; the old one is left in the
    /// stage, which is removed as the update returns.
    pub(super) fn swap(new_app: &Path, app: &Path, _stage: &Path) -> Result<(), String> {
        let text = |path: &Path| CString::new(path.as_os_str().as_bytes()).ok();
        let (Some(from), Some(to)) = (text(new_app), text(app)) else {
            return Err(
                "The app's path cannot be named to the system. Nothing was installed.".into(),
            );
        };
        // SAFETY: both are NUL-terminated paths that outlive the call.
        if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_SWAP) } != 0 {
            let error = io::Error::last_os_error();
            return Err(match error.kind() {
                io::ErrorKind::PermissionDenied => not_writable(app, &error),
                _ => format!(
                    "Could not put the new app in place of {} ({error}). The running one is unchanged.",
                    app.display()
                ),
            });
        }
        if let Some(parent) = app.parent() {
            let _ = fs::File::open(parent).and_then(|folder| folder.sync_all());
        }
        Ok(())
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::super::{dir_swap, handover};
    use super::*;
    use rdx_control::interface::{UpdateFailure, UPDATE_FAILED_ARG};
    use std::os::windows::ffi::OsStrExt;

    const APP_EXECUTABLE: &str = "rdx-app-windows.exe";
    const WAIT_GUI_TIMEOUT_MS: u32 = 15_000;

    /// Refuses an app folder this account cannot change.
    pub(super) fn refuse_unless_ours(app: &Path) -> Result<(), String> {
        for path in [Some(app), app.parent()].into_iter().flatten() {
            writable(path).map_err(|error| not_writable(app, &error))?;
        }
        Ok(())
    }

    pub(super) fn unpack(download: &Path, into: &Path, app: &Path) -> Result<PathBuf, String> {
        dir_swap::remove_left_aside(app);
        let file = fs::File::open(download).map_err(|error| saving(download, error))?;
        super::super::archive::extract_tree_zip(io::BufReader::new(file), into)?;
        Ok(into.to_owned())
    }

    pub(super) fn check(
        program: &Path,
        _app: &Path,
        new_app: &Path,
        order: &AppOrder,
        _output: &mut impl Write,
    ) -> Result<(), String> {
        crate::windows_app_install::new_app_at(new_app, order.version).map_err(|error| {
            format!("The downloaded app did not pass its checks ({error}). Nothing was installed.")
        })?;
        let interface = required_new_interface(new_app)?;
        let app_exe = new_app.join(APP_EXECUTABLE);
        verify_authenticode_if_current_signed(program, &[&app_exe, &interface])?;
        interface_answers(&interface, order.published)
    }

    /// Checks whether `path` carries a valid Windows Authenticode signature via `WinVerifyTrust`.
    fn has_valid_authenticode(path: &Path) -> bool {
        use std::ptr::null_mut;
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Security::WinTrust::{
            WinVerifyTrust, WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0,
            WINTRUST_FILE_INFO, WTD_CHOICE_FILE, WTD_REVOCATION_CHECK_NONE, WTD_REVOKE_NONE,
            WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE,
        };

        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut file_info = WINTRUST_FILE_INFO {
            cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
            pcwszFilePath: wide.as_ptr(),
            hFile: null_mut(),
            pgKnownSubject: null_mut(),
        };
        let mut data = WINTRUST_DATA {
            cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
            pPolicyCallbackData: null_mut(),
            pSIPClientData: null_mut(),
            dwUIChoice: WTD_UI_NONE,
            fdwRevocationChecks: WTD_REVOKE_NONE,
            dwUnionChoice: WTD_CHOICE_FILE,
            Anonymous: WINTRUST_DATA_0 {
                pFile: &mut file_info,
            },
            dwStateAction: WTD_STATEACTION_VERIFY,
            hWVTStateData: null_mut(),
            pwszURLReference: null_mut(),
            dwProvFlags: WTD_REVOCATION_CHECK_NONE,
            dwUIContext: 0,
            pSignatureSettings: null_mut(),
        };
        let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        // SAFETY: all structs carry exact `cbStruct`, `wide` outlives both calls, and `CLOSE`
        // releases any state data allocated during `VERIFY`.
        let status = unsafe {
            WinVerifyTrust(
                INVALID_HANDLE_VALUE,
                &mut action,
                (&mut data as *mut WINTRUST_DATA).cast(),
            )
        };
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        unsafe {
            WinVerifyTrust(
                INVALID_HANDLE_VALUE,
                &mut action,
                (&mut data as *mut WINTRUST_DATA).cast(),
            );
        }
        status == 0
    }

    /// When the running binary is Authenticode-signed, require every downloaded executable in
    /// `candidates` to also pass `WinVerifyTrust`. Unsigned development builds rely on the
    /// Ed25519-signed manifest + SHA-256 archive verification.
    fn verify_authenticode_if_current_signed(
        current: &Path,
        candidates: &[&Path],
    ) -> Result<(), String> {
        if !has_valid_authenticode(current) {
            return Ok(());
        }
        for candidate in candidates {
            if !has_valid_authenticode(candidate) {
                return Err(format!(
                    "The downloaded {} does not have a valid Windows signature. Nothing was installed.",
                    candidate
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                ));
            }
        }
        Ok(())
    }

    /// Copies the verified `stage\new\rdx-interface.exe` to
    /// `%LOCALAPPDATA%\RDX\<channel>\.rdx-updater-<pid>-<nonce>.exe`.
    pub(super) fn copy_verified_updater_helper(
        new_app: &Path,
        channel: &Path,
    ) -> Result<PathBuf, String> {
        let interface = required_new_interface(new_app)?;
        let nonce = rdx_control::nonce().map_err(|error| saving(channel, error))?;
        let helper = channel.join(format!(
            "{}{}-{nonce}.exe",
            super::super::WINDOWS_UPDATER_HELPER_PREFIX,
            std::process::id()
        ));
        fs::copy(&interface, &helper).map_err(|error| saving(&helper, error))?;
        Ok(helper)
    }

    /// Spawns the detached windowless helper `.rdx-updater-*.exe` so the GUI can exit cleanly.
    pub(super) fn spawn_detached_updater(
        helper: &Path,
        app_dir: &Path,
        stage_dir: &Path,
        wait_pid: u32,
    ) -> Result<(), String> {
        use std::process::Stdio;
        let mut cmd = rdx_windows_lifetime::detached_windowless_command(helper);
        cmd.args([
            std::ffi::OsStr::new("update"),
            std::ffi::OsStr::new(super::super::APPLY_APP_UPDATE),
            std::ffi::OsStr::new(super::super::APP_DIR_ARG),
            app_dir.as_os_str(),
            std::ffi::OsStr::new(super::super::STAGE_ARG),
            stage_dir.as_os_str(),
            std::ffi::OsStr::new(super::super::WAIT_PID_ARG),
            std::ffi::OsStr::new(&wait_pid.to_string()),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        cmd.spawn().map(|_| ()).map_err(|error| {
            format!("Could not start the RDX updater helper ({error}). Nothing was installed.")
        })
    }

    /// Waits for `pid` to exit via `WaitForSingleObject(handle, 15_000)`.
    fn wait_for_pid(pid: u32) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
        };
        // SAFETY: `OpenProcess` returns a handle we own and close unconditionally.
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            return;
        }
        unsafe {
            WaitForSingleObject(handle, WAIT_GUI_TIMEOUT_MS);
            CloseHandle(handle);
        }
    }

    /// Shows a native Windows error dialog when relaunching the updated interface fails so the
    /// error is never silently dropped.
    fn show_error_dialog(message: &str) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        let wide = |text: &str| text.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        let body = wide(message);
        let title = wide("RDX Update");
        // SAFETY: both pointers are NUL-terminated UTF-16 buffers that outlive the call.
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                body.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }

    /// Launches `<app>\rdx-interface.exe` (passing `--update-failed <kind>` on rollback),
    /// surfacing any spawn error via `MessageBoxW`.
    fn relaunch_interface(app_dir: &Path, failure: Option<UpdateFailure>) -> Result<(), String> {
        use std::process::Stdio;
        let interface = rdx_control::interface::program_in_app(app_dir).ok_or_else(|| {
            let msg =
                "RDX could not locate its interface after updating. Open RDX from the Start menu.";
            show_error_dialog(msg);
            msg.to_owned()
        })?;
        let mut cmd = rdx_windows_lifetime::windowless_command(&interface);
        cmd.current_dir(app_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(kind) = failure {
            cmd.args([UPDATE_FAILED_ARG, kind.word()]);
        }
        cmd.spawn().map(|_| ()).map_err(|error| {
            let msg = format!(
                "RDX finished updating, but could not reopen automatically ({error}). Open RDX from the Start menu."
            );
            show_error_dialog(&msg);
            msg
        })
    }

    /// Runs inside the detached `.rdx-updater-*.exe` helper:
    /// 1. Waits for `wait_pid` via `WaitForSingleObject(handle, 15_000)`.
    /// 2. Acquires `app-update.lock`.
    /// 3. Asks `<app>\rdx-app-windows.exe` to quit if running and waits until `path_occupied(<app>)`
    ///    clears.
    /// 4. Performs atomic 2-rename directory swap (falling back to manifest-last file swap only
    ///    if a persistent external handle blocks dir rename), deletes `stage_dir`.
    /// 5. Moves any running background host onto the new build.
    /// 6. Unconditionally relaunches `<app>\rdx-interface.exe` (with `--update-failed <kind>`
    ///    on rollback, showing `MessageBoxW` on spawn failure).
    pub(super) fn apply_app_update(
        app_dir: &Path,
        stage_dir: &Path,
        wait_pid: Option<u32>,
    ) -> Result<(), String> {
        if let Some(pid) = wait_pid {
            wait_for_pid(pid);
        }
        let channel = install::ensure_channel_folder().map_err(|error| {
            let _ = relaunch_interface(app_dir, Some(UpdateFailure::Failed));
            format!("Could not prepare this account's RDX folder ({error}).")
        })?;
        let _lock = match install::Lock::take_at(&channel.join(install::APP_LOCK_NAME)) {
            Ok(lock) => lock,
            Err(error) => {
                let _ = fs::remove_dir_all(stage_dir);
                let _ = relaunch_interface(app_dir, Some(UpdateFailure::Failed));
                return Err(error);
            }
        };

        // Close sibling viewer shell if running from `<app>` and wait for processes in `<app>` to exit.
        let app_exe = app_dir.join(APP_EXECUTABLE);
        if clients::path_occupied(app_dir).unwrap_or(false) {
            if app_exe.is_file() {
                let _ = clients::request_quit(&app_exe);
            }
            clients::wait_until_clear(&[app_dir.to_path_buf()], clients::CLOSE_WAIT, &mut || false);
        }

        let new_app = stage_dir.join("new");
        let swap_outcome = dir_swap::swap_directory_or_files(&new_app, app_dir, stage_dir);
        let _ = fs::remove_dir_all(stage_dir);

        match swap_outcome {
            Ok(()) => {
                if let Some(new_interface) = rdx_control::interface::program_in_app(app_dir) {
                    let _ = handover::move_running_host(
                        &new_interface,
                        handover::After::Installed,
                        &mut io::sink(),
                    );
                }
                relaunch_interface(app_dir, None)
            }
            Err(swap_err) => {
                let failure = match swap_err.kind {
                    dir_swap::SwapErrorKind::PermissionDenied => UpdateFailure::FolderLocked,
                    _ => UpdateFailure::Failed,
                };
                let _ = relaunch_interface(app_dir, Some(failure));
                Err(swap_err.into_update_message(app_dir))
            }
        }
    }

    /// Synchronous swap (used for headless remote updates and Repair).
    pub(super) fn swap(new_app: &Path, app: &Path, stage: &Path) -> Result<(), String> {
        dir_swap::swap_directory_or_files(new_app, app, stage)
            .map_err(|error| error.into_update_message(app))
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    /// The one folder the published archive holds: the app's.
    const TOP: &str = "RDX";

    /// Refuses an app this account cannot change: one a system package put in place, which
    /// the package manager updates.
    pub(super) fn refuse_unless_ours(app: &Path) -> Result<(), String> {
        for path in [Some(app), app.parent()].into_iter().flatten() {
            if let Err(error) = writable(path) {
                return Err(if app.starts_with("/usr") || app.starts_with("/opt") {
                    format!(
                        "RDX in {} was installed by the system's package manager, which updates it: install the new RDX package from getrdx.io. Nothing was changed.",
                        app.display()
                    )
                } else {
                    not_writable(app, &error)
                });
            }
        }
        Ok(())
    }

    /// Unpacks the archive's one folder, `RDX`, and returns it.
    pub(super) fn unpack(download: &Path, into: &Path, _app: &Path) -> Result<PathBuf, String> {
        let file = fs::File::open(download).map_err(|error| saving(download, error))?;
        let files = super::super::archive::extract_tree_tar_gz(io::BufReader::new(file), into)?;
        if !files.iter().all(|path| path.starts_with(TOP)) {
            return Err(
                "The downloaded archive does not hold exactly one app. Nothing was installed."
                    .into(),
            );
        }
        Ok(into.join(TOP))
    }

    pub(super) fn check(
        _program: &Path,
        _app: &Path,
        new_app: &Path,
        order: &AppOrder,
        _output: &mut impl Write,
    ) -> Result<(), String> {
        crate::component::validate_new_app(new_app, order.version).map_err(|error| {
            format!("The downloaded app did not pass its checks ({error}). Nothing was installed.")
        })?;
        let interface = required_new_interface(new_app)?;
        let app_program = new_app.join(crate::component::LINUX_APP_EXECUTABLE);
        for program in [&app_program, &interface] {
            if !rdx_session::lan::app_cli::is_trusted(program) {
                return Err("The downloaded app was unpacked in a folder others can change. Nothing was installed.".into());
            }
        }
        interface_answers(&interface, order.published)
    }

    /// Exchanges the new folder and the running one in one step; the old one is left in the
    /// stage, which is removed as the update returns.
    pub(super) fn swap(new_app: &Path, app: &Path, _stage: &Path) -> Result<(), String> {
        let text = |path: &Path| CString::new(path.as_os_str().as_bytes()).ok();
        let (Some(from), Some(to)) = (text(new_app), text(app)) else {
            return Err(
                "The app's path cannot be named to the system. Nothing was installed.".into(),
            );
        };
        // SAFETY: both are NUL-terminated paths that outlive the call.
        let exchanged = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_EXCHANGE,
            )
        };
        if exchanged != 0 {
            let error = io::Error::last_os_error();
            return Err(match error.kind() {
                io::ErrorKind::PermissionDenied => not_writable(app, &error),
                _ => format!(
                    "Could not put the new app in place of {} ({error}). The running one is unchanged.",
                    app.display()
                ),
            });
        }
        if let Some(parent) = app.parent() {
            let _ = fs::File::open(parent).and_then(|folder| folder.sync_all());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "rdx-app-swap-{name}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
            }
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(target_os = "linux")]
    fn start_waiting_copy(path: &Path) -> std::process::Child {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::copy("/bin/sh", path).unwrap();
        crate::start_waiting_shell(path).unwrap()
    }

    #[cfg(not(target_os = "linux"))]
    /// Starts a copy of a program that waits about 30 seconds, at `path` in the app.
    fn start_waiting_copy(path: &Path) -> std::process::Child {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        #[cfg(windows)]
        let (program, args) = {
            let system = std::env::var_os("SystemRoot").expect("SystemRoot is set");
            let program = PathBuf::from(system).join(r"System32\PING.EXE");
            (program, &["-n", "30", "127.0.0.1"][..])
        };
        #[cfg(unix)]
        let (program, args) = (PathBuf::from("/bin/sleep"), &["30"][..]);
        fs::copy(program, path).unwrap();
        std::process::Command::new(path)
            .args(args)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }

    /// A repair refuses while any program of the app runs that is not spared, while an update
    /// proceeds (closing the interface before swap).
    #[test]
    fn a_repair_refuses_while_an_unspared_program_of_the_app_runs() {
        let app = Folder::new("refuse-running");
        let artifact = Artifact {
            key: "app".to_owned(),
            url: reqwest::Url::parse("https://example.invalid/app.zip").unwrap(),
            sha256: "0".repeat(64),
            size: 1,
        };
        let order = AppOrder {
            artifact: &artifact,
            version: "1.0.0",
            published: "rdx 1.0.0",
            current: "rdx 1.0.0",
            purpose: Purpose::Repair { spared: None },
        };
        assert_eq!(refuse_while_running(&app.0, &order), Ok(()));
        let mut child = start_waiting_copy(&app.0.join("programs").join("app-program"));
        let beside_another = refuse_while_running(&app.0, &order);
        let update = AppOrder {
            purpose: Purpose::Update { handoff_pid: None },
            ..order
        };
        let updating = refuse_while_running(&app.0, &update);
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(beside_another, Err(RUNNING.to_owned()));
        assert_eq!(updating, Ok(()));
    }

    /// The new app is checked, then the interface of the app it replaces is closed, then the
    /// two are swapped: a refusal at a step ends the update there, so an app that failed its
    /// checks never closes the window, and one whose window did not close is never swapped.
    #[test]
    fn the_swap_comes_only_after_the_checks_and_the_interfaces_close() {
        let refused = || Err::<(), String>("refused".to_owned());
        for (check_fails, close_fails, expected) in [
            (true, false, vec!["check"]),
            (false, true, vec!["check", "close"]),
            (false, false, vec!["check", "close", "swap"]),
        ] {
            let steps = std::cell::RefCell::new(Vec::new());
            let step = |name: &'static str, fails: bool| {
                steps.borrow_mut().push(name);
                if fails {
                    refused()
                } else {
                    Ok(())
                }
            };
            let result = put_in_place(
                || step("check", check_fails),
                || step("close", close_fails),
                || step("swap", false),
            );
            assert_eq!(result.is_ok(), !check_fails && !close_fails);
            assert_eq!(steps.into_inner(), expected);
        }
    }

    #[cfg(rdx_update_test_feed)]
    #[test]
    fn a_test_fault_fails_the_update_after_the_close_and_before_the_swap() {
        super::super::run_alone(module_path!(), "test_fault_alone");
    }

    #[cfg(rdx_update_test_feed)]
    #[test]
    #[ignore = "sets this process's RDX_UPDATE_TEST_FAULT: run alone by the test before it"]
    fn test_fault_alone() {
        if !super::super::is_alone() {
            return;
        }
        for (value, expected) in [
            (None, vec!["check", "close", "swap"]),
            (Some("swap-fails"), vec!["check", "close"]),
            (Some("swap-fails "), vec!["check", "close", "swap"]),
            (Some("close-fails"), vec!["check", "close", "swap"]),
        ] {
            match value {
                Some(value) => std::env::set_var("RDX_UPDATE_TEST_FAULT", value),
                None => std::env::remove_var("RDX_UPDATE_TEST_FAULT"),
            }
            let steps = std::cell::RefCell::new(Vec::new());
            let step = |name: &'static str| {
                steps.borrow_mut().push(name);
                Ok(())
            };
            let result = put_in_place(|| step("check"), || step("close"), || step("swap"));
            assert_eq!(steps.into_inner(), expected, "{value:?}");
            if expected.len() == 2 {
                let said = result.unwrap_err();
                assert!(
                    said.contains("test") && said.ends_with("Nothing was installed."),
                    "{said}"
                );
            } else {
                assert_eq!(result, Ok(()), "{value:?}");
            }
        }
        std::env::remove_var("RDX_UPDATE_TEST_FAULT");
    }

    #[cfg(unix)]
    fn with_interface(app: &Path, line: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let program = rdx_control::interface::program_in_app(app).unwrap();
        fs::create_dir_all(program.parent().unwrap()).unwrap();
        fs::write(&program, format!("#!/bin/sh\nprintf '%s\\n' '{line}'\n")).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        program
    }

    #[cfg(unix)]
    #[test]
    fn the_interface_of_the_app_being_replaced_must_close_before_the_swap() {
        let without = Folder::new("close-without");
        let with = Folder::new("close-with");
        let program = with_interface(&with.0, "");
        let place = rdx_control::interface::place_in_app(&with.0).unwrap();
        #[derive(Debug, PartialEq)]
        enum Ends {
            Closed,
            Busy,
            Unknown,
        }
        struct Case<'a> {
            app: &'a Folder,
            runs: Vec<io::Result<bool>>,
            answer: Option<Asked>,
            wait: Duration,
            ends: Ends,
        }
        let case = |app, runs, answer, wait, ends| Case {
            app,
            runs,
            answer,
            wait,
            ends,
        };
        let long = Duration::from_secs(60);
        let unreadable = || Err(io::Error::other("no process list"));
        let cases = [
            case(&without, vec![], None, Duration::ZERO, Ends::Closed),
            case(&with, vec![Ok(false)], None, Duration::ZERO, Ends::Closed),
            case(&with, vec![Ok(true)], Some(Asked::Kept), long, Ends::Busy),
            case(
                &with,
                vec![Ok(true), Ok(true), Ok(true), Ok(false)],
                Some(Asked::GaveWay),
                long,
                Ends::Closed,
            ),
            case(
                &with,
                vec![Ok(true), Ok(true)],
                Some(Asked::GaveWay),
                Duration::ZERO,
                Ends::Busy,
            ),
            case(
                &with,
                vec![unreadable()],
                None,
                Duration::ZERO,
                Ends::Unknown,
            ),
        ];
        for Case {
            app,
            runs,
            answer,
            wait,
            ends,
        } in cases
        {
            let label = format!("{runs:?} {answer:?}");
            let mut runs = runs.into_iter();
            let mut asked = Vec::new();
            let result = close_interface(
                &app.0,
                wait,
                &mut |path| {
                    assert_eq!(path, place, "{label}");
                    runs.next()
                        .unwrap_or_else(|| panic!("looked once too often: {label}"))
                },
                &mut |path| {
                    asked.push(path.to_owned());
                    answer.unwrap_or_else(|| panic!("asked: {label}"))
                },
            );
            assert!(runs.next().is_none(), "not looked at enough: {label}");
            assert_eq!(asked.len(), usize::from(answer.is_some()), "{label}");
            assert!(asked.iter().all(|path| *path == program), "{label}");
            let ended = match &result {
                Ok(()) => Ends::Closed,
                Err(error) if error == WINDOW_BUSY => Ends::Busy,
                Err(error) if error.contains("no process list") => Ends::Unknown,
                Err(error) => panic!("{label}: {error}"),
            };
            assert_eq!(ended, ends, "{label}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_wait_for_the_interface_ends_once_rdx_is_closing() {
        super::super::run_alone(module_path!(), "closing_alone");
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "stops this process's updates: run alone by the test before it"]
    fn closing_alone() {
        if !super::super::is_alone() {
            return;
        }
        let app = Folder::new("close-closing");
        with_interface(&app.0, "");
        let mut looks = 0;
        let result = close_interface(
            &app.0,
            Duration::from_secs(5),
            &mut |_| {
                looks += 1;
                Ok(true)
            },
            &mut |_| {
                install::stop();
                Asked::GaveWay
            },
        );
        assert_eq!(result, Err(install::CLOSING.to_owned()));
        assert_eq!(looks, 1, "looked again once rdx was closing");
    }

    /// A new tree must carry an interface that answers `--version` with the published build's
    /// line under `rdx-interface`.
    #[cfg(unix)]
    #[test]
    fn a_new_interface_is_required_and_must_answer_as_the_published_build() {
        let published = "rdx 0.2.0 (development 0123456789ab)";
        let without = Folder::new("new-without");
        let right = Folder::new("new-right");
        let wrong = Folder::new("new-wrong");
        let right_program =
            with_interface(&right.0, "rdx-interface 0.2.0 (development 0123456789ab)");
        with_interface(&wrong.0, published);
        assert!(required_new_interface(&without.0).is_err());
        assert_eq!(required_new_interface(&right.0), Ok(right_program.clone()));
        assert_eq!(interface_answers(&right_program, published), Ok(()));
        let wrong_program = required_new_interface(&wrong.0).unwrap();
        let refused = interface_answers(&wrong_program, published).unwrap_err();
        assert!(refused.contains("rdx-interface"), "{refused}");
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_this_account_cannot_change_is_found_before_the_download() {
        use std::os::unix::fs::PermissionsExt;
        let folder = Folder::new("writable");
        assert!(writable(&folder.0).is_ok());
        fs::set_permissions(&folder.0, fs::Permissions::from_mode(0o500)).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            assert!(writable(&folder.0).is_err());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_linux_swap_exchanges_the_two_folders() {
        let stage = Folder::new("linux-stage");
        let app = stage.0.join("app");
        let new = stage.0.join("new");
        for (folder, body) in [(&app, "old"), (&new, "new")] {
            fs::create_dir(folder).unwrap();
            fs::write(folder.join("rdx-interface"), body).unwrap();
        }
        platform::swap(&new, &app, &stage.0).unwrap();
        assert_eq!(
            fs::read_to_string(app.join("rdx-interface")).unwrap(),
            "new"
        );
        assert_eq!(
            fs::read_to_string(new.join("rdx-interface")).unwrap(),
            "old"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_linux_app_a_package_installed_is_left_to_the_package_manager() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let refused = platform::refuse_unless_ours(Path::new("/usr/lib/rdx")).unwrap_err();
        assert!(refused.contains("package manager"), "{refused}");
    }

    #[test]
    fn stage_beside_creates_unique_randomized_directories() {
        let parent = Folder::new("stage-random");
        let app = parent.0.join("RDX.app");
        fs::create_dir(&app).unwrap();
        let first = Stage::beside(&app).unwrap();
        let second = Stage::beside(&app).unwrap();
        assert_ne!(first.path, second.path);
        assert!(first.path.is_dir());
        assert!(second.path.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::symlink_metadata(&first.path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o077,
                0
            );
        }
    }

    #[test]
    fn macos_app_zip_validation_accepts_bundle_and_rejects_unsafe_entries() {
        use std::io::Cursor;
        use zip::write::SimpleFileOptions;
        let build_zip = |entries: &[(&str, &[u8])]| {
            let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
            let opts = SimpleFileOptions::default();
            for (name, data) in entries {
                if name.ends_with('/') {
                    writer.add_directory(*name, opts).unwrap();
                } else {
                    writer.start_file(*name, opts).unwrap();
                    writer.write_all(data).unwrap();
                }
            }
            writer.finish().unwrap().into_inner()
        };

        let good = build_zip(&[
            ("RDX.app/", b""),
            ("RDX.app/Contents/Info.plist", b"<plist/>"),
            ("__MACOSX/RDX.app/Contents/._Info.plist", b"meta"),
        ]);
        assert_eq!(validate_macos_app_zip(Cursor::new(good)), Ok(()));

        for (label, archive) in [
            ("empty", build_zip(&[])),
            (
                "traversal",
                build_zip(&[("RDX.app/Contents/../../evil", b"x")]),
            ),
            ("absolute", build_zip(&[("/etc/passwd", b"x")])),
            ("nul", build_zip(&[("RDX.app/Contents/bad\0name", b"x")])),
            (
                "backslash",
                build_zip(&[("RDX.app\\Contents\\Info.plist", b"x")]),
            ),
            (
                "unexpected_top_level",
                build_zip(&[("RDX.app/Contents/Info.plist", b"x"), ("evil.sh", b"x")]),
            ),
            (
                "two_apps",
                build_zip(&[("A.app/a", b"x"), ("B.app/b", b"x")]),
            ),
        ] {
            assert!(
                validate_macos_app_zip(Cursor::new(archive)).is_err(),
                "{label}"
            );
        }

        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .add_symlink(
                "RDX.app/Contents/evil",
                "/etc/passwd",
                SimpleFileOptions::default(),
            )
            .unwrap();
        let symlink_zip = writer.finish().unwrap().into_inner();
        assert!(validate_macos_app_zip(Cursor::new(symlink_zip)).is_err());
    }
}
