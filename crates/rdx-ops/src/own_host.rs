//! `rdx host status` with no target, and with this computer as the target: what this
//! computer's own host is doing. Joining the computer a command runs on makes no sense, so
//! the target form of the command refuses it (`this_computer`); this is the question that
//! has an answer there.
//!
//! Everything here is read from what the product keeps on this computer: the host's control
//! socket or pipe (whether it runs, who keeps it alive, whether a viewer is connected), the
//! installed host's own word on whether it is registered to start at sign-in (on Linux the
//! user manager's word on the sign-in unit), and the LAN hosting line that `rdx host lan`
//! shows. No new question is put to the host. A host that
//! cannot be read is said so, and is never described.
use rdx_words::mac_settings::ControlPane;
use std::io::Write;

/// What a run that `RDX_STATE_DIR` isolates says in place of reading the host: the host
/// that answers is the installed RDX's, as for `rdx host lan` and `rdx host access`.
pub const ISOLATED: &str =
    "The running host and its sign-in startup are not read while RDX_STATE_DIR is set.";

/// Whether a host runs on this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Run {
    No,
    /// A host is there, and what it was asked was not answered or not understood.
    Unreadable,
    /// A host runs, and says what it does of itself.
    Yes(Detail),
}

impl Run {
    /// This host state as the access-rule report check represents it.
    pub fn to_running(&self) -> crate::host_access::rule::Running {
        use crate::host_access::rule::Running;
        match self {
            Self::No => Running::No,
            Self::Unreadable => Running::Unreadable,
            Self::Yes(detail) => Running::Instance(detail.instance.clone()),
        }
    }
}

/// What a running host says of itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detail {
    /// Names the host that answered, for reading what it recorded of itself. Never rendered
    /// or logged.
    pub instance: String,
    pub start: Start,
    /// The host's own word for whether a viewer is connected.
    pub occupancy: String,
    /// The number of the session in use, as the host says it beside `in_use`, for matching
    /// its saved peer record. Never shown.
    pub session: Option<u64>,
    /// The host's words for Screen Recording and Accessibility. Only a macOS host has these
    /// to grant.
    pub permissions: Option<[String; 2]>,
    /// Whether the host runs with administrator rights. Only a Windows host is asked.
    pub elevation: Option<Elevation>,
    /// The guest links the host says it holds, and whether a guest is in. Only a host that
    /// serves guest links and holds one says this.
    pub guest_links: Option<rdx_control::guest::GuestLinks>,
}

/// What a Windows host's own process token says of administrator rights.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub enum Elevation {
    Elevated,
    NotElevated,
    /// The token could not be read.
    Unread,
}

#[cfg(target_os = "windows")]
impl Elevation {
    /// The token's answer as `WindowsHostClient::runs_elevated` gives it, None when unread.
    pub fn of(runs_elevated: Option<bool>) -> Self {
        match runs_elevated {
            Some(true) => Self::Elevated,
            Some(false) => Self::NotElevated,
            None => Self::Unread,
        }
    }
}

pub fn elevation_line(elevation: Elevation) -> &'static str {
    match elevation {
        Elevation::Elevated => rdx_words::host::STATUS_ELEVATED,
        Elevation::NotElevated => rdx_words::host::STATUS_NOT_ELEVATED,
        Elevation::Unread => rdx_words::host::STATUS_ELEVATION_UNREAD,
    }
}

/// Who keeps the host alive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// A terminal's `rdx host`, or `rdx tui`: it stops with them.
    Foreground,
    /// `rdx host --detach` or `--daemon`: no terminal holds it.
    Background,
    Stopping,
    /// The host answered and its lifetime could not be read.
    Unknown,
}

/// Whether the host is registered to start at every sign-in. Each platform reads some of
/// these and no platform all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum SignIn {
    On,
    Off,
    /// Registered, and macOS has not been told to allow it yet.
    NeedsApproval,
    /// The installed host could not be asked.
    Unread,
    /// Nothing in this build can ask.
    NotRead,
}

