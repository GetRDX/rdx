use super::host_banner::{
    has_lan, pairing_notice, Invitations, JoinLines, PairingNotices, SelfName,
};
use super::host_invitation::{after_invitation, not_given, take_line, NoCode, NO_CODE_YET};
use super::installed::{startup_operation, MismatchedHost, ShutdownHost};
use rdx_control::{
    connect_host, invalid, read_socket, socket_timeout, write, Bootstrap, Message, StartupAction,
    StartupHosting, StartupRegistration, StartupReport, UnregistrationRecovery,
};
use rdx_words::mac_settings::ControlPane;
use std::{
    fs::File,
    io::{self, Write},
    os::fd::{AsRawFd, FromRawFd, RawFd},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Release);
}

/// How long one run of a host is given to listen for the first time. A host says "starting"
/// while it has no address to listen on, which is also what it says later on, once LAN
/// hosting is turned off while it runs and Tailscale gives it no address. That host started,
/// so the wait is over for good once it has listened.
#[derive(Default)]
struct ListenerWait {
    deadline: Option<Instant>,
    timed_out: bool,
    has_listened: bool,
}

impl ListenerWait {
    fn observe(&mut self, snapshot: &rdx_control::HostSnapshot, now: Instant) -> bool {
        self.has_listened |= snapshot.listener == "listening";
        if snapshot.screen_capture != "granted"
            || snapshot.accessibility != "granted"
            || snapshot.event_posting != "granted"
            || self.has_listened
        {
            self.deadline = None;
        } else {
            let deadline = self.deadline.get_or_insert(now + Duration::from_secs(30));
            self.timed_out |= now >= *deadline;
        }
        self.timed_out
    }
}

struct PermissionNotices {
    /// What this computer's System Settings calls the pane that holds the control permission.
    pane: ControlPane,
    checking_announced: bool,
    observed: Option<(String, String, String)>,
}

impl PermissionNotices {
    fn new(pane: ControlPane) -> Self {
        Self {
            pane,
            checking_announced: false,
            observed: None,
        }
    }

    fn observe(&mut self, snapshot: &rdx_control::HostSnapshot) -> Vec<String> {
        if snapshot == &rdx_control::HostSnapshot::default() {
            if self.checking_announced || self.observed.is_some() {
                return Vec::new();
            }
            self.checking_announced = true;
            return vec!["Checking desktop access.".into()];
        }
        let observed = (
            snapshot.screen_capture.clone(),
            snapshot.accessibility.clone(),
            snapshot.event_posting.clone(),
        );
        if self.observed.as_ref() == Some(&observed) {
            return Vec::new();
        }
        let was_missing = self.observed.as_ref().is_some_and(|previous| {
            permission_guidance(&[&previous.0, &previous.1, &previous.2]).is_some()
        });
        let guidance = permission_guidance(&[&observed.0, &observed.1, &observed.2]);
        let notices = match guidance {
            Some(guidance) => vec![
                format!(
                    "Host permissions: Screen Recording {}; {} {}; event posting {}.",
                    observed.0,
                    self.pane.name(),
                    observed.1,
                    observed.2
                ),
                guidance.into(),
            ],
            // Granted access is the normal case, so it is announced only as a recovery.
            None if was_missing => vec!["Desktop access is granted.".into()],
            None => Vec::new(),
        };
        self.observed = Some(observed);
        notices
    }
}

/// How every permission notice of a foreground host ends. The full-screen interface names
/// its own key instead, so the three texts below must keep ending with it.
pub const CANCEL_HINT: &str = " Press Ctrl+C to cancel hosting.";

fn permission_guidance(grants: &[&str]) -> Option<&'static str> {
    match (grants.contains(&"not_granted"), grants.contains(&"unknown")) {
        (true, true) => Some("Some permissions are missing or could not be checked. Open permission setup in RDX Host to review access. Press Ctrl+C to cancel hosting."),
        (true, false) => Some("Permission is needed. Open permission setup in RDX Host. Press Ctrl+C to cancel hosting."),
        (false, true) => Some("RDX could not check desktop access. Open permission setup in RDX Host and choose Check again. Press Ctrl+C to cancel hosting."),
        (false, false) => None,
    }
}

/// For a host this command does not own: one line only when access is known to be missing.
fn missing_access(snapshot: &rdx_control::HostSnapshot, pane: ControlPane) -> Option<String> {
    [
        &snapshot.screen_capture,
        &snapshot.accessibility,
        &snapshot.event_posting,
    ]
    .iter()
    .any(|grant| *grant == "not_granted")
    .then(|| {
        format!(
            "Desktop access needs setup: Screen Recording {}; {} {}. Open permission setup in RDX Host.",
            snapshot.screen_capture,
            pane.name(),
            snapshot.accessibility
        )
    })
}

/// What a foreground host says when a device connects and its host's record does not name it.
const DEVICE_CONNECTED: &str = "A device connected to this Mac.";

/// Announces viewer connection changes; the state seen first is never announced.
#[derive(Default)]
struct OccupancyNotices {
    connected: Option<bool>,
}

impl OccupancyNotices {
    fn observe(&mut self, occupancy: &str) -> Option<&'static str> {
        let connected = match (occupancy, self.connected) {
            ("in_use", _) => true,
            ("vacant", _) => false,
            (_, Some(connected)) => connected,
            (_, None) => false,
        };
        let previous = self.connected.replace(connected)?;
        match (previous, connected) {
            (false, true) => Some(DEVICE_CONNECTED),
            (true, false) => Some("The device disconnected. Still hosting."),
            _ => None,
        }
    }
}

/// Says "A device connected to this Mac." where no line names the device that joined. The
/// host saves that device on a thread of its own, so its record can be read a turn after
/// the snapshot that says a device connected, or a turn before it. The line is therefore
/// held for one turn, and left out where a device was named in the turn before, the same
/// turn or the next.
#[derive(Default)]
struct ConnectedLine {
    /// A device connected in the last turn, and no line has named it yet.
    is_held: bool,
    /// The last turn named a device as it joined.
    was_named: bool,
}

impl ConnectedLine {
    /// The lines of one turn, from what `occupancy` says of it and whether this turn names a
    /// device as it joined.
    fn observe(&mut self, occupancy: Option<&'static str>, is_named: bool) -> Vec<&'static str> {
        let mut lines = Vec::new();
        if std::mem::take(&mut self.is_held) && !is_named {
            lines.push(DEVICE_CONNECTED);
        }
        match occupancy {
            Some(DEVICE_CONNECTED) => self.is_held = !is_named && !self.was_named,
            Some(notice) => lines.push(notice),
            None => {}
        }
        self.was_named = is_named;
        lines
    }
}

/// What keeps a foreground host alive: once `alive` is false the lease ends and the host stops.
pub trait LeaseOwner: Send + 'static {
    fn alive(&self) -> io::Result<bool>;
    /// Ends ownership from inside the lease (the listener never came up).
    fn stop(&self);
    /// Whether a new pairing code was asked for since the last call.
    fn take_renewal(&self) -> io::Result<bool>;
    /// The lease began, or began again after a permission restart gave the host a new
    /// instance. `command_nonce` is what the host takes as proof of this lease when it is
    /// asked for a pairing code.
    fn leased(&self, _instance: &str, _command_nonce: &str) {}
}

enum TerminalSource {
    Terminal(File),
    Stream(File),
}
struct TerminalOwner {
    source: TerminalSource,
    launcher: Option<super::launcher_owner::LauncherOwner>,
    /// The terminal is also standard input, so Enter can ask for a new pairing code.
    reads_input: bool,
}
impl TerminalOwner {
    fn capture(launcher: Option<super::launcher_owner::LauncherOwner>) -> io::Result<Self> {
        let terminal = (0..=2).find(|fd| unsafe { libc::isatty(*fd) } == 1);
        let source = match terminal {
            Some(fd) => TerminalSource::Terminal(duplicate(fd)?),
            None => TerminalSource::Stream(duplicate(0)?),
        };
        let owner = Self {
            source,
            launcher,
            reads_input: terminal == Some(0),
        };
        if !owner.alive()? {
            return Err(invalid(
                "Foreground hosting requires a live terminal or stdin owner stream.",
            ));
        }
        Ok(owner)
    }
}
impl LeaseOwner for TerminalOwner {
    fn alive(&self) -> io::Result<bool> {
        if STOP.load(Ordering::Acquire)
            || self.launcher.as_ref().is_some_and(|owner| !owner.alive())
        {
            return Ok(false);
        }
        match &self.source {
            TerminalSource::Terminal(file) => fd_alive(file.as_raw_fd(), false),
            TerminalSource::Stream(file) => fd_alive(file.as_raw_fd(), true),
        }
    }
    fn stop(&self) {
        STOP.store(true, Ordering::Release);
    }
    /// Consumes typed input and reports whether it ended a line.
    fn take_renewal(&self) -> io::Result<bool> {
        match &self.source {
            TerminalSource::Terminal(file) if self.reads_input => take_line(file.as_raw_fd()),
            _ => Ok(false),
        }
    }
}
fn duplicate(fd: RawFd) -> io::Result<File> {
    let owned = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if owned < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(owned) })
}
fn fd_alive(fd: RawFd, consume: bool) -> io::Result<bool> {
    let mut descriptor = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let result = unsafe { libc::poll(&mut descriptor, 1, 0) };
    if result < 0 {
        return if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            Ok(true)
        } else {
            Err(io::Error::last_os_error())
        };
    }
    if descriptor.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
        return Ok(false);
    }
    if consume && descriptor.revents & libc::POLLIN != 0 {
        let mut buffer = [0u8; 256];
        let size = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        if size <= 0 {
            return Ok(false);
        }
    }
    Ok(true)
}

struct RestartReservation {
    ticket: rdx_control::RestartTicket,
    armed: bool,
}
impl Drop for RestartReservation {
    fn drop(&mut self) {
        if self.armed {
            let _ = cancel_restart_ticket(&self.ticket);
        }
    }
}

/// The host ended the lease with its cleanup pending. A type of its own, with the words
/// `rdx host` prints, so the interface can tell this end from any other failure: a host whose
/// only unconfirmed cleanup is capture exits right after saying so, and one that may still
/// hold input stays, with its window.
#[derive(Debug)]
pub struct CleanupPending;

impl std::fmt::Display for CleanupPending {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Host cleanup is still pending. Check the installed host window.")
    }
}

impl std::error::Error for CleanupPending {}

#[derive(Debug, PartialEq, Eq)]
pub enum ForegroundEnd {
    Stopped,
    /// Another command adopted the host, which now runs in the background.
    Transferred,
}

/// What `begin` found or started.
pub enum Begun {
    /// A background host already runs; nothing was started.
    Background {
        instance: String,
        snapshot: Box<rdx_control::HostSnapshot>,
    },
    Leased(Lease),
}

