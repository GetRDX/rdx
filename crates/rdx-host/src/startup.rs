use crate::lifecycle_log::log_lifecycle;
use rdx_control::{
    connect_host, invalid, read_socket, runtime_dir, same_user, socket_timeout, write, Bootstrap,
    GuiSessionKey, HostControl, HostInstance, HostLifetime, HostSnapshot, LifecycleGuard,
    LifecycleStopFence, Message, NativeAdoption, NativeLaunch, RestartCheck, RestartTicket,
    ResumeAuthority, SessionIntent, StartupAction, StartupHosting, StartupRegistration,
    StartupReport, UnregistrationRecovery,
};
use std::{
    fmt,
    fs::File,
    io,
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        mpsc::{self, RecvTimeoutError, SyncSender},
        Mutex,
    },
    thread,
    time::{Duration, Instant},
};

#[repr(C)]
#[derive(Default)]
struct ServiceResult {
    status: i32,
    error_category: i32,
    error_code: i64,
}
extern "C" {
    fn rdx_startup_status(result: *mut ServiceResult) -> i32;
    fn rdx_startup_register(result: *mut ServiceResult) -> i32;
    fn rdx_startup_unregister(result: *mut ServiceResult) -> i32;
    fn rdx_startup_gui_session_key(key: *mut GuiSessionKey) -> i32;
    fn rdx_video_installation_allowed() -> i32;
}

/// `RDX_STARTUP_ERROR_WRONG_THREAD` in `native/startup.h`.
const STARTUP_ERROR_WRONG_THREAD: i32 = 3;

/// SMAppService was called off the main thread, where `agentService` refuses.
#[derive(Debug)]
struct WrongThread;

impl fmt::Display for WrongThread {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("macOS startup registration is readable only on the main thread")
    }
}

impl std::error::Error for WrongThread {}

fn is_wrong_thread(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<WrongThread>())
}

/// An off-main call is a programming error, so it is logged and stops debug builds
/// instead of reading as "not enabled", as it silently did for restarts until round 7.
fn on_main_thread(category: i32) -> io::Result<()> {
    let wrong_thread = category == STARTUP_ERROR_WRONG_THREAD;
    if wrong_thread {
        log_lifecycle("startup_registration wrong_thread");
    }
    debug_assert!(!wrong_thread, "SMAppService called off the main thread");
    if wrong_thread {
        return Err(io::Error::other(WrongThread));
    }
    Ok(())
}

fn service(
    call: unsafe extern "C" fn(*mut ServiceResult) -> i32,
) -> io::Result<StartupRegistration> {
    let mut result = ServiceResult::default();
    let category = unsafe { call(&mut result) };
    on_main_thread(category)?;
    if (category != 0 || result.error_category != 0) && result.status != 2 {
        return Err(invalid("macOS startup operation failed"));
    }
    Ok(match result.status {
        0 => StartupRegistration::NotRegistered,
        1 => StartupRegistration::Enabled,
        2 => StartupRegistration::RequiresApproval,
        3 => StartupRegistration::NotFound,
        _ => StartupRegistration::Unavailable,
    })
}

/// Main thread only (see `on_main_thread`). Any other failure to read the registration
/// reads as "not enabled", which refuses.
fn registration_enabled() -> io::Result<bool> {
    match service(rdx_startup_status) {
        Ok(registration) => Ok(registration == StartupRegistration::Enabled),
        Err(error) if is_wrong_thread(&error) => Err(error),
        Err(_) => Ok(false),
    }
}

/// Native hosting needs sign-in registration or a `host --detach` for this GUI session.
/// Main thread only.
fn native_allowed(guard: &LifecycleGuard) -> io::Result<bool> {
    Ok(registration_enabled()? || guard.detached_run()?)
}

/// Whether a native host may be adopted or started now. Fails closed.
pub fn native_hosting_allowed() -> bool {
    registration_enabled().unwrap_or(false)
        || session_key()
            .and_then(rdx_control::detached_hosting)
            .unwrap_or(false)
}

/// Whether a running native host must stop because nothing allows it any more. An
/// unreadable record keeps the host: `rdx host down` stops it through its stop fence.
pub fn native_hosting_withdrawn() -> bool {
    withdrawn(
        session_key().and_then(rdx_control::detached_hosting),
        || registration_enabled().unwrap_or(false),
    )
}

/// Reads the record before registration: startup installation clears a detached run
/// only after registration is enabled, so this order never sees neither allowance.
fn withdrawn(detached: io::Result<bool>, registration_enabled: impl FnOnce() -> bool) -> bool {
    detached.is_ok_and(|detached| !detached) && !registration_enabled()
}

/// A detached run survives startup installation only while its background host runs:
/// one left by a failed `--detach` or an exited host must not let a later Login Items
/// approval start hosting on its own.
fn native_host_running(hosting: &StartupHosting) -> bool {
    matches!(
        hosting,
        StartupHosting::Live {
            lifetime: HostLifetime::Native {},
            ..
        }
    )
}

fn session_key() -> io::Result<GuiSessionKey> {
    let mut key = GuiSessionKey::default();
    if unsafe { rdx_startup_gui_session_key(&mut key) } != 0 {
        return Err(invalid("could not identify the installed app GUI session"));
    }
    Ok(key)
}

fn guard() -> io::Result<LifecycleGuard> {
    LifecycleGuard::acquire(session_key()?, Instant::now() + Duration::from_secs(75))
}

/// A step of restart preparation, named in the line logged when it fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrepareStep {
    Session,
    Stopping,
    Guard,
    Unregistration,
    Registration,
    Reserve,
    Bootstrap,
    Launch,
    Greeting,
    Ready,
    Arm,
}

impl PrepareStep {
    fn label(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Stopping => "stopping",
            Self::Guard => "guard",
            Self::Unregistration => "unregistration",
            Self::Registration => "registration",
            Self::Reserve => "reserve",
            Self::Bootstrap => "bootstrap",
            Self::Launch => "launch",
            Self::Greeting => "greeting",
            Self::Ready => "ready",
            Self::Arm => "arm",
        }
    }

    fn failed(self) -> impl FnOnce(io::Error) -> PrepareFailure {
        move |error| (self, error)
    }
}

type PrepareFailure = (PrepareStep, io::Error);

