use rdx_control::invalid;
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Output},
    thread,
    time::{Duration, Instant},
};

const SYSTEMCTL: &str = "/usr/bin/systemctl";
const SYSTEMD_RUN: &str = "/usr/bin/systemd-run";
const LOGINCTL: &str = "/usr/bin/loginctl";
/// The user target a GNOME session holds active while it runs, and stops when it ends.
const GRAPHICAL_SESSION: &str = "graphical-session.target";

/// The installed host's folder, as `component::Component::app_name` names it.
fn host_component_name() -> io::Result<&'static str> {
    let arm = cfg!(target_arch = "aarch64");
    match (rdx_control::CHANNEL, arm) {
        ("development", false) => Ok("rdx-host-development-linux-x64"),
        ("development", true) => Ok("rdx-host-development-linux-arm64"),
        ("release", false) => Ok("rdx-host-linux-x64"),
        ("release", true) => Ok("rdx-host-linux-arm64"),
        _ => Err(invalid("unsupported RDX build channel")),
    }
}

/// The desktop session a host started from here shares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopSession {
    /// GNOME on X11, which holds `graphical-session.target` active while it runs.
    GnomeX11,
    /// A Wayland session. GNOME and KDE hold `graphical-session.target` active; a wlroots
    /// compositor such as labwc may not, and a host there ends with its compositor.
    Wayland,
}

impl DesktopSession {
    /// The variables a host started from here is given from this command's environment, by
    /// name: the ones of this kind of session that are set.
    fn variable_names(self) -> Vec<&'static str> {
        let names: &[&'static str] = match self {
            Self::GnomeX11 => &[
                "DISPLAY",
                "XAUTHORITY",
                "XDG_SESSION_TYPE",
                "XDG_CURRENT_DESKTOP",
            ],
            Self::Wayland => &["WAYLAND_DISPLAY", "XDG_SESSION_TYPE", "XDG_CURRENT_DESKTOP"],
        };
        names
            .iter()
            .copied()
            .filter(|name| env::var_os(name).is_some_and(|value| !value.is_empty()))
            .collect()
    }
}

struct Registration {
    unit: &'static str,
    /// The folders under the home folder that hold the file.
    segments: &'static [&'static str],
    directory: PathBuf,
    path: PathBuf,
    body: String,
}

#[derive(Debug, PartialEq, Eq)]
enum RegistrationState {
    Absent,
    Owned,
}

pub(crate) enum RegisteredStop {
    Absent,
    AlreadyStopped,
    Confirmed,
}

#[derive(Debug)]
struct Runtime {
    load: String,
    active: String,
    unit_file: String,
    main_pid: u32,
}

impl Runtime {
    fn running_pid(&self) -> io::Result<Option<u32>> {
        match self.active.as_str() {
            "active" | "activating" if self.main_pid > 0 => Ok(Some(self.main_pid)),
            "inactive" | "failed" | "activating" if self.main_pid == 0 => Ok(None),
            _ => Err(invalid(
                "RDX user service is changing state; retry after it settles",
            )),
        }
    }

    /// Whether systemd has finished with the unit: inactive (or unloaded after `--collect`)
    /// or failed.
    fn has_ended(&self) -> bool {
        matches!(self.active.as_str(), "inactive" | "failed")
    }
}

impl Registration {
    fn new() -> io::Result<Self> {
        let home = rdx_control::account_home()?;
        let unit = match rdx_control::CHANNEL {
            "development" => "rdx-host-development.service",
            "release" => "rdx-host.service",
            _ => return Err(invalid("unsupported RDX build channel")),
        };
        let directory = home.join(".config/systemd/user");
        let host = home
            .join(".local/share/rdx")
            .join(rdx_control::CHANNEL)
            .join("components")
            .join(host_component_name()?)
            .join("rdx-host");
        let executable = systemd_quote(&host)?;
        // Kept word for word as earlier builds wrote it (the X11 name included, though the
        // unit also starts a Wayland host), so the unit one of them registered is still this
        // build's to change or remove.
        let body = format!(
            "[Unit]\nDescription=RDX {} X11 host\nAfter=graphical-session.target\nPartOf=graphical-session.target\nCollectMode=inactive-or-failed\n\n[Service]\nType=exec\nExecStart={executable} managed-x11\nRestart=no\nTimeoutStopSec=30s\n\n[Install]\nWantedBy=graphical-session.target\n",
            rdx_control::CHANNEL
        );
        Ok(Self {
            unit,
            segments: &[".config", "systemd", "user"],
            path: directory.join(unit),
            directory,
            body,
        })
    }

    /// The XDG autostart entry that starts the sign-in unit, for a session that never holds
    /// `graphical-session.target` active (a wlroots compositor such as labwc). It gives the user
    /// manager the session's Wayland variables first, which the unit's host reads. Where the
    /// target is active it starts a unit that the target already started, which does nothing.
    fn autostart() -> io::Result<Self> {
        let unit = Self::new()?.unit;
        let home = rdx_control::account_home()?;
        let directory = home.join(".config/autostart");
        let name = match rdx_control::CHANNEL {
            "development" => "rdx-host-development.desktop",
            "release" => "rdx-host.desktop",
            _ => return Err(invalid("unsupported RDX build channel")),
        };
        let body = format!(
            "[Desktop Entry]\nType=Application\nName=RDX {channel} host\nNoDisplay=true\nExec=/bin/sh -c \"{SYSTEMCTL} --user import-environment WAYLAND_DISPLAY XDG_SESSION_TYPE XDG_CURRENT_DESKTOP; exec {SYSTEMCTL} --user start {unit}\"\n",
            channel = rdx_control::CHANNEL
        );
        Ok(Self {
            unit: name,
            segments: &[".config", "autostart"],
            path: directory.join(name),
            directory,
            body,
        })
    }

    fn check_directories(&self, create: bool) -> io::Result<bool> {
        let home = rdx_control::account_home()?;
        checked_directory(&home)?;
        let mut current = home;
        for segment in self.segments {
            current.push(segment);
            match checked_directory(&current) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::NotFound && create => {
                    match fs::create_dir(&current) {
                        Ok(()) => {
                            fs::set_permissions(&current, fs::Permissions::from_mode(0o700))?;
                            File::open(current.parent().unwrap())?.sync_all()?;
                        }
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                        Err(error) => return Err(error),
                    }
                    checked_directory(&current)?;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(error),
            }
        }
        Ok(true)
    }

