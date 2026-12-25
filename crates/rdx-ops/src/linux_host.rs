use super::host_banner::Invitations;
use rdx_control::{connect_host, invalid, read_socket, socket_timeout, write, Bootstrap, Message};
use std::{
    fs::File,
    io::{self, Write},
    os::fd::{AsRawFd, FromRawFd, RawFd},
    os::unix::net::UnixStream,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    sync::{Arc, Mutex, PoisonError},
    thread,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Release);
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
    /// Standard output is a terminal, where a pairing code may be shown.
    shows_codes: bool,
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
            shows_codes: super::host_invitation::stdout_interactive(),
        };
        if !owner.alive()? {
            return Err(invalid(
                "Foreground hosting requires a live terminal or stdin owner stream.",
            ));
        }
        Ok(owner)
    }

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
}

/// What the full-screen interface shares with the hosting loop it runs on a worker thread.
/// It owns no terminal and installs no signal handler: setting `stop` is how it ends hosting.
pub struct InterfaceOwner {
    pub stop: Arc<AtomicBool>,
    pub owned: Arc<Mutex<Owned>>,
    /// Called once the host has been given this owner's lease.
    pub on_lease: Box<dyn Fn() + Send>,
}

/// The lease of the host this process started. No `Debug`: the nonce proves ownership.
#[derive(Default)]
pub struct Owned {
    lease: Option<(String, Zeroizing<String>)>,
}

impl Owned {
    /// What a pairing-code request to the host `instance` carries as proof of its lease.
    /// None for any other host.
    pub fn proof_for(&self, instance: &str) -> Option<String> {
        let (leased, nonce) = self.lease.as_ref()?;
        (leased == instance).then(|| nonce.as_str().to_owned())
    }
}

fn lock(owned: &Mutex<Owned>) -> std::sync::MutexGuard<'_, Owned> {
    owned.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Who keeps the host alive: the terminal `rdx host` runs in, or the full-screen interface,
/// which hosts for as long as it runs.
enum Owner {
    Terminal(TerminalOwner),
    Interface(InterfaceOwner),
}

impl Owner {
    fn alive(&self) -> io::Result<bool> {
        match self {
            Self::Terminal(terminal) => terminal.alive(),
            Self::Interface(interface) => Ok(!interface.stop.load(Ordering::Acquire)),
        }
    }

    /// What asks the host `instance` for pairing codes under the lease that `command_nonce`
    /// proves: a terminal's own requests. The interface asks for each code itself, under the
    /// proof `leased` keeps, when it can show the code in a card.
    fn codes(&self, instance: &str, command_nonce: &str) -> Option<TerminalCodes> {
        let Self::Terminal(terminal) = self else {
            return None;
        };
        Some(TerminalCodes {
            instance: instance.to_owned(),
            command_nonce: Zeroizing::new(command_nonce.to_owned()),
            shows_codes: terminal.shows_codes,
            offers_renewal: terminal.reads_input,
            has_begun: false,
            is_on_lan: false,
            is_renewal_due: false,
            pending: None,
        })
    }

    /// Consumes what was typed in the terminal and says whether Enter was pressed. Only a
    /// terminal that is also standard input is read.
    fn take_renewal(&self) -> io::Result<bool> {
        match self {
            Self::Terminal(TerminalOwner {
                source: TerminalSource::Terminal(file),
                reads_input: true,
                ..
            }) => super::host_invitation::take_line(file.as_raw_fd()),
            _ => Ok(false),
        }
    }

    /// The host took the lease that `command_nonce` proves.
    fn leased(&self, instance: &str, command_nonce: &str) {
        if let Self::Interface(interface) = self {
            let nonce = Zeroizing::new(command_nonce.to_owned());
            lock(&interface.owned).lease = Some((instance.to_owned(), nonce));
            (interface.on_lease)();
        }
    }
}

type CodeRequest = thread::JoinHandle<io::Result<super::host_invitation::PendingInvitation>>;

/// The pairing codes a terminal asks the host it keeps alive for, under its lease, with the
/// words and rules of a macOS terminal (`host_invitation::after_invitation`): the first once
/// the host has an address on this network, and a new one each time Enter is pressed after
/// that.
/// One request runs at a time, on a thread of its own, so that the lease is renewed while
/// the host prepares a code; Enter pressed meanwhile asks once that one is answered.
struct TerminalCodes {
    instance: String,
    /// The proof of the lease, which the host takes from a request for a code.
    command_nonce: Zeroizing<String>,
    /// Standard output is a terminal: a code is asked for only where it can be shown.
    shows_codes: bool,
    /// Enter is read, which the first answer says.
    offers_renewal: bool,
    /// The first code was asked for, or said to be withheld.
    has_begun: bool,
    /// The host had an address on this network at its latest report.
    is_on_lan: bool,
    /// Enter was pressed for a code that is not asked for yet.
    is_renewal_due: bool,
    pending: Option<(rdx_control::invitation::Mode, CodeRequest)>,
}

impl TerminalCodes {
    /// The host reported whether it has an address on this network (`host_banner::has_lan`,
    /// as a macOS terminal reads it). The first time it does, its first code is asked for,
    /// when `can_ask`: the terminal is not stopping its host. A host whose pairing is not
    /// available there is asked all the same, and the terminal says that no code came.
    fn observe(
        &mut self,
        is_on_lan: bool,
        can_ask: bool,
        output: &mut impl Write,
    ) -> io::Result<()> {
        self.is_on_lan = is_on_lan;
        if self.has_begun || !is_on_lan {
            return Ok(());
        }
        self.has_begun = true;
        if !self.shows_codes {
            return writeln!(output, "{}", super::host_invitation::WITHHELD);
        }
        if can_ask {
            self.ask(rdx_control::invitation::Mode::Initial);
        }
        Ok(())
    }

    /// Enter was pressed: a new code is due once the first was asked for and the host has
    /// an address on this network, as a macOS terminal has it.
    fn entered(&mut self, output: &mut impl Write) -> io::Result<()> {
        if self.has_begun && self.is_on_lan {
            self.is_renewal_due = true;
            return Ok(());
        }
        writeln!(output, "{}", super::host_invitation::NO_CODE_YET)?;
        output.flush()
    }

    /// Asks for the new code that is due, once no other request runs.
    fn ask_due(&mut self, output: &mut impl Write) -> io::Result<()> {
        if !self.is_renewal_due || self.pending.is_some() {
            return Ok(());
        }
        self.is_renewal_due = false;
        if !self.shows_codes {
            writeln!(output, "{}", super::host_invitation::WITHHELD)?;
            return output.flush();
        }
        self.ask(rdx_control::invitation::Mode::Renew);
        Ok(())
    }

    fn ask(&mut self, mode: rdx_control::invitation::Mode) {
        let instance = self.instance.clone();
        let command_nonce = self.command_nonce.clone();
        let request = thread::spawn(move || {
            let proof = Some(command_nonce.as_str().to_owned());
            super::host_invitation::request(&instance, proof, mode)
        });
        self.pending = Some((mode, request));
    }