/// Names the step and the OS error number only: error text can carry paths.
fn prepare_failed_line(step: PrepareStep, error: &io::Error) -> String {
    format!(
        "restart prepare_failed step={} errno={}",
        step.label(),
        error.raw_os_error().unwrap_or(0)
    )
}

fn host_stopping() -> PrepareFailure {
    (
        PrepareStep::Stopping,
        invalid("host stopped before restart preparation"),
    )
}

fn restart_guard(control: &HostControl) -> Result<LifecycleGuard, PrepareFailure> {
    let key = session_key().map_err(PrepareStep::Session.failed())?;
    let deadline = Instant::now() + Duration::from_secs(75);
    loop {
        if control.stopping() {
            return Err(host_stopping());
        }
        match LifecycleGuard::acquire(key, Instant::now() + Duration::from_millis(50)) {
            Ok(guard) => return Ok(guard),
            Err(error) if error.kind() == io::ErrorKind::TimedOut && Instant::now() < deadline => {}
            Err(error) => return Err((PrepareStep::Guard, error)),
        }
    }
}

pub fn foreground(bootstrap: &Path, nonce: &str) -> io::Result<HostControl> {
    let guard = guard()?;
    if guard.pending_unregistration()? {
        return Err(invalid(
            "an interrupted startup removal blocks foreground hosting; run rdx host reset",
        ));
    }
    if guard.restart_reservation()?.is_some() {
        return Err(invalid(
            "a pending lifecycle operation blocks foreground hosting",
        ));
    }
    if observe()?.is_some() {
        return Err(invalid("a host instance is already running"));
    }
    wait_for_exit()?;
    let control = HostControl::start(bootstrap, nonce, session_key)?;
    if let Err(error) = guard.write(SessionIntent::Run) {
        stop_control(&control, &guard)?;
        return Err(error);
    }
    Ok(control)
}

pub fn foreground_resume(bootstrap: &Path, nonce: &str) -> io::Result<HostControl> {
    let guard = guard()?;
    wait_for_exit()?;
    let control = HostControl::start_resume(bootstrap, nonce, session_key)?;
    let admission = (|| {
        let ticket = control
            .resume_ticket()
            .ok_or_else(|| invalid("foreground resume ticket is absent"))?;
        match &ticket.authority {
            ResumeAuthority::Foreground { command_nonce }
                if control.command_nonce().as_ref() == Some(command_nonce) => {}
            _ => return Err(invalid("foreground resume owner does not match")),
        }
        guard.consume_restart(&ticket)
    })();
    if let Err(error) = admission {
        stop_control(&control, &guard)?;
        return Err(error);
    }
    control.confirm_resume();
    Ok(control)
}

/// A sign-in registration read that a worker asks the main thread for, because
/// SMAppService answers only there. Like native adoption, the host's main-thread tick
/// answers it, and only while a worker waits.
struct MainThreadRead(Mutex<Option<SyncSender<io::Result<bool>>>>);

static REGISTRATION_READ: MainThreadRead = MainThreadRead::new();

/// The tick runs every 20 ms, so this bounds only a main thread that stopped ticking.
const REGISTRATION_READ_TIMEOUT: Duration = Duration::from_secs(5);

impl MainThreadRead {
    const fn new() -> Self {
        Self(Mutex::new(None))
    }

    /// Waits for the main thread's read; gives up when `stopping` or at `timeout`.
    fn request(&self, stopping: impl Fn() -> bool, timeout: Duration) -> io::Result<bool> {
        let (reply, answer) = mpsc::sync_channel(1);
        *self.0.lock().unwrap() = Some(reply);
        let deadline = Instant::now() + timeout;
        let read = loop {
            match answer.recv_timeout(Duration::from_millis(20)) {
                Ok(read) => break read,
                Err(RecvTimeoutError::Timeout) if stopping() => {
                    break Err(invalid("host stopped before its registration was read"))
                }
                Err(RecvTimeoutError::Timeout) if Instant::now() >= deadline => {
                    break Err(io::Error::from_raw_os_error(libc::ETIMEDOUT))
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    break Err(invalid("registration read request was dropped"))
                }
            }
        };
        self.0.lock().unwrap().take();
        read
    }

    fn answer(&self, read: impl FnOnce() -> io::Result<bool>) {
        let Some(reply) = self.0.lock().unwrap().take() else {
            return;
        };
        let _ = reply.send(read());
    }
}

/// Called by the host's main-thread tick. Reads nothing unless a restart worker waits.
pub fn answer_registration_read() {
    REGISTRATION_READ.answer(registration_enabled);
}

/// Called on the main thread; the worker does the rest. It reads the sign-in
/// registration only once it holds the lifecycle guard, which `--daemon` and
/// `--daemon-remove` also hold while they change it, so the read cannot go stale before
/// the reservation. It reads it only for a native host that is not detached, after the
/// other checks, and through the main thread (`REGISTRATION_READ`): read on the worker,
/// it was always "not enabled" (hardware, round 7: `restart prepare_failed
/// step=registration errno=0`).
pub fn prepare_restart(control: &HostControl) -> io::Result<()> {
    control.start_restart_worker(prepare_restart_worker)
}

/// Logs a failed step here, before the caller of this worker stops hosting: a host whose
/// only unconfirmed cleanup is capture exits right after that stop.
fn prepare_restart_worker(control: HostControl) -> io::Result<()> {
    prepare_restart_steps(&control).map_err(|(step, error)| {
        log_lifecycle(&prepare_failed_line(step, &error));
        error
    })
}

fn prepare_restart_steps(control: &HostControl) -> Result<(), PrepareFailure> {
    let guard = restart_guard(control)?;
    let ticket = control
        .prepare_restart_checked(&guard, || {
            REGISTRATION_READ.request(|| control.stopping(), REGISTRATION_READ_TIMEOUT)
        })
        .map_err(|(check, error)| match check {
            RestartCheck::Stopping => host_stopping(),
            RestartCheck::Registration if control.stopping() => host_stopping(),
            RestartCheck::Unregistration => (PrepareStep::Unregistration, error),
            RestartCheck::Registration => (PrepareStep::Registration, error),
            RestartCheck::Reserve => (PrepareStep::Reserve, error),
        })?;
    if ticket.authority != (ResumeAuthority::Native {}) {
        return Ok(());
    }
    // The lifecycle guard stays held until the coordinator is armed.
    arm_native_coordinator(control, &ticket)
}