/// A foreground host whose lease is being kept on a thread of its own.
pub struct Lease {
    worker: thread::JoinHandle<io::Result<ForegroundEnd>>,
}

impl Lease {
    /// Waits for the lease to end and, for a stopped host, for its process to exit.
    pub fn finish(self) -> io::Result<ForegroundEnd> {
        let end = self
            .worker
            .join()
            .map_err(|_| invalid("foreground host owner failed"))??;
        if end == ForegroundEnd::Stopped {
            wait_for_exit()?;
        }
        Ok(end)
    }
}

fn supports_native_transfer(mut stream: std::os::unix::net::UnixStream, instance: &str) -> bool {
    if socket_timeout(&stream, Duration::from_secs(1)).is_err()
        || write(&mut stream, Message::InspectCapabilities {}).is_err()
    {
        return false;
    }
    matches!(read_socket(&mut stream, Duration::from_secs(1)),
        Ok(Message::HostCapabilities { instance: actual, native_lifetime_transfer: true, permission_restart: true, .. })
            if actual.as_str() == instance)
}

pub enum HostEvent {
    Notice(String),
    /// The listener's endpoints, sent when hosting starts and whenever they change, and the
    /// hosting instance that listens there: a host that was restarted is another one.
    Listening {
        instance: String,
        endpoints: Vec<rdx_control::HostEndpoint>,
    },
    /// A report of a host that listens at the endpoints already announced, and on no LAN
    /// address: what a terminal could not draw yet when it announced them, such as the
    /// code-free QR code while the host's record of its key is not saved, is drawn now. What
    /// was drawn already is not drawn again.
    StillListening {
        instance: String,
        endpoints: Vec<rdx_control::HostEndpoint>,
    },
    Invitation {
        instance: String,
        owner_nonce: String,
        mode: rdx_control::invitation::Mode,
    },
    /// The code the host had open closed while it still listens on this network. The
    /// terminal asks the host why on a thread of its own, and says so if it took no more
    /// starts (`host_invitation::ask_used_up`).
    CodeClosed {
        instance: String,
    },
}

const BACKGROUND_TIP: &str =
    "Tip: rdx host --detach keeps hosting after this terminal closes; rdx host --daemon also after restarts.";

/// Whether the saved setting lets a host listen on this network.
fn lan_allowed() -> bool {
    rdx_session::lan::hosting::installed().allows_lan()
}

fn present_invitation(
    output: &mut impl Write,
    instance: &str,
    owner_nonce: Option<String>,
    mode: rdx_control::invitation::Mode,
    lines: &mut JoinLines,
    invitations: Invitations,
) -> Result<(), NoCode> {
    if invitations == Invitations::Withhold || !super::host_invitation::stdout_interactive() {
        let withheld = super::host_invitation::WITHHELD;
        return writeln!(output, "{withheld}").map_err(NoCode::Lost);
    }
    let is_stopping = || STOP.load(Ordering::Acquire);
    // A host that this terminal is stopping is not asked for a code it would only close.
    if is_stopping() {
        return Err(NoCode::Lost(super::host_invitation::cancellation()));
    }
    // The stop is read again once the host has answered or failed to, which can take as
    // long as it prepares a code: a stop that came meanwhile is taken for why no code was
    // given, and withholds one that was, which the host then closes.
    let pending = super::host_invitation::request(instance, owner_nonce, mode)
        .map_err(|error| not_given(error, is_stopping()))?;
    let presented = pending.present(output, is_stopping(), lines);
    presented.map_err(NoCode::Lost)
}

/// The join lines that were not printed yet and, under the first Tailscale one, who the host
/// that answered with `instance` lets in over Tailscale. `lines` also keeps the Tailscale
/// route of these endpoints for the QR code of that host's next code.
fn write_join_lines(
    output: &mut impl Write,
    instance: &str,
    endpoints: &[rdx_control::HostEndpoint],
    lines: &mut JoinLines,
    names: &mut SelfName,
) -> io::Result<()> {
    lines.observe_route(instance, endpoints, names);
    for line in lines.update(endpoints, names) {
        writeln!(output, "{line}")?;
    }
    for line in lines.causes(names) {
        writeln!(output, "{line}")?;
    }
    super::host_banner::write_access_line(output, lines, instance)?;
    super::host_qr::write_host_code(output, instance, endpoints, lines)
}

/// Prints a notice of the lease. After the one that says LAN hosting is off, the line for
/// this network is owed again: LAN hosting can be turned on again while the host runs, and
/// the terminal's last word on it would otherwise stay that it is off.
fn write_notice(output: &mut impl Write, notice: &str, lines: &mut JoinLines) -> io::Result<()> {
    if notice == super::host_lan::OFF_NOTICE {
        lines.forget_lan();
    }
    writeln!(output, "{notice}")?;
    output.flush()
}

/// A terminal-bound host shows codes only in its own terminal.
const ALREADY_IN_TERMINAL: &str = "RDX is already hosting in another terminal. Press Enter there for a new pairing code, or run rdx host --detach to keep it running in the background.";

pub fn up(
    output: &mut impl Write,
    launcher: Option<super::launcher_owner::LauncherOwner>,
) -> io::Result<()> {
    let owner = TerminalOwner::capture(launcher).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("Could not check the foreground owner: {error}"),
        )
    })?;
    STOP.store(false, Ordering::Release);
    unsafe {
        libc::signal(
            libc::SIGINT,
            stop_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            stop_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGHUP,
            stop_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
        );
    }
    let offers_renewal = owner.reads_input;
    let (events, output_events) = std::sync::mpsc::sync_channel(8);
    let lease = match begin(owner, events)? {
        Begun::Background { instance, snapshot } => {
            return report_running_background(output, &instance, &snapshot)
        }
        Begun::Leased(lease) => lease,
    };
    let mut names = SelfName::lookup();
    let mut lines = JoinLines::default();
    let mut banner_shown = false;
    // Why a code closed is asked on a thread that holds only this channel, so the loop ends
    // with the lease, and an answer that comes after it is never printed.
    let (used_up_sender, used_up) = std::sync::mpsc::channel();
    loop {
        let event = match output_events.recv_timeout(USED_UP_POLL) {
            Ok(event) => event,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if say_all_used_up(output, &used_up, offers_renewal).is_err() {
                    STOP.store(true, Ordering::Release);
                    break;
                }
                continue;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let result = match event {
            HostEvent::Notice(notice) => write_notice(output, &notice, &mut lines),
            HostEvent::Listening {
                instance,
                endpoints,
            } => {
                let header = !std::mem::replace(&mut banner_shown, true);
                (|| {
                    if header {
                        writeln!(output, "Hosting this Mac. Press Ctrl+C to stop.")?;
                    }
                    write_join_lines(output, &instance, &endpoints, &mut lines, &mut names)?;
                    if header {
                        writeln!(output, "{BACKGROUND_TIP}")?;
                    }
                    output.flush()
                })()
            }
            HostEvent::StillListening {
                instance,
                endpoints,
            } => super::host_qr::write_host_code(output, &instance, &endpoints, &mut lines),
            HostEvent::Invitation {
                instance,
                owner_nonce,
                mode,
            } => {
                let presented = present_invitation(
                    output,
                    &instance,
                    Some(owner_nonce),
                    mode,
                    &mut lines,
                    Invitations::Request,
                );
                after_invitation(output, presented, mode, offers_renewal)
            }
            HostEvent::CodeClosed { instance } => {
                let sender = used_up_sender.clone();
                super::host_invitation::ask_used_up(&instance, move |limit| {
                    let _ = sender.send(limit);
                });
                Ok(())
            }
        }
        .and_then(|()| say_all_used_up(output, &used_up, offers_renewal));
        if result.is_err() {
            STOP.store(true, Ordering::Release);
            break;
        }
    }
    match lease.finish()? {
        ForegroundEnd::Stopped => writeln!(output, "Hosting stopped. Cleanup confirmed."),
        ForegroundEnd::Transferred => writeln!(
            output,
            "Hosting continues independently of this terminal. Run `rdx host down` to stop it."
        ),
    }
}

/// How often the terminal looks for an answer about a closed code while the lease says nothing.
const USED_UP_POLL: Duration = Duration::from_secs(1);

/// Says each answer that came about a code that took no more starts.
fn say_all_used_up(
    output: &mut impl Write,
    used_up: &std::sync::mpsc::Receiver<rdx_control::PairingLimit>,
    offers_renewal: bool,
) -> io::Result<()> {
    used_up
        .try_iter()
        .try_for_each(|limit| super::host_invitation::say_used_up(output, limit, offers_renewal))
}

/// What `rdx host` prints when a background host already runs: how to join it and a new code.
fn report_running_background(
    output: &mut impl Write,
    instance: &str,
    snapshot: &rdx_control::HostSnapshot,
) -> io::Result<()> {
    writeln!(
        output,
        "RDX is already hosting this Mac in the background. Stop with rdx host down."
    )?;
    let mut lines = JoinLines::default();
    write_join_lines(
        output,
        instance,
        super::host_qr::listening_endpoints(snapshot),
        &mut lines,
        &mut SelfName::lookup(),
    )?;
    if has_lan(snapshot) {
        present_invitation(
            output,
            instance,
            None,
            rdx_control::invitation::Mode::Renew,
            &mut lines,
            // The terminal interface never calls `up`: it cannot own a terminal.
            Invitations::Request,
        )?;
    } else {
        let notice = pairing_notice(snapshot.pairing, lan_allowed);
        writeln!(output, "{notice}")?;
    }
    Ok(())
}

/// Starts the installed host and takes its lease, unless a host already runs. Nothing here
/// reads a terminal or installs a signal handler, so the full-screen interface can call it.
/// The lease is renewed on a thread of its own until `owner` is no longer alive.
pub fn begin<O: LeaseOwner>(
    owner: O,
    events: std::sync::mpsc::SyncSender<HostEvent>,
) -> io::Result<Begun> {
    let bundle = super::component::ensure(super::component::Component::Host, &mut || {
        owner.alive().map(|alive| !alive)
    })
    .map(|installed| installed.path().to_owned())
    .map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("{}: {error}", crate::ops::host::NOT_VERIFIED),
        )
    })?;
    if let Ok(current) = connect_host() {
        return existing_host(current);
    }
    let (lease, instance, command_nonce) = launch_leased(&bundle, &owner)?;
    owner.leased(&instance, &command_nonce);
    let worker =
        thread::spawn(move || run_lease(lease, instance, command_nonce, bundle, owner, events));
    Ok(Begun::Leased(Lease { worker }))
}