    /// Shows the code of a request that was answered, or says that none came. Nothing is
    /// shown or said for a host that `is_stopping`: a code it gave is withheld, and the host
    /// closes it. An error ends hosting: a first code that came to nothing on this side, or
    /// a terminal that takes no more output.
    fn show_answered(
        &mut self,
        output: &mut impl Write,
        lines: &mut super::host_banner::JoinLines,
        is_stopping: bool,
    ) -> io::Result<()> {
        use super::host_invitation::{after_invitation, not_given, NoCode};
        if !self
            .pending
            .as_ref()
            .is_some_and(|(_, request)| request.is_finished())
        {
            return Ok(());
        }
        let (mode, request) = self.pending.take().expect("an answered code request");
        let answer = request
            .join()
            .map_err(|_| invalid("private invitation worker failed"))?;
        if is_stopping {
            return Ok(());
        }
        let presented = match answer {
            Ok(pending) => pending
                .present(output, STOP.load(Ordering::Acquire), lines)
                .map_err(NoCode::Lost),
            Err(error) => Err(not_given(error, false)),
        };
        after_invitation(output, presented, mode, self.offers_renewal)
    }
}

/// What a start answers when a host already runs. The interface tells it from other failures
/// by this type, never by its words.
#[derive(Debug)]
pub struct AlreadyHosting;

impl std::fmt::Display for AlreadyHosting {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("RDX is already hosting. Run `rdx host down` to stop it.")
    }
}

impl std::error::Error for AlreadyHosting {}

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
        let count = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        if count <= 0 {
            return Ok(false);
        }
    }
    Ok(true)
}

struct HostChild {
    process: Child,
    leased: bool,
}

impl HostChild {
    fn wait_for_exit(&mut self) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if self.process.try_wait()?.is_some() {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(20));
        }
        Err(invalid(
            "Host cleanup was reported, but its process has not exited.",
        ))
    }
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

impl Drop for HostChild {
    fn drop(&mut self) {
        if self.leased {
            let _ = self.wait_for_exit();
        } else if self.process.try_wait().ok().flatten().is_none() {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }
}

fn absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

pub(crate) struct HostObservation {
    pub instance: String,
    pub pid: u32,
    pub snapshot: rdx_control::HostSnapshot,
}

pub(crate) fn observe_host(timeout: Duration) -> io::Result<Option<HostObservation>> {
    let mut stream = match connect_host() {
        Ok(stream) => stream,
        Err(error) if absent(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut credentials = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    if unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            credentials.as_mut_ptr().cast(),
            &mut length,
        )
    } != 0
        || length as usize != std::mem::size_of::<libc::ucred>()
    {
        return Err(invalid("could not identify the host control process"));
    }
    let credentials = unsafe { credentials.assume_init() };
    if credentials.uid != unsafe { libc::geteuid() } || credentials.pid <= 0 {
        return Err(invalid("host control process belongs to another account"));
    }
    socket_timeout(&stream, timeout)?;
    write(&mut stream, Message::Inspect {})?;
    match read_socket(&mut stream, timeout)? {
        Message::HostState { instance, snapshot } if rdx_control::valid_nonce(&instance) => {
            Ok(Some(HostObservation {
                instance,
                pid: credentials.pid as u32,
                snapshot,
            }))
        }
        _ => Err(invalid("invalid host identity response")),
    }
}

fn current_instance(timeout: Duration) -> io::Result<Option<String>> {
    observe_host(timeout).map(|host| host.map(|host| host.instance))
}

fn wait_for_host_departure(
    instance: &str,
    deadline: Instant,
    mut observe: impl FnMut(Duration) -> io::Result<Option<String>>,
) -> io::Result<()> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(invalid(
                "Host cleanup was confirmed, but the stopped instance still owns local control.",
            ));
        }
        match observe(remaining.min(Duration::from_secs(1))) {
            Ok(Some(current)) if current == instance => (),
            Ok(_) => return Ok(()),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::NotConnected
                        | io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::TimedOut
                ) => {}
            Err(error) => return Err(error),
        }
        thread::sleep(remaining.min(Duration::from_millis(20)));
    }
}

fn accept_host(bootstrap: &Bootstrap, child: &mut Child, owner: &Owner) -> io::Result<UnixStream> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if !owner.alive()? {
            return Err(invalid(
                "The foreground owner closed before host bootstrap.",
            ));
        }
        if let Some(status) = child.try_wait()? {
            return Err(io::Error::other(format!(
                "Installed Linux host exited before bootstrap ({status})."
            )));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Installed Linux host did not acknowledge launch within 15 seconds.",
            ));
        }
        match bootstrap.accept((Instant::now() + Duration::from_millis(250)).min(deadline)) {
            Ok(stream) => return Ok(stream),
            Err(error) if error.kind() == io::ErrorKind::TimedOut => (),
            Err(error) => return Err(error),
        }
    }
}

fn snapshot_line(snapshot: &rdx_control::HostSnapshot) -> io::Result<String> {
    if snapshot.listener == "listening" && snapshot.address.is_none() {
        return Err(invalid("listener address missing"));
    }
    let address = snapshot
        .address
        .as_deref()
        .map(|value| format!(" at {value}"))
        .unwrap_or_default();
    Ok(format!(
        "Host listener: {}{}. Desktop: {}. Screen capture: {}. Accessibility: {}. Event posting: {}.",
        snapshot.listener,
        address,
        snapshot.desktop.replace('_', " "),
        snapshot.screen_capture.replace('_', " "),
        snapshot.accessibility.replace('_', " "),
        snapshot.event_posting.replace('_', " "),
    ))
}

fn has_bound_lan_endpoint(snapshot: &rdx_control::HostSnapshot) -> bool {
    snapshot.listener == "listening"
        && matches!(
            snapshot.pairing,
            rdx_control::PairingAvailability::Closed | rdx_control::PairingAvailability::Open
        )
        && snapshot
            .endpoints
            .iter()
            .any(|endpoint| endpoint.transport == rdx_control::HostTransport::Lan)
}

/// Whether the saved setting lets a host listen on this network.
fn lan_allowed() -> bool {
    rdx_session::lan::hosting::installed().allows_lan()
}

pub fn up(
    output: &mut impl Write,
    launcher: Option<super::launcher_owner::LauncherOwner>,
) -> io::Result<()> {
    STOP.store(false, Ordering::Release);
    let owner = TerminalOwner::capture(launcher).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("Could not check the foreground owner: {error}"),
        )
    })?;
    catch_stop_signals();
    host(output, &Owner::Terminal(owner))
}

/// Ctrl+C, a closed terminal and a stop request set `STOP` instead of ending this command.
fn catch_stop_signals() {
    let handler = stop_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe { libc::signal(signal, handler) };
    }
}

/// Hosts until `owner.stop` is set, for the full-screen interface. Unlike `up` it captures no
/// terminal and installs no signal handler, and it asks for no pairing code: the interface
/// asks for its own under the proof `owner.owned` keeps, and shows it in a card.
pub fn host_from_interface(output: &mut impl Write, owner: InterfaceOwner) -> io::Result<()> {
    host(output, &Owner::Interface(owner))
}