fn arm_native_coordinator(
    control: &HostControl,
    ticket: &RestartTicket,
) -> Result<(), PrepareFailure> {
    let bootstrap = Bootstrap::new().map_err(PrepareStep::Bootstrap.failed())?;
    launch_app("resume-once", Some(&bootstrap)).map_err(PrepareStep::Launch.failed())?;
    let mut stream =
        request_native_resume(&bootstrap, ticket).map_err(PrepareStep::Greeting.failed())?;
    require_resume_ready(
        &mut stream,
        &bootstrap.nonce,
        ticket,
        Duration::from_secs(5),
    )
    .map_err(PrepareStep::Ready.failed())?;
    control
        .arm_native_restart(ticket, stream)
        .map_err(PrepareStep::Arm.failed())
}

fn receive_native_resume(bootstrap: &Path, nonce: &str) -> io::Result<(UnixStream, RestartTicket)> {
    if unsafe { rdx_video_installation_allowed() } != 1 {
        return Err(invalid(
            "native resume requires the stable installed bundle",
        ));
    }
    if !rdx_control::valid_nonce(nonce) || bootstrap.parent() != Some(runtime_dir()?.as_path()) {
        return Err(invalid("invalid native resume bootstrap"));
    }
    let mut stream = UnixStream::connect(bootstrap)?;
    same_user(&stream)?;
    socket_timeout(&stream, Duration::from_secs(5))?;
    write(
        &mut stream,
        Message::ResumeHello {
            nonce: nonce.into(),
        },
    )?;
    let ticket = match read_socket(&mut stream, Duration::from_secs(5))? {
        Message::ResumeRequest {
            nonce: actual,
            ticket,
        } if actual == nonce => ticket,
        _ => return Err(invalid("invalid native resume request")),
    };
    ticket.validate()?;
    if ticket.authority != (ResumeAuthority::Native {}) || ticket.channel != rdx_control::CHANNEL {
        return Err(invalid("native resume authority does not match"));
    }
    Ok((stream, ticket))
}

fn request_native_resume(bootstrap: &Bootstrap, ticket: &RestartTicket) -> io::Result<UnixStream> {
    let mut stream = bootstrap.accept(Instant::now() + Duration::from_secs(5))?;
    match read_socket(&mut stream, Duration::from_secs(5))? {
        Message::ResumeHello { nonce } if nonce == bootstrap.nonce => (),
        _ => return Err(invalid("invalid native resume greeting")),
    }
    write(
        &mut stream,
        Message::ResumeRequest {
            nonce: bootstrap.nonce.clone(),
            ticket: ticket.clone(),
        },
    )?;
    Ok(stream)
}

fn require_resume_ready(
    stream: &mut UnixStream,
    nonce: &str,
    ticket: &RestartTicket,
    timeout: Duration,
) -> io::Result<()> {
    match read_socket(stream, timeout)? {
        Message::ResumeReady {
            nonce: actual,
            ticket: ready,
        } if actual == nonce && &ready == ticket => Ok(()),
        _ => Err(invalid("native resume peer did not become ready")),
    }
}

/// How the old host drained before its native restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Drain {
    Confirmed,
    /// Only capture cleanup was unconfirmed; it ends when the old process exits.
    CaptureUnconfirmed,
}

/// End of input without a drain, as after a crash or a stop that took the restart, is
/// refused: a host whose input release is uncertain never drains and never exits.
fn restart_drain(message: io::Result<Message>, ticket: &RestartTicket) -> io::Result<Drain> {
    match message {
        Ok(Message::RestartDrained {
            ticket: actual,
            cleanup_confirmed,
        }) if actual == *ticket => Ok(if cleanup_confirmed {
            Drain::Confirmed
        } else {
            Drain::CaptureUnconfirmed
        }),
        _ => Err(invalid("native restart cleanup was not confirmed")),
    }
}

/// The replacement starts only after the old instance released its lock, whichever way
/// it drained (for unconfirmed capture, the exit is what ends the stream), and while the
/// reservation is unchanged: every stop rewrites the lifecycle intent and so clears it.
fn resume_allowed(
    old_exited: bool,
    reservation_matches: bool,
    native_allowed: bool,
) -> io::Result<()> {
    if !old_exited {
        return Err(invalid("host cleanup has not released its instance"));
    }
    if !native_allowed || !reservation_matches {
        return Err(invalid(
            "startup registration no longer allows native resume",
        ));
    }
    Ok(())
}

pub fn resume_once(bootstrap: &Path, nonce: &str) -> io::Result<()> {
    let _deadline = ControllerDeadline::new(180);
    let (mut stream, ticket) = receive_native_resume(bootstrap, nonce)?;
    let result = relaunch_after_drain(&mut stream, nonce, &ticket);
    if result.is_err() {
        // A refused resume must not leave its reservation: it blocks every automatic start.
        let _ = cancel_restart(&ticket);
    }
    result
}

fn relaunch_after_drain(
    stream: &mut UnixStream,
    nonce: &str,
    ticket: &RestartTicket,
) -> io::Result<()> {
    write(
        stream,
        Message::ResumeReady {
            nonce: nonce.into(),
            ticket: ticket.clone(),
        },
    )?;
    let drain = restart_drain(read_socket(stream, Duration::from_secs(60)), ticket)?;
    let old_exited = wait_for_exit().is_ok();
    let guard = guard()?;
    let reservation_matches = guard.restart_reservation()?.as_ref() == Some(ticket);
    resume_allowed(old_exited, reservation_matches, native_allowed(&guard)?)?;
    if drain == Drain::CaptureUnconfirmed {
        log_lifecycle("capture_recovery relaunch");
    }
    let ticket = ticket.clone();
    wait_for_exit()?;
    drop(guard);
    let replacement = Bootstrap::new()?;
    launch_app("native-resume", Some(&replacement))?;
    let mut replacement_stream = request_native_resume(&replacement, &ticket)?;
    require_resume_ready(
        &mut replacement_stream,
        &replacement.nonce,
        &ticket,
        Duration::from_secs(90),
    )?;
    write(
        &mut replacement_stream,
        Message::ResumeReady {
            nonce: replacement.nonce.clone(),
            ticket,
        },
    )
}