#[cfg(target_os = "macos")]
impl SignIn {
    /// The installed host's report of its registration.
    pub fn of(registration: rdx_control::StartupRegistration) -> Self {
        use rdx_control::StartupRegistration as Registration;
        match registration {
            Registration::Enabled => Self::On,
            Registration::NotRegistered | Registration::NotFound => Self::Off,
            Registration::RequiresApproval => Self::NeedsApproval,
            Registration::Unavailable => Self::Unread,
        }
    }
}

/// Whether the installed host is registered to start at sign-in, as this computer's own
/// status reads it. A run that `RDX_STATE_DIR` isolates reads nothing of the installed RDX
/// and never launches it, and has no answer, as `write` says for the command.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn sign_in() -> SignIn {
    sign_in_unless(
        crate::discovery::state_dir_override().is_some(),
        read::sign_in,
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn sign_in_unless(is_isolated: bool, read: impl FnOnce() -> SignIn) -> SignIn {
    if is_isolated {
        return SignIn::NotRead;
    }
    read()
}

/// The running host's hosting instance with what it says of itself, for an update a host
/// hands over (`update`): None where no host runs or it cannot be read. It reads the
/// installed RDX's host, so its caller turns away a run that `RDX_STATE_DIR` isolates first.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn running() -> Option<(String, Detail)> {
    read::running()
}

/// Whether no host runs here, for certain: a host that is there and cannot be read is not
/// taken for none. Like [`running`], its caller turns away a run that `RDX_STATE_DIR`
/// isolates first.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn is_absent() -> bool {
    read::is_absent()
}

/// What the running host's own records say started it, which sign-in startup alone does not:
/// a host that `rdx host --detach` started can run while sign-in startup is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(target_os = "windows", allow(dead_code))]
pub enum Keeper {
    /// `rdx host --detach`: its record names this host.
    Detached,
    /// Sign-in startup (`rdx host --daemon`): it runs the host, and no detached record names
    /// the host.
    AtSignIn,
    /// Neither names it, both do, or a record could not be read.
    Unknown,
}

/// What started the running host `instance` names, for an update a host hands over. It reads
/// the installed RDX's records, so its caller turns away a run that `RDX_STATE_DIR` isolates
/// first.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn keeper(instance: &str) -> Keeper {
    read::keeper(instance)
}

/// What one read of this computer found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    pub run: Run,
    pub sign_in: SignIn,
    /// The sentence `rdx host lan` shows.
    pub lan: String,
}

fn run_line(run: &Run) -> &'static str {
    match run {
        Run::No => "No host is running on this computer.",
        Run::Unreadable => "A host is there and could not be read just now.",
        Run::Yes(_) => "A host is running on this computer.",
    }
}

/// How the host was started, which only a host that runs has. Sign-in startup decides
/// what a background host is: with it off a background host was started by `--detach`, and
/// with it on it can also have been started by `--detach` before.
fn start_line(start: Start, sign_in: SignIn) -> &'static str {
    match (start, sign_in) {
        (Start::Foreground, _) => "It runs in the foreground: a terminal's rdx host or rdx tui keeps it alive, and it stops with them.",
        (Start::Background, SignIn::Off | SignIn::NeedsApproval) => {
            "It runs in the background until you sign out or restart (rdx host --detach)."
        }
        (Start::Background, SignIn::On) => {
            "It runs in the background (rdx host --detach or rdx host --daemon)."
        }
        (Start::Background, SignIn::Unread | SignIn::NotRead) => {
            "It runs in the background; whether that is rdx host --detach or rdx host --daemon could not be read."
        }
        (Start::Stopping, _) => "It is stopping.",
        (Start::Unknown, _) => "Who keeps it alive could not be read.",
    }
}

pub fn viewer_line(occupancy: &str) -> &'static str {
    match occupancy {
        "vacant" => "No viewer is connected.",
        "admitting" => "A viewer is being let in.",
        "in_use" => "A viewer is connected.",
        "draining" => "A viewer's session is ending.",
        "cleanup_uncertain" => "The cleanup of the last session is not confirmed.",
        _ => "Whether a viewer is connected could not be read.",
    }
}

/// What the host says of a permission it needs, in words a person reads. Only the three
/// words a macOS host gives are told apart.
fn permission_word(word: &str) -> &'static str {
    match word {
        "granted" => "granted",
        "not_granted" => "not granted",
        _ => "not known",
    }
}