    fn state(&self) -> io::Result<RegistrationState> {
        if !self.check_directories(false)? {
            return Ok(RegistrationState::Absent);
        }
        let metadata = match fs::symlink_metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(RegistrationState::Absent);
            }
            Err(error) => return Err(error),
        };
        if !metadata.file_type().is_file()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.nlink() != 1
            || metadata.permissions().mode() & 0o777 != 0o600
        {
            return Err(invalid(
                "RDX startup file has unsafe ownership, mode, or link count",
            ));
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&self.path)?;
        let opened = file.metadata()?;
        if opened.ino() != metadata.ino() || opened.dev() != metadata.dev() {
            return Err(invalid("RDX startup file changed while reading"));
        }
        let mut content = String::new();
        file.take(8192).read_to_string(&mut content)?;
        if content != self.body || metadata.len() != self.body.len() as u64 {
            return Err(invalid(
                "RDX startup file differs from this build; leaving it untouched",
            ));
        }
        Ok(RegistrationState::Owned)
    }

    fn publish(&self) -> io::Result<()> {
        if self.state()? == RegistrationState::Owned {
            return Ok(());
        }
        self.check_directories(true)?;
        let temporary = self
            .directory
            .join(format!(".{}.{}", self.unit, rdx_control::nonce()?));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        let result = (|| {
            file.write_all(self.body.as_bytes())?;
            file.sync_all()?;
            let source = std::ffi::CString::new(temporary.as_os_str().as_encoded_bytes())
                .map_err(|_| invalid("invalid unit path"))?;
            let target = std::ffi::CString::new(self.path.as_os_str().as_encoded_bytes())
                .map_err(|_| invalid("invalid unit path"))?;
            if unsafe {
                libc::syscall(
                    libc::SYS_renameat2,
                    libc::AT_FDCWD,
                    source.as_ptr(),
                    libc::AT_FDCWD,
                    target.as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            File::open(&self.directory)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        if let Err(error) = result {
            if error.kind() != io::ErrorKind::AlreadyExists
                || self.state()? != RegistrationState::Owned
            {
                return Err(error);
            }
        }
        self.state()?;
        Ok(())
    }

    fn remove_owned(&self) -> io::Result<()> {
        if self.state()? == RegistrationState::Absent {
            return Ok(());
        }
        let before = fs::symlink_metadata(&self.path)?;
        self.state()?;
        let after = fs::symlink_metadata(&self.path)?;
        if before.ino() != after.ino() || before.dev() != after.dev() {
            return Err(invalid("RDX startup file changed before removal"));
        }
        fs::remove_file(&self.path)?;
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }

    fn runtime(&self) -> io::Result<Runtime> {
        unit_runtime(self.unit)
    }
}

fn unit_runtime(unit: &str) -> io::Result<Runtime> {
    let output = systemctl(&[
        "--user",
        "--no-pager",
        "show",
        "--property=LoadState",
        "--property=ActiveState",
        "--property=UnitFileState",
        "--property=MainPID",
        unit,
    ])?;
    let fields = properties(&output)?;
    Ok(Runtime {
        load: property(&fields, "LoadState")?.to_owned(),
        active: property(&fields, "ActiveState")?.to_owned(),
        unit_file: property(&fields, "UnitFileState")?.to_owned(),
        main_pid: property(&fields, "MainPID")?
            .parse()
            .map_err(|_| invalid("invalid RDX user service PID"))?,
    })
}

/// The transient user unit the host of `rdx host --detach` runs as. Like the sign-in unit it
/// is part of the graphical session, so it stops when that session ends at sign-out, also
/// where the user manager outlives it (lingering), and it is no child of the terminal that
/// started it, so closing that terminal leaves it running.
pub(crate) struct BackgroundUnit {
    name: &'static str,
}

impl BackgroundUnit {
    /// Starts the host at `host` as this channel's background unit, for `session`, the one
    /// `background_session` found. systemd refuses the start when a graphical session the unit
    /// is bound to is not active, as `Requisite=` says, or when the unit already exists.
    pub(crate) fn start(host: &Path, session: DesktopSession) -> io::Result<Self> {
        let unit = Self::of_this_channel()?;
        let bound = graphical_session_target().is_ok();
        let arguments = background_unit_command(unit.name, host, &session.variable_names(), bound)?;
        // In a process group of its own, so a Ctrl+C at the terminal reaches only this
        // command, which then stops the unit once queued, never systemd-run while it queues.
        let output = Command::new(SYSTEMD_RUN)
            .args(&arguments)
            .process_group(0)
            .output()?;
        successful_output(output, SYSTEMD_RUN)?;
        Ok(unit)
    }

    /// This channel's background unit, whether or not it runs.
    pub(crate) fn of_this_channel() -> io::Result<Self> {
        let name = match rdx_control::CHANNEL {
            "development" => "rdx-host-development-background.service",
            "release" => "rdx-host-background.service",
            _ => return Err(invalid("unsupported RDX build channel")),
        };
        Ok(Self { name })
    }

    /// Whether systemd has not finished with the unit: it starts, runs or is stopping. False
    /// where this computer has no systemctl, and so no unit.
    pub(crate) fn is_present(&self) -> io::Result<bool> {
        match unit_runtime(self.name) {
            Ok(runtime) => Ok(!runtime.has_ended()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// The host process while the unit runs it; None once it has ended or is ending.
    pub(crate) fn main_pid(&self) -> io::Result<Option<u32>> {
        let runtime = unit_runtime(self.name)?;
        Ok((runtime.active == "active" && runtime.main_pid > 0).then_some(runtime.main_pid))
    }

    /// Stops the unit as sign-out would (SIGTERM, then SIGKILL after `TimeoutStopSec`), and
    /// says whether it has ended.
    pub(crate) fn stop(&self) -> io::Result<bool> {
        if unit_runtime(self.name)?.has_ended() {
            return Ok(true);
        }
        systemctl(&["--user", "stop", self.name])?;
        Ok(unit_runtime(self.name)?.has_ended())
    }
}

/// The `systemd-run` arguments that start the host at `host` as the transient unit `unit`,
/// bound to the graphical session as the sign-in unit is (`Registration::new`) where
/// `graphical-session.target` is active (`bound`). Where it is not (a wlroots compositor such
/// as labwc), the unit is bound to nothing and its host ends with its compositor, whose
/// connection it holds. The desktop variables `names` are passed from this command's own
/// environment, which `graphical_session` checked, without changing the user manager's; the
/// session's id among them, so that an updater the host hands an update to can start it
/// again in that session.
fn background_unit_command(
    unit: &str,
    host: &Path,
    names: &[&str],
    bound: bool,
) -> io::Result<Vec<String>> {
    let path = host
        .to_str()
        .ok_or_else(|| invalid("non-UTF-8 host path"))?;
    // systemd may expand specifiers and variables in a command line it is given.
    if !host.is_absolute() || path.chars().any(|c| c.is_control() || c == '%' || c == '$') {
        return Err(invalid("unsafe host path for systemd"));
    }
    let mut arguments: Vec<String> = ["--user", "--quiet", "--collect", "--property=Type=exec"]
        .map(str::to_owned)
        .into();
    if bound {
        arguments.extend(
            [
                "--property=Requisite=graphical-session.target",
                "--property=PartOf=graphical-session.target",
                "--property=After=graphical-session.target",
            ]
            .map(str::to_owned),
        );
    }
    arguments.push("--property=TimeoutStopSec=30s".to_owned());
    arguments.extend(
        names
            .iter()
            .chain(&["XDG_SESSION_ID"])
            .map(|name| format!("--setenv={name}")),
    );
    arguments.push(format!("--unit={unit}"));
    arguments.push(format!(
        "--description=RDX {} host (rdx host --detach)",
        rdx_control::CHANNEL
    ));
    arguments.extend(["--".to_owned(), path.to_owned(), "managed-x11".to_owned()]);
    Ok(arguments)
}

/// Starts `program` with `args` as a transient user unit of its own, apart from the host's: a
/// host's unit ends every process in it when it stops, however they were started, and the
/// updater a host hands an update to stops that host. It returns once systemd started it.
pub(crate) fn start_apart(program: &Path, args: &[&str]) -> io::Result<()> {
    let session = env::var("XDG_SESSION_ID").ok();
    let names: Vec<&str> = [
        "DISPLAY",
        "XAUTHORITY",
        "WAYLAND_DISPLAY",
        "XDG_SESSION_TYPE",
        "XDG_CURRENT_DESKTOP",
    ]
    .into_iter()
    .filter(|name| env::var_os(name).is_some_and(|value| !value.is_empty()))
    .collect();
    let arguments = apart_unit_command(program, args, &names, session.as_deref())?;
    let output = Command::new(SYSTEMD_RUN).args(&arguments).output()?;
    successful_output(output, SYSTEMD_RUN).map(drop)
}

/// The `systemd-run` arguments of `start_apart`. The desktop variables `names`, the ones this
/// host was given, are passed on as `background_unit_command` passes them, for the host the updater starts again, and with
/// them `session`, the id of the desktop session this host runs in, by which the updater's
/// `rdx host --detach` or `--daemon` finds that session (`graphical_session`). A host that
/// was given none passes none, and one that is not a plain id is refused.
fn apart_unit_command(
    program: &Path,
    args: &[&str],
    names: &[&str],
    session: Option<&str>,
) -> io::Result<Vec<String>> {
    let path = program
        .to_str()
        .ok_or_else(|| invalid("non-UTF-8 program path"))?;
    // systemd may expand specifiers and variables in a command line it is given.
    let is_unsafe = |text: &str| text.chars().any(|c| c.is_control() || c == '%' || c == '$');
    if !program.is_absolute() || is_unsafe(path) || args.iter().any(|arg| is_unsafe(arg)) {
        return Err(invalid("unsafe command line for systemd"));
    }
    let mut arguments: Vec<String> = ["--user", "--quiet", "--collect", "--property=Type=exec"]
        .map(str::to_owned)
        .into();
    arguments.extend(names.iter().map(|name| format!("--setenv={name}")));
    if let Some(session) = session {
        if session.is_empty() || !session.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            return Err(invalid("invalid login session ID"));
        }
        arguments.push(format!("--setenv=XDG_SESSION_ID={session}"));
    }
    arguments.push(format!(
        "--description=RDX {} update a host handed over",
        rdx_control::CHANNEL
    ));
    arguments.push("--".to_owned());
    arguments.push(path.to_owned());
    arguments.extend(args.iter().map(|arg| (*arg).to_owned()));
    Ok(arguments)
}

/// The variables a program started in this account's active desktop session has, which
/// `rdx host --detach` and `--daemon` read to find that session (`graphical_session`), for a
/// program `rdx update` starts there from anywhere, over SSH too: the session is the one
/// logind names as the account's graphical session, and it must be an active GNOME X11 or
/// Wayland session of this account. A Wayland session's are taken from the user manager. `XAUTHORITY` and `XDG_CURRENT_DESKTOP` are taken from the user
/// manager, which the session gave them to (or from gdm's place for the session's authority,
/// and the session's desktop), and what they name is checked by the start that reads them.
pub(crate) fn desktop_session_variables() -> io::Result<Vec<(&'static str, String)>> {
    let uid = unsafe { libc::geteuid() }.to_string();
    let user = command_output(LOGINCTL, &["show-user", &uid, "--property=Display"])?;
    let user = properties(&user)?;
    let session = property(&user, "Display")?;
    if session.is_empty() || !session.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return Err(invalid("this account has no graphical login session"));
    }
    let details = command_output(
        LOGINCTL,
        &[
            "show-session",
            session,
            "--property=Type",
            "--property=Desktop",
            "--property=Active",
            "--property=User",
            "--property=Display",
        ],
    )?;
    let fields = properties(&details)?;
    if property(&fields, "Active")? != "yes" || property(&fields, "User")? != uid {
        return Err(invalid("this account's graphical session is not active"));
    }
    let manager = systemctl(&["--user", "show-environment"])?;
    let from_manager = |name: &str| {
        manager.lines().find_map(|line| {
            line.strip_prefix(name)
                .and_then(|rest| rest.strip_prefix('='))
                .filter(|value| !value.starts_with("$'"))
                .map(str::to_owned)
        })
    };
    if property(&fields, "Type")? == "wayland" {
        // The session gave its compositor's socket to the user manager, as it does for the
        // programs it starts.
        let display = from_manager("WAYLAND_DISPLAY")
            .ok_or_else(|| invalid("the Wayland session's display is unknown"))?;
        let mut variables = vec![
            ("WAYLAND_DISPLAY", display),
            ("XDG_SESSION_TYPE", "wayland".to_owned()),
            ("XDG_SESSION_ID", session.to_owned()),
        ];
        if let Some(desktop) = from_manager("XDG_CURRENT_DESKTOP") {
            variables.push(("XDG_CURRENT_DESKTOP", desktop));
        }
        return passable(variables);
    }
    let desktop = property(&fields, "Desktop")?;
    let display = property(&fields, "Display")?;
    if property(&fields, "Type")? != "x11"
        || !["gnome", "gnome-xorg", "ubuntu", "ubuntu-xorg"]
            .iter()
            .any(|candidate| desktop.eq_ignore_ascii_case(candidate))
        || property(&fields, "Active")? != "yes"
        || property(&fields, "User")? != uid
        || display.is_empty()
    {
        return Err(invalid(
            "this account's graphical session is neither GNOME X11 nor Wayland",
        ));
    }
    let authority =
        from_manager("XAUTHORITY").unwrap_or_else(|| format!("/run/user/{uid}/gdm/Xauthority"));
    let current_desktop = from_manager("XDG_CURRENT_DESKTOP").unwrap_or_else(|| {
        if desktop.to_ascii_lowercase().starts_with("ubuntu") {
            "ubuntu:GNOME".to_owned()
        } else {
            "GNOME".to_owned()
        }
    });
    let variables = vec![
        ("DISPLAY", display.to_owned()),
        ("XAUTHORITY", authority),
        ("XDG_SESSION_TYPE", "x11".to_owned()),
        ("XDG_CURRENT_DESKTOP", current_desktop),
        ("XDG_SESSION_ID", session.to_owned()),
    ];
    passable(variables)
}

/// `variables`, unless systemd would expand any of them.
fn passable(variables: Vec<(&'static str, String)>) -> io::Result<Vec<(&'static str, String)>> {
    if variables.iter().any(|(_, value)| {
        value
            .chars()
            .any(|c| c.is_control() || c == '%' || c == '$')
    }) {
        return Err(invalid(
            "the graphical session's variables cannot be passed on",
        ));
    }
    Ok(variables)
}

/// Starts `program` with `args` as a transient user unit of its own, with `variables` set, so
/// that what it starts finds the desktop session they name. It returns once systemd started
/// it.
pub(crate) fn start_in_desktop(
    program: &Path,
    args: &[&str],
    variables: &[(&str, String)],
) -> io::Result<()> {
    let arguments = desktop_unit_command(program, args, variables)?;
    let output = Command::new(SYSTEMD_RUN).args(&arguments).output()?;
    successful_output(output, SYSTEMD_RUN).map(drop)
}

/// The `systemd-run` arguments of `start_in_desktop`.
fn desktop_unit_command(
    program: &Path,
    args: &[&str],
    variables: &[(&str, String)],
) -> io::Result<Vec<String>> {
    let path = program
        .to_str()
        .ok_or_else(|| invalid("non-UTF-8 program path"))?;
    let is_unsafe = |text: &str| text.chars().any(|c| c.is_control() || c == '%' || c == '$');
    if !program.is_absolute()
        || is_unsafe(path)
        || args.iter().any(|arg| is_unsafe(arg))
        || variables
            .iter()
            .any(|(name, value)| is_unsafe(name) || is_unsafe(value))
    {
        return Err(invalid("unsafe command line for systemd"));
    }
    let mut arguments: Vec<String> = ["--user", "--quiet", "--collect", "--property=Type=exec"]
        .map(str::to_owned)
        .into();
    arguments.extend(
        variables
            .iter()
            .map(|(name, value)| format!("--setenv={name}={value}")),
    );
    arguments.push(format!(
        "--description=RDX {} update moving this computer's host",
        rdx_control::CHANNEL
    ));
    arguments.push("--".to_owned());
    arguments.push(path.to_owned());
    arguments.extend(args.iter().map(|arg| (*arg).to_owned()));
    Ok(arguments)
}

/// Whether this command runs where a background host or sign-in startup could capture the
/// desktop, and which: this account's active GNOME X11 session, held active by the user
/// manager, the session such a host ends with; or this account's active Wayland session.
/// Reads only; it starts nothing.
pub fn background_session() -> io::Result<DesktopSession> {
    let session = graphical_session()?;
    if session == DesktopSession::GnomeX11 {
        graphical_session_target()?;
    }
    Ok(session)
}

/// Whether the user manager holds the graphical session active, the session a background
/// host ends with.
fn graphical_session_target() -> io::Result<()> {
    let output = systemctl(&[
        "--user",
        "--no-pager",
        "show",
        "--property=ActiveState",
        GRAPHICAL_SESSION,
    ])?;
    let fields = properties(&output)?;
    if property(&fields, "ActiveState")? != "active" {
        return Err(invalid("graphical-session.target is not active"));
    }
    Ok(())
}

/// Whether `path` is a folder only this account can change: its own, writable by nobody else,
/// or by its group only where that group is the account's own private group (Debian and
/// Raspberry Pi OS make one per account, and there `~/.config` is often group-writable).
fn checked_directory(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    let mode = metadata.permissions().mode();
    let group_ok = mode & 0o020 == 0 || is_private_group(metadata.gid());
    if !metadata.file_type().is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || mode & 0o002 != 0
        || !group_ok
    {
        return Err(invalid("unsafe RDX user unit directory"));
    }
    Ok(())
}

/// Whether `gid` is this account's private group: its primary group, named as the account
/// is, with no member but the account. Anything that cannot be read is not.
fn is_private_group(gid: libc::gid_t) -> bool {
    let uid = unsafe { libc::geteuid() };
    let mut buffer = vec![0 as libc::c_char; 16 * 1024];
    let mut account: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    let read = unsafe {
        libc::getpwuid_r(
            uid,
            &mut account,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut found,
        )
    };
    if read != 0 || found.is_null() || account.pw_gid != gid || account.pw_name.is_null() {
        return false;
    }
    let name = unsafe { std::ffi::CStr::from_ptr(account.pw_name) }.to_owned();
    let mut group_buffer = vec![0 as libc::c_char; 64 * 1024];
    let mut group: libc::group = unsafe { std::mem::zeroed() };
    let mut found_group: *mut libc::group = std::ptr::null_mut();
    let read = unsafe {
        libc::getgrgid_r(
            gid,
            &mut group,
            group_buffer.as_mut_ptr(),
            group_buffer.len(),
            &mut found_group,
        )
    };
    if read != 0 || found_group.is_null() || group.gr_name.is_null() {
        return false;
    }
    if unsafe { std::ffi::CStr::from_ptr(group.gr_name) } != name.as_c_str() {
        return false;
    }
    let mut member = group.gr_mem;
    while !member.is_null() && !unsafe { *member }.is_null() {
        if unsafe { std::ffi::CStr::from_ptr(*member) } != name.as_c_str() {
            return false;
        }
        member = unsafe { member.add(1) };
    }
    true
}

fn systemd_quote(path: &Path) -> io::Result<String> {
    let value = path
        .to_str()
        .ok_or_else(|| invalid("non-UTF-8 host path"))?;
    if !path.is_absolute() || value.chars().any(char::is_control) {
        return Err(invalid("unsafe host path for systemd"));
    }
    Ok(format!(
        "\"{}\"",
        value
            .replace('%', "%%")
            .replace('$', "$$")
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
    ))
}

fn properties(output: &str) -> io::Result<BTreeMap<&str, &str>> {
    let mut fields = BTreeMap::new();
    for line in output.lines() {
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| invalid("invalid systemd property output"))?;
        if fields.insert(key, value).is_some() {
            return Err(invalid("duplicate systemd property"));
        }
    }
    Ok(fields)
}

fn property<'a>(fields: &'a BTreeMap<&str, &str>, name: &str) -> io::Result<&'a str> {
    fields
        .get(name)
        .copied()
        .ok_or_else(|| invalid("missing systemd property"))
}

fn command_output(program: &str, args: &[&str]) -> io::Result<String> {
    let output = Command::new(program).args(args).output()?;
    successful_output(output, program)
}

fn successful_output(output: Output, program: &str) -> io::Result<String> {
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "{program} failed: {}",
            stderr.trim().chars().take(240).collect::<String>()
        )));
    }
    String::from_utf8(output.stdout).map_err(|_| invalid("invalid command output"))
}