/// A host answers already: a background one is reported, and one that some terminal owns is
/// left to that terminal.
fn existing_host(mut current: std::os::unix::net::UnixStream) -> io::Result<Begun> {
    write(&mut current, Message::Inspect {}).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("Could not request the current host status: {error}"),
        )
    })?;
    if let Message::HostState { instance, snapshot } =
        read_socket(&mut current, Duration::from_secs(5))?
    {
        if connect_host()
            .ok()
            .and_then(|stream| inspect_lifetime(stream, &instance))
            == Some(rdx_control::HostLifetime::Native {})
        {
            return Ok(Begun::Background {
                instance,
                snapshot: Box::new(snapshot),
            });
        }
        return Err(invalid(ALREADY_IN_TERMINAL));
    }
    Err(invalid("RDX host control is occupied"))
}

/// Launches the host and gives it the lease. Returns the lease connection, the host's
/// instance and the nonce that proves ownership of the lease.
fn launch_leased(
    bundle: &std::path::Path,
    owner: &impl LeaseOwner,
) -> io::Result<(std::os::unix::net::UnixStream, String, String)> {
    let bootstrap = Bootstrap::new()?;
    if !owner.alive()? {
        return Err(invalid("The foreground owner closed before host launch."));
    }
    super::installed::launch(bundle, &bootstrap)?;
    let mut lease = bootstrap.accept(Instant::now() + Duration::from_secs(15))?;
    let instance = match read_socket(&mut lease, Duration::from_secs(50))? {
        Message::HostHello { nonce, instance }
            if nonce == bootstrap.nonce && rdx_control::valid_nonce(&instance) =>
        {
            instance
        }
        Message::CleanupPending { .. } => {
            return Err(invalid(
                "Host cleanup is still pending. Check the installed host window.",
            ))
        }
        Message::Error { code } => return Err(invalid(&code)),
        _ => return Err(invalid("host launch identity mismatch")),
    };
    if !owner.alive()? {
        return Err(invalid(
            "The foreground owner closed before the host lease began.",
        ));
    }
    let command_nonce = rdx_control::nonce()?;
    write(
        &mut lease,
        Message::Lease {
            nonce: bootstrap.nonce.clone(),
            instance: instance.clone(),
            command_nonce: command_nonce.clone(),
            background: false,
        },
    )?;
    Ok((lease, instance, command_nonce))
}

/// Keeps the lease: renews it while `owner` is alive, stops the host when it is not, and
/// reports what the host says on `events`. Ends when the host stops or another command
/// adopts it.
fn run_lease<O: LeaseOwner>(
    mut lease: std::os::unix::net::UnixStream,
    mut instance: String,
    command_nonce: String,
    bundle: std::path::PathBuf,
    owner: O,
    events: std::sync::mpsc::SyncSender<HostEvent>,
) -> io::Result<ForegroundEnd> {
    let mut listener_wait = ListenerWait::default();
    let mut announced_endpoints: Option<Vec<rdx_control::HostEndpoint>> = None;
    let mut lan_available = false;
    let mut invitation_announced = false;
    let mut pairing_notices = PairingNotices::default();
    let mut open_code = super::host_banner::OpenCode::default();
    let mut host_failed = false;
    let mut transfer_checked = false;
    let mut transfer_requested = false;
    let mut transfer_ready = false;
    let control_pane = rdx_control::running_control_pane();
    let mut permissions = PermissionNotices::new(control_pane);
    let mut occupancy = OccupancyNotices::default();
    let mut connected = ConnectedLine::default();
    let mut peers = super::host_peer::PeerLines::default();
    let mut restart_ticket: Option<RestartReservation> = None;
    let mut restart_used = false;
    loop {
        match read_socket(&mut lease, Duration::from_secs(50))? {
            Message::HostState {
                instance: actual,
                snapshot,
            } if actual == instance => {
                host_failed |= snapshot.listener == "failed";
                for notice in permissions.observe(&snapshot) {
                    let _ = events.try_send(HostEvent::Notice(notice));
                }
                let said = peers.turn(&instance, has_lan(&snapshot));
                let occupied = occupancy.observe(&snapshot.occupancy);
                for notice in connected.observe(occupied, said.has_joined) {
                    let _ = events.try_send(HostEvent::Notice(notice.into()));
                }
                for line in said.lines {
                    let _ = events.try_send(HostEvent::Notice(line));
                }
                if listener_wait.observe(&snapshot, Instant::now()) {
                    owner.stop();
                }
                // A host that listens again is announced again. One without Tailscale has
                // no address while LAN hosting is turned off, and comes back at the one it
                // had: its terminal then says how to join it there.
                // The terminal is told it has no route then, so a QR code never names the
                // Tailscale route of a host that stopped listening.
                if snapshot.listener != "listening" && announced_endpoints.take().is_some() {
                    let _ = events.try_send(HostEvent::Listening {
                        instance: instance.clone(),
                        endpoints: Vec::new(),
                    });
                }
                // A host on no LAN address gives no code, and its terminal draws the
                // code-free QR code of a key the host saves as it starts: the terminal tries
                // again with each report, as the Windows and Linux terminals do.
                if snapshot.listener == "listening"
                    && announced_endpoints.as_ref() == Some(&snapshot.endpoints)
                    && !has_lan(&snapshot)
                {
                    let _ = events.try_send(HostEvent::StillListening {
                        instance: instance.clone(),
                        endpoints: snapshot.endpoints.clone(),
                    });
                }
                if snapshot.listener == "listening"
                    && announced_endpoints.as_ref() != Some(&snapshot.endpoints)
                {
                    snapshot
                        .address
                        .as_ref()
                        .ok_or_else(|| invalid("listener address missing"))?;
                    let listening = HostEvent::Listening {
                        instance: instance.clone(),
                        endpoints: snapshot.endpoints.clone(),
                    };
                    if events.try_send(listening).is_ok() {
                        announced_endpoints = Some(snapshot.endpoints.clone());
                    }
                }
                lan_available = has_lan(&snapshot);
                if let Some(notice) = pairing_notices.observe(&snapshot, lan_allowed) {
                    let _ = events.try_send(HostEvent::Notice(notice.into()));
                }
                if open_code.closed(&snapshot) {
                    let instance = instance.clone();
                    let _ = events.try_send(HostEvent::CodeClosed { instance });
                }
                if !invitation_announced && lan_available {
                    invitation_announced = events
                        .try_send(HostEvent::Invitation {
                            instance: instance.clone(),
                            owner_nonce: command_nonce.clone(),
                            mode: rdx_control::invitation::Mode::Initial,
                        })
                        .is_ok();
                }
                if !transfer_checked {
                    transfer_checked = true;
                    if connect_host()
                        .is_ok_and(|stream| supports_native_transfer(stream, &instance))
                    {
                        write(
                            &mut lease,
                            Message::EnableNativeTransfer {
                                instance: instance.parse()?,
                            },
                        )?;
                        transfer_requested = true;
                        continue;
                    }
                }
            }
            Message::LeaseTransferReady { instance: actual }
                if transfer_requested && actual.as_str() == instance =>
            {
                transfer_ready = true;
            }
            Message::HostTransferred { instance: actual }
                if transfer_ready && actual.as_str() == instance =>
            {
                return Ok(ForegroundEnd::Transferred);
            }
            Message::ResumeCommitted {
                instance: actual,
                ticket,
            } if actual.as_str() == instance
                && restart_ticket
                    .as_ref()
                    .is_some_and(|reservation| reservation.ticket == ticket) =>
            {
                if let Some(mut reservation) = restart_ticket.take() {
                    reservation.armed = false;
                }
                continue;
            }
            Message::RestartPrepared { ticket }
                if !restart_used
                    && ticket.old_instance.as_str() == instance
                    && ticket.channel == rdx_control::CHANNEL
                    && matches!(&ticket.authority, rdx_control::ResumeAuthority::Foreground { command_nonce: actual } if actual == &command_nonce) =>
            {
                if !owner.alive()? {
                    write(
                        &mut lease,
                        Message::Stop {
                            instance: instance.clone(),
                        },
                    )?;
                    continue;
                }
                restart_used = true;
                restart_ticket = Some(RestartReservation {
                    ticket: ticket.clone(),
                    armed: true,
                });
                let _ = events.try_send(HostEvent::Notice(
                    "Restarting RDX after permission setup. Waiting for cleanup.".into(),
                ));
                write(&mut lease, Message::RestartAccepted { ticket })?;
                continue;
            }
            Message::RestartDrained {
                ticket,
                cleanup_confirmed,
            } if restart_ticket
                .as_ref()
                .map(|reservation| &reservation.ticket)
                == Some(&ticket) =>
            {
                if !cleanup_confirmed {
                    return Err(invalid("permission restart cleanup is unconfirmed"));
                }
                drop(lease);
                wait_for_exit()?;
                if !owner.alive()? {
                    cancel_restart_ticket(&ticket)?;
                    return Ok(ForegroundEnd::Stopped);
                }
                let fresh = Bootstrap::new()?;
                super::installed::launch_resume(&bundle, &fresh)?;
                lease = fresh.accept(Instant::now() + Duration::from_secs(15))?;
                instance = match read_socket(&mut lease, Duration::from_secs(5))? {
                    Message::HostHello {
                        nonce,
                        instance: next,
                    } if nonce == fresh.nonce
                        && rdx_control::valid_nonce(&next)
                        && next != instance =>
                    {
                        next
                    }
                    _ => {
                        cancel_restart_ticket(&ticket)?;
                        return Err(invalid("permission resume identity mismatch"));
                    }
                };
                if !owner.alive()? {
                    cancel_restart_ticket(&ticket)?;
                    return Err(invalid("foreground owner closed before permission resume"));
                }
                write(
                    &mut lease,
                    Message::ResumeLease {
                        nonce: fresh.nonce.clone(),
                        instance: instance.clone(),
                        ticket: ticket.clone(),
                    },
                )?;
                match read_socket(&mut lease, Duration::from_secs(5))? {
                    Message::ResumeReady {
                        nonce,
                        ticket: actual,
                    } if nonce == fresh.nonce && actual == ticket => (),
                    _ => return Err(invalid("foreground resume was not acknowledged")),
                }
                if !owner.alive()? {
                    return Err(invalid("foreground owner closed during permission resume"));
                }
                write(
                    &mut lease,
                    Message::ResumeReady {
                        nonce: fresh.nonce.clone(),
                        ticket,
                    },
                )?;
                // Consumption happens after this acknowledgement. Keep cancellation ownership until the new host reports its state.
                owner.leased(&instance, &command_nonce);

                listener_wait = ListenerWait::default();
                announced_endpoints = None;
                lan_available = false;
                invitation_announced = false;
                transfer_checked = false;
                transfer_requested = false;
                transfer_ready = false;
                permissions = PermissionNotices::new(control_pane);
                continue;
            }
            Message::Stopped {
                instance: actual,
                cleanup_confirmed,
                snapshot,
            } if actual == instance => {
                return if cleanup_confirmed
                    && !host_failed
                    && !listener_wait.timed_out
                    && snapshot.listener != "failed"
                {
                    Ok(ForegroundEnd::Stopped)
                } else if cleanup_confirmed {
                    Err(invalid("The host could not start or its listener failed. Check the LAN interface, Tailscale if used, and whether TCP49379 is already in use."))
                } else {
                    Err(invalid(
                        "Host cleanup is not confirmed. Check the installed host window.",
                    ))
                };
            }
            Message::CleanupPending { .. } => {
                return Err(io::Error::new(io::ErrorKind::InvalidData, CleanupPending))
            }
            Message::Error { code } => return Err(invalid(&code)),
            _ => return Err(invalid("invalid host lease response")),
        }
        let renewal = Instant::now() + Duration::from_secs(1);
        while Instant::now() < renewal && owner.alive()? {
            if owner.take_renewal()? {
                let _ = events.try_send(if invitation_announced && lan_available {
                    HostEvent::Invitation {
                        instance: instance.clone(),
                        owner_nonce: command_nonce.clone(),
                        mode: rdx_control::invitation::Mode::Renew,
                    }
                } else {
                    HostEvent::Notice(NO_CODE_YET.into())
                });
            }
            thread::sleep(Duration::from_millis(50));
        }
        if owner.alive()? {
            write(
                &mut lease,
                Message::Renew {
                    instance: instance.clone(),
                },
            )?;
        } else {
            socket_timeout(&lease, Duration::from_secs(50))?;
            write(
                &mut lease,
                Message::Stop {
                    instance: instance.clone(),
                },
            )?;
        }
    }
}