fn permissions_line([screen, accessibility]: &[String; 2], pane: ControlPane) -> String {
    format!(
        "Screen Recording is {}; {} is {}.",
        permission_word(screen),
        pane.name(),
        permission_word(accessibility)
    )
}

/// What to do about a grant the host reports as not granted, which `permissions_line` alone
/// leaves open. None when neither is.
fn permissions_hint([screen, accessibility]: &[String; 2], pane: ControlPane) -> Option<String> {
    [screen, accessibility]
        .iter()
        .any(|word| *word == "not_granted")
        .then(|| format!("Run rdx host permissions: RDX Host shows its permission window, where macOS asks for Screen Recording and {} and then lists RDX Host in System Settings > Privacy & Security. Once both are on there, restart the host (rdx host down, then rdx host --daemon). If RDX Host is listed and switched on but still not granted, remove it with \u{2212} and add it again: a grant made for a build signed differently no longer counts.", pane.name()))
}

pub fn sign_in_line(sign_in: SignIn) -> Option<&'static str> {
    match sign_in {
        SignIn::On => Some("It is registered to start at every sign-in."),
        SignIn::Off => Some("It is not registered to start at sign-in."),
        SignIn::NeedsApproval => Some(
            "Starting at sign-in waits for approval in System Settings > General > Login Items.",
        ),
        SignIn::Unread => Some("Whether it is registered to start at sign-in could not be read."),
        SignIn::NotRead => None,
    }
}

fn guest_links_line(links: rdx_control::guest::GuestLinks) -> String {
    let guest = links.guest.map(rdx_control::guest::GuestPresence::may);
    rdx_words::guest::status_links(links.live, guest)
}