fn systemctl(args: &[&str]) -> io::Result<String> {
    command_output(SYSTEMCTL, args)
}

/// Which desktop session this command runs in, if it is one a host started from here can
/// share: this account's active GNOME X11 session, or this account's active Wayland session.
/// Sign-in startup and `rdx host --detach` take it from here. A Wayland compositor the host
/// cannot share (GNOME and KDE until the portal path) is found by the host's own preflight.
fn graphical_session() -> io::Result<DesktopSession> {
    let session = env::var("XDG_SESSION_ID")
        .map_err(|_| invalid("the desktop's login session is unavailable"))?;
    if session.is_empty() || !session.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return Err(invalid("invalid login session ID"));
    }
    let details = command_output(
        LOGINCTL,
        &[
            "show-session",
            &session,
            "--property=Type",
            "--property=Desktop",
            "--property=Active",
            "--property=User",
            "--property=Display",
        ],
    )?;
    let fields = properties(&details)?;
    let user = unsafe { libc::geteuid() }.to_string();
    if property(&fields, "Active")? != "yes" || property(&fields, "User")? != user {
        return Err(invalid(
            "this login session is not this account's active desktop session",
        ));
    }
    if property(&fields, "Type")? == "wayland" {
        if env::var("XDG_SESSION_TYPE").as_deref() != Ok("wayland") {
            return Err(invalid(
                "XDG_SESSION_TYPE does not match the Wayland session",
            ));
        }
        let display = env::var_os("WAYLAND_DISPLAY")
            .ok_or_else(|| invalid("WAYLAND_DISPLAY is unavailable"))?;
        wayland_socket(Path::new(&display))?;
        return Ok(DesktopSession::Wayland);
    }
    let desktop = property(&fields, "Desktop")?;
    if property(&fields, "Type")? != "x11"
        || !["gnome", "gnome-xorg", "ubuntu", "ubuntu-xorg"]
            .iter()
            .any(|candidate| desktop.eq_ignore_ascii_case(candidate))
        || env::var("XDG_SESSION_TYPE").as_deref() != Ok("x11")
        || !env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .split(':')
            .any(|desktop| desktop.eq_ignore_ascii_case("GNOME"))
    {
        return Err(invalid(
            "this login session is neither a GNOME X11 session nor a Wayland session",
        ));
    }
    let display = env::var("DISPLAY").map_err(|_| invalid("DISPLAY is unavailable"))?;
    if display.is_empty()
        || display.chars().any(char::is_control)
        || (!property(&fields, "Display")?.is_empty() && property(&fields, "Display")? != display)
    {
        return Err(invalid("DISPLAY does not match the GNOME X11 session"));
    }
    let authority =
        env::var_os("XAUTHORITY").ok_or_else(|| invalid("XAUTHORITY is unavailable"))?;
    let authority = Path::new(&authority);
    let metadata = fs::symlink_metadata(authority)?;
    if !authority.is_absolute()
        || !metadata.file_type().is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err(invalid("XAUTHORITY is not a private account-owned file"));
    }
    Ok(DesktopSession::GnomeX11)
}