fn cancel_restart_ticket(ticket: &rdx_control::RestartTicket) -> io::Result<()> {
    let guard = rdx_control::LifecycleGuard::acquire(
        ticket.session,
        Instant::now() + Duration::from_secs(5),
    )?;
    if guard.restart_reservation()?.as_ref() == Some(ticket) {
        guard.write(if guard.pending_unregistration()? {
            rdx_control::SessionIntent::UnregisterPending
        } else {
            rdx_control::SessionIntent::Stopped
        })?;
    }
    Ok(())
}

fn wait_for_exit() -> io::Result<()> {
    if exited_within(Duration::from_secs(10))? {
        return Ok(());
    }
    Err(invalid(
        "Host cleanup was reported, but its instance has not exited.",
    ))
}

/// Whether the host's process ended within `limit`: its instance lock is free by then.
pub fn exited_within(limit: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + limit;
    let path = rdx_control::runtime_dir()?.join("host.lock");
    let lock = File::open(path)?;
    while Instant::now() < deadline {
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(true);
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(false)
}

/// What a start had to take out of the way before the host it runs could be replaced by the
/// build this CLI pins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Obstacles {
    /// The older host was set to start at sign-in, and its registration was removed.
    sign_in: bool,
    /// An older host was running, and was stopped.
    running: bool,
}

/// Gives the installed host, replacing it with the build this CLI pins where it differs. A
/// refusal to replace an older host because it is set to start at sign-in, or because it runs,
/// is what an update leaves behind, and a person asking to host is never told to type a
/// command for it: the registration is removed with the installed host's own startup
/// controller (`rdx host --daemon-remove`) or the host stopped (`rdx host down`), each at most
/// once, and the host asked for again. Where the host still cannot be had, what was taken away
/// is put back with the host that is still installed, so that a failed start never leaves
/// the computer without the sign-in startup or the host it had.
fn ensure_replacing() -> io::Result<(std::path::PathBuf, Obstacles)> {
    let ensure = || {
        super::component::ensure(super::component::Component::Host, &mut || Ok(false))
            .map(|installed| installed.path().to_owned())
    };
    let mut cleared = Obstacles::default();
    loop {
        let error = match ensure() {
            Ok(bundle) => return Ok((bundle, cleared)),
            Err(error) => error,
        };
        let outcome = if !cleared.sign_in && super::installed::is_sign_in_refusal(&error) {
            cleared.sign_in = true;
            uninstall(&mut io::sink())
        } else if !cleared.running && super::installed::is_host_in_use(&error) {
            cleared.running = true;
            down(&mut io::sink())
        } else {
            put_back(cleared);
            return Err(error);
        };
        if let Err(failed) = outcome {
            put_back(cleared);
            return Err(io::Error::new(
                failed.kind(),
                format!("{error} (clearing it failed: {failed})"),
            ));
        }
    }
}

/// Puts back what a start that failed took away, with the host still installed and its own
/// startup controller: its sign-in registration, which also starts it, or the host it
/// stopped, until sign-out. Nothing taken away is nothing to do; a host that cannot be put
/// back is left as the failed start left it, which the start's error already says.
fn put_back(cleared: Obstacles) {
    let action = if cleared.sign_in {
        StartupAction::Install
    } else if cleared.running {
        StartupAction::Detach
    } else {
        return;
    };
    let bundle = match super::installed::host_for_shutdown() {
        Ok(ShutdownHost::Current(bundle)) => bundle,
        Ok(ShutdownHost::Mismatched(host)) => host.path().to_owned(),
        Ok(ShutdownHost::Absent) | Err(_) => return,
    };
    if matches!(
        rdx_control::startup_capability(&bundle, rdx_control::CHANNEL),
        Ok(Some(_))
    ) {
        let _ = startup_operation(&bundle, action);
    }
}

/// The installed host a background start runs, with whether its sign-in registration had to
/// be taken off to replace it (`Obstacles::sign_in`), which the start then puts back.
fn installed_startup_host(purpose: &str) -> io::Result<(std::path::PathBuf, Obstacles)> {
    let (bundle, cleared) = ensure_replacing()?;
    if rdx_control::startup_capability(&bundle, rdx_control::CHANNEL)?.is_none() {
        return Err(invalid(&format!(
            "The installed host does not support {purpose}. Update RDX Host, then retry."
        )));
    }
    Ok((bundle, cleared))
}

fn running_instance() -> io::Result<Option<String>> {
    match connect_host() {
        Ok(mut stream) => {
            write(&mut stream, Message::Inspect {})?;
            match read_socket(&mut stream, Duration::from_secs(5))? {
                Message::HostState { instance, .. } => Ok(Some(instance)),
                _ => Err(invalid("invalid existing host state")),
            }
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn confirmed_native(report: &StartupReport) -> bool {
    matches!(&report.hosting,
        StartupHosting::Live { lifetime: rdx_control::HostLifetime::Native {}, snapshot, .. }
            if matches!(snapshot.listener.as_str(), "starting" | "listening"))
}

/// Why startup is not enabled yet. A detached host keeps running meanwhile, since
/// installation keeps it until registration is confirmed.
fn unfinished_startup(report: &StartupReport) -> &'static str {
    let approval = report.registration == StartupRegistration::RequiresApproval;
    match (approval, confirmed_native(report)) {
        (true, true) => "Startup needs approval in System Settings > General > Login Items. Hosting continues in the background until you sign out or restart. Run this command again after approval to also host at sign-in.",
        (true, false) => "Startup needs approval in System Settings > General > Login Items. Run this command again after approval.",
        (false, true) => "macOS could not enable RDX startup. Hosting continues in the background until you sign out or restart. Stop with rdx host down.",
        (false, false) => "macOS could not enable RDX startup. Hosting has not been made independent of this terminal.",
    }
}

/// `host --daemon`: registers sign-in startup and hosts now, independently of this terminal.
pub fn install(output: &mut impl Write, invitations: Invitations) -> io::Result<()> {
    let (bundle, _) = installed_startup_host("startup")?;
    let previous_instance = running_instance()?;
    let report = startup_operation(&bundle, StartupAction::Install)?;
    if report.registration != StartupRegistration::Enabled {
        return Err(invalid(unfinished_startup(&report)));
    }
    if !confirmed_native(&report) {
        return Err(invalid(
            "Startup is enabled, but an independent running host has not been confirmed.",
        ));
    }
    writeln!(
        output,
        "Hosting this Mac now and at every sign-in, independently of this terminal."
    )?;
    report_background(output, report.hosting, previous_instance, invitations)?;
    writeln!(
        output,
        "Stop with rdx host down. Stop starting at sign-in with rdx host --daemon-remove."
    )
}

/// `host --detach`: hosts independently of this terminal until sign-out or restart,
/// without sign-in startup. A host running in another terminal moves to the background.
pub fn detach(output: &mut impl Write, invitations: Invitations) -> io::Result<()> {
    let (bundle, cleared) = installed_startup_host("background hosting")?;
    let previous_instance = running_instance()?;
    // A host whose sign-in registration was removed to replace it is registered again: the
    // person set it to start at sign-in, and an update must not take that away.
    let action = if cleared.sign_in {
        StartupAction::Install
    } else {
        StartupAction::Detach
    };
    let report = startup_operation(&bundle, action).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("Background hosting did not start: {error}. If RDX Host is older than this command, update it, then retry."),
        )
    })?;
    if !confirmed_native(&report) {
        return Err(invalid(
            "Background hosting was requested, but an independent running host has not been confirmed.",
        ));
    }
    writeln!(
        output,
        "Hosting this Mac in the background until you sign out or restart."
    )?;
    report_background(output, report.hosting, previous_instance, invitations)?;
    if report.registration == StartupRegistration::Enabled {
        writeln!(
            output,
            "Sign-in startup is also on; rdx host --daemon-remove turns it off."
        )?;
    }
    writeln!(
        output,
        "Hosting continues in the background. Stop with rdx host down."
    )
}