/// What the command prints for `facts`: one sentence a line.
pub fn lines(facts: &Facts, pane: ControlPane) -> Vec<String> {
    let mut lines = vec![run_line(&facts.run).to_owned()];
    match &facts.run {
        Run::Yes(detail) => {
            lines.push(start_line(detail.start, facts.sign_in).to_owned());
            lines.push(viewer_line(&detail.occupancy).to_owned());
            lines.extend(detail.guest_links.map(guest_links_line));
            lines.extend(
                detail
                    .permissions
                    .as_ref()
                    .map(|permissions| permissions_line(permissions, pane)),
            );
            lines.extend(
                detail
                    .permissions
                    .as_ref()
                    .and_then(|permissions| permissions_hint(permissions, pane)),
            );
            lines.extend(
                detail
                    .elevation
                    .map(|elevation| elevation_line(elevation).to_owned()),
            );
        }
        Run::No | Run::Unreadable => {}
    }
    lines.extend(sign_in_line(facts.sign_in).map(str::to_owned));
    lines.push(facts.lan.clone());
    lines
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod read {
    use super::{Detail, Facts, Keeper, Run, SignIn, Start};
    use crate::host_status::{HostMode, HostStatus};
    use crate::host_words;

    /// What the host's status says of whether and how it runs.
    pub(super) fn run_of(status: &HostStatus) -> Run {
        match status {
            HostStatus::NotHosting => Run::No,
            // A poll that has not asked yet is not one that was answered.
            HostStatus::Checking | HostStatus::Unreachable(_) => Run::Unreadable,
            HostStatus::Hosting(info) => Run::Yes(Detail {
                instance: info.instance().to_owned(),
                start: match info.mode {
                    HostMode::Terminal | HostMode::Interface => Start::Foreground,
                    HostMode::Native => Start::Background,
                    HostMode::Stopping => Start::Stopping,
                    HostMode::Unknown => Start::Unknown,
                },
                occupancy: info.occupancy.clone(),
                session: info.session,
                // Control needs Accessibility and event posting both, and every other surface
                // shows the worse of the two words.
                permissions: cfg!(target_os = "macos").then(|| {
                    let input = host_words::input_access(&info.accessibility, &info.event_posting);
                    [info.screen_capture.clone(), input.to_owned()]
                }),
                elevation: info.elevation,
                guest_links: info.guest_links,
            }),
        }
    }

    /// A macOS and a Linux host answer on the same control socket and are read the same way.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn status() -> HostStatus {
        crate::host_status::poll()
    }

    #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
    fn status() -> HostStatus {
        crate::host_status::own_status()
    }

    #[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
    fn status() -> HostStatus {
        crate::host_status::poll()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn sign_in() -> SignIn {
        crate::installed_host::sign_in()
    }

    #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
    pub(super) fn sign_in() -> SignIn {
        match crate::windows_host::starts_at_sign_in() {
            Some(true) => SignIn::On,
            Some(false) => SignIn::Off,
            None => SignIn::Unread,
        }
    }

    #[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
    pub(super) fn sign_in() -> SignIn {
        SignIn::NotRead
    }

    /// The user manager's word on the sign-in unit. A unit that cannot be read, or that is not
    /// this build's, is said to be unread and not guessed to be off.
    #[cfg(target_os = "linux")]
    pub(super) fn sign_in() -> SignIn {
        match crate::linux_startup::starts_at_sign_in() {
            Ok(true) => SignIn::On,
            Ok(false) => SignIn::Off,
            Err(_) => SignIn::Unread,
        }
    }

    /// The record a `host --detach` leaves names the GUI session it was made in, which the
    /// host runs in too and the first stage the host starts inherits. With no such record a
    /// background host runs only because sign-in startup allows it.
    #[cfg(target_os = "macos")]
    pub(super) fn keeper(_instance: &str) -> Keeper {
        match super::gui_session::key().and_then(rdx_control::detached_hosting) {
            Ok(true) => Keeper::Detached,
            Ok(false) => Keeper::AtSignIn,
            Err(_) => Keeper::Unknown,
        }
    }

    /// Which of this channel's user units runs the host process: `host --detach`'s
    /// background unit or the sign-in unit.
    #[cfg(target_os = "linux")]
    pub(super) fn keeper(instance: &str) -> Keeper {
        let observed = crate::linux_host::observe_host(std::time::Duration::from_secs(5));
        match observed {
            Ok(Some(host)) if host.instance == instance => {
                crate::linux_startup::keeper_of(host.pid).unwrap_or(Keeper::Unknown)
            }
            _ => Keeper::Unknown,
        }
    }

    /// The background owner's mark on the host process, or sign-in startup's own record of
    /// the host it started.
    #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
    pub(super) fn keeper(instance: &str) -> Keeper {
        crate::host_status::own_keeper(instance)
    }

    /// Without the host catalog nothing here can tell who started the host.
    #[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
    pub(super) fn keeper(_instance: &str) -> Keeper {
        Keeper::Unknown
    }

    pub(super) fn is_absent() -> bool {
        matches!(run_of(&status()), Run::No)
    }

    pub(super) fn running() -> Option<(String, Detail)> {
        let status = status();
        let HostStatus::Hosting(info) = &status else {
            return None;
        };
        match run_of(&status) {
            Run::Yes(detail) => Some((info.instance().to_owned(), detail)),
            Run::No | Run::Unreadable => None,
        }
    }

    pub(super) fn poll_run() -> Run {
        run_of(&status())
    }

    pub(super) fn facts() -> Facts {
        facts_with(sign_in())
    }

    pub(super) fn facts_with(sign_in: SignIn) -> Facts {
        let run = poll_run();
        let running = run.to_running();
        let (_, report) = crate::host_access::rule::Standing::read_with_report(&running);
        let lan = crate::host_lan::current_line_with(
            rdx_session::lan::hosting::installed(),
            &running,
            &report,
        );
        Facts { run, sign_in, lan }
    }
}

/// This process's GUI session, as the installed host names its own (`rdx-host`'s native
/// `rdx_startup_gui_session_key`): the boot time and the audit session.
#[cfg(target_os = "macos")]
mod gui_session {
    use std::io;

    /// `struct au_mask` of `<bsm/audit.h>`.
    #[repr(C)]
    struct AuditMask {
        success: u32,
        failure: u32,
    }

    /// `struct au_tid_addr`.
    #[repr(C)]
    struct TerminalAddress {
        port: i32,
        kind: u32,
        address: [u32; 4],
    }

    /// `struct auditinfo_addr`.
    #[repr(C)]
    struct AuditInfo {
        user: u32,
        mask: AuditMask,
        terminal: TerminalAddress,
        session: i32,
        flags: u64,
    }

    extern "C" {
        fn getaudit_addr(info: *mut AuditInfo, length: i32) -> i32;
    }

    fn unread(what: &str) -> io::Error {
        io::Error::other(format!("could not read this process's {what}"))
    }

    pub(super) fn key() -> io::Result<rdx_control::GuiSessionKey> {
        Ok(rdx_control::GuiSessionKey {
            audit_session: audit_session()?,
            ..boot_time()?
        })
    }

    /// The audit session; 0 (`AU_DEFAUDITSID`) is none.
    fn audit_session() -> io::Result<u32> {
        let mut info = AuditInfo {
            user: 0,
            mask: AuditMask {
                success: 0,
                failure: 0,
            },
            terminal: TerminalAddress {
                port: 0,
                kind: 0,
                address: [0; 4],
            },
            session: 0,
            flags: 0,
        };
        let length =
            i32::try_from(std::mem::size_of::<AuditInfo>()).map_err(|_| unread("audit session"))?;
        // SAFETY: the kernel writes at most `length` bytes of this process's own audit
        // information into `info`, which is that long.
        if unsafe { getaudit_addr(&mut info, length) } != 0 {
            return Err(unread("audit session"));
        }
        u32::try_from(info.session)
            .ok()
            .filter(|&session| session != 0)
            .ok_or_else(|| unread("audit session"))
    }

    fn boot_time() -> io::Result<rdx_control::GuiSessionKey> {
        let mut boot = libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        };
        let mut size = std::mem::size_of::<libc::timeval>();
        let mut name = [libc::CTL_KERN, libc::KERN_BOOTTIME];
        // SAFETY: sysctl writes at most `size` bytes, the size of `boot`, and changes nothing.
        let status = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                2,
                std::ptr::from_mut(&mut boot).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if status != 0 || size != std::mem::size_of::<libc::timeval>() {
            return Err(unread("boot time"));
        }
        let seconds = u64::try_from(boot.tv_sec).map_err(|_| unread("boot time"))?;
        let microseconds = u32::try_from(boot.tv_usec)
            .ok()
            .filter(|&microseconds| microseconds < 1_000_000)
            .ok_or_else(|| unread("boot time"))?;
        Ok(rdx_control::GuiSessionKey {
            boot_seconds: seconds,
            boot_microseconds: microseconds,
            audit_session: 0,
        })
    }

    #[cfg(test)]
    mod tests {
        /// This process's session is read as a real one, the same at each read: an audit
        /// session that is set and a boot time of the past. The installed host reads its
        /// own the same way, and a detached record names the session it was made in.
        #[test]
        fn this_processs_gui_session_is_read() {
            let key = super::key().unwrap();
            assert_ne!(key.audit_session, 0);
            assert_ne!(key.audit_session, u32::MAX);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            assert!(key.boot_seconds > 0 && key.boot_seconds < now, "{key:?}");
            assert_eq!(super::key().unwrap(), key);
        }
    }
}