/// Whether `display`, a `WAYLAND_DISPLAY`, names a socket of this account: a bare name in the
/// account's runtime folder, or a full path. It is passed on by name to systemd, so a name
/// systemd would expand is refused.
fn wayland_socket(display: &Path) -> io::Result<()> {
    let text = display
        .to_str()
        .ok_or_else(|| invalid("WAYLAND_DISPLAY is not UTF-8"))?;
    if text.is_empty() || text.chars().any(|c| c.is_control() || c == '%' || c == '$') {
        return Err(invalid("WAYLAND_DISPLAY cannot be passed on"));
    }
    let path = if display.is_absolute() {
        display.to_path_buf()
    } else {
        if display.components().count() != 1 {
            return Err(invalid("WAYLAND_DISPLAY is not a socket name"));
        }
        let runtime = env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::geteuid() })));
        runtime.join(display)
    };
    let metadata = fs::symlink_metadata(&path)
        .map_err(|_| invalid("the Wayland compositor's socket is missing"))?;
    if !metadata.file_type().is_socket() || metadata.uid() != unsafe { libc::geteuid() } {
        return Err(invalid("the Wayland socket is not this account's"));
    }
    Ok(())
}

fn foreground_conflict(runtime: &Runtime) -> io::Result<()> {
    let observed = super::linux_host::observe_host(Duration::from_secs(5))?;
    if let Some(host) = observed {
        if runtime.running_pid()? != Some(host.pid) {
            return Err(invalid(
                "Another host is running (rdx host, rdx host --detach or rdx tui). Stop it with rdx host down before changing startup registration.",
            ));
        }
    }
    Ok(())
}