/// Prints how to join a host that no longer depends on this terminal, and a pairing
/// code when the host was not already running before this command.
fn report_background(
    output: &mut impl Write,
    hosting: StartupHosting,
    previous_instance: Option<String>,
    invitations: Invitations,
) -> io::Result<()> {
    let StartupHosting::Live {
        mut snapshot,
        instance,
        ..
    } = hosting
    else {
        return Ok(());
    };
    if let Some(line) = missing_access(&snapshot, rdx_control::running_control_pane()) {
        writeln!(output, "{line}")?;
    }
    let mut lines = JoinLines::default();
    let mut names = SelfName::lookup();
    let fresh = previous_instance.as_deref() != Some(instance.as_str());
    let allows_lan = rdx_session::lan::hosting::installed().allows_lan();
    if fresh && allows_lan {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !has_lan(&snapshot) && Instant::now() < deadline {
            let mut status = connect_host()?;
            write(&mut status, Message::Inspect {})?;
            match read_socket(&mut status, Duration::from_secs(2))? {
                Message::HostState {
                    instance: actual,
                    snapshot: next,
                } if actual == instance.as_str() => *snapshot = next,
                _ => return Err(invalid("host changed before invitation")),
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    let endpoints = &snapshot.endpoints;
    write_join_lines(output, instance.as_str(), endpoints, &mut lines, &mut names)?;
    if !fresh {
        return writeln!(output, "{}", rdx_words::host::NO_CODE_REQUESTED);
    }
    if !allows_lan {
        return writeln!(output, "{}", super::host_lan::OFF_NOTICE);
    }
    if has_lan(&snapshot) {
        let presented = present_invitation(
            output,
            instance.as_str(),
            None,
            rdx_control::invitation::Mode::Initial,
            &mut lines,
            invitations,
        );
        presented.map_err(io::Error::from)
    } else {
        let notice = pairing_notice(snapshot.pairing, lan_allowed);
        writeln!(output, "{notice}")
    }
}

/// Whether the installed host is registered to start at sign-in, as that host itself says:
/// macOS answers only the app that registers (`StartupAction::Inspect` changes nothing, and
/// asks no host to start, stop or detach). No installed host is registered for nothing. An
/// installed host of another version is asked too; one that cannot be asked is not read.
pub fn sign_in() -> super::own_host::SignIn {
    use super::own_host::SignIn;
    // An installed host of another version, as one is right after an update put a newer rdx
    // in place, is asked by its own startup controller as well: its registration is what
    // the update has to move, and asking it changes nothing.
    let bundle = match super::installed::host_for_shutdown() {
        Ok(ShutdownHost::Current(bundle)) => bundle,
        Ok(ShutdownHost::Mismatched(host)) => host.path().to_owned(),
        Ok(ShutdownHost::Absent) => return SignIn::Off,
        Err(_) => return SignIn::Unread,
    };
    if !matches!(
        rdx_control::startup_capability(&bundle, rdx_control::CHANNEL),
        Ok(Some(_))
    ) {
        return SignIn::Unread;
    }
    match startup_operation(&bundle, StartupAction::Inspect) {
        Ok(report) => SignIn::of(report.registration),
        Err(_) => SignIn::Unread,
    }
}

pub fn down(output: &mut impl Write) -> io::Result<()> {
    down_with_startup(output, false)
}

pub fn uninstall(output: &mut impl Write) -> io::Result<()> {
    down_with_startup(output, true)?;
    if crate::host_mic::installed_driver_exists() {
        writeln!(output, "{}", rdx_words::mic::cli::UNINSTALL_HOST_REMINDER)?;
    }
    Ok(())
}

fn down_with_startup(output: &mut impl Write, uninstall: bool) -> io::Result<()> {
    let action = if uninstall {
        StartupAction::Uninstall
    } else {
        StartupAction::Stop
    };
    match super::installed::host_for_shutdown()? {
        ShutdownHost::Current(bundle) => {
            match rdx_control::startup_capability(&bundle, rdx_control::CHANNEL)? {
                Some(_) => report_shutdown(output, &startup_operation(&bundle, action)?, uninstall),
                None => socket_shutdown(output, uninstall, &|_| Ok(())),
            }
        }
        ShutdownHost::Mismatched(host) => down_mismatched(output, &host, action),
        ShutdownHost::Absent => Err(invalid(
            "No verified installed host is available for shutdown.",
        )),
    }
}

fn report_shutdown(
    output: &mut impl Write,
    report: &StartupReport,
    uninstall: bool,
) -> io::Result<()> {
    if !matches!(report.hosting, StartupHosting::Absent {}) {
        return Err(invalid("host cleanup is not confirmed"));
    }
    writeln!(output, "Hosting stopped. Cleanup confirmed.")?;
    if !uninstall {
        return Ok(());
    }
    if report.registration != StartupRegistration::NotRegistered {
        return Err(invalid("startup removal is not confirmed"));
    }
    if matches!(
        report.recovery,
        Some(UnregistrationRecovery::Cleared | UnregistrationRecovery::Unregistered)
    ) {
        writeln!(output, "Completed an interrupted startup removal.")?;
    }
    writeln!(
        output,
        "RDX will no longer start at sign-in. Device identity and saved pairings were kept."
    )
}

/// An installed host that no longer matches this CLI keeps its control-protocol
/// shutdown paths: its own startup controller first, then its verified control socket.
fn down_mismatched(
    output: &mut impl Write,
    host: &MismatchedHost,
    action: StartupAction,
) -> io::Result<()> {
    let uninstall = action == StartupAction::Uninstall;
    writeln!(output, "{}", host.notice())?;
    let controller = match rdx_control::startup_capability(host.path(), rdx_control::CHANNEL) {
        Ok(capability) => capability.is_some(),
        Err(error) => {
            writeln!(
                output,
                "The installed host's startup capability was not recognized ({error})."
            )?;
            false
        }
    };
    if controller {
        match startup_operation(host.path(), action) {
            Ok(report) => return report_shutdown(output, &report, uninstall),
            Err(error) if uninstall => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("The installed host's startup controller did not complete startup removal: {error}. Update the RDX host component, then retry."),
                ))
            }
            Err(error) => writeln!(
                output,
                "The installed host's startup controller did not respond compatibly ({error}). Stopping over its local control socket."
            )?,
        }
    }
    socket_shutdown(output, uninstall, &|stream| host.verify_peer(stream))
}

type PeerCheck<'a> = &'a dyn Fn(&std::os::unix::net::UnixStream) -> io::Result<()>;

fn socket_shutdown(output: &mut impl Write, uninstall: bool, verify: PeerCheck) -> io::Result<()> {
    let stopped = stop_over_socket(output, verify)?;
    if uninstall {
        return Err(invalid("The installed startup controller could not be verified. Startup removal was not performed."));
    }
    if stopped == FallbackStop::StartupUnverified {
        return Err(invalid("Hosting stopped, but the installed startup controller could not be verified. Suppression of automatic startup is unverified."));
    }
    Ok(())
}

pub fn reset(output: &mut impl Write) -> io::Result<()> {
    let (bundle, mismatched) = match super::installed::host_for_shutdown()? {
        ShutdownHost::Current(bundle) => (bundle, false),
        ShutdownHost::Mismatched(host) => {
            writeln!(output, "{}", host.notice())?;
            (host.path().to_owned(), true)
        }
        ShutdownHost::Absent => {
            return Err(invalid(
                "No verified installed host is available to reset startup state.",
            ))
        }
    };
    if rdx_control::startup_capability(&bundle, rdx_control::CHANNEL)?.is_none() {
        return Err(invalid(
            "The installed host does not support startup, so it has no startup removal to reset.",
        ));
    }
    let report = startup_operation(&bundle, StartupAction::Reset).map_err(|error| {
        if mismatched {
            io::Error::new(
                error.kind(),
                format!("The installed host did not complete the reset: {error}. If it predates this CLI, update the RDX host component, then retry."),
            )
        } else {
            error
        }
    })?;
    writeln!(output, "{}", reset_summary(&report)?)?;
    writeln!(output, "Device identity and pairing data were preserved.")
}

fn reset_summary(report: &StartupReport) -> io::Result<&'static str> {
    let removed = report.registration == StartupRegistration::NotRegistered
        && matches!(report.hosting, StartupHosting::Absent {});
    match report.recovery {
        Some(UnregistrationRecovery::NotPending) => {
            Ok("No interrupted startup removal was found. Nothing changed.")
        }
        Some(UnregistrationRecovery::Cleared) if removed => Ok("macOS reports no startup registration. Cleared the interrupted startup removal; startup can be installed again."),
        Some(UnregistrationRecovery::Unregistered) if removed => Ok("Retried startup removal and macOS confirmed it. Cleared the interrupted startup removal; startup can be installed again."),
        _ => Err(invalid("The installed host did not confirm the reset outcome.")),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum FallbackStop {
    Absent,
    Foreground,
    StartupUnverified,
}

/// Asks the host on `stream` who keeps it alive. None when it does not say, or when another
/// host than `instance` answers.
pub(crate) fn inspect_lifetime(
    mut stream: std::os::unix::net::UnixStream,
    instance: &str,
) -> Option<rdx_control::HostLifetime> {
    write(&mut stream, Message::InspectLifetime {}).ok()?;
    match read_socket(&mut stream, Duration::from_secs(2)).ok()? {
        Message::HostLifetime {
            instance: actual,
            lifetime,
        } if actual.as_str() == instance => Some(lifetime),
        _ => None,
    }
}

fn connect_verified(verify: PeerCheck) -> io::Result<std::os::unix::net::UnixStream> {
    let stream = connect_host()?;
    verify(&stream)?;
    Ok(stream)
}

fn stop_over_socket(output: &mut impl Write, verify: PeerCheck) -> io::Result<FallbackStop> {
    let mut inspect = match connect_verified(verify) {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            writeln!(output, "RDX is not hosting.")?;
            return Ok(FallbackStop::Absent);
        }
        Err(error) => return Err(error),
    };
    write(&mut inspect, Message::Inspect {})?;
    let instance = match read_socket(&mut inspect, Duration::from_secs(5))? {
        Message::HostState { instance, .. } => instance,
        _ => return Err(invalid("invalid host identity response")),
    };
    // A host that cannot report its lifetime predates native ownership, so it is foreground.
    let foreground = !matches!(
        connect_verified(verify)
            .ok()
            .and_then(|stream| inspect_lifetime(stream, &instance)),
        Some(rdx_control::HostLifetime::Native {} | rdx_control::HostLifetime::Stopping {})
    );
    let mut stream = connect_verified(verify)?;
    socket_timeout(&stream, Duration::from_secs(50))?;
    write(
        &mut stream,
        Message::Stop {
            instance: instance.clone(),
        },
    )?;
    match read_socket(&mut stream, Duration::from_secs(50))? {
        Message::Stopped {
            instance: actual,
            cleanup_confirmed: true,
            ..
        } if actual == instance => (),
        _ => {
            return Err(invalid(
                "Host cleanup is not confirmed. Check the installed host window.",
            ))
        }
    }
    wait_for_exit()?;
    writeln!(output, "Hosting stopped. Cleanup confirmed.")?;
    Ok(if foreground {
        FallbackStop::Foreground
    } else {
        FallbackStop::StartupUnverified
    })
}

#[cfg(test)]
mod tests {
    fn observed_permissions(
        screen: &str,
        accessibility: &str,
        posting: &str,
    ) -> rdx_control::HostSnapshot {
        rdx_control::HostSnapshot {
            screen_capture: screen.into(),
            accessibility: accessibility.into(),
            event_posting: posting.into(),
            desktop: "verification_pending".into(),
            ..rdx_control::HostSnapshot::default()
        }
    }