pub fn native_resume(bootstrap: &Path, nonce: &str) -> io::Result<HostControl> {
    let _deadline = ControllerDeadline::new(120);
    let (mut stream, ticket) = receive_native_resume(bootstrap, nonce)?;
    let guard = guard()?;
    if !peer_connected(&stream) || !native_allowed(&guard)? {
        return Err(invalid(
            "native resume coordinator or registration unavailable",
        ));
    }
    wait_for_exit()?;
    guard.consume_restart(&ticket)?;
    let control = match HostControl::start_native_resumed(session_key) {
        Ok(control) => control,
        Err(error) => {
            guard.write(SessionIntent::Stopped)?;
            return Err(error);
        }
    };
    let acknowledgement = write(
        &mut stream,
        Message::ResumeReady {
            nonce: nonce.into(),
            ticket: ticket.clone(),
        },
    )
    .and_then(|()| require_resume_ready(&mut stream, nonce, &ticket, Duration::from_secs(5)));
    if let Err(error) = acknowledgement {
        stop_control(&control, &guard)?;
        return Err(error);
    }
    Ok(control)
}

struct ControllerDeadline;

impl ControllerDeadline {
    fn new(seconds: u32) -> Self {
        unsafe {
            libc::signal(libc::SIGALRM, libc::SIG_DFL);
            libc::alarm(seconds);
        }
        Self
    }
}

impl Drop for ControllerDeadline {
    fn drop(&mut self) {
        unsafe {
            libc::alarm(0);
        }
    }
}

pub fn automatic() -> io::Result<Option<HostControl>> {
    let guard = guard()?;
    if !native_allowed(&guard)? || !guard.automatic_allowed()? {
        return Ok(None);
    }
    if observe()?.is_some() {
        return Ok(None);
    }
    let control = HostControl::start_native(session_key)?;
    Ok(Some(control))
}

/// Stops a host this process just started, after a later step of its start failed, so the
/// caller can still report that step's error. After a wall-clock step since `guard()` moved
/// the session's boot time, the fence is left out rather than risk a refusal that would hide
/// that error (the host matches an earlier key only by the boot identity saved with it). The
/// record then says stopped under the earlier key, and the stop is the host's own, whose
/// worker writes it again under the current key once the caller releases the lock, if the
/// process has not exited by then.
fn stop_control(control: &HostControl, guard: &LifecycleGuard) -> io::Result<()> {
    guard.write(if guard.pending_unregistration()? {
        SessionIntent::UnregisterPending
    } else {
        SessionIntent::Stopped
    })?;
    let fence = guard.stop_fence()?;
    if session_key().is_ok_and(|session| session == fence.session) {
        control.request_stop_fenced(&fence)?;
    }
    control.finish(true);
    Ok(())
}

fn request(message: Message) -> io::Result<Message> {
    let mut stream = connect_host()?;
    write(&mut stream, message)?;
    read_socket(&mut stream, Duration::from_secs(5))
}