fn host(output: &mut impl Write, owner: &Owner) -> io::Result<()> {
    let root = super::component::ensure(super::component::Component::Host, &mut || {
        owner.alive().map(|alive| !alive)
    })
    .map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("{}: {error}", crate::ops::host::NOT_VERIFIED),
        )
    })?;
    if current_instance(Duration::from_secs(5))?.is_some() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, AlreadyHosting));
    }
    let bootstrap = Bootstrap::new()?;
    if !owner.alive()? {
        return Err(invalid("The foreground owner closed before host launch."));
    }
    let mut child = HostChild {
        process: Command::new(root.path().join("rdx-host"))
            .arg("public-x11")
            .arg(&bootstrap.path)
            .arg(&bootstrap.nonce)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(host_log())
            .spawn()?,
        leased: false,
    };
    let mut lease = accept_host(&bootstrap, &mut child.process, owner)?;
    let instance = match read_socket(&mut lease, Duration::from_secs(5))? {
        Message::HostHello { nonce, instance }
            if nonce == bootstrap.nonce && rdx_control::valid_nonce(&instance) =>
        {
            instance
        }
        Message::Error { code } => return Err(invalid(&code)),
        _ => return Err(invalid("host launch identity mismatch")),
    };
    if !owner.alive()? {
        return Err(invalid(
            "The foreground owner closed before the host lease began.",
        ));
    }
    child.leased = true;
    keep_lease(lease, &bootstrap.nonce, instance, &mut child, owner, output)
}

/// Where the host's own lines go: `host.log` in the runtime directory, which the session
/// folder clears at sign-out, with the previous start's kept beside it as `host.previous.log`.
/// They hold names of devices that joined, so the file is the account's alone. A log that
/// cannot be opened leaves the host's lines unwritten rather than refuse the start.
fn host_log() -> Stdio {
    rdx_control::runtime_dir()
        .and_then(|dir| open_host_log(&dir))
        .map_or_else(|_| Stdio::null(), Stdio::from)
}

fn open_host_log(dir: &std::path::Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let log = dir.join("host.log");
    match std::fs::rename(&log, dir.join("host.previous.log")) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(log)
}

/// Gives the host that said hello on `lease` its lease, then keeps it: renews it while
/// `owner` is alive, asks the host to stop once it is not, and writes what the host reports.
/// Returns once the host stopped and confirmed its cleanup, or failed.
fn keep_lease(
    mut lease: UnixStream,
    bootstrap_nonce: &str,
    instance: String,
    child: &mut HostChild,
    owner: &Owner,
    output: &mut impl Write,
) -> io::Result<()> {
    let command_nonce = rdx_control::nonce()?;
    write(
        &mut lease,
        Message::Lease {
            nonce: bootstrap_nonce.to_owned(),
            instance: instance.clone(),
            command_nonce: command_nonce.clone(),
            background: false,
        },
    )?;
    owner.leased(&instance, &command_nonce);
    let mut last_line = None;
    let mut failed = false;
    let mut listener_wait = ListenerWait::default();
    let mut stopping = false;
    let mut codes = owner.codes(&instance, &command_nonce);
    // The join lines, Tailscale first by this computer's short name, as a Mac or Windows
    // start prints them, and what a code's QR names of this host: the Tailscale route of its
    // latest report while it listens. The name is looked up in the background.
    let mut lines = super::host_banner::JoinLines::default();
    let mut names = super::host_banner::SelfName::lookup();
    let mut invitation_error = None;
    let mut pairing_notices = super::host_banner::PairingNotices::default();
    let mut open_code = super::host_banner::OpenCode::default();
    let (used_up_sender, used_up) = std::sync::mpsc::channel();
    let mut peers = super::host_peer::PeerLines::default();
    loop {
        match read_socket(&mut lease, Duration::from_secs(6))? {
            Message::HostState {
                instance: actual,
                snapshot,
            } if actual == instance => {
                let listening = super::host_qr::listening_endpoints(&snapshot);
                lines.observe_route(&instance, listening, &mut names);
                let line = snapshot_line(&snapshot)?;
                if last_line.as_ref() != Some(&line) {
                    writeln!(output, "{line}")?;
                    output.flush()?;
                    last_line = Some(line);
                }
                for line in lines.update(listening, &mut names) {
                    writeln!(output, "{line}")?;
                }
                if !listening.is_empty() {
                    for line in lines.causes(&mut names) {
                        writeln!(output, "{line}")?;
                    }
                }
                super::host_banner::write_access_line(output, &mut lines, &instance)?;
                output.flush()?;
                super::host_qr::write_host_code(output, &instance, listening, &mut lines)?;
                let said = peers.turn(&instance, has_bound_lan_endpoint(&snapshot));
                for line in said.lines {
                    writeln!(output, "{line}")?;
                    output.flush()?;
                }
                // Why the host gives no pairing code over LAN, as a macOS terminal says it:
                // LAN hosting that the saved setting turned off each time, a fault once.
                if let Some(notice) = pairing_notices.observe(&snapshot, lan_allowed) {
                    writeln!(output, "{notice}")?;
                    output.flush()?;
                }
                // A code that took no more starts brings no new one by itself.
                let is_closed = open_code.closed(&snapshot);
                if codes
                    .as_ref()
                    .is_some_and(|codes| is_closed && codes.shows_codes)
                {
                    let sender = used_up_sender.clone();
                    super::host_invitation::ask_used_up(&instance, move |limit| {
                        let _ = sender.send(limit);
                    });
                }
                failed |= snapshot.listener == "failed";
                stopping |= listener_wait.observe(&snapshot, Instant::now());
                if let Some(codes) = codes.as_mut() {
                    let can_ask = !stopping && owner.alive()?;
                    let is_on_lan = super::host_banner::has_lan(&snapshot);
                    codes.observe(is_on_lan, can_ask, output)?;
                }
            }
            Message::Stopped {
                instance: actual,
                cleanup_confirmed: true,
                snapshot,
            } if actual == instance => {
                child.wait_for_exit()?;
                if let Some(error) = invitation_error {
                    return Err(error);
                }
                if failed || listener_wait.timed_out || snapshot.listener == "failed" {
                    return Err(invalid("The Linux host listener failed. Check the desktop session, network interface, and TCP 49379."));
                }
                return writeln!(output, "Hosting stopped. Cleanup confirmed.");
            }
            Message::CleanupPending { .. } | Message::Stopped { .. } => {
                return Err(invalid("Host cleanup is not confirmed."));
            }
            Message::Error { code } => return Err(invalid(&code)),
            _ => return Err(invalid("invalid host lease response")),
        }
        if let Some(codes) = codes.as_ref() {
            for limit in used_up.try_iter() {
                super::host_invitation::say_used_up(output, limit, codes.offers_renewal)?;
            }
        }
        if let Some(codes) = codes.as_mut() {
            let is_stopping = stopping || !owner.alive()?;
            if let Err(error) = codes.show_answered(output, &mut lines, is_stopping) {
                invitation_error = Some(error);
                stopping = true;
            }
        }
        if !stopping {
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline && owner.alive()? {
                if owner.take_renewal()? {
                    if let Some(codes) = codes.as_mut() {
                        codes.entered(output)?;
                    }
                }
                thread::sleep(Duration::from_millis(50));
            }
            stopping = failed || !owner.alive()?;
        }
        if let Some(codes) = codes.as_mut().filter(|_| !stopping) {
            codes.ask_due(output)?;
        }
        socket_timeout(&lease, Duration::from_secs(50))?;
        let message = if stopping {
            Message::Stop {
                instance: instance.clone(),
            }
        } else {
            Message::Renew {
                instance: instance.clone(),
            }
        };
        write(&mut lease, message)?;
    }
}