    #[test]
    fn occupancy_notices_announce_only_connection_transitions() {
        let mut notices = super::OccupancyNotices::default();
        assert_eq!(notices.observe("vacant"), None);
        assert_eq!(notices.observe("vacant"), None);
        assert_eq!(notices.observe("admitting"), None);
        assert_eq!(
            notices.observe("in_use"),
            Some("A device connected to this Mac.")
        );
        assert_eq!(notices.observe("in_use"), None);
        assert_eq!(notices.observe("draining"), None);
        assert_eq!(
            notices.observe("vacant"),
            Some("The device disconnected. Still hosting.")
        );
        assert_eq!(notices.observe("cleanup_uncertain"), None);
        assert_eq!(notices.observe("vacant"), None);

        let mut already_connected = super::OccupancyNotices::default();
        assert_eq!(already_connected.observe("in_use"), None);
        assert_eq!(
            already_connected.observe("vacant"),
            Some("The device disconnected. Still hosting.")
        );
        let mut admitting_first = super::OccupancyNotices::default();
        assert_eq!(admitting_first.observe("admitting"), None);
        assert_eq!(
            admitting_first.observe("in_use"),
            Some("A device connected to this Mac.")
        );
    }

    /// The host saves the device it let in on a thread of its own, so the line that names it
    /// can come a turn after the snapshot that says a device connected, or a turn before.
    /// Either way it is the one line said of that join.
    #[test]
    fn a_device_named_as_it_joins_is_not_also_said_to_have_connected() {
        const CONNECTED: &str = "A device connected to this Mac.";
        const LEFT: &str = "The device disconnected. Still hosting.";
        // Each case is a host start of its own.
        let turns = |turns: &[(Option<&'static str>, bool)]| {
            let mut line = super::ConnectedLine::default();
            let said = turns
                .iter()
                .map(|(occupancy, is_named)| line.observe(*occupancy, *is_named));
            said.collect::<Vec<_>>()
        };
        let none: &[&str] = &[];
        // Named in the same turn, the next one and the one before.
        assert_eq!(turns(&[(Some(CONNECTED), true)]), [none]);
        let next = [(Some(CONNECTED), false), (None, true)];
        assert_eq!(turns(&next), [none, none]);
        let before = [(None, true), (Some(CONNECTED), false), (None, false)];
        assert_eq!(turns(&before), [none, none, none]);
        // Not named: said a turn late, before what the next turn says of the device.
        let unnamed = [(Some(CONNECTED), false), (None, false)];
        assert_eq!(turns(&unnamed), [none, &[CONNECTED]]);
        let gone = [(Some(CONNECTED), false), (Some(LEFT), false)];
        assert_eq!(turns(&gone), [none, &[CONNECTED, LEFT]]);
        assert_eq!(turns(&[(Some(LEFT), true)]), [&[LEFT]]);
    }

    #[test]
    fn permission_notices_separate_initial_check_from_real_unknown() {
        let mut notices = super::PermissionNotices::new(ControlPane::Accessibility);
        let initial = rdx_control::HostSnapshot::default();
        assert_eq!(notices.observe(&initial), ["Checking desktop access."]);
        assert!(notices.observe(&initial).is_empty());
        let unknown = observed_permissions("unknown", "unknown", "unknown");
        let reported = notices.observe(&unknown);
        assert_eq!(reported.len(), 2);
        assert_eq!(reported[0], "Host permissions: Screen Recording unknown; Accessibility unknown; event posting unknown.");
        assert!(reported[1].contains("could not check"));
        assert!(!reported[1].contains("Waiting for"));
        assert!(notices.observe(&unknown).is_empty());
    }

    #[test]
    fn permission_notices_keep_initial_to_granted_path_free_of_setup_guidance() {
        let mut notices = super::PermissionNotices::new(ControlPane::Accessibility);
        let granted = observed_permissions("granted", "granted", "granted");
        assert_eq!(
            notices.observe(&rdx_control::HostSnapshot::default()),
            ["Checking desktop access."]
        );
        assert!(notices.observe(&granted).is_empty());
        assert!(notices.observe(&granted).is_empty());
        assert!(notices
            .observe(&rdx_control::HostSnapshot::default())
            .is_empty());
        assert!(notices.observe(&granted).is_empty());
    }

    #[test]
    fn permission_notices_preserve_each_missing_or_unavailable_grant() {
        for index in 0..3 {
            for state in ["not_granted", "unknown"] {
                let mut values = ["granted"; 3];
                values[index] = state;
                let snapshot = observed_permissions(values[0], values[1], values[2]);
                let mut notices = super::PermissionNotices::new(ControlPane::Accessibility);
                let reported = notices.observe(&snapshot);
                assert_eq!(reported.len(), 2);
                assert!(reported[0].contains(state));
                assert!(reported[1].contains(if state == "unknown" {
                    "could not check"
                } else {
                    "Permission is needed"
                }));
                assert!(notices.observe(&snapshot).is_empty());
                assert_eq!(
                    notices.observe(&observed_permissions("granted", "granted", "granted")),
                    ["Desktop access is granted."]
                );
                assert_eq!(notices.observe(&snapshot).len(), 2);
            }
        }
        let mixed = observed_permissions("not_granted", "granted", "unknown");
        let reported = super::PermissionNotices::new(ControlPane::Accessibility).observe(&mixed);
        assert!(reported[1].contains("missing or could not be checked"));
    }

    #[test]
    fn permission_wait_suspends_listener_deadline_until_grants_recover() {
        let now = std::time::Instant::now();
        let mut wait = super::ListenerWait::default();
        let mut snapshot = rdx_control::HostSnapshot {
            listener: "starting".into(),
            ..rdx_control::HostSnapshot::default()
        };
        for seconds in [0, 31, 120] {
            assert!(!wait.observe(&snapshot, now + std::time::Duration::from_secs(seconds)));
        }
        snapshot.screen_capture = "granted".into();
        snapshot.accessibility = "granted".into();
        snapshot.event_posting = "granted".into();
        assert!(!wait.observe(&snapshot, now + std::time::Duration::from_secs(121)));
        assert!(!wait.observe(&snapshot, now + std::time::Duration::from_secs(150)));
        assert!(wait.observe(&snapshot, now + std::time::Duration::from_secs(151)));
    }

    #[test]
    fn missing_access_resets_listener_wait_and_listening_never_claims_operation() {
        let now = std::time::Instant::now();
        let mut wait = super::ListenerWait::default();
        let mut snapshot = rdx_control::HostSnapshot {
            screen_capture: "granted".into(),
            accessibility: "granted".into(),
            event_posting: "granted".into(),
            ..rdx_control::HostSnapshot::default()
        };
        assert!(!wait.observe(&snapshot, now));
        snapshot.accessibility = "not_granted".into();
        assert!(!wait.observe(&snapshot, now + std::time::Duration::from_secs(40)));
        snapshot.accessibility = "granted".into();
        assert!(!wait.observe(&snapshot, now + std::time::Duration::from_secs(100)));
        snapshot.listener = "listening".into();
        assert!(!wait.observe(&snapshot, now + std::time::Duration::from_secs(140)));
        assert_eq!(snapshot.desktop, "not_attempted");
    }

    /// LAN hosting turned off while the host runs leaves a host without Tailscale no address,
    /// and it says "starting" until it has one again. That host started: it is not stopped.
    #[test]
    fn a_host_that_listened_is_kept_while_it_has_no_address_to_listen_on() {
        let now = std::time::Instant::now();
        let at = |seconds| now + std::time::Duration::from_secs(seconds);
        let mut wait = super::ListenerWait::default();
        let mut snapshot = observed_permissions("granted", "granted", "granted");
        assert!(!wait.observe(&snapshot, at(0)));
        snapshot.listener = "listening".into();
        assert!(!wait.observe(&snapshot, at(10)));
        snapshot.listener = "starting".into();
        for seconds in [11, 41, 600] {
            assert!(!wait.observe(&snapshot, at(seconds)), "{seconds}");
        }
    }

    use super::*;

    /// A snapshot of a host that listens on Tailscale, or says `listener`, with a LAN
    /// address or without one.
    fn lan_snapshot(
        listener: &str,
        has_lan: bool,
        pairing: rdx_control::PairingAvailability,
    ) -> rdx_control::HostSnapshot {
        let lan = endpoint(rdx_control::HostTransport::Lan, "192.0.2.20:49379");
        rdx_control::HostSnapshot {
            listener: listener.into(),
            pairing,
            endpoints: has_lan.then_some(lan).into_iter().collect(),
            ..observed_permissions("granted", "granted", "granted")
        }
    }

    /// Without a switch each join line is printed once. After the notice that LAN hosting
    /// is off, the line for this network is printed again once the host is back on it.
    #[test]
    fn the_lan_join_line_is_printed_again_after_the_notice_that_lan_hosting_is_off() {
        use rdx_control::HostTransport::{Lan, Tailscale};
        let both = [
            endpoint(Lan, "192.0.2.20:49379"),
            endpoint(Tailscale, "198.51.100.7:49379"),
        ];
        let mut lines = JoinLines::default();
        let mut names = SelfName::fixed(None);
        let mut output = Vec::new();
        assert_eq!(lines.update(&both, &mut names).len(), 2);
        write_notice(&mut output, "Synthetic advice.", &mut lines).unwrap();
        assert!(lines.update(&both, &mut names).is_empty());
        let off = crate::host_lan::OFF_NOTICE;
        write_notice(&mut output, off, &mut lines).unwrap();
        let again = lines.update(&both, &mut names);
        assert_eq!(again, [crate::host_banner::join_line(Lan, "192.0.2.20")]);
        let printed = String::from_utf8(output).unwrap();
        assert_eq!(printed, format!("Synthetic advice.\n{off}\n"));
    }

    #[test]
    fn access_line_appears_only_for_known_missing_grants() {
        let mut snapshot = observed_permissions("granted", "granted", "granted");
        let pane = ControlPane::Accessibility;
        assert_eq!(missing_access(&snapshot, pane), None);
        assert_eq!(
            missing_access(&rdx_control::HostSnapshot::default(), pane),
            None
        );
        snapshot.accessibility = "not_granted".into();
        assert!(missing_access(&snapshot, ControlPane::Accessibility)
            .unwrap()
            .contains("Accessibility not_granted"));
        assert!(missing_access(&snapshot, ControlPane::DeviceControl)
            .unwrap()
            .contains("Device Control and Data Access not_granted"));
    }

    #[test]
    fn the_permission_notice_names_the_pane_this_mac_shows() {
        let unknown = observed_permissions("unknown", "unknown", "unknown");
        let reported = super::PermissionNotices::new(ControlPane::DeviceControl).observe(&unknown);
        assert_eq!(reported[0], "Host permissions: Screen Recording unknown; Device Control and Data Access unknown; event posting unknown.");
    }

    #[test]
    fn a_second_terminal_is_told_how_to_get_a_code_without_stopping_the_host() {
        assert!(ALREADY_IN_TERMINAL.contains("Press Enter there"));
        assert!(ALREADY_IN_TERMINAL.contains("rdx host --detach"));
    }

    /// A host that is not listening yet offers no route to join, whatever endpoints it lists.
    #[test]
    fn a_running_background_host_that_is_not_listening_prints_no_join_line() {
        let mut snapshot =
            lan_snapshot("starting", false, rdx_control::PairingAvailability::Closed);
        snapshot.endpoints = vec![endpoint(
            rdx_control::HostTransport::Tailscale,
            "198.51.100.7:49379",
        )];
        let mut output = Vec::new();
        report_running_background(&mut output, &instance(), &snapshot).unwrap();
        let printed = String::from_utf8(output).unwrap();
        assert!(!printed.contains("rdx join"), "{printed}");
    }

    /// An owner the test stops and asks for renewals, as a signal and Enter do for a terminal.
    #[derive(Default)]
    struct Flags {
        is_stopped: AtomicBool,
        wants_renewal: AtomicBool,
    }

    struct FlagOwner(std::sync::Arc<Flags>);

    impl LeaseOwner for FlagOwner {
        fn alive(&self) -> io::Result<bool> {
            Ok(!self.0.is_stopped.load(Ordering::Acquire))
        }
        fn stop(&self) {
            self.0.is_stopped.store(true, Ordering::Release);
        }
        fn take_renewal(&self) -> io::Result<bool> {
            Ok(self.0.wants_renewal.swap(false, Ordering::AcqRel))
        }
    }

    const LEASE_NONCE: &str = "synthetic-lease-nonce";

    struct LeaseUnderTest {
        host: std::os::unix::net::UnixStream,
        flags: std::sync::Arc<Flags>,
        events: std::sync::mpsc::Receiver<HostEvent>,
        lease: thread::JoinHandle<io::Result<ForegroundEnd>>,
    }

    impl LeaseUnderTest {
        /// A lease already granted; the test plays the host at the other end of it. The lease
        /// also asks the control socket of a host that runs on this computer, if one does,
        /// what it supports: a read that changes nothing, and that host is never this one.
        fn start() -> Self {
            let (lease, host) = std::os::unix::net::UnixStream::pair().unwrap();
            let flags = std::sync::Arc::new(Flags::default());
            let owner = FlagOwner(flags.clone());
            let (sender, events) = std::sync::mpsc::sync_channel(8);
            let lease = thread::spawn(move || {
                let bundle = std::path::PathBuf::new();
                run_lease(lease, instance(), LEASE_NONCE.into(), bundle, owner, sender)
            });
            Self {
                host,
                flags,
                events,
                lease,
            }
        }

        fn report(&mut self, endpoints: Vec<rdx_control::HostEndpoint>) {
            let snapshot = rdx_control::HostSnapshot {
                listener: "listening".into(),
                address: Some("192.0.2.20:49379".into()),
                // Anything else is a pairing fault, which the lease reports first.
                pairing: rdx_control::PairingAvailability::Closed,
                endpoints,
                ..observed_permissions("granted", "granted", "granted")
            };
            self.state(snapshot);
        }

        /// The host answers the lease with `snapshot`.
        fn state(&mut self, snapshot: rdx_control::HostSnapshot) {
            let instance = instance();
            write(&mut self.host, Message::HostState { instance, snapshot }).unwrap();
        }

        fn event(&self) -> HostEvent {
            self.events.recv_timeout(Duration::from_secs(5)).unwrap()
        }

        fn said(&mut self) -> Message {
            read_socket(&mut self.host, Duration::from_secs(5)).unwrap()
        }

        fn stop(self, cleanup_confirmed: bool) -> io::Result<ForegroundEnd> {
            self.stop_answered(Message::Stopped {
                instance: instance(),
                cleanup_confirmed,
                snapshot: rdx_control::HostSnapshot::default(),
            })
        }

        /// The owner goes away, the lease asks the host to stop, and the host answers. A
        /// renewal that was already on its way is answered first, as a host would.
        fn stop_answered(mut self, answer: Message) -> io::Result<ForegroundEnd> {
            self.flags.is_stopped.store(true, Ordering::Release);
            loop {
                match self.said() {
                    Message::Renew { .. } => self.report(Vec::new()),
                    Message::Stop { instance: asked } if asked == instance() => break,
                    _ => panic!("the lease sent something other than a renewal or a stop"),
                }
            }
            write(&mut self.host, answer).unwrap();
            self.lease.join().unwrap()
        }
    }

    fn instance() -> String {
        "a".repeat(64)
    }

    fn endpoint(transport: rdx_control::HostTransport, address: &str) -> rdx_control::HostEndpoint {
        rdx_control::HostEndpoint {
            transport,
            address: address.parse().unwrap(),
        }
    }

    #[test]
    fn a_lease_offers_codes_under_its_nonce_renews_and_stops_the_host_with_its_owner() {
        use rdx_control::invitation::Mode;
        let mut lease = LeaseUnderTest::start();
        // Asked for before the host reports, so the lease finds it in its first wait whatever
        // the timing: it looks only between two renewals.
        lease.flags.wants_renewal.store(true, Ordering::Release);
        lease.report(vec![endpoint(
            rdx_control::HostTransport::Lan,
            "192.0.2.20:49379",
        )]);
        assert!(
            matches!(lease.event(), HostEvent::Listening { instance: named, endpoints }
            if named == instance() && endpoints.len() == 1)
        );
        let is_offer = |event: HostEvent, expected: Mode| {
            matches!(event, HostEvent::Invitation { instance: named, owner_nonce, mode }
                if named == instance() && owner_nonce == LEASE_NONCE && mode == expected)
        };
        assert!(is_offer(lease.event(), Mode::Initial));
        assert!(is_offer(lease.event(), Mode::Renew));
        assert!(
            matches!(lease.said(), Message::Renew { instance: renewed } if renewed == instance())
        );
        // The host answers a renewal with its state, and the lease goes on.
        lease.report(vec![endpoint(
            rdx_control::HostTransport::Lan,
            "192.0.2.20:49379",
        )]);
        assert_eq!(lease.stop(true).unwrap(), ForegroundEnd::Stopped);
    }

    /// A host without Tailscale has no address while LAN hosting is turned off: it says
    /// that it is starting, and comes back at the address it had. It is announced again
    /// then, so that its terminal can say how to join it there.
    #[test]
    fn a_host_that_listens_again_at_the_address_it_had_is_announced_again() {
        let lan = || {
            vec![endpoint(
                rdx_control::HostTransport::Lan,
                "192.0.2.20:49379",
            )]
        };
        let is_renewal = |said: Message| matches!(said, Message::Renew { .. });
        let mut lease = LeaseUnderTest::start();
        lease.report(lan());
        assert!(matches!(lease.event(), HostEvent::Listening { .. }));
        assert!(matches!(lease.event(), HostEvent::Invitation { .. }));
        assert!(is_renewal(lease.said()));
        // The pairing word of a host whose LAN hosting is on its way names no fault.
        let on_its_way = rdx_control::PairingAvailability::Closed;
        lease.state(lan_snapshot("starting", false, on_its_way));
        assert!(is_renewal(lease.said()));
        // It listens nowhere meanwhile, so the terminal drops the route it had for a QR code.
        assert!(matches!(lease.event(),
            HostEvent::Listening { endpoints, .. } if endpoints.is_empty()));
        lease.report(lan());
        assert!(matches!(lease.event(),
            HostEvent::Listening { endpoints, .. } if endpoints == lan()));
        assert_eq!(lease.stop(true).unwrap(), ForegroundEnd::Stopped);
    }

    /// A host on Tailscale alone gives no code, and the terminal draws the code-free QR code
    /// of its key when the host's record of it is saved, which can be after the endpoints
    /// were announced and with no change in them. Each report of a host that still listens
    /// there is passed on for the terminal to try again, and a host that listens on this
    /// network as well has no code-free QR code to retry.
    #[test]
    fn a_report_of_a_host_on_no_lan_address_is_passed_on_for_the_code_free_qr_to_retry() {
        let tailscale = || {
            vec![endpoint(
                rdx_control::HostTransport::Tailscale,
                "198.51.100.7:49379",
            )]
        };
        let mut lease = LeaseUnderTest::start();
        lease.report(tailscale());
        assert!(matches!(lease.event(), HostEvent::Listening { .. }));
        assert!(matches!(lease.said(), Message::Renew { .. }));
        lease.report(tailscale());
        assert!(matches!(lease.event(),
            HostEvent::StillListening { instance: named, endpoints }
            if named == instance() && endpoints == tailscale()));
        assert_eq!(lease.stop(true).unwrap(), ForegroundEnd::Stopped);

        let both = || {
            vec![
                endpoint(rdx_control::HostTransport::Tailscale, "198.51.100.7:49379"),
                endpoint(rdx_control::HostTransport::Lan, "192.0.2.20:49379"),
            ]
        };
        let mut lease = LeaseUnderTest::start();
        lease.report(both());
        assert!(matches!(lease.event(), HostEvent::Listening { .. }));
        assert!(matches!(lease.event(), HostEvent::Invitation { .. }));
        assert!(matches!(lease.said(), Message::Renew { .. }));
        lease.report(both());
        assert!(matches!(lease.said(), Message::Renew { .. }));
        assert!(lease.events.try_recv().is_err());
        // The host answers the renewal, as `stop` expects it to.
        lease.report(both());
        assert_eq!(lease.stop(true).unwrap(), ForegroundEnd::Stopped);
    }

    /// The terminal's event loop ends once the lease ends, so `rdx host` exits as soon as its
    /// host is stopped or handed off: nothing the lease started for a closed code holds a
    /// sender of the events past it, also while the host is asked why the code closed.
    #[test]
    fn a_code_that_closed_holds_the_terminal_no_longer_than_the_lease() {
        let lan = || {
            vec![endpoint(
                rdx_control::HostTransport::Lan,
                "192.0.2.20:49379",
            )]
        };
        let mut lease = LeaseUnderTest::start();
        let open = rdx_control::HostSnapshot {
            listener: "listening".into(),
            address: Some("192.0.2.20:49379".into()),
            pairing: rdx_control::PairingAvailability::Open,
            endpoints: lan(),
            ..observed_permissions("granted", "granted", "granted")
        };
        lease.state(open);
        assert!(matches!(lease.said(), Message::Renew { .. }));
        // The code closes on a host that still listens here.
        lease.report(lan());
        assert!(matches!(lease.said(), Message::Renew { .. }));
        lease.report(lan());
        let (_, unused) = std::sync::mpsc::sync_channel(0);
        let events = std::mem::replace(&mut lease.events, unused);
        assert_eq!(lease.stop(true).unwrap(), ForegroundEnd::Stopped);
        let mut was_closed = false;
        loop {
            match events.recv_timeout(Duration::from_secs(2)) {
                Ok(HostEvent::CodeClosed { instance: named }) => was_closed |= named == instance(),
                Ok(_) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    panic!("something holds the terminal's events past the lease")
                }
            }
        }
        assert!(was_closed);
    }