fn observe() -> io::Result<Option<(HostInstance, HostSnapshot)>> {
    match request(Message::Inspect {}) {
        Ok(Message::HostState { instance, snapshot }) => Ok(Some((instance.parse()?, snapshot))),
        Ok(_) => Err(invalid("invalid host observation")),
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

fn lifetime(instance: &HostInstance) -> io::Result<HostLifetime> {
    match request(Message::InspectLifetime {})? {
        Message::HostLifetime {
            instance: actual,
            lifetime,
        } if actual == *instance => Ok(lifetime),
        _ => Err(invalid(
            "running host does not support startup installation",
        )),
    }
}

fn hosting() -> io::Result<StartupHosting> {
    match observe()? {
        Some((instance, snapshot)) => {
            let lifetime = lifetime(&instance)?;
            Ok(StartupHosting::Live {
                instance,
                lifetime,
                snapshot: Box::new(snapshot),
            })
        }
        None => Ok(StartupHosting::Absent {}),
    }
}

/// Clears a restart reservation that still names `ticket`, as `rdx host` does for a
/// foreground restart it gives up.
fn cancel_restart(ticket: &RestartTicket) -> io::Result<()> {
    let guard = LifecycleGuard::acquire(ticket.session, Instant::now() + Duration::from_secs(5))?;
    if guard.restart_reservation()?.as_ref() == Some(ticket) {
        guard.write(if guard.pending_unregistration()? {
            SessionIntent::UnregisterPending
        } else {
            SessionIntent::Stopped
        })?;
        log_lifecycle("capture_recovery reservation_cleared");
    }
    Ok(())
}

fn wait_for_exit() -> io::Result<()> {
    wait_for_exit_within(Duration::from_secs(12))
}

fn wait_for_exit_within(timeout: Duration) -> io::Result<()> {
    let file = match File::open(runtime_dir()?.join("host.lock")) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let deadline = Instant::now() + timeout;
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(invalid("host cleanup has not released its instance"));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Why a stop was not confirmed. Each reason has one fixed word for the host's log and one
/// sentence for the person, so a refusal says which condition failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopRefusal {
    /// The host answered that its cleanup was pending after its own 45 s wait for the stop
    /// to finish ran out: the main thread did not complete it.
    CleanupPending,
    /// The host reported the stop with its cleanup unconfirmed.
    CleanupUnconfirmed,
    /// Another host instance answered than the one asked.
    OtherInstance,
    /// No answer arrived within the wait.
    NoAnswer,
    /// The host kept itself running because input may still be held (or its stop record
    /// failed), and said so to the stop at once. Told from `CleanupPending` by the host's
    /// own state, which the reply does not carry.
    CleanupUncertain,
    /// The host closed the connection without answering, as when it rejects the stop request.
    Closed,
    /// An answer a stop does not get, or one that could not be read.
    Unexpected,
}

impl StopRefusal {
    fn word(self) -> &'static str {
        match self {
            Self::CleanupPending => "cleanup_pending",
            Self::CleanupUncertain => "cleanup_uncertain",
            Self::CleanupUnconfirmed => "cleanup_unconfirmed",
            Self::OtherInstance => "other_instance",
            Self::NoAnswer => "no_answer",
            Self::Closed => "connection_closed",
            Self::Unexpected => "unexpected_answer",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopReply {
    Confirmed,
    /// Cleanup pending, a stop without confirmation, or no reply before the host exited.
    Unconfirmed(StopRefusal),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopOutcome {
    Confirmed,
    /// The host exited with capture cleanup unconfirmed; the exit ended the capture.
    EndedWithProcess,
}

/// How long a stop waits for a host that answered without confirmed cleanup to exit. A
/// host whose only unconfirmed cleanup is capture exits on a stop; one that may still
/// hold input does not.
const UNCONFIRMED_STOP_EXIT: Duration = Duration::from_secs(15);

fn stop_reply(reply: io::Result<Message>, instance: &HostInstance) -> StopReply {
    let refusal = match reply {
        Ok(Message::Stopped {
            instance: actual,
            cleanup_confirmed,
            ..
        }) if actual == instance.as_str() => {
            if cleanup_confirmed {
                return StopReply::Confirmed;
            }
            StopRefusal::CleanupUnconfirmed
        }
        Ok(Message::CleanupPending { instance: actual }) if actual == instance.as_str() => {
            StopRefusal::CleanupPending
        }
        Ok(Message::Stopped { .. } | Message::CleanupPending { .. }) => StopRefusal::OtherInstance,
        Ok(_) => StopRefusal::Unexpected,
        Err(error) => match error.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => StopRefusal::NoAnswer,
            io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe => StopRefusal::Closed,
            _ => StopRefusal::Unexpected,
        },
    };
    StopReply::Unconfirmed(refusal)
}

/// Tells a host that kept itself running with its cleanup uncertain from one whose stop did
/// not finish in time: both answer `CleanupPending`, and only the host's state (the
/// occupancy its snapshot reports) says which.
fn pending_cause(occupancy: Option<&str>) -> StopRefusal {
    if occupancy == Some("cleanup_uncertain") {
        StopRefusal::CleanupUncertain
    } else {
        StopRefusal::CleanupPending
    }
}

/// The occupancy the host `instance` reports now, when it still answers.
fn host_occupancy(instance: &HostInstance) -> Option<String> {
    let (actual, snapshot) = observe().ok().flatten()?;
    (actual == *instance).then_some(snapshot.occupancy)
}

/// What the person reads when a stop is refused: the condition that failed, then what to do.
/// The menu's stop is the one that has worked on a host that did not stop in time; it cannot
/// help a host that is kept running for input that may be held.
fn stop_refusal_sentence(refusal: StopRefusal) -> String {
    const MENU: &str = "Choose Stop hosting in the RDX menu on that Mac, then try again.";
    let (condition, advice) = match refusal {
        StopRefusal::CleanupUncertain => (
            "The host is kept running because its cleanup is not confirmed and input may still be held",
            "Run rdx host status to see what it reports.",
        ),
        StopRefusal::CleanupPending => (
            "The host did not finish stopping in time, and it is still running",
            MENU,
        ),
        StopRefusal::CleanupUnconfirmed => (
            "The host reported that its cleanup is not confirmed, and it is still running",
            MENU,
        ),
        StopRefusal::OtherInstance => (
            "The host that answered is not the one that was asked to stop, and it is still running",
            MENU,
        ),
        StopRefusal::NoAnswer => (
            "The host did not answer the stop request in time, and it is still running",
            MENU,
        ),
        StopRefusal::Closed => (
            "The host closed the connection without answering the stop request, and it is still running",
            MENU,
        ),
        StopRefusal::Unexpected => (
            "The host gave an answer to the stop request that was not understood, and it is still running",
            MENU,
        ),
    };
    format!("{condition}. Startup registration was kept. {advice}")
}

fn stop_outcome(reply: StopReply, exited: bool) -> io::Result<StopOutcome> {
    match (reply, exited) {
        (StopReply::Confirmed, true) => Ok(StopOutcome::Confirmed),
        (StopReply::Confirmed, false) => Err(invalid("host cleanup has not released its instance")),
        (StopReply::Unconfirmed(_), true) => Ok(StopOutcome::EndedWithProcess),
        (StopReply::Unconfirmed(refusal), false) => Err(invalid(&stop_refusal_sentence(refusal))),
    }
}

fn stop_host(fence: &LifecycleStopFence) -> io::Result<StopOutcome> {
    let Some((instance, _)) = observe()? else {
        wait_for_exit()?;
        return Ok(StopOutcome::Confirmed);
    };
    let mut stream = connect_host()?;
    socket_timeout(&stream, Duration::from_secs(50))?;
    write(
        &mut stream,
        Message::StopFenced {
            instance: instance.to_string(),
            fence: fence.clone(),
        },
    )?;
    let reply = match stop_reply(read_socket(&mut stream, Duration::from_secs(50)), &instance) {
        StopReply::Unconfirmed(StopRefusal::CleanupPending) => {
            StopReply::Unconfirmed(pending_cause(host_occupancy(&instance).as_deref()))
        }
        reply => reply,
    };
    let exited = match reply {
        StopReply::Confirmed => wait_for_exit(),
        StopReply::Unconfirmed(_) => wait_for_exit_within(UNCONFIRMED_STOP_EXIT),
    }
    .is_ok();
    if let StopReply::Unconfirmed(refusal) = reply {
        log_lifecycle(&format!(
            "stop unconfirmed reason={} host_exited={}",
            refusal.word(),
            u8::from(exited)
        ));
    }
    let outcome = stop_outcome(reply, exited)?;
    if outcome == StopOutcome::EndedWithProcess {
        log_lifecycle("stop capture_cleanup=ended_with_process");
        eprintln!("rdx-host: capture cleanup was not confirmed; it ended with the host process");
    }
    Ok(outcome)
}

fn bundle() -> io::Result<PathBuf> {
    std::env::current_exe()?
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .map(Path::to_owned)
        .ok_or_else(|| invalid("host bundle unavailable"))
}

fn launch_service() -> io::Result<()> {
    launch_app("startup-service", None)
}

fn launch_app(entry: &str, bootstrap: Option<&Bootstrap>) -> io::Result<()> {
    let mut command = Command::new("/usr/bin/open");
    command
        .args(["-n", "-g", "-a"])
        .arg(bundle()?)
        .args(["--args", entry]);
    if let Some(bootstrap) = bootstrap {
        command.arg(&bootstrap.path).arg(&bootstrap.nonce);
    }
    if run_bounded(command)?.success() {
        Ok(())
    } else {
        Err(invalid("startup host launch failed"))
    }
}

/// Runs a launch command with no standard streams, for at most 10 s.
fn run_bounded(mut command: Command) -> io::Result<std::process::ExitStatus> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(invalid("startup host launch timed out"));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn peer_connected(peer: &UnixStream) -> bool {
    let mut descriptor = libc::pollfd {
        fd: peer.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    if unsafe { libc::poll(&mut descriptor, 1, 0) } < 0
        || descriptor.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
    {
        return false;
    }
    if descriptor.revents & libc::POLLIN != 0 {
        let mut byte = 0u8;
        return unsafe {
            libc::recv(
                peer.as_raw_fd(),
                (&mut byte as *mut u8).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        } > 0;
    }
    true
}

fn unregister(
    guard: &LifecycleGuard,
    registration: StartupRegistration,
) -> io::Result<StartupRegistration> {
    match registration {
        StartupRegistration::NotRegistered | StartupRegistration::NotFound => {
            guard.write(SessionIntent::Stopped)?;
            Ok(StartupRegistration::NotRegistered)
        }
        StartupRegistration::Enabled | StartupRegistration::RequiresApproval => {
            let attempt = guard.begin_unregistration()?;
            if service(rdx_startup_unregister)? != StartupRegistration::NotRegistered {
                return Err(invalid("startup unregistration has no confirmed completion; run rdx host reset to retry"));
            }
            attempt.complete()?;
            Ok(StartupRegistration::NotRegistered)
        }
        StartupRegistration::Unavailable => Err(invalid("Hosting stopped; startup removal could not be verified. Retry host down --uninstall after macOS reports its registration status")),
    }
}

fn execute(action: StartupAction, peer: &UnixStream) -> io::Result<StartupReport> {
    if action == StartupAction::Inspect {
        return Ok(StartupReport {
            registration: service(rdx_startup_status)?,
            hosting: hosting()?,
            recovery: None,
        });
    }
    let guard = guard()?;
    if !peer_connected(peer) {
        return Err(invalid(
            "startup caller disconnected while waiting for the lifecycle lock",
        ));
    }
    // Detach never changes registration, so it proceeds when macOS cannot report it.
    let mut registration = match service(rdx_startup_status) {
        Ok(registration) => registration,
        Err(_) if action != StartupAction::Install => StartupRegistration::Unavailable,
        Err(error) => return Err(error),
    };
    let pending = guard.pending_unregistration()?;
    match action {
        StartupAction::Inspect => unreachable!(),
        StartupAction::Reset if !pending => {
            return Ok(StartupReport {
                registration,
                hosting: hosting()?,
                recovery: Some(UnregistrationRecovery::NotPending),
            });
        }
        StartupAction::Stop | StartupAction::Uninstall | StartupAction::Reset => {
            guard.write(if pending {
                SessionIntent::UnregisterPending
            } else {
                SessionIntent::Stopped
            })?;
            stop_host(&guard.stop_fence()?)?;
            let mut recovery = None;
            if pending && action != StartupAction::Stop {
                recovery =
                    Some(guard.recover_unregistration(registration, || {
                        service(rdx_startup_unregister)
                    })?);
                registration = StartupRegistration::NotRegistered;
            } else if action == StartupAction::Uninstall {
                registration = unregister(&guard, registration)?;
            }
            return Ok(StartupReport {
                registration,
                hosting: StartupHosting::Absent {},
                recovery,
            });
        }
        StartupAction::Install => {
            if pending {
                return Err(invalid("a previous startup removal has no confirmed completion; startup installation is blocked. Run rdx host reset, then retry."));
            }
            if guard.restart_reservation()?.is_some() {
                return Err(invalid(
                    "a pending host restart blocks startup installation",
                ));
            }
        }
        StartupAction::Detach => {
            if pending {
                return Err(invalid("a previous startup removal has no confirmed completion; background hosting is blocked. Run rdx host reset, then retry."));
            }
            if guard.restart_reservation()?.is_some() {
                return Err(invalid("a pending host restart blocks background hosting"));
            }
        }
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    let current = loop {
        let current = hosting()?;
        if !matches!(
            current,
            StartupHosting::Live {
                lifetime: HostLifetime::Terminal {
                    transfer_ready: false,
                },
                ..
            }
        ) {
            break current;
        }
        if Instant::now() >= deadline {
            return Err(invalid("the running host terminal cannot transfer ownership; stop it with rdx host down first"));
        }
        thread::sleep(Duration::from_millis(50));
    };
    if action == StartupAction::Detach {
        guard.write_detached_run()?;
        return run_native(guard, registration, action);
    }
    if registration == StartupRegistration::Unavailable {
        return Err(invalid("macOS startup registration is unavailable"));
    }
    guard.prepare_registration(native_host_running(&current))?;
    if matches!(
        registration,
        StartupRegistration::NotRegistered | StartupRegistration::NotFound
    ) {
        registration = service(rdx_startup_register)?;
    }
    if registration != StartupRegistration::Enabled {
        return Ok(StartupReport {
            registration,
            hosting: hosting()?,
            recovery: None,
        });
    }
    guard.write(SessionIntent::Run)?;
    run_native(guard, registration, action)
}

/// Adopts the running host as native, or launches one, and waits until it is native.
fn run_native(
    guard: LifecycleGuard,
    registration: StartupRegistration,
    action: StartupAction,
) -> io::Result<StartupReport> {
    let mut needs_launch = true;
    if let Some((instance, _)) = observe()? {
        match request(Message::AdoptNative {
            instance: instance.clone(),
        })? {
            Message::NativeAdoption {
                instance: actual,
                outcome,
            } if actual == instance => match outcome {
                NativeAdoption::Adopted | NativeAdoption::AlreadyNative => needs_launch = false,
                NativeAdoption::Stopping => wait_for_exit()?,
                _ => return Err(invalid("the running host could not move to the background")),
            },
            _ => return Err(invalid("invalid native ownership response")),
        }
    }
    drop(guard);
    let launch = needs_launch.then(|| {
        rdx_control::native_launch(action, unsafe { libc::getuid() }, rdx_control::CHANNEL)
    });
    let mut kickstart_failed = false;
    match &launch {
        Some(NativeLaunch::SignInJob { target }) => kickstart_failed |= !kickstart(target),
        Some(NativeLaunch::App) => launch_service()?,
        None => (),
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut next_kickstart = Instant::now() + JOB_KICKSTART_RETRY;
    loop {
        let hosting = hosting()?;
        if matches!(
            hosting,
            StartupHosting::Live {
                lifetime: HostLifetime::Native {},
                ..
            }
        ) {
            return Ok(StartupReport {
                registration,
                hosting,
                recovery: None,
            });
        }
        if Instant::now() >= deadline {
            return Err(invalid(if kickstart_failed {
                JOB_START_FAILED
            } else {
                "the background host did not start"
            }));
        }
        // A kickstart is a no-op while launchd still counts the job's previous process
        // as running (a host that just released its instance lock, or a startup service
        // that is exiting), so it is repeated until a host appears.
        if let Some(NativeLaunch::SignInJob { target }) = &launch {
            if matches!(hosting, StartupHosting::Absent {}) && Instant::now() >= next_kickstart {
                kickstart_failed |= !kickstart(target);
                next_kickstart = Instant::now() + JOB_KICKSTART_RETRY;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// How often a sign-in job start is repeated while no host has appeared.
const JOB_KICKSTART_RETRY: Duration = Duration::from_millis(500);

/// Why `--daemon` started no host when launchd refused the sign-in job: the host is never
/// started outside the job instead.
const JOB_START_FAILED: &str = "macOS did not start the RDX sign-in job. Run rdx host --daemon-remove, then rdx host --daemon.";

/// Starts the sign-in job, or leaves its running instance alone: never `-k`, which would
/// kill a running host. Returns whether launchd accepted it. A refusal is only logged: a
/// host that still appears (the job's own run-at-load start, say) is the outcome that
/// counts, so the caller reports it only when no host appears.
fn kickstart(target: &str) -> bool {
    let mut command = Command::new("/bin/launchctl");
    command.args(["kickstart", target]);
    let status = run_bounded(command);
    if matches!(&status, Ok(status) if status.success()) {
        return true;
    }
    let code = status.ok().and_then(|status| status.code()).unwrap_or(-1);
    log_lifecycle(&format!("startup kickstart_failed status={code}"));
    false
}

pub fn control(bootstrap: &Path, nonce: &str) -> io::Result<()> {
    let _deadline = ControllerDeadline::new(180);
    if !rdx_control::valid_nonce(nonce) || bootstrap.parent() != Some(runtime_dir()?.as_path()) {
        return Err(invalid("invalid startup bootstrap"));
    }
    let mut stream = UnixStream::connect(bootstrap)?;
    same_user(&stream)?;
    socket_timeout(&stream, Duration::from_secs(5))?;
    write(
        &mut stream,
        Message::StartupHello {
            nonce: nonce.into(),
        },
    )?;
    let action = match read_socket(&mut stream, Duration::from_secs(5))? {
        Message::StartupRequest {
            nonce: actual,
            action,
        } if actual == nonce => action,
        _ => return Err(invalid("invalid startup request")),
    };
    match execute(action, &stream) {
        Ok(report) => write(
            &mut stream,
            Message::StartupResult {
                nonce: nonce.into(),
                report,
            },
        ),
        Err(error) => {
            let _ = write(
                &mut stream,
                Message::Error {
                    code: error.to_string(),
                },
            );
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_detached_run_is_never_withdrawn_whatever_registration_reports() {
        let mut asked = false;
        assert!(!withdrawn(Ok(true), || {
            asked = true;
            false
        }));
        assert!(!asked);
    }

    #[test]
    fn only_a_running_background_host_keeps_a_detached_run_through_installation() {
        let live = |lifetime| StartupHosting::Live {
            instance: rdx_control::nonce().unwrap().try_into().unwrap(),
            lifetime,
            snapshot: Box::default(),
        };
        assert!(native_host_running(&live(HostLifetime::Native {})));
        assert!(!native_host_running(&live(HostLifetime::Terminal {
            transfer_ready: true
        })));
        assert!(!native_host_running(&StartupHosting::Absent {}));
    }

    #[test]
    fn withdrawal_needs_a_readable_plain_record_and_no_registration() {
        assert!(withdrawn(Ok(false), || false));
        assert!(!withdrawn(Ok(false), || true));
        assert!(!withdrawn(Err(invalid("unreadable")), || false));
    }

    fn ticket() -> RestartTicket {
        RestartTicket {
            id: rdx_control::nonce().unwrap(),
            old_instance: rdx_control::nonce().unwrap().try_into().unwrap(),
            channel: rdx_control::CHANNEL.into(),
            session: GuiSessionKey {
                boot_seconds: 1234,
                boot_microseconds: 5,
                audit_session: 77,
            },
            generation: 3,
            authority: ResumeAuthority::Native {},
        }
    }

    fn stopped(instance: &HostInstance, cleanup_confirmed: bool) -> io::Result<Message> {
        Ok(Message::Stopped {
            instance: instance.to_string(),
            cleanup_confirmed,
            snapshot: HostSnapshot::default(),
        })
    }

    #[test]
    fn stop_accepts_unconfirmed_cleanup_only_once_the_host_process_exited() {
        let instance: HostInstance = rdx_control::nonce().unwrap().try_into().unwrap();
        assert_eq!(
            stop_reply(stopped(&instance, true), &instance),
            StopReply::Confirmed
        );
        let unconfirmed = StopReply::Unconfirmed(StopRefusal::CleanupPending);
        assert_eq!(
            stop_outcome(unconfirmed, true).unwrap(),
            StopOutcome::EndedWithProcess
        );
        assert!(stop_outcome(unconfirmed, false).is_err());
        assert_eq!(
            stop_outcome(StopReply::Confirmed, true).unwrap(),
            StopOutcome::Confirmed
        );
        assert!(stop_outcome(StopReply::Confirmed, false).is_err());
    }

    /// A host that keeps itself running with its cleanup uncertain answers the stop as
    /// pending at once. The person is not sent to the menu for it: that stop cannot help.
    #[test]
    fn a_host_kept_running_for_uncertain_cleanup_says_so_and_is_not_sent_to_the_menu() {
        assert_eq!(
            pending_cause(Some("cleanup_uncertain")),
            StopRefusal::CleanupUncertain
        );
        assert_eq!(pending_cause(Some("vacant")), StopRefusal::CleanupPending);
        assert_eq!(pending_cause(None), StopRefusal::CleanupPending);
        let said = stop_outcome(StopReply::Unconfirmed(StopRefusal::CleanupUncertain), false)
            .unwrap_err()
            .to_string();
        assert_eq!(
            said,
            "The host is kept running because its cleanup is not confirmed and input may still be held. Startup registration was kept. Run rdx host status to see what it reports."
        );
        assert_eq!(StopRefusal::CleanupUncertain.word(), "cleanup_uncertain");
    }

    /// A host up for a day refused five stops with one sentence that named no condition. Each
    /// way a stop goes unconfirmed is told apart, in the sentence the person reads and in the
    /// word the host's log keeps.
    #[test]
    fn a_refused_stop_names_the_condition_that_failed() {
        let instance: HostInstance = rdx_control::nonce().unwrap().try_into().unwrap();
        let other: HostInstance = rdx_control::nonce().unwrap().try_into().unwrap();
        let pending = |actual: &HostInstance| {
            Ok(Message::CleanupPending {
                instance: actual.to_string(),
            })
        };
        let cases = [
            (
                pending(&instance),
                "cleanup_pending",
                "The host did not finish stopping in time, and it is still running.",
            ),
            (
                stopped(&instance, false),
                "cleanup_unconfirmed",
                "The host reported that its cleanup is not confirmed, and it is still running.",
            ),
            (
                stopped(&other, true),
                "other_instance",
                "The host that answered is not the one that was asked to stop, and it is still running.",
            ),
            (
                pending(&other),
                "other_instance",
                "The host that answered is not the one that was asked to stop, and it is still running.",
            ),
            (
                Err(io::ErrorKind::TimedOut.into()),
                "no_answer",
                "The host did not answer the stop request in time, and it is still running.",
            ),
            (
                Err(io::ErrorKind::UnexpectedEof.into()),
                "connection_closed",
                "The host closed the connection without answering the stop request, and it is still running.",
            ),
            (
                Ok(Message::Error {
                    code: "refused".into(),
                }),
                "unexpected_answer",
                "The host gave an answer to the stop request that was not understood, and it is still running.",
            ),
            (
                Err(invalid("garbled")),
                "unexpected_answer",
                "The host gave an answer to the stop request that was not understood, and it is still running.",
            ),
        ];
        for (reply, word, condition) in cases {
            let StopReply::Unconfirmed(refusal) = stop_reply(reply, &instance) else {
                panic!("{word} was taken for a confirmed stop");
            };
            assert_eq!(refusal.word(), word);
            let said = stop_outcome(StopReply::Unconfirmed(refusal), false)
                .unwrap_err()
                .to_string();
            assert_eq!(
                said,
                format!(
                    "{condition} Startup registration was kept. Choose Stop hosting in the RDX menu on that Mac, then try again."
                )
            );
        }
    }

    fn panic_text(payload: &(dyn std::any::Any + Send)) -> &str {
        payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or_default()
    }

    #[test]
    fn a_registration_read_off_the_main_thread_is_its_own_error_never_not_enabled() {
        // Round 7: a worker's read silently meant "not enabled" and refused every restart.
        let read = thread::spawn(registration_enabled).join();
        if cfg!(debug_assertions) {
            let payload = read.unwrap_err();
            assert!(panic_text(payload.as_ref()).contains("main thread"));
        } else {
            assert!(is_wrong_thread(&read.unwrap().unwrap_err()));
        }
    }

    #[test]
    fn a_restart_worker_gets_a_fresh_registration_read_from_the_main_thread_tick() {
        let read = MainThreadRead::new();
        // A tick with no worker waiting reads nothing.
        read.answer(|| panic!("registration read with no worker waiting"));
        thread::scope(|scope| {
            let worker = scope.spawn(|| read.request(|| false, Duration::from_secs(5)));
            while !worker.is_finished() {
                read.answer(|| Ok(true));
                thread::sleep(Duration::from_millis(1));
            }
            assert!(worker.join().unwrap().unwrap());
        });
        // A stop ends the wait at once; a main thread that never answers, at the timeout.
        let started = Instant::now();
        assert!(read.request(|| true, Duration::from_secs(5)).is_err());
        assert!(started.elapsed() < Duration::from_secs(1));
        let unanswered = read
            .request(|| false, Duration::from_millis(50))
            .unwrap_err();
        assert_eq!(unanswered.raw_os_error(), Some(libc::ETIMEDOUT));
        // A request given up is withdrawn: a late tick does not read for it.
        read.answer(|| panic!("registration read for a withdrawn request"));
    }

    #[test]
    fn a_failed_restart_preparation_logs_its_step_and_errno_but_never_the_error_text() {
        // Error text can carry paths; the unified log gets the step and OS error only.
        let refused = invalid("unsafe lifecycle file /tmp/example/lifecycle.lock");
        assert_eq!(
            prepare_failed_line(PrepareStep::Guard, &refused),
            "restart prepare_failed step=guard errno=0"
        );
        let denied = io::Error::from_raw_os_error(libc::EACCES);
        assert_eq!(
            prepare_failed_line(PrepareStep::Launch, &denied),
            format!("restart prepare_failed step=launch errno={}", libc::EACCES)
        );
    }

    #[test]
    fn resume_needs_an_exact_drain_and_accepts_unconfirmed_capture_only_after_exit() {
        let ticket = ticket();
        let drained = |cleanup_confirmed| {
            Ok(Message::RestartDrained {
                ticket: ticket.clone(),
                cleanup_confirmed,
            })
        };
        assert_eq!(
            restart_drain(drained(true), &ticket).unwrap(),
            Drain::Confirmed
        );
        assert_eq!(
            restart_drain(drained(false), &ticket).unwrap(),
            Drain::CaptureUnconfirmed
        );
        // A coordinator that sees end of input without a drain, as from a crash or from a
        // stop that took the restart, refuses: that keeps an input-uncertain host safe.
        assert!(restart_drain(Err(io::ErrorKind::UnexpectedEof.into()), &ticket).is_err());
        let mut mismatched = ticket.clone();
        mismatched.id = rdx_control::nonce().unwrap();
        assert!(restart_drain(
            Ok(Message::RestartDrained {
                ticket: mismatched,
                cleanup_confirmed: false,
            }),
            &ticket
        )
        .is_err());

        // Whichever way it drained, the old host must have exited.
        assert!(resume_allowed(true, true, true).is_ok());
        assert!(resume_allowed(false, true, true).is_err());
        // A stop or another lifecycle write replaced the reservation.
        assert!(resume_allowed(true, false, true).is_err());
        // Sign-in registration and the detached run are both gone.
        assert!(resume_allowed(true, true, false).is_err());
    }
}