pub(crate) fn stop_exact(instance: &str) -> io::Result<()> {
    let mut stream = connect_host()?;
    socket_timeout(&stream, Duration::from_secs(50))?;
    write(
        &mut stream,
        Message::Stop {
            instance: instance.to_owned(),
        },
    )?;
    match read_socket(&mut stream, Duration::from_secs(50))? {
        Message::Stopped {
            instance: actual,
            cleanup_confirmed: true,
            ..
        } if actual == instance => wait_for_host_departure(
            instance,
            Instant::now() + Duration::from_secs(10),
            current_instance,
        ),
        _ => Err(invalid("Host cleanup is not confirmed.")),
    }
}

/// What `rdx host --detach` answers outside the desktop a background host would capture,
/// before the cause in parentheses.
const NO_DESKTOP: &str =
    "Background hosting must start from this account's active desktop session (GNOME on X11, or Wayland), not SSH";
/// How long a background host has to pass its desktop preflight and listen, as the sign-in
/// host has (`linux_startup::install`).
const BACKGROUND_START_LIMIT: Duration = Duration::from_secs(35);
/// How long a background host that listens is given to listen on this network too, before
/// the command returns without a pairing code.
const LAN_WAIT: Duration = Duration::from_secs(15);

thread_local! {
    /// What stops a background start run by the full-screen interface on this thread, set
    /// by `with_interface_stop`.
    static INTERFACE_STOP: std::cell::Cell<Option<fn() -> bool>> =
        const { std::cell::Cell::new(None) };
}

/// Runs `run`, a command of the full-screen interface, so that a background start in it
/// stops when `is_stopped` says, and leaves the interface's own signal handlers in place.
pub fn with_interface_stop<T>(is_stopped: fn() -> bool, run: impl FnOnce() -> T) -> T {
    struct Reset(Option<fn() -> bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            INTERFACE_STOP.with(|stop| stop.set(self.0));
        }
    }
    let _reset = Reset(INTERFACE_STOP.with(|stop| stop.replace(Some(is_stopped))));
    run()
}

fn stop_requested() -> bool {
    STOP.load(Ordering::Acquire)
}

/// What stops a background start: the interface's request to end, inside it; elsewhere
/// Ctrl+C, a closed terminal or a stop request, caught from here on.
fn background_stop() -> fn() -> bool {
    if let Some(is_stopped) = INTERFACE_STOP.with(std::cell::Cell::get) {
        return is_stopped;
    }
    STOP.store(false, Ordering::Release);
    catch_stop_signals();
    stop_requested
}

/// Whether a host passed its desktop preflight and listens: the point from which it hosts on its
/// own. The sign-in host is waited for to this point too.
pub(crate) fn passed_preflight(snapshot: &rdx_control::HostSnapshot) -> bool {
    snapshot.listener == "listening"
        && snapshot.screen_capture == "granted"
        && snapshot.accessibility == "granted"
        && snapshot.event_posting == "granted"
        && snapshot.desktop == "verification_pending"
}

/// `host --detach`: starts a host that keeps itself alive, as the sign-in host does, as a
/// user unit that is part of this graphical session (`linux_startup::BackgroundUnit`), and
/// returns once it listens. It hosts until it is stopped or the session ends, at sign-out or
/// restart. Like the macOS background host it holds no lease, so this command asks it for the
/// first pairing code without one, and shows it here, under this terminal's own checks for
/// the code and its QR.
pub fn detach(output: &mut impl Write, invitations: Invitations, lan: LanFlag) -> io::Result<()> {
    let session = super::linux_startup::background_session().map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("{NO_DESKTOP} ({error}). No host state changed."),
        )
    })?;
    if let Some(host) = observe_host(Duration::from_secs(5))? {
        return report_existing(output, &host, lan);
    }
    let is_stopped = background_stop();
    let root =
        super::component::ensure(super::component::Component::Host, &mut || Ok(is_stopped()))
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("{}: {error}", crate::ops::host::NOT_VERIFIED),
                )
            })?;
    let unit =
        match super::linux_startup::BackgroundUnit::start(&root.path().join("rdx-host"), session) {
            Ok(unit) => unit,
            // Another start may have taken the unit, or the host's place, since the look above.
            Err(error) => return report_winner(output, error, lan),
        };
    let host = match await_background_host(&unit, is_stopped) {
        Ok(host) => host,
        Err(Startup::Lost(error)) => {
            let error = abandon(&unit, &error);
            return report_winner(output, error, lan);
        }
        Err(Startup::Failed(error)) => return Err(abandon(&unit, &error)),
    };
    writeln!(
        output,
        "Hosting this computer in the background until you sign out or restart."
    )?;
    writeln!(output, "{}", snapshot_line(&host.snapshot)?)?;
    present_first_code(output, &host, invitations, is_stopped)?;
    writeln!(
        output,
        "Hosting continues in the background. Stop with rdx host down."
    )
}

/// Why a background host did not start.
enum Startup {
    /// It ended, or another host answered in its place: another start may have won.
    Lost(io::Error),
    Failed(io::Error),
}

/// What a start that may have lost to another answers: the host that runs now, as a start
/// that found it would; the start's own error when none does.
fn report_winner(output: &mut impl Write, error: io::Error, lan: LanFlag) -> io::Result<()> {
    match observe_host(Duration::from_secs(5)) {
        Ok(Some(host)) => report_existing(output, &host, lan),
        _ => Err(error),
    }
}

/// Waits until the host `unit` runs passes its preflight and listens, then a while longer
/// for it to listen on this network, and returns what it reports then.
fn await_background_host(
    unit: &super::linux_startup::BackgroundUnit,
    is_stopped: fn() -> bool,
) -> Result<HostObservation, Startup> {
    let deadline = Instant::now() + BACKGROUND_START_LIMIT;
    let mut host = loop {
        if let Some(host) = started_host(unit, is_stopped)? {
            if passed_preflight(&host.snapshot) {
                break host;
            }
        }
        if Instant::now() >= deadline {
            return Err(Startup::Failed(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "The background host did not pass its desktop preflight and listen within {} seconds.",
                    BACKGROUND_START_LIMIT.as_secs()
                ),
            )));
        }
        thread::sleep(Duration::from_millis(100));
    };
    let deadline = Instant::now() + LAN_WAIT;
    while !has_bound_lan_endpoint(&host.snapshot) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(100));
        host = started_host(unit, is_stopped)?
            .ok_or_else(|| Startup::Failed(invalid("The background host stopped answering.")))?;
    }
    Ok(host)
}