pub fn install(output: &mut impl Write) -> io::Result<()> {
    let session = graphical_session()?;
    systemctl(&["--user", "show-environment"])?;
    let registration = Registration::new()?;
    let autostart = Registration::autostart()?;
    autostart.state()?;
    let prior = registration.state()?;
    let runtime = registration.runtime()?;
    if prior == RegistrationState::Absent && runtime.load != "not-found" {
        return Err(invalid("RDX unit name is already occupied"));
    }
    foreground_conflict(&runtime)?;
    let installed = super::component::ensure(super::component::Component::Host, &mut || Ok(false))?;
    let expected = rdx_control::account_home()?
        .join(".local/share/rdx")
        .join(rdx_control::CHANNEL)
        .join("components")
        .join(host_component_name()?);
    if installed.path() != expected {
        return Err(invalid(
            "installed host is outside the stable account location",
        ));
    }
    let mut import = vec!["--user", "import-environment"];
    import.extend(session.variable_names());
    systemctl(&import)?;
    registration.publish()?;
    autostart.publish()?;
    systemctl(&["--user", "daemon-reload"])?;
    systemctl(&["--user", "enable", registration.unit])?;
    systemctl(&["--user", "start", registration.unit])?;
    let deadline = Instant::now() + Duration::from_secs(35);
    loop {
        let runtime = registration.runtime()?;
        if runtime.unit_file != "enabled" {
            return Err(invalid("RDX user service did not remain enabled"));
        }
        if runtime.active == "failed" {
            return Err(invalid("RDX host service exited during startup"));
        }
        if let Some(pid) = runtime.running_pid()? {
            if let Some(host) = super::linux_host::observe_host(Duration::from_secs(2))? {
                if host.pid != pid {
                    return Err(invalid("another host owns the local control socket"));
                }
                let snapshot = &host.snapshot;
                if snapshot.listener == "failed" || snapshot.desktop == "operation_failed" {
                    return Err(invalid("RDX host failed its desktop or listener preflight"));
                }
                if super::linux_host::passed_preflight(snapshot) {
                    let latest = registration.runtime()?;
                    if latest.active != "active" || latest.running_pid()? != Some(pid) {
                        return Err(invalid("RDX host service changed while checking startup"));
                    }
                    return writeln!(
                        output,
                        "Hosting started for this desktop session. Startup is enabled at sign-in. Desktop preflight passed; remote session readiness still requires an authenticated check."
                    );
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(invalid(
                "RDX host did not become available after service start",
            ));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// Whether the host is registered to start at every sign-in: its unit and autostart entry are
/// the ones this build writes and the user manager has the unit enabled. A unit that differs from this build's cannot
/// be told to be this build's, and is an error. Reads only; it starts and enables nothing.
pub(crate) fn starts_at_sign_in() -> io::Result<bool> {
    let registration = Registration::new()?;
    if registration.state()? == RegistrationState::Absent
        || Registration::autostart()?.state()? == RegistrationState::Absent
    {
        return Ok(false);
    }
    Ok(registration.runtime()?.unit_file == "enabled")
}

/// Which of this channel's user units runs the host process `pid`: the background unit of
/// `rdx host --detach` or the sign-in unit. Neither, or a unit that cannot be read, is not
/// guessed.
pub(crate) fn keeper_of(pid: u32) -> io::Result<super::own_host::Keeper> {
    use super::own_host::Keeper;
    let is_detached = BackgroundUnit::of_this_channel()?.main_pid()? == Some(pid);
    let registration = Registration::new()?;
    let is_at_sign_in = registration.state()? == RegistrationState::Owned
        && registration.runtime()?.running_pid()? == Some(pid);
    Ok(match (is_detached, is_at_sign_in) {
        (true, false) => Keeper::Detached,
        (false, true) => Keeper::AtSignIn,
        (true, true) | (false, false) => Keeper::Unknown,
    })
}

pub(crate) fn stop_registered() -> io::Result<RegisteredStop> {
    let registration = Registration::new()?;
    if registration.state()? == RegistrationState::Absent {
        return Ok(RegisteredStop::Absent);
    }
    let runtime = registration.runtime()?;
    let mut stopped = false;
    if let Some(pid) = runtime.running_pid()? {
        let host = super::linux_host::observe_host(Duration::from_secs(5))?
            .ok_or_else(|| invalid("RDX service is active but host control is unavailable"))?;
        if host.pid != pid {
            return Err(invalid(
                "RDX service PID does not own the host control socket",
            ));
        }
        super::linux_host::stop_exact(&host.instance)?;
        stopped = true;
    }
    systemctl(&["--user", "stop", registration.unit])?;
    let settled = registration.runtime()?;
    if settled.running_pid()?.is_some() {
        return Err(invalid("RDX user service remains active after stop"));
    }
    Ok(if stopped {
        RegisteredStop::Confirmed
    } else {
        RegisteredStop::AlreadyStopped
    })
}

pub fn uninstall(output: &mut impl Write) -> io::Result<()> {
    let registration = Registration::new()?;
    let autostart = Registration::autostart()?;
    if registration.state()? == RegistrationState::Absent {
        autostart.remove_owned()?;
        if let Some(host) = super::linux_host::observe_host(Duration::from_secs(5))? {
            super::linux_host::stop_exact(&host.instance)?;
            return writeln!(output, "Hosting stopped. RDX startup is not installed.");
        }
        return writeln!(output, "RDX startup is not installed.");
    }
    foreground_conflict(&registration.runtime()?)?;
    // The autostart entry goes first: without the unit it would start nothing.
    autostart.remove_owned()?;
    stop_registered()?;
    systemctl(&["--user", "disable", registration.unit])?;
    registration.remove_owned()?;
    systemctl(&["--user", "daemon-reload"])?;
    let runtime = registration.runtime()?;
    if runtime.load != "not-found" || runtime.unit_file == "enabled" {
        return Err(invalid("RDX startup registration remains loaded"));
    }
    writeln!(
        output,
        "Hosting stopped. Startup registration removed. Pairing and history preserved."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_is_channel_specific_and_bound_to_graphical_session() {
        let registration = Registration::new().unwrap();
        assert!(registration
            .path
            .starts_with(rdx_control::account_home().unwrap()));
        assert!(registration
            .body
            .contains("PartOf=graphical-session.target\n"));
        assert!(registration
            .body
            .contains("CollectMode=inactive-or-failed\n"));
        assert!(registration.body.contains("Restart=no\n"));
        assert!(registration.body.contains("TimeoutStopSec=30s\n"));
        assert!(registration.body.contains(" managed-x11\n"));
        assert!(registration
            .body
            .contains("WantedBy=graphical-session.target\n"));
        assert!(!registration.body.contains("XAUTHORITY="));
        assert!(!registration.body.contains("DISPLAY="));
    }

    /// `rdx host --detach` hosts until sign-out: its host runs as a transient user unit that
    /// stops with the graphical session, as the sign-in unit does, and is not a child of the
    /// terminal, so neither closing it nor logind's handling of the terminal's processes
    /// decides when hosting ends.
    #[test]
    fn the_move_runs_as_a_unit_of_its_own_with_the_desktop_sessions_variables() {
        let variables = [
            ("DISPLAY", ":0".to_owned()),
            ("XDG_SESSION_ID", "2".to_owned()),
        ];
        let arguments = desktop_unit_command(
            Path::new("/opt/rdx/bin/rdx"),
            &["update", "--move-host", "7"],
            &variables,
        )
        .unwrap();
        let has = |word: &str| arguments.iter().any(|argument| argument == word);
        assert!(has("--user") && has("--collect"));
        assert!(has("--setenv=DISPLAY=:0") && has("--setenv=XDG_SESSION_ID=2"));
        assert!(!arguments.iter().any(|argument| argument.contains("PartOf")));
        let tail = &arguments[arguments.len() - 5..];
        assert_eq!(
            tail,
            ["--", "/opt/rdx/bin/rdx", "update", "--move-host", "7"]
        );
        for unsafe_value in ["%h", "$HOME", ":0\n"] {
            let variables = [("DISPLAY", unsafe_value.to_owned())];
            assert!(desktop_unit_command(Path::new("/rdx"), &[], &variables).is_err());
        }
        assert!(desktop_unit_command(Path::new("rdx"), &[], &[]).is_err());
    }

    #[test]
    fn a_background_host_runs_as_a_unit_that_ends_with_the_graphical_session() {
        let host = Path::new("/home/example/.local/share/rdx/components/rdx-host");
        let names = [
            "DISPLAY",
            "XAUTHORITY",
            "XDG_SESSION_TYPE",
            "XDG_CURRENT_DESKTOP",
        ];
        let command =
            background_unit_command("rdx-host-test-background.service", host, &names, true)
                .unwrap();
        let has = |word: &str| command.iter().any(|said| said == word);
        assert!(has("--user"));
        assert!(has("--unit=rdx-host-test-background.service"));
        // systemd refuses the start outside an active graphical session, and the unit stops
        // with it, given as long to clean up as the sign-in host.
        assert!(has("--property=Requisite=graphical-session.target"));
        assert!(has("--property=PartOf=graphical-session.target"));
        assert!(has("--property=After=graphical-session.target"));
        assert!(has("--property=TimeoutStopSec=30s"));
        assert!(has("--property=Type=exec"));
        assert!(has("--collect"));
        // The host checks the desktop it captures by these, taken from this command.
        for name in names.iter().chain(&["XDG_SESSION_ID"]) {
            assert!(has(&format!("--setenv={name}")), "{name}");
        }
        assert!(command.ends_with(&[
            "--".to_owned(),
            host.to_str().unwrap().to_owned(),
            "managed-x11".to_owned()
        ]));
        // systemd may expand these in a command line, so such a path is refused.
        for unsafe_path in [
            "/home/a$b/rdx-host",
            "/home/a%b/rdx-host",
            "relative/rdx-host",
        ] {
            let refused = background_unit_command("x.service", Path::new(unsafe_path), &[], true);
            assert!(refused.is_err(), "{unsafe_path}");
        }
    }

    /// A Wayland session whose compositor never holds `graphical-session.target` active
    /// (labwc) still hosts in the background: the unit is bound to no target, which would
    /// refuse it, and its host ends with the compositor whose connection it holds. It is given
    /// the Wayland variables and no X11 ones.
    #[test]
    fn a_background_host_of_a_wayland_session_without_the_target_is_bound_to_none() {
        let host = Path::new("/home/example/.local/share/rdx/components/rdx-host");
        let names = ["WAYLAND_DISPLAY", "XDG_SESSION_TYPE"];
        let command = background_unit_command("x.service", host, &names, false).unwrap();
        assert!(!command
            .iter()
            .any(|said| said.contains("graphical-session.target")));
        let has = |word: &str| command.iter().any(|said| said == word);
        assert!(has("--setenv=WAYLAND_DISPLAY") && has("--setenv=XDG_SESSION_TYPE"));
        assert!(has("--setenv=XDG_SESSION_ID") && has("--property=TimeoutStopSec=30s"));
        assert!(!has("--setenv=DISPLAY") && !has("--setenv=XAUTHORITY"));
    }

    /// Sign-in startup in a session without `graphical-session.target` comes from an XDG
    /// autostart entry that hands the user manager the Wayland variables and starts the same
    /// unit; it is this build's own file, beside the unit, and names nothing but systemctl.
    #[test]
    fn the_autostart_entry_starts_the_sign_in_unit_with_the_sessions_variables() {
        let unit = Registration::new().unwrap();
        let entry = Registration::autostart().unwrap();
        assert!(entry.path.starts_with(
            rdx_control::account_home()
                .unwrap()
                .join(".config/autostart")
        ));
        assert!(entry
            .body
            .starts_with("[Desktop Entry]\nType=Application\n"));
        assert!(entry.body.contains("\nNoDisplay=true\n"));
        let exec = entry
            .body
            .lines()
            .find_map(|line| line.strip_prefix("Exec="))
            .unwrap();
        assert_eq!(
            exec,
            format!(
                "/bin/sh -c \"/usr/bin/systemctl --user import-environment WAYLAND_DISPLAY XDG_SESSION_TYPE XDG_CURRENT_DESKTOP; exec /usr/bin/systemctl --user start {}\"",
                unit.unit
            )
        );
        assert!(!entry.body.contains('%') && !entry.body.contains('$'));
    }

    /// The host folder the sign-in unit runs is the one `rdx` installs for this computer's
    /// architecture.
    #[test]
    fn the_sign_in_unit_runs_the_host_built_for_this_architecture() {
        let arch = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x64"
        };
        assert!(host_component_name()
            .unwrap()
            .ends_with(&format!("-linux-{arch}")));
        assert!(Registration::new()
            .unwrap()
            .body
            .contains(&format!("-linux-{arch}/rdx-host\" managed-x11\n")));
    }

    #[test]
    fn service_state_requires_a_real_main_process() {
        let runtime = Runtime {
            load: "loaded".into(),
            active: "active".into(),
            unit_file: "enabled".into(),
            main_pid: 0,
        };
        assert!(runtime.running_pid().is_err());
        let runtime = Runtime {
            active: "inactive".into(),
            ..runtime
        };
        assert_eq!(runtime.running_pid().unwrap(), None);
    }

    /// Stopping a background unit is skipped only once systemd has finished with it. A unit
    /// still activating or already deactivating is not "active", yet its host may still run
    /// (a deactivating unit keeps its MainPID), so it is stopped and waited for all the same.
    #[test]
    fn a_unit_has_ended_only_once_systemd_says_it_is_inactive_or_failed() {
        let runtime = |active: &str, main_pid| Runtime {
            load: "loaded".into(),
            active: active.into(),
            unit_file: "transient".into(),
            main_pid,
        };
        for (active, main_pid) in [("inactive", 0), ("failed", 0)] {
            assert!(runtime(active, main_pid).has_ended(), "{active}");
        }
        for (active, main_pid) in [
            ("active", 4242),
            ("active", 0),
            ("activating", 0),
            ("deactivating", 4242),
            ("deactivating", 0),
            ("reloading", 4242),
        ] {
            assert!(
                !runtime(active, main_pid).has_ended(),
                "{active} {main_pid}"
            );
        }
    }

    /// The updater runs in a unit of its own, which systemd collects when it ends, with the
    /// desktop variables the host it starts again needs, and only with a command line that
    /// systemd takes as it is.
    #[test]
    fn an_updater_runs_apart_from_the_host_with_its_command_line_as_given() {
        let program = Path::new("/home/user/.local/bin/rdx");
        let args = ["update", "--apply-for-host", "ab12", "detach"];
        let names = ["DISPLAY", "XAUTHORITY", "XDG_SESSION_TYPE"];
        let arguments = apart_unit_command(program, &args, &names, Some("2")).unwrap();
        let has = |word: &str| arguments.iter().any(|argument| argument == word);
        assert!(has("--user") && has("--collect") && has("--property=Type=exec"));
        assert!(has("--setenv=DISPLAY") && has("--setenv=XAUTHORITY"));
        // The updater's `rdx host --detach` finds the desktop session by its id.
        assert!(has("--setenv=XDG_SESSION_ID=2"));
        let without = apart_unit_command(program, &args, &names, None).unwrap();
        assert!(!without.iter().any(|said| said.contains("XDG_SESSION_ID")));
        assert!(apart_unit_command(program, &args, &names, Some("2;x")).is_err());
        let command = arguments
            .iter()
            .position(|argument| argument == "--")
            .unwrap();
        assert_eq!(
            arguments[command + 1..],
            [
                "/home/user/.local/bin/rdx",
                "update",
                "--apply-for-host",
                "ab12",
                "detach"
            ]
        );
        assert!(apart_unit_command(Path::new("rdx"), &args, &names, None).is_err());
        assert!(apart_unit_command(Path::new("/opt/%h/rdx"), &args, &names, None).is_err());
        assert!(apart_unit_command(program, &["update", "$HOME"], &names, None).is_err());
    }

    /// A folder its group may write to is refused unless that group is the account's own
    /// private group; one anyone may write to is always refused.
    #[test]
    fn a_folder_writable_by_the_accounts_private_group_alone_is_kept() {
        let folder = std::env::temp_dir().join(format!("rdx-private-group-{}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        let set = |mode| fs::set_permissions(&folder, fs::Permissions::from_mode(mode)).unwrap();
        set(0o700);
        assert!(checked_directory(&folder).is_ok());
        set(0o777);
        assert!(checked_directory(&folder).is_err());
        set(0o770);
        let gid = fs::metadata(&folder).unwrap().gid();
        assert_eq!(checked_directory(&folder).is_ok(), is_private_group(gid));
        // No account's private group is a group other than its own primary one.
        assert!(!is_private_group(gid.wrapping_add(4242)));
        fs::remove_dir(&folder).unwrap();
    }

    #[test]
    fn unit_path_quotes_systemd_metacharacters() {
        let quoted = systemd_quote(Path::new("/home/example/a% $b/rdx-host")).unwrap();
        assert_eq!(quoted, "\"/home/example/a%% $$b/rdx-host\"");
        assert!(systemd_quote(Path::new("relative/rdx-host")).is_err());
        assert!(systemd_quote(Path::new("/home/example/line\nbreak")).is_err());
    }
}