/// One read of this computer's running host over its control socket or pipe. Its caller turns
/// away a run that `RDX_STATE_DIR` isolates first.
pub fn poll_run() -> Run {
    read::poll_run()
}

/// `rdx host status` with no target: what this computer's own host is doing.
pub fn run(output: &mut impl Write) -> Result<(), String> {
    write(crate::discovery::state_dir_override().is_some(), output)
}

/// What `run` prints. A run that `RDX_STATE_DIR` isolates (`is_isolated`) reads nothing of
/// the installed RDX and says so.
pub fn write(is_isolated: bool, output: &mut impl Write) -> Result<(), String> {
    let lines = if is_isolated {
        vec![ISOLATED.to_owned()]
    } else {
        lines(&read::facts(), rdx_control::running_control_pane())
    };
    lines
        .iter()
        .try_for_each(|line| writeln!(output, "{line}"))
        .map_err(|_| crate::OUTPUT_ERROR.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run that `RDX_STATE_DIR` isolates never asks the installed host about sign-in
    /// startup, which on macOS launches it, and has no answer to show.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn an_isolated_run_does_not_read_sign_in_startup() {
        let unread = || -> SignIn { panic!("the installed host was asked") };
        assert_eq!(sign_in_unless(true, unread), SignIn::NotRead);
        assert_eq!(sign_in_unless(false, || SignIn::On), SignIn::On);
    }

    fn host(start: Start, occupancy: &str) -> Run {
        Run::Yes(Detail {
            instance: String::new(),
            start,
            occupancy: occupancy.into(),
            session: None,
            permissions: None,
            elevation: None,
            guest_links: None,
        })
    }

    const LAN_ON: &str = "LAN hosting is saved as on.";

    fn said(run: Run, sign_in: SignIn, lan: &str) -> Vec<String> {
        said_on(ControlPane::Accessibility, run, sign_in, lan)
    }

    fn said_on(pane: ControlPane, run: Run, sign_in: SignIn, lan: &str) -> Vec<String> {
        lines(
            &Facts {
                run,
                sign_in,
                lan: lan.to_owned(),
            },
            pane,
        )
    }

    #[test]
    fn a_missing_grant_comes_with_what_to_do_about_it() {
        let with = |screen: &str, input: &str| {
            let run = Run::Yes(Detail {
                instance: String::new(),
                start: Start::Background,
                occupancy: "vacant".into(),
                session: None,
                permissions: Some([screen.into(), input.into()]),
                elevation: None,
                guest_links: None,
            });
            said(run, SignIn::NotRead, LAN_ON)
        };
        let hint = |lines: &[String]| {
            lines
                .iter()
                .any(|line| line.starts_with("Run rdx host permissions"))
        };
        assert!(hint(&with("granted", "not_granted")));
        assert!(hint(&with("not_granted", "granted")));
        assert!(!hint(&with("granted", "granted")));
        assert!(!hint(&with("unknown", "granted")));
    }

    /// The line and the hint send the person to the pane their Mac shows, which macOS 27
    /// renamed.
    #[test]
    fn the_permission_lines_name_the_pane_this_computer_shows() {
        let with = |pane| {
            let run = Run::Yes(Detail {
                instance: String::new(),
                start: Start::Background,
                occupancy: "vacant".into(),
                session: None,
                permissions: Some(["granted".into(), "not_granted".into()]),
                elevation: None,
                guest_links: None,
            });
            said_on(pane, run, SignIn::NotRead, LAN_ON)
        };
        for (pane, name) in [
            (ControlPane::Accessibility, "Accessibility"),
            (ControlPane::DeviceControl, "Device Control and Data Access"),
        ] {
            let said = with(pane);
            assert_eq!(
                said[3],
                format!("Screen Recording is granted; {name} is not granted.")
            );
            assert!(
                said[4].contains(&format!(
                    "asks for Screen Recording and {name} and then lists"
                )),
                "{}",
                said[4]
            );
        }
    }

    #[test]
    fn a_host_that_is_not_running_or_not_readable_is_not_described() {
        assert_eq!(
            said(Run::No, SignIn::Off, LAN_ON),
            [
                "No host is running on this computer.",
                "It is not registered to start at sign-in.",
                LAN_ON,
            ]
        );
        assert_eq!(
            said(Run::Unreadable, SignIn::Unread, LAN_ON),
            [
                "A host is there and could not be read just now.",
                "Whether it is registered to start at sign-in could not be read.",
                LAN_ON,
            ]
        );
    }

    #[test]
    fn a_running_host_says_who_keeps_it_alive_whether_a_viewer_is_connected_and_sign_in_startup() {
        let lan = "LAN hosting is saved as off. The running host listens on no local network.";
        for (start, sign_in, how) in [
            (Start::Foreground, SignIn::Off, "It runs in the foreground: a terminal's rdx host or rdx tui keeps it alive, and it stops with them."),
            (Start::Background, SignIn::Off, "It runs in the background until you sign out or restart (rdx host --detach)."),
            (Start::Background, SignIn::NeedsApproval, "It runs in the background until you sign out or restart (rdx host --detach)."),
            (Start::Background, SignIn::On, "It runs in the background (rdx host --detach or rdx host --daemon)."),
            (Start::Background, SignIn::Unread, "It runs in the background; whether that is rdx host --detach or rdx host --daemon could not be read."),
            (Start::Stopping, SignIn::On, "It is stopping."),
            (Start::Unknown, SignIn::Off, "Who keeps it alive could not be read."),
        ] {
            let said = said(host(start, "in_use"), sign_in, lan);
            assert_eq!(said[0], "A host is running on this computer.");
            assert_eq!(said[1], how, "{start:?} {sign_in:?}");
            assert_eq!(said[2], "A viewer is connected.");
            assert_eq!(said.last().map(String::as_str), Some(lan), "{start:?}");
        }
    }

    /// A Windows host says whether it runs with administrator rights, as its own token was
    /// read, after the viewer line; a token that was not read is said so and not guessed.
    #[test]
    fn a_windows_host_says_whether_it_runs_with_administrator_rights() {
        for (elevation, expected) in [
            (Elevation::Elevated, rdx_words::host::STATUS_ELEVATED),
            (Elevation::NotElevated, rdx_words::host::STATUS_NOT_ELEVATED),
            (Elevation::Unread, rdx_words::host::STATUS_ELEVATION_UNREAD),
        ] {
            let run = Run::Yes(Detail {
                instance: String::new(),
                start: Start::Background,
                occupancy: "vacant".into(),
                session: None,
                permissions: None,
                elevation: Some(elevation),
                guest_links: None,
            });
            let said = said(run, SignIn::On, LAN_ON);
            assert_eq!(said[2], "No viewer is connected.");
            assert_eq!(said[3], expected, "{elevation:?}");
        }
        let unasked = said(host(Start::Background, "vacant"), SignIn::On, LAN_ON);
        assert_eq!(unasked.len(), 5, "{unasked:?}");
    }

    #[test]
    fn each_word_a_host_gives_for_its_occupancy_has_a_sentence_and_an_unknown_one_is_not_guessed() {
        for (occupancy, expected) in [
            ("vacant", "No viewer is connected."),
            ("admitting", "A viewer is being let in."),
            ("in_use", "A viewer is connected."),
            ("draining", "A viewer's session is ending."),
            (
                "cleanup_uncertain",
                "The cleanup of the last session is not confirmed.",
            ),
            (
                "from-a-later-host",
                "Whether a viewer is connected could not be read.",
            ),
        ] {
            let said = said(host(Start::Foreground, occupancy), SignIn::NotRead, LAN_ON);
            assert_eq!(said[2], expected, "{occupancy}");
            // A build that cannot ask about sign-in startup says nothing of it.
            assert_eq!(said[3..], [LAN_ON], "{said:?}");
        }
    }

    /// A host that holds guest links says how many and whether a guest is in, by what the
    /// guest's link allows, after the viewer line; one that holds none says nothing of them.
    #[test]
    fn a_host_that_holds_guest_links_says_how_many_and_whether_a_guest_is_in() {
        use rdx_control::guest::{GuestLinks, GuestPresence};
        let with = |guest_links| {
            let run = Run::Yes(Detail {
                instance: String::new(),
                start: Start::Background,
                occupancy: "vacant".into(),
                session: None,
                permissions: None,
                elevation: None,
                guest_links,
            });
            said(run, SignIn::NotRead, LAN_ON)
        };
        assert_eq!(with(None).len(), 4, "{:?}", with(None));
        let guest = |input, sound| Some(GuestPresence { input, sound });
        for (live, guest, expected) in [
            (1, None, "It holds 1 guest link; no guest is in."),
            (
                2,
                guest(false, false),
                "It holds 2 guest links; a guest sees this screen.",
            ),
            (
                1,
                guest(true, false),
                "It holds 1 guest link; a guest sees this screen and may use the pointer and the keyboard.",
            ),
            (
                1,
                guest(false, true),
                "It holds 1 guest link; a guest sees this screen and may hear its sound.",
            ),
            (
                1,
                guest(true, true),
                "It holds 1 guest link; a guest sees this screen, may hear its sound and may use \
                 the pointer and the keyboard.",
            ),
        ] {
            let said = with(Some(GuestLinks { live, guest }));
            assert_eq!(said[3], expected);
            assert_eq!(said.len(), 5, "{said:?}");
        }
    }

    /// A macOS host has permissions to be granted, and the line says each in words. A word
    /// it does not give is not described.
    #[test]
    fn the_permissions_of_a_macos_host_are_said_in_words_and_an_unknown_word_is_not_guessed() {
        let with = |screen: &str, accessibility: &str| {
            let run = Run::Yes(Detail {
                instance: String::new(),
                start: Start::Foreground,
                occupancy: "vacant".into(),
                session: None,
                permissions: Some([screen.into(), accessibility.into()]),
                elevation: None,
                guest_links: None,
            });
            said(run, SignIn::NotRead, LAN_ON)[3].clone()
        };
        assert_eq!(
            with("granted", "not_granted"),
            "Screen Recording is granted; Accessibility is not granted."
        );
        assert_eq!(
            with("unknown", "verified"),
            "Screen Recording is not known; Accessibility is not known."
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn each_registration_the_installed_host_reports_is_one_sign_in_state() {
        use rdx_control::StartupRegistration as Registration;
        for (registration, expected) in [
            (Registration::Enabled, SignIn::On),
            (Registration::NotRegistered, SignIn::Off),
            (Registration::NotFound, SignIn::Off),
            (Registration::RequiresApproval, SignIn::NeedsApproval),
            (Registration::Unavailable, SignIn::Unread),
        ] {
            assert_eq!(SignIn::of(registration), expected, "{registration:?}");
        }
    }

    /// Control needs Accessibility and event posting both: the line says the worse word, as
    /// the Host tab and the status another computer reads do.
    #[cfg(target_os = "macos")]
    #[test]
    fn accessibility_is_granted_only_when_event_posting_is_too() {
        use crate::host_status::{HostInfo, HostMode, HostStatus};
        use rdx_control::HostSnapshot;
        let instance = "a".repeat(64);
        let said = |accessibility: &str, event_posting: &str| {
            let snapshot = HostSnapshot {
                screen_capture: "granted".into(),
                accessibility: accessibility.into(),
                event_posting: event_posting.into(),
                ..HostSnapshot::default()
            };
            let info = HostInfo::with_mode(&instance, &snapshot, HostMode::Terminal);
            let Run::Yes(detail) = read::run_of(&HostStatus::Hosting(Box::new(info))) else {
                panic!("a host that runs");
            };
            permissions_line(&detail.permissions.unwrap(), ControlPane::Accessibility)
        };
        for (accessibility, event_posting, expected) in [
            ("granted", "granted", "granted"),
            ("granted", "not_granted", "not granted"),
            ("granted", "unknown", "not known"),
            ("not_granted", "granted", "not granted"),
        ] {
            assert_eq!(
                said(accessibility, event_posting),
                format!("Screen Recording is granted; Accessibility is {expected}."),
                "{accessibility} {event_posting}"
            );
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn the_status_of_the_host_is_read_as_whether_and_how_it_runs() {
        use crate::host_status::{HostInfo, HostMode, HostStatus};
        use rdx_control::HostSnapshot;
        const INSTANCE: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
        let snapshot = HostSnapshot {
            occupancy: "admitting".into(),
            ..HostSnapshot::default()
        };
        let running = |mode| {
            let info = HostInfo::with_mode(INSTANCE, &snapshot, mode);
            read::run_of(&HostStatus::Hosting(Box::new(info)))
        };
        for (mode, start) in [
            (HostMode::Terminal, Start::Foreground),
            (HostMode::Interface, Start::Foreground),
            (HostMode::Native, Start::Background),
            (HostMode::Stopping, Start::Stopping),
            (HostMode::Unknown, Start::Unknown),
        ] {
            let Run::Yes(detail) = running(mode) else {
                panic!("{mode:?} is a host that runs");
            };
            assert_eq!(
                (detail.start, detail.occupancy.as_str()),
                (start, "admitting"),
                "{mode:?}"
            );
            // Screen Recording and Accessibility are macOS's to grant: no other host is
            // described in their words, whatever its snapshot holds.
            assert_eq!(
                detail.permissions.is_some(),
                cfg!(target_os = "macos"),
                "{mode:?}"
            );
        }
        assert_eq!(read::run_of(&HostStatus::NotHosting), Run::No);
        let unreachable = HostStatus::Unreachable("timed out".into());
        assert_eq!(read::run_of(&unreachable), Run::Unreadable);
        assert_eq!(read::run_of(&HostStatus::Checking), Run::Unreadable);
    }
}