    #[test]
    fn a_renewal_without_lan_hosting_is_a_notice_and_an_unconfirmed_cleanup_an_error() {
        let mut lease = LeaseUnderTest::start();
        lease.flags.wants_renewal.store(true, Ordering::Release);
        lease.report(vec![endpoint(
            rdx_control::HostTransport::Tailscale,
            "198.51.100.7:49379",
        )]);
        assert!(matches!(lease.event(), HostEvent::Listening { .. }));
        assert!(matches!(lease.event(), HostEvent::Notice(text)
            if text == "No pairing code is available yet; LAN hosting has not started."));
        let error = lease.stop(false).unwrap_err();
        assert!(error.to_string().contains("Host cleanup is not confirmed"));
    }

    #[test]
    fn a_stop_answered_with_cleanup_pending_keeps_its_words_and_carries_what_tells_it_apart() {
        let mut lease = LeaseUnderTest::start();
        lease.report(Vec::new());
        let pending = Message::CleanupPending {
            instance: instance(),
        };
        let error = lease.stop_answered(pending).unwrap_err();
        // What `rdx host` prints, and the kind it had as a plain message.
        assert_eq!(
            error.to_string(),
            "Host cleanup is still pending. Check the installed host window."
        );
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        // What the interface tells this end by.
        assert!(error.get_ref().unwrap().is::<CleanupPending>());
    }