/// The host `unit` runs while it starts: None while it does not answer yet. Fails once it
/// has ended, failed, been cancelled here, or another host answers in its place; the host
/// that answers is the unit's own only when it is the unit's main process.
fn started_host(
    unit: &super::linux_startup::BackgroundUnit,
    is_stopped: fn() -> bool,
) -> Result<Option<HostObservation>, Startup> {
    if is_stopped() {
        return Err(Startup::Failed(invalid(
            "Background hosting was cancelled before it was ready.",
        )));
    }
    let Some(pid) = unit.main_pid().map_err(Startup::Failed)? else {
        return Err(Startup::Lost(io::Error::other(
            "The background host exited during startup. Check the desktop session, network interface, and TCP 49379.",
        )));
    };
    let Some(host) = observe_host(Duration::from_secs(2)).map_err(Startup::Failed)? else {
        return Ok(None);
    };
    if host.pid != pid {
        return Err(Startup::Lost(io::Error::new(
            io::ErrorKind::InvalidData,
            AlreadyHosting,
        )));
    }
    if host.snapshot.listener == "failed" || host.snapshot.desktop == "operation_failed" {
        return Err(Startup::Failed(invalid(
            "The background host failed its desktop or listener preflight.",
        )));
    }
    Ok(Some(host))
}

/// Stops a background host that did not start as it should, as sign-out would, and says
/// whether it is gone.
fn abandon(unit: &super::linux_startup::BackgroundUnit, error: &io::Error) -> io::Error {
    let cleanup = if unit.stop().unwrap_or(false) {
        "The host this command started was stopped."
    } else {
        "The host this command started is not confirmed stopped; run rdx host down."
    };
    io::Error::new(error.kind(), format!("{error} {cleanup}"))
}

/// The first pairing code of a background host this command started, shown here when this
/// is a terminal that can show it. A host that does not listen on this network has none,
/// and says why, as the macOS background start does.
fn present_first_code(
    output: &mut impl Write,
    host: &HostObservation,
    invitations: Invitations,
    is_stopped: fn() -> bool,
) -> io::Result<()> {
    // How to join, Tailscale first by this computer's short name, as a Mac or Windows
    // background start says it, and the route a code's QR names.
    let listening = super::host_qr::listening_endpoints(&host.snapshot);
    let mut lines = super::host_banner::JoinLines::default();
    let mut names = super::host_banner::SelfName::lookup();
    lines.observe_route(&host.instance, listening, &mut names);
    for line in lines.update(listening, &mut names) {
        writeln!(output, "{line}")?;
    }
    for line in lines.causes(&mut names) {
        writeln!(output, "{line}")?;
    }
    super::host_banner::write_access_line(output, &mut lines, &host.instance)?;
    if !has_bound_lan_endpoint(&host.snapshot) {
        write_code_free(output, host)?;
        let notice = super::host_banner::pairing_notice(host.snapshot.pairing, lan_allowed);
        return writeln!(output, "{notice}");
    }
    if invitations == Invitations::Withhold || !super::host_invitation::stdout_interactive() {
        return writeln!(output, "{}", super::host_invitation::WITHHELD);
    }
    let mode = rdx_control::invitation::Mode::Initial;
    let shown = super::host_invitation::request(&host.instance, None, mode)
        .and_then(|pending| pending.present(output, is_stopped(), &mut lines));
    match shown {
        Ok(()) => Ok(()),
        Err(error) => writeln!(
            output,
            "Could not get a pairing code ({error}). Hosting continues; press c on the Host tab of rdx tui for one."
        ),
    }
}

/// With `--qr`, what a background host on no LAN address, which gives no pairing code, has in
/// its place: the code-free QR code of its key and Tailscale route, or the line that says it
/// names no key for a phone (`host_qr::write_host_code`). Only then is this computer's name looked up.
fn write_code_free(output: &mut impl Write, host: &HostObservation) -> io::Result<()> {
    if !super::host_qr::shows_qr() {
        return Ok(());
    }
    let listening = super::host_qr::listening_endpoints(&host.snapshot);
    let mut lines = super::host_banner::JoinLines::default();
    let mut names = super::host_banner::SelfName::lookup();
    lines.observe_route(&host.instance, listening, &mut names);
    super::host_qr::write_host_code(output, &host.instance, listening, &mut lines)
}

/// What a background start answers when a host already runs: a background host is left as it
/// is, and one that ends with a terminal or the interface is not moved to the background.
fn report_existing(
    output: &mut impl Write,
    host: &HostObservation,
    lan: LanFlag,
) -> io::Result<()> {
    use rdx_control::HostLifetime;
    match inspect_lifetime(&host.instance) {
        Some(HostLifetime::Native {}) => {
            writeln!(output, "{}", already_in_background(lan))?;
            writeln!(output, "{}", snapshot_line(&host.snapshot)?)?;
            if !has_bound_lan_endpoint(&host.snapshot) {
                write_code_free(output, host)?;
            }
            writeln!(
                output,
                "For a pairing code, press c on the Host tab of rdx tui. Stop with rdx host down."
            )
        }
        Some(HostLifetime::Stopping {}) => Err(invalid(STOPPING_REFUSAL)),
        Some(HostLifetime::Terminal { .. }) | None => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            ELSEWHERE_REFUSAL,
        )),
    }
}

/// Whether the start came with `--lan` or `--no-lan`, which saved the setting before it. A
/// host that already runs goes by that setting at once, so a start after the save that
/// finds one, or is turned away, must not say that nothing changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanFlag {
    Absent,
    Saved,
}

/// What a start that was turned away says last where it changed nothing.
const UNCHANGED: &str = "No host state changed.";
/// What it says there after [`LanFlag::Saved`]: only what the start itself did not do.
const NOT_STARTED: &str = "No host was started.";
const STOPPING_REFUSAL: &str = "The running host is stopping. Run rdx host --detach again once it has stopped. No host state changed.";
const ELSEWHERE_REFUSAL: &str = "RDX is already hosting this computer from a terminal or rdx tui, and stops when that ends. Stop it there or with rdx host down, then run rdx host --detach again. No host state changed.";

/// The answer of a start that failed after `--lan` or `--no-lan` saved its setting. Where
/// that answer ends by saying that no host state changed, it says that no host was started.
pub fn after_lan_flag(error: io::Error) -> io::Error {
    let text = error.to_string();
    match text.strip_suffix(UNCHANGED) {
        Some(reason) => io::Error::new(error.kind(), format!("{reason}{NOT_STARTED}")),
        None => error,
    }
}

/// The first line about a background host that already runs.
fn already_in_background(lan: LanFlag) -> &'static str {
    match lan {
        LanFlag::Absent => {
            "RDX is already hosting this computer in the background. Nothing changed."
        }
        LanFlag::Saved => "RDX is already hosting this computer in the background.",
    }
}

/// Who keeps the host `instance` alive, as it says; None when it does not say, or another
/// host answers.
pub(crate) fn inspect_lifetime(instance: &str) -> Option<rdx_control::HostLifetime> {
    let mut stream = connect_host().ok()?;
    socket_timeout(&stream, Duration::from_secs(2)).ok()?;
    write(&mut stream, Message::InspectLifetime {}).ok()?;
    match read_socket(&mut stream, Duration::from_secs(2)).ok()? {
        Message::HostLifetime {
            instance: actual,
            lifetime,
        } if actual.as_str() == instance => Some(lifetime),
        _ => None,
    }
}

pub fn down(output: &mut impl Write) -> io::Result<()> {
    let service_stop = super::linux_startup::stop_registered()?;
    if let Some(host) = observe_host(Duration::from_secs(5))? {
        stop_exact(&host.instance)?;
        return writeln!(output, "Hosting stopped. Cleanup confirmed.");
    }
    let background_stopped = stop_silent_background()?;
    if background_stopped {
        writeln!(
            output,
            "The background host did not answer, and was stopped."
        )?;
    }
    match service_stop {
        super::linux_startup::RegisteredStop::Confirmed => {
            writeln!(
                output,
                "Hosting stopped. Cleanup confirmed. Startup remains enabled."
            )
        }
        super::linux_startup::RegisteredStop::AlreadyStopped if background_stopped => {
            writeln!(output, "Startup remains enabled.")
        }
        super::linux_startup::RegisteredStop::AlreadyStopped => {
            writeln!(output, "RDX is not hosting. Startup remains enabled.")
        }
        super::linux_startup::RegisteredStop::Absent if background_stopped => Ok(()),
        super::linux_startup::RegisteredStop::Absent => writeln!(output, "RDX is not hosting."),
    }
}

/// Stops this channel's background unit when its host does not answer on local control, as a
/// start that could not confirm it stopped its own host leaves it, and says whether there was
/// one to stop.
fn stop_silent_background() -> io::Result<bool> {
    let unit = super::linux_startup::BackgroundUnit::of_this_channel()?;
    if !unit.is_present()? {
        return Ok(false);
    }
    if !unit.stop()? {
        return Err(invalid(
            "The background host does not answer and is not confirmed stopped.",
        ));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    /// The app bridge tells a start refused outside the desktop by how its sentence begins.
    #[test]
    fn the_refusal_outside_the_desktop_begins_as_the_bridge_reads_it() {
        assert!(super::NO_DESKTOP.starts_with(crate::ops::host::NEEDS_DESKTOP));
    }

    /// Each start writes a fresh log the account alone may read, and keeps the one before.
    #[test]
    fn each_host_start_logs_afresh_and_keeps_the_previous_start() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("rdx-host-log-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let mut first = super::open_host_log(&dir).unwrap();
        first.write_all(b"first start\n").unwrap();
        drop(first);
        let mut second = super::open_host_log(&dir).unwrap();
        second.write_all(b"second start\n").unwrap();
        drop(second);
        let log = dir.join("host.log");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "second start\n");
        assert_eq!(
            std::fs::read_to_string(dir.join("host.previous.log")).unwrap(),
            "first start\n"
        );
        let mode = std::fs::metadata(&log).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    use super::*;
    use std::os::fd::IntoRawFd;

    /// `--lan` and `--no-lan` save their setting before the start, and a host that already
    /// runs goes by it at once. A start that is then turned away, or finds that host, says
    /// what it did not do and no longer that nothing changed, as on Windows.
    #[test]
    fn a_start_that_came_with_a_lan_flag_never_answers_that_nothing_changed() {
        const STOPPING: &str = "The running host is stopping. Run rdx host --detach again once it has stopped. No host was started.";
        const TERMINAL: &str = "RDX is already hosting this computer from a terminal or rdx tui, and stops when that ends. Stop it there or with rdx host down, then run rdx host --detach again. No host was started.";
        let kind = io::ErrorKind::AlreadyExists;
        for (refusal, expected) in [(STOPPING_REFUSAL, STOPPING), (ELSEWHERE_REFUSAL, TERMINAL)] {
            let said = after_lan_flag(io::Error::new(kind, refusal));
            assert_eq!((said.kind(), said.to_string().as_str()), (kind, expected));
        }
        assert_eq!(
            already_in_background(LanFlag::Saved),
            "RDX is already hosting this computer in the background."
        );
        // Without the flag every answer is as it always was.
        assert_eq!(
            already_in_background(LanFlag::Absent),
            "RDX is already hosting this computer in the background. Nothing changed."
        );
        // An answer that says nothing of the kind stays as it is, with what it carries: the
        // interface tells the refusal of a running host by it.
        let other = after_lan_flag(io::Error::new(kind, AlreadyHosting));
        let is_kept =
            |inner: &(dyn std::error::Error + Send + Sync + 'static)| inner.is::<AlreadyHosting>();
        assert!(other.get_ref().is_some_and(is_kept));
    }

    /// A background start run by `rdx tui` runs in the interface's own process, so it must
    /// leave the interface's SIGTERM and SIGHUP handlers in place; a start from the CLI
    /// catches them itself.
    #[test]
    fn a_background_start_in_the_interface_keeps_its_signal_handlers() {
        extern "C" fn interface_handler(_: libc::c_int) {}
        fn action(signal: libc::c_int) -> libc::sigaction {
            let mut current = std::mem::MaybeUninit::<libc::sigaction>::zeroed();
            assert_eq!(
                unsafe { libc::sigaction(signal, std::ptr::null(), current.as_mut_ptr()) },
                0
            );
            unsafe { current.assume_init() }
        }
        let interface = interface_handler as extern "C" fn(libc::c_int) as libc::sighandler_t;
        let ours = stop_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        // The CLI's start catches SIGINT too; all three are put back as they were.
        let saved =
            [libc::SIGINT, libc::SIGTERM, libc::SIGHUP].map(|signal| (signal, action(signal)));
        let signals = [libc::SIGTERM, libc::SIGHUP];
        for signal in signals {
            unsafe { libc::signal(signal, interface) };
        }
        let is_stopped = with_interface_stop(|| true, background_stop);
        let kept = signals.map(|signal| action(signal).sa_sigaction);
        let is_cli_stopped = background_stop();
        let caught = signals.map(|signal| action(signal).sa_sigaction);
        for (signal, previous) in &saved {
            assert_eq!(
                unsafe { libc::sigaction(*signal, previous, std::ptr::null_mut()) },
                0
            );
        }
        assert_eq!(kept, [interface; 2]);
        assert!(is_stopped());
        assert!(!is_cli_stopped());
        assert_eq!(caught, [ours; 2]);
    }

    #[test]
    fn owner_stream_detects_eof() {
        let (reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let fd = reader.into_raw_fd();
        assert!(fd_alive(fd, true).unwrap());
        drop(writer);
        assert!(!fd_alive(fd, true).unwrap());
        unsafe { libc::close(fd) };
    }

    #[test]
    fn listener_notice_preserves_desktop_state() {
        let snapshot = rdx_control::HostSnapshot {
            listener: "listening".into(),
            address: Some("127.0.0.1:49379".into()),
            ..Default::default()
        };
        let line = snapshot_line(&snapshot).unwrap();
        assert!(line.contains("Host listener: listening at 127.0.0.1:49379"));
        assert!(line.contains("Desktop: not attempted"));
        assert!(!line.contains("ready"));
    }

    #[test]
    fn listening_requires_reported_address() {
        let snapshot = rdx_control::HostSnapshot {
            listener: "listening".into(),
            ..Default::default()
        };
        assert!(snapshot_line(&snapshot).is_err());
    }

    #[test]
    fn pairing_waits_for_an_eligible_bound_lan_endpoint() {
        let mut snapshot = rdx_control::HostSnapshot {
            listener: "listening".into(),
            address: Some("192.0.2.1:49379".into()),
            pairing: rdx_control::PairingAvailability::Closed,
            ..Default::default()
        };
        assert!(!has_bound_lan_endpoint(&snapshot));
        snapshot.endpoints.push(rdx_control::HostEndpoint {
            transport: rdx_control::HostTransport::Tailscale,
            address: "192.0.2.1:49379".parse().unwrap(),
        });
        assert!(!has_bound_lan_endpoint(&snapshot));
        snapshot.endpoints.push(rdx_control::HostEndpoint {
            transport: rdx_control::HostTransport::Lan,
            address: "192.0.2.2:49379".parse().unwrap(),
        });
        assert!(has_bound_lan_endpoint(&snapshot));
        snapshot.pairing = rdx_control::PairingAvailability::StorageFailed;
        assert!(!has_bound_lan_endpoint(&snapshot));
        snapshot.pairing = rdx_control::PairingAvailability::Closed;
        snapshot.listener = "starting".into();
        assert!(!has_bound_lan_endpoint(&snapshot));
    }

    /// A background start whose host listens on no LAN address has no code to show: without
    /// `--qr` it says how to join over Tailscale, who that lets in, and why there is no code,
    /// and draws no code-free QR code.
    #[test]
    fn a_host_on_no_lan_address_says_why_it_gives_no_code_and_draws_no_qr_without_qr() {
        let host = HostObservation {
            instance: "a".repeat(64),
            pid: 1,
            snapshot: rdx_control::HostSnapshot {
                listener: "listening".into(),
                pairing: rdx_control::PairingAvailability::UnsupportedStorage,
                endpoints: vec![rdx_control::HostEndpoint {
                    transport: rdx_control::HostTransport::Tailscale,
                    address: "198.51.100.7:49379".parse().unwrap(),
                }],
                ..Default::default()
            },
        };
        let mut output = Vec::new();
        present_first_code(&mut output, &host, Invitations::Request, || false).unwrap();
        let notice = crate::host_banner::pairing_notice(host.snapshot.pairing, || true);
        let output = String::from_utf8(output).unwrap();
        let lines: Vec<&str> = output.lines().collect();
        // Who the Tailscale line lets in is said from this computer's own host report, which a
        // test does not control, so only its place is checked.
        let [join, _access, said] = lines[..] else {
            panic!("{output}");
        };
        assert_eq!(join, "  Over Tailscale:          rdx join 198.51.100.7");
        assert_eq!(said, notice);
    }

    #[test]
    fn host_listener_must_start_after_desktop_preflight() {
        let mut wait = ListenerWait::default();
        let start = Instant::now();
        let mut snapshot = rdx_control::HostSnapshot {
            screen_capture: "granted".into(),
            accessibility: "granted".into(),
            event_posting: "granted".into(),
            ..Default::default()
        };
        assert!(!wait.observe(&snapshot, start));
        assert!(!wait.observe(&snapshot, start + Duration::from_secs(29)));
        assert!(wait.observe(&snapshot, start + Duration::from_secs(30)));
        snapshot.listener = "listening".into();
        assert!(wait.observe(&snapshot, start + Duration::from_secs(31)));
    }

    /// LAN hosting turned off while the host runs leaves a host without Tailscale no address,
    /// and it says "starting" until it has one again. That host started: it is not stopped,
    /// as on macOS.
    #[test]
    fn a_host_that_listened_is_kept_while_it_has_no_address_to_listen_on() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut wait = ListenerWait::default();
        let mut snapshot = rdx_control::HostSnapshot {
            screen_capture: "granted".into(),
            accessibility: "granted".into(),
            event_posting: "granted".into(),
            ..Default::default()
        };
        assert!(!wait.observe(&snapshot, at(0)));
        snapshot.listener = "listening".into();
        assert!(!wait.observe(&snapshot, at(10)));
        snapshot.listener = "starting".into();
        for seconds in [11, 41, 600] {
            assert!(!wait.observe(&snapshot, at(seconds)), "{seconds}");
        }
    }

    #[test]
    fn shutdown_waits_only_for_the_stopped_instance() {
        let stopped = "a".repeat(64);
        let next = "b".repeat(64);
        let mut observations =
            [Some(stopped.clone()), Some(stopped.clone()), Some(next)].into_iter();
        let mut attempts = 0;
        wait_for_host_departure(&stopped, Instant::now() + Duration::from_secs(1), |_| {
            attempts += 1;
            Ok(observations.next().unwrap())
        })
        .unwrap();
        assert_eq!(attempts, 3);
        wait_for_host_departure(&stopped, Instant::now() + Duration::from_secs(1), |_| {
            Ok(None)
        })
        .unwrap();
    }

    #[test]
    fn shutdown_retries_a_reset_until_the_stopped_host_departs() {
        let stopped = "a".repeat(64);
        let mut attempts = 0;
        wait_for_host_departure(&stopped, Instant::now() + Duration::from_secs(1), |_| {
            attempts += 1;
            match attempts {
                1 => Err(io::ErrorKind::ConnectionReset.into()),
                2 => Ok(Some(stopped.clone())),
                _ => Ok(None),
            }
        })
        .unwrap();
        assert_eq!(attempts, 3);
    }

    #[test]
    fn shutdown_does_not_retry_an_invalid_control_response() {
        let stopped = "a".repeat(64);
        let error =
            wait_for_host_departure(&stopped, Instant::now() + Duration::from_secs(1), |_| {
                Err(io::ErrorKind::InvalidData.into())
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn shutdown_does_not_claim_departure_while_same_host_answers() {
        let stopped = "a".repeat(64);
        let error =
            wait_for_host_departure(&stopped, Instant::now() + Duration::from_millis(50), |_| {
                Ok(Some(stopped.clone()))
            })
            .unwrap_err();
        assert!(error.to_string().contains("still owns local control"));
    }

    fn listening_on_lan() -> rdx_control::HostSnapshot {
        let address: std::net::SocketAddr = "192.0.2.2:49379".parse().unwrap();
        rdx_control::HostSnapshot {
            listener: "listening".into(),
            address: Some(address.to_string()),
            pairing: rdx_control::PairingAvailability::Closed,
            endpoints: vec![rdx_control::HostEndpoint {
                transport: rdx_control::HostTransport::Lan,
                address,
            }],
            ..Default::default()
        }
    }

    /// A terminal's lease, against a host on the other end of the lease connection, as on
    /// macOS. Enter before the host listens on this network says that no code is available
    /// yet. Once it listens the first code is asked for, and a code the host does not give
    /// leaves hosting as it was and says that Enter asks again; Enter then asks for a new
    /// code, and one that does not come leaves hosting as it was too. Nothing in the test
    /// serves the host's control socket, so the host gives no code here. The run ends when
    /// the terminal closes.
    #[test]
    fn enter_in_a_terminal_asks_for_a_new_code_and_hosting_goes_on_without_one() {
        enum Typed {
            Nothing,
            Enter,
            Closed,
        }
        const NOT_YET: &str = "No pairing code is available yet; LAN hosting has not started.";
        const AGAIN: &str = "Press Enter here for a new code.";
        let instance = "a".repeat(64);
        let (mut host, lease) = UnixStream::pair().unwrap();
        let (terminal, typed) = UnixStream::pair().unwrap();
        let owner = Owner::Terminal(TerminalOwner {
            source: TerminalSource::Terminal(duplicate(terminal.as_raw_fd()).unwrap()),
            launcher: None,
            reads_input: true,
            shows_codes: true,
        });
        let host_instance = instance.clone();
        let host_side = thread::spawn(move || {
            let wait = Duration::from_secs(10);
            let Message::Lease { .. } = read_socket(&mut host, wait).unwrap() else {
                panic!("the lease comes first");
            };
            let starting = rdx_control::HostSnapshot {
                listener: "starting".into(),
                pairing: rdx_control::PairingAvailability::Unavailable,
                ..Default::default()
            };
            // Each report is answered about a second later. What is typed, or the closing
            // of the terminal, comes before the report it is to be read after.
            let mut typed = Some(typed);
            let mut report = |snapshot: rdx_control::HostSnapshot, terminal: Typed| {
                match terminal {
                    Typed::Nothing => {}
                    Typed::Enter => typed.as_mut().unwrap().write_all(b"\n").unwrap(),
                    Typed::Closed => typed = None,
                }
                let state = Message::HostState {
                    instance: host_instance.clone(),
                    snapshot,
                };
                write(&mut host, state).unwrap();
                read_socket(&mut host, wait).unwrap()
            };
            let mut answers = vec![report(starting, Typed::Enter)];
            answers.push(report(listening_on_lan(), Typed::Nothing));
            answers.push(report(listening_on_lan(), Typed::Enter));
            answers.push(report(listening_on_lan(), Typed::Nothing));
            answers.push(report(listening_on_lan(), Typed::Nothing));
            let stop = report(listening_on_lan(), Typed::Closed);
            let stopped = Message::Stopped {
                instance: host_instance,
                cleanup_confirmed: true,
                snapshot: listening_on_lan(),
            };
            write(&mut host, stopped).unwrap();
            (answers, stop)
        });
        let mut child = HostChild {
            process: Command::new("true").spawn().unwrap(),
            leased: true,
        };
        let mut output = Vec::new();
        let nonce = "c".repeat(64);
        let ended = keep_lease(lease, &nonce, instance, &mut child, &owner, &mut output);
        let (answers, stop) = host_side.join().unwrap();
        let output = String::from_utf8(output).unwrap();
        ended.unwrap_or_else(|error| panic!("{error}: {output}"));
        assert!(answers
            .iter()
            .all(|said| matches!(said, Message::Renew { .. })));
        assert!(matches!(stop, Message::Stop { .. }), "{output}");
        // How to join is said once, as soon as the host listens, before its first code.
        assert!(
            output.contains("Event posting: unknown.\n  This network:            rdx join 192.0.2.2\nCould not get a pairing code ("),
            "{output}"
        );
        assert_eq!(output.matches("rdx join").count(), 1, "{output}");
        let said: Vec<&str> = output
            .lines()
            .filter(|line| !line.starts_with("Host listener:") && !line.starts_with("  "))
            .collect();
        let [not_yet, no_first, again, no_new, stopped] = said[..] else {
            panic!("{output}");
        };
        assert_eq!([not_yet, again], [NOT_YET, AGAIN]);
        let (first, then) = ("Could not get a pairing code (", "). Hosting continues.");
        assert!(
            no_first.starts_with(first) && no_first.ends_with(then),
            "{output}"
        );
        let new = "Could not get a new pairing code (";
        assert!(
            no_new.starts_with(new) && no_new.ends_with(then),
            "{output}"
        );
        assert_eq!(stopped, "Hosting stopped. Cleanup confirmed.");
    }

    /// The interface's lease, against a host on the other end of the lease connection. The
    /// proof the interface keeps is the nonce the host was given with the lease, which is what
    /// the host takes from a pairing-code request, and it is kept for that host only. The
    /// lease is renewed while the interface runs and the host is asked to stop once the
    /// interface's stop is set, which ends the run once the host confirms. Though the host
    /// listens on this network, no code is asked for, and nothing says one was not: the
    /// interface asks for its own codes.
    #[test]
    fn the_interface_keeps_the_lease_proof_and_its_stop_ends_hosting() {
        let instance = "a".repeat(64);
        let (mut host, lease) = UnixStream::pair().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let owned = Arc::new(Mutex::new(Owned::default()));
        let leases = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&leases);
        let owner = Owner::Interface(InterfaceOwner {
            stop: Arc::clone(&stop),
            owned: Arc::clone(&owned),
            on_lease: Box::new(move || {
                counted.fetch_add(1, Ordering::AcqRel);
            }),
        });
        let host_instance = instance.clone();
        let host_side = thread::spawn(move || {
            let wait = Duration::from_secs(10);
            let Message::Lease { command_nonce, .. } = read_socket(&mut host, wait).unwrap() else {
                panic!("the lease comes first");
            };
            // Read at the first renewal, which comes after the lease was published.
            let mut proofs = (None, None);
            let mut renewals = 0;
            loop {
                let state = Message::HostState {
                    instance: host_instance.clone(),
                    snapshot: listening_on_lan(),
                };
                write(&mut host, state).unwrap();
                match read_socket(&mut host, wait).unwrap() {
                    Message::Renew { .. } => {
                        renewals += 1;
                        let kept = lock(&owned);
                        proofs = (
                            kept.proof_for(&host_instance),
                            kept.proof_for(&"b".repeat(64)),
                        );
                        drop(kept);
                        stop.store(true, Ordering::Release);
                    }
                    Message::Stop { .. } => break,
                    _ => panic!("only a renewal or a stop answers the host's state"),
                }
            }
            let stopped = Message::Stopped {
                instance: host_instance,
                cleanup_confirmed: true,
                snapshot: listening_on_lan(),
            };
            write(&mut host, stopped).unwrap();
            (command_nonce, proofs, renewals)
        });
        let mut child = HostChild {
            process: Command::new("true").spawn().unwrap(),
            leased: true,
        };
        let mut output = Vec::new();
        let nonce = "c".repeat(64);
        keep_lease(lease, &nonce, instance, &mut child, &owner, &mut output).unwrap();
        let (command_nonce, (proof, other_proof), renewals) = host_side.join().unwrap();
        assert_eq!(proof, Some(command_nonce));
        assert_eq!(other_proof, None);
        assert_eq!(renewals, 1);
        assert_eq!(leases.load(Ordering::Acquire), 1);
        let output = String::from_utf8(output).unwrap();
        assert!(
            output.ends_with("Hosting stopped. Cleanup confirmed.\n"),
            "{output}"
        );
        assert!(!output.contains("invitation"), "{output}");
    }
}