    #[test]
    fn every_permission_notice_ends_with_the_hint_the_interface_rewords() {
        for grants in [
            ["not_granted", "unknown"],
            ["not_granted", "granted"],
            ["granted", "unknown"],
        ] {
            assert!(permission_guidance(&grants).unwrap().ends_with(CANCEL_HINT));
        }
    }

    #[test]
    fn transfer_capability_requires_matching_instance_and_survives_legacy_rejection() {
        for response in [
            None,
            Some(Message::HostCapabilities {
                instance: "b".repeat(64).parse().unwrap(),
                native_lifetime_transfer: true,
                permission_restart: true,
                lease_transfer: false,
            }),
            Some(Message::HostCapabilities {
                instance: "a".repeat(64).parse().unwrap(),
                native_lifetime_transfer: false,
                permission_restart: true,
                lease_transfer: false,
            }),
            Some(Message::HostCapabilities {
                instance: "a".repeat(64).parse().unwrap(),
                native_lifetime_transfer: true,
                permission_restart: true,
                lease_transfer: false,
            }),
        ] {
            let expected = matches!(&response, Some(Message::HostCapabilities {
                instance, native_lifetime_transfer: true, permission_restart: true, ..
            }) if instance.as_str() == "a".repeat(64));
            let (client, mut host) = std::os::unix::net::UnixStream::pair().unwrap();
            let worker = thread::spawn(move || {
                assert!(matches!(
                    read_socket(&mut host, Duration::from_secs(2)).unwrap(),
                    Message::InspectCapabilities {}
                ));
                if let Some(response) = response {
                    write(&mut host, response).unwrap();
                }
            });
            assert_eq!(supports_native_transfer(client, &"a".repeat(64)), expected);
            worker.join().unwrap();
        }
    }

    #[test]
    fn fallback_lifetime_requires_matching_terminal_identity_and_tolerates_legacy_eof() {
        for response in [
            None,
            Some(Message::HostLifetime {
                instance: "a".repeat(64).parse().unwrap(),
                lifetime: rdx_control::HostLifetime::Terminal {
                    transfer_ready: false,
                },
            }),
            Some(Message::HostLifetime {
                instance: "a".repeat(64).parse().unwrap(),
                lifetime: rdx_control::HostLifetime::Native {},
            }),
            Some(Message::HostLifetime {
                instance: "b".repeat(64).parse().unwrap(),
                lifetime: rdx_control::HostLifetime::Terminal {
                    transfer_ready: false,
                },
            }),
        ] {
            let expected = match &response {
                Some(Message::HostLifetime { instance, lifetime })
                    if instance.as_str() == "a".repeat(64) =>
                {
                    Some(*lifetime)
                }
                _ => None,
            };
            let (client, mut host) = std::os::unix::net::UnixStream::pair().unwrap();
            let worker = thread::spawn(move || {
                assert!(matches!(
                    read_socket(&mut host, Duration::from_secs(2)).unwrap(),
                    Message::InspectLifetime {}
                ));
                if let Some(response) = response {
                    write(&mut host, response).unwrap();
                }
            });
            assert_eq!(inspect_lifetime(client, &"a".repeat(64)), expected);
            worker.join().unwrap();
        }
    }

    fn report(
        registration: StartupRegistration,
        live: bool,
        recovery: Option<UnregistrationRecovery>,
    ) -> StartupReport {
        StartupReport {
            registration,
            hosting: if live {
                StartupHosting::Live {
                    instance: "a".repeat(64).parse().unwrap(),
                    lifetime: rdx_control::HostLifetime::Native {},
                    snapshot: Box::default(),
                }
            } else {
                StartupHosting::Absent {}
            },
            recovery,
        }
    }

    #[test]
    fn unfinished_startup_says_whether_background_hosting_continues() {
        let mut detached = report(StartupRegistration::RequiresApproval, true, None);
        if let StartupHosting::Live { snapshot, .. } = &mut detached.hosting {
            snapshot.listener = "listening".into();
        }
        let continuing = unfinished_startup(&detached);
        assert!(continuing.contains("Login Items"));
        // The app bridge tells this refusal by how it begins.
        assert!(continuing.starts_with(crate::ops::host::LOGIN_ITEMS));
        assert!(continuing
            .contains("Hosting continues in the background until you sign out or restart"));
        detached.registration = StartupRegistration::Unavailable;
        assert!(unfinished_startup(&detached).contains("Hosting continues in the background"));
        let stopped = report(StartupRegistration::RequiresApproval, false, None);
        assert!(!unfinished_startup(&stopped).contains("continues"));
        assert!(unfinished_startup(&stopped).contains("Run this command again after approval"));
        assert!(
            unfinished_startup(&report(StartupRegistration::NotFound, false, None))
                .contains("has not been made independent")
        );
    }

    #[test]
    fn reset_summary_reports_only_confirmed_outcomes() {
        use UnregistrationRecovery::*;
        assert!(reset_summary(&report(
            StartupRegistration::Enabled,
            true,
            Some(NotPending)
        ))
        .unwrap()
        .contains("Nothing changed"));
        assert!(reset_summary(&report(
            StartupRegistration::NotRegistered,
            false,
            Some(Cleared)
        ))
        .unwrap()
        .contains("Cleared the interrupted startup removal"));
        assert!(reset_summary(&report(
            StartupRegistration::NotRegistered,
            false,
            Some(Unregistered)
        ))
        .unwrap()
        .contains("macOS confirmed it"));
        for unconfirmed in [
            report(StartupRegistration::NotRegistered, false, None),
            report(StartupRegistration::Enabled, false, Some(Cleared)),
            report(StartupRegistration::NotRegistered, true, Some(Unregistered)),
            report(
                StartupRegistration::RequiresApproval,
                false,
                Some(Unregistered),
            ),
        ] {
            assert!(reset_summary(&unconfirmed).is_err());
        }
    }

    #[test]
    fn shutdown_report_requires_cleanup_and_confirmed_removal() {
        let mut output = Vec::new();
        report_shutdown(
            &mut output,
            &report(StartupRegistration::Enabled, false, None),
            false,
        )
        .unwrap();
        assert_eq!(output, b"Hosting stopped. Cleanup confirmed.\n");
        assert!(report_shutdown(
            &mut Vec::new(),
            &report(StartupRegistration::NotRegistered, true, None),
            false
        )
        .is_err());
        assert!(report_shutdown(
            &mut Vec::new(),
            &report(StartupRegistration::Enabled, false, None),
            true
        )
        .is_err());
        let mut output = Vec::new();
        report_shutdown(
            &mut output,
            &report(
                StartupRegistration::NotRegistered,
                false,
                Some(UnregistrationRecovery::Unregistered),
            ),
            true,
        )
        .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("Completed an interrupted startup removal."));
        assert!(output.contains("no longer start at sign-in"));
        assert!(output.contains("saved pairings were kept"));
    }

    /// A hang-up is not instant when another test thread's `posix_spawn` child briefly holds
    /// a close-on-exec copy of the descriptor until it execs, so the tests wait for it.
    fn eventually(mut is_so: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !is_so() {
            assert!(
                std::time::Instant::now() < deadline,
                "the hang-up was never seen"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn actual_pty_stays_alive_until_its_master_closes() {
        use std::{
            ffi::{CStr, OsStr},
            os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
        };
        let master = File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open("/dev/ptmx")
            .unwrap();
        assert_eq!(unsafe { libc::grantpt(master.as_raw_fd()) }, 0);
        assert_eq!(unsafe { libc::unlockpt(master.as_raw_fd()) }, 0);
        let name = unsafe { libc::ptsname(master.as_raw_fd()) };
        assert!(!name.is_null());
        let name = unsafe { CStr::from_ptr(name) }.to_bytes();
        let slave = File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(OsStr::from_bytes(name))
            .unwrap();
        let retained = duplicate(slave.as_raw_fd()).unwrap();
        assert!(fd_alive(retained.as_raw_fd(), false).unwrap());
        drop(master);
        eventually(|| !fd_alive(retained.as_raw_fd(), false).unwrap());
    }

    #[test]
    fn stdin_owner_stream_stops_at_writer_eof() {
        let (reader, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let retained = duplicate(reader.as_raw_fd()).unwrap();
        assert!(fd_alive(retained.as_raw_fd(), true).unwrap());
        writer.write_all(b"owner").unwrap();
        assert!(fd_alive(retained.as_raw_fd(), true).unwrap());
        drop(writer);
        eventually(|| !fd_alive(retained.as_raw_fd(), true).unwrap());
    }

    #[test]
    fn launcher_eof_ends_foreground_ownership_while_terminal_stream_is_open() {
        let (reader, _terminal_writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let (launcher_reader, mut launcher_writer) =
            std::os::unix::net::UnixStream::pair().unwrap();
        launcher_writer
            .write_all(b"RDX-LAUNCHER-OWNER/1\n")
            .unwrap();
        let launcher = super::super::launcher_owner::LauncherOwner::from_channel(
            File::from(std::os::fd::OwnedFd::from(launcher_reader)),
            Duration::from_millis(50),
        )
        .unwrap();
        let owner = TerminalOwner {
            source: TerminalSource::Stream(duplicate(reader.as_raw_fd()).unwrap()),
            launcher: Some(launcher),
            reads_input: false,
        };
        assert!(!owner.take_renewal().unwrap());
        assert!(owner.alive().unwrap());
        drop(launcher_writer);
        eventually(|| !owner.alive().unwrap());
        assert!(fd_alive(reader.as_raw_fd(), true).unwrap());
    }
}
