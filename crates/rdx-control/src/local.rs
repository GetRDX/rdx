use crate::{
    invalid, nonce, read, valid_nonce, write, HostInstance, HostLifetime, HostSnapshot,
    LifecycleGuard, Message, NativeAdoption, RestartTicket, ResumeAuthority, SessionIntent,
    CHANNEL,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::{
        fd::{AsFd, AsRawFd},
        unix::{
            fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

pub fn same_user(peer: &impl AsFd) -> io::Result<()> {
    let fd = peer.as_fd();
    #[cfg(target_os = "macos")]
    let peer_uid = {
        let mut uid = 0;
        let mut gid = 0;
        if unsafe { libc::getpeereid(fd.as_raw_fd(), &mut uid, &mut gid) } != 0 {
            return Err(invalid("local peer identity mismatch"));
        }
        uid
    };
    #[cfg(target_os = "linux")]
    let peer_uid = {
        let mut credentials = std::mem::MaybeUninit::<libc::ucred>::uninit();
        let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        if unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                credentials.as_mut_ptr().cast(),
                &mut length,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        if length as usize != std::mem::size_of::<libc::ucred>() {
            return Err(invalid("invalid local peer credentials"));
        }
        unsafe { credentials.assume_init() }.uid
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = fd;
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "local peer identity is unsupported",
        ));
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if peer_uid != unsafe { libc::geteuid() } {
        return Err(invalid("local peer identity mismatch"));
    }
    #[allow(unreachable_code)]
    Ok(())
}

pub fn socket_timeout(stream: &UnixStream, duration: Duration) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(duration))?;
    stream.set_write_timeout(Some(duration))
}

/// The channel's private runtime directory, made if it is missing: it holds the host's,
/// the client owner's, the app's and every bootstrap's socket, their locks and the startup
/// fences. It must be a real directory of this account with mode 0700.
///
/// It is in a folder that no other account may write to, since another account could make
/// a directory of its name first in one it may write to, and lock this account out of RDX:
/// on macOS `rdx-<channel>` in the account's own temporary folder
/// (`confstr(_CS_DARWIN_USER_TEMP_DIR)`, never `TMPDIR`), on Linux `rdx-<channel>` in the
/// account's session folder `/run/user/<euid>` where that is a real directory of the account
/// with mode 0700 when the process first asks, and otherwise `/tmp/rdx-<euid>-<channel>`.
/// `scripts/rdx_runtime.py` names it by the same rule.
///
/// A bootstrap socket's path must fit in 100 bytes (`rdx-app`'s `args`). macOS names the
/// temporary folder `/var/folders/<2>/<30>/T/`, 49 bytes for every account, since it encodes
/// the account's fixed-size UUID and uid; `rdx-development/launch-<16 hex>.sock` makes 93.
pub fn runtime_dir() -> io::Result<PathBuf> {
    require_channel()?;
    private_directory(runtime_location()?.clone())
}

fn require_channel() -> io::Result<()> {
    if matches!(CHANNEL, "development" | "release") {
        Ok(())
    } else {
        Err(invalid("unsupported RDX build channel"))
    }
}

/// `path`, made with mode 0700 if it is missing, where it is a real directory of this
/// account with mode 0700; any other is refused.
fn private_directory(path: PathBuf) -> io::Result<PathBuf> {
    match fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error),
    }
    if !is_private_to_this_account(&fs::symlink_metadata(&path)?) {
        return Err(invalid("unsafe RDX runtime directory"));
    }
    Ok(path)
}

/// `/tmp/rdx-<euid>-<channel>`: the runtime directory of every build from before
/// [`runtime_dir`]'s rule (transitional, as [`earlier_build_host_runs`]).
fn earlier_runtime_location() -> PathBuf {
    PathBuf::from(format!("/tmp/rdx-{}-{CHANNEL}", unsafe { libc::geteuid() }))
}

/// Whether `metadata` is of a real directory (not a link) of this account with mode 0700.
fn is_private_to_this_account(metadata: &fs::Metadata) -> bool {
    metadata.is_dir()
        && metadata.uid() == unsafe { libc::geteuid() }
        && metadata.mode() & 0o777 == 0o700
}

/// Whether a host that an RDX build from before this runtime directory started still runs
/// for this account. Such a host keeps its sockets and its instance lock in
/// `/tmp/rdx-<euid>-<channel>`, where this build no longer looks, so it neither reaches nor
/// stops that host, and would start a second one beside it.
///
/// Transitional: it is removed once the owner's machines run builds that keep the runtime
/// directory where [`runtime_dir`] says. It makes nothing and waits for nothing. Where that
/// folder is this build's own runtime directory (a Linux account without a session folder of
/// its own), the host there is not an earlier build's.
pub fn earlier_build_host_runs() -> bool {
    let earlier = earlier_runtime_location();
    runtime_location().is_ok_and(|current| *current != earlier) && host_lock_held_in(&earlier)
}

/// Whether a host holds its instance lock in `folder`, which must be a real directory of this
/// account with mode 0700, as every build required of its runtime directory, so that another
/// account cannot make one look held. The lock is neither made nor waited for.
fn host_lock_held_in(folder: &Path) -> bool {
    if !fs::symlink_metadata(folder).is_ok_and(|metadata| is_private_to_this_account(&metadata)) {
        return false;
    }
    let Ok(lock) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(folder.join("host.lock"))
    else {
        return false;
    };
    // A shared lock is refused only while a host holds its exclusive one, and is let go as
    // the file closes.
    let is_refused = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0;
    is_refused && io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK)
}

/// Where the runtime directory is, chosen once for the life of the process, so that a
/// process never looks for its own sockets and locks somewhere else than it made them (on
/// Linux the account's session folder can appear or go while it runs).
fn runtime_location() -> io::Result<&'static PathBuf> {
    static LOCATION: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    if let Some(location) = LOCATION.get() {
        return Ok(location);
    }
    let location = locate_runtime_dir()?;
    Ok(LOCATION.get_or_init(|| location))
}

#[cfg(target_os = "macos")]
fn locate_runtime_dir() -> io::Result<PathBuf> {
    Ok(account_temporary_folder()?.join(format!("rdx-{CHANNEL}")))
}

/// The account's own temporary folder, which macOS makes for each account and which only
/// the account may write to. A folder that another account may write to is refused.
#[cfg(target_os = "macos")]
fn account_temporary_folder() -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let unavailable = || invalid("account temporary folder unavailable");
    let mut buffer = vec![0u8; libc::PATH_MAX as usize];
    let length = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_TEMP_DIR,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    // The length counts the terminating NUL; a longer folder than the buffer is truncated.
    if length < 2 || length > buffer.len() {
        return Err(unavailable());
    }
    buffer.truncate(length - 1);
    let folder: PathBuf = PathBuf::from(std::ffi::OsString::from_vec(buffer))
        .components()
        .collect();
    if !folder.is_absolute() {
        return Err(unavailable());
    }
    let metadata = fs::symlink_metadata(&folder)?;
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o022 != 0
    {
        return Err(invalid("unsafe RDX runtime directory"));
    }
    Ok(folder)
}

#[cfg(target_os = "linux")]
fn locate_runtime_dir() -> io::Result<PathBuf> {
    let euid = unsafe { libc::geteuid() };
    let session = PathBuf::from(format!("/run/user/{euid}"));
    if fs::symlink_metadata(&session).is_ok_and(|metadata| is_private_to_this_account(&metadata)) {
        return Ok(session.join(format!("rdx-{CHANNEL}")));
    }
    Ok(PathBuf::from(format!("/tmp/rdx-{euid}-{CHANNEL}")))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn locate_runtime_dir() -> io::Result<PathBuf> {
    Ok(PathBuf::from(format!("/tmp/rdx-{}-{CHANNEL}", unsafe {
        libc::geteuid()
    })))
}

pub struct Bootstrap {
    listener: UnixListener,
    pub path: PathBuf,
    pub nonce: String,
}
impl Bootstrap {
    pub fn new() -> io::Result<Self> {
        Self::in_directory(&runtime_dir()?)
    }

    /// A bootstrap in the runtime directory of the builds from before [`runtime_dir`]'s rule,
    /// for the startup controller of a host component that such a build installed: it takes
    /// a bootstrap only in `/tmp/rdx-<euid>-<channel>`, and refuses one anywhere else before
    /// it connects. The directory is made as those builds made it, and is refused unless it is
    /// a real directory of this account with mode 0700, so that no other account can reach the
    /// socket or stand in for the directory.
    ///
    /// Transitional, as [`earlier_build_host_runs`]: it is removed with it.
    #[cfg(target_os = "macos")]
    pub fn for_earlier_build() -> io::Result<Self> {
        require_channel()?;
        Self::in_directory(&private_directory(earlier_runtime_location())?)
    }

    fn in_directory(directory: &Path) -> io::Result<Self> {
        let nonce = nonce()?;
        let path = directory.join(format!("launch-{}.sock", &nonce[..16]));
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            path,
            nonce,
        })
    }
    pub fn accept(&self, deadline: Instant) -> io::Result<UnixStream> {
        Self::accept_any(&[self], deadline).map(|(_, stream)| stream)
    }

    /// Waits until `deadline` for the first connection to any of `bootstraps`, and says which
    /// of them took it. The peer must be of this account, as for [`Bootstrap::accept`].
    pub fn accept_any(bootstraps: &[&Self], deadline: Instant) -> io::Result<(usize, UnixStream)> {
        while Instant::now() < deadline {
            for (index, bootstrap) in bootstraps.iter().enumerate() {
                match bootstrap.listener.accept() {
                    Ok((stream, _)) => {
                        same_user(&stream)?;
                        socket_timeout(&stream, Duration::from_secs(5))?;
                        return Ok((index, stream));
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
                    Err(error) => return Err(error),
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "installed app did not acknowledge launch",
        ))
    }
}
impl Drop for Bootstrap {
    fn drop(&mut self) {
        let _ = remove_owned_socket(&self.path);
    }
}

pub fn connect_host() -> io::Result<UnixStream> {
    let stream = UnixStream::connect(runtime_dir()?.join("host.sock"))?;
    same_user(&stream)?;
    socket_timeout(&stream, Duration::from_secs(5))?;
    Ok(stream)
}

enum AdoptionState {
    Pending { deadline: Instant, peer: UnixStream },
    Completed(NativeAdoption),
    Cancelled,
}
struct AdoptionRequest {
    state: Mutex<AdoptionState>,
    changed: Condvar,
}

enum RestartState {
    Prepared(RestartTicket),
    Draining {
        ticket: RestartTicket,
        native_peer: Option<UnixStream>,
    },
}
impl RestartState {
    fn ticket(&self) -> &RestartTicket {
        match self {
            Self::Prepared(ticket) | Self::Draining { ticket, .. } => ticket,
        }
    }
}

/// The check that refused a restart before its reservation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartCheck {
    Stopping,
    Unregistration,
    Registration,
    Reserve,
}

impl RestartCheck {
    fn failed(self) -> impl FnOnce(io::Error) -> (Self, io::Error) {
        move |error| (self, error)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StopFenceState {
    Unbound,
    Needed,
    Pending,
    Confirmed,
    Failed,
}

struct HostShared {
    instance: HostInstance,
    lifetime: Mutex<HostLifetime>,
    adoption: Mutex<Option<Arc<AdoptionRequest>>>,
    invitation: Mutex<Option<InvitationRequest>>,
    invitation_busy: Arc<AtomicBool>,
    forget: Mutex<Option<crate::ForgetRequest>>,
    /// A pending reset of the daily pairing starts, for the host loop to answer.
    starts_reset: Mutex<Option<crate::StartsResetRequest>>,
    /// A held request to show the permission setup window, for the host loop to answer.
    permission_setup: Mutex<Option<crate::PermissionSetupRequest>>,
    /// The host loop answers permission setup requests (a macOS host); any other host refuses
    /// them before one is held.
    serves_permission_setup: AtomicBool,
    /// Why the pairing code the host opened last takes no more starts, as its loop last said.
    pairing_limit: Mutex<Option<crate::PairingLimit>>,
    guest_links: Mutex<Option<GuestLinkSink>>,
    restart: Mutex<Option<RestartState>>,
    command_nonce: Option<String>,
    resume_ticket: Option<RestartTicket>,
    resume_committed: AtomicBool,
    restart_attempted: bool,
    restart_preparing: AtomicBool,
    restart_preparation_failed: AtomicBool,
    directory: PathBuf,
    /// Names the host's GUI session as the kernel reports it now; see
    /// [`crate::GuiSessionSource`].
    lifecycle_session: Mutex<Option<crate::GuiSessionSource>>,
    stop_fence: Mutex<StopFenceState>,
    stop_worker: Mutex<Option<thread::JoinHandle<()>>>,
    closing: AtomicBool,
    snapshot: Mutex<HostSnapshot>,
    finished: Mutex<Option<bool>>,
    changed: Condvar,
    _lock: File,
    path: PathBuf,
}
impl HostShared {
    fn request_stop(self: &Arc<Self>) {
        {
            let mut lifetime = self.lifetime.lock().unwrap();
            *lifetime = HostLifetime::Stopping {};
            self.restart.lock().unwrap().take();
        }
        let mut fence = self.stop_fence.lock().unwrap();
        if *fence != StopFenceState::Needed {
            return;
        }
        let Some(session_source) = *self.lifecycle_session.lock().unwrap() else {
            *fence = StopFenceState::Failed;
            return;
        };
        *fence = StopFenceState::Pending;
        let shared = Arc::clone(self);
        match thread::Builder::new()
            .name("rdx-stop-fence".into())
            .spawn(move || {
                let result = (|| {
                    let deadline = Instant::now() + Duration::from_secs(75);
                    let guard = loop {
                        if *shared.stop_fence.lock().unwrap() == StopFenceState::Confirmed {
                            return Ok(());
                        }
                        // The wait can outlast a wall-clock step, so the key is read for each
                        // attempt and again once the lock is held: the record names the
                        // session as the next controller will.
                        let session = session_source()?;
                        match LifecycleGuard::acquire_in(
                            shared.directory.clone(),
                            session,
                            Instant::now() + Duration::from_millis(50),
                        ) {
                            Ok(guard) if session_source()? == session => break guard,
                            Ok(_)
                                if Instant::now() < deadline
                                    && !shared.closing.load(Ordering::Acquire) => {}
                            Ok(_) => return Err(invalid("GUI session key did not settle")),
                            Err(error)
                                if error.kind() == io::ErrorKind::TimedOut
                                    && Instant::now() < deadline
                                    && !shared.closing.load(Ordering::Acquire) => {}
                            Err(error) => return Err(error),
                        }
                    };
                    if *shared.stop_fence.lock().unwrap() == StopFenceState::Confirmed {
                        return Ok(());
                    }
                    guard.write(if guard.pending_unregistration()? {
                        SessionIntent::UnregisterPending
                    } else {
                        SessionIntent::Stopped
                    })
                })();
                let mut fence = shared.stop_fence.lock().unwrap();
                if *fence != StopFenceState::Confirmed {
                    *fence = if result.is_ok() {
                        StopFenceState::Confirmed
                    } else {
                        StopFenceState::Failed
                    };
                }
                shared.changed.notify_all();
            }) {
            Ok(worker) => *self.stop_worker.lock().unwrap() = Some(worker),
            Err(_) => *fence = StopFenceState::Failed,
        }
    }

    fn request_stop_fenced(self: &Arc<Self>, fence: &crate::LifecycleStopFence) -> io::Result<()> {
        let mismatch = || invalid("stop fence GUI session mismatch");
        let Some(session) = *self.lifecycle_session.lock().unwrap() else {
            return Err(mismatch());
        };
        if !crate::startup::stop_fence_names_in(&self.directory, fence, session()?)? {
            return Err(mismatch());
        }
        *self.stop_fence.lock().unwrap() = StopFenceState::Confirmed;
        self.request_stop();
        Ok(())
    }

    fn end_terminal(self: &Arc<Self>) -> HostLifetime {
        let lifetime = self.lifetime.lock().unwrap();
        if matches!(*lifetime, HostLifetime::Terminal { .. }) {
            drop(lifetime);
            self.request_stop();
            return HostLifetime::Stopping {};
        }
        *lifetime
    }

    fn adopt_native(&self) -> NativeAdoption {
        let mut lifetime = self.lifetime.lock().unwrap();
        if self.restart.lock().unwrap().is_some() {
            return NativeAdoption::Stopping;
        }
        match *lifetime {
            HostLifetime::Terminal {
                transfer_ready: true,
            } => {
                *lifetime = HostLifetime::Native {};
                NativeAdoption::Adopted
            }
            HostLifetime::Terminal {
                transfer_ready: false,
            } => NativeAdoption::LegacyOwner,
            HostLifetime::Native {} => NativeAdoption::AlreadyNative,
            HostLifetime::Stopping {} => NativeAdoption::Stopping,
        }
    }
}
impl Drop for HostShared {
    fn drop(&mut self) {
        let _ = remove_owned_socket(&self.path);
    }
}

type GuestLinkSink = Arc<dyn Fn(crate::guest::GuestLinkRequest) + Send + Sync>;

struct SocketGuard(Option<PathBuf>);

impl SocketGuard {
    fn path(&self) -> &Path {
        self.0.as_deref().expect("socket path still owned")
    }

    fn take(&mut self) -> PathBuf {
        self.0.take().expect("socket path still owned")
    }
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = remove_owned_socket(path);
        }
    }
}

struct OwnerGuard {
    shared: Arc<HostShared>,
    workers: Arc<Mutex<Vec<thread::JoinHandle<()>>>>,
}

impl Drop for OwnerGuard {
    fn drop(&mut self) {
        if *self.shared.finished.lock().unwrap() != Some(true) {
            self.shared.request_stop();
        }
        self.shared.closing.store(true, Ordering::Release);
        let mut finished = self.shared.finished.lock().unwrap();
        if finished.is_none() {
            *finished = Some(false);
        }
        drop(finished);
        self.shared.changed.notify_all();
        join_workers(&self.shared, &self.workers);
    }
}

fn join_workers(shared: &HostShared, workers: &Mutex<Vec<thread::JoinHandle<()>>>) {
    let current = thread::current().id();
    loop {
        let drained: Vec<_> = {
            let mut guard = workers.lock().unwrap();
            let mut joinable = Vec::new();
            let mut index = 0;
            while index < guard.len() {
                if guard[index].thread().id() == current {
                    index += 1;
                } else {
                    joinable.push(guard.swap_remove(index));
                }
            }
            joinable
        };
        let stop_worker = {
            let mut guard = shared.stop_worker.lock().unwrap();
            if guard
                .as_ref()
                .is_some_and(|worker| worker.thread().id() != current)
            {
                guard.take()
            } else {
                None
            }
        };
        if drained.is_empty() && stop_worker.is_none() {
            break;
        }
        for worker in drained {
            let _ = worker.join();
        }
        if let Some(worker) = stop_worker {
            let _ = worker.join();
        }
    }
}

#[derive(Clone)]
pub struct HostControl(
    Arc<HostShared>,
    Arc<Mutex<Vec<thread::JoinHandle<()>>>>,
    #[allow(dead_code)] Option<Arc<OwnerGuard>>,
);

pub struct InvitationRequest {
    pub mode: crate::invitation::Mode,
    pub initial_allowed: bool,
    pub nonce: String,
    pub instance: HostInstance,
    stream: UnixStream,
    busy: Arc<AtomicBool>,
}
impl Drop for InvitationRequest {
    fn drop(&mut self) {
        self.busy.store(false, Ordering::Release);
    }
}
impl InvitationRequest {
    pub fn unchanged(mut self) -> io::Result<()> {
        crate::invitation::unchanged(&mut self.stream, self.instance.clone(), self.nonce.clone())
    }

    pub fn deliver(mut self, invitation: crate::invitation::Invitation) -> io::Result<()> {
        crate::invitation::write(&mut self.stream, invitation)?;
        match read_socket(&mut self.stream, Duration::from_secs(5))? {
            Message::InvitationDelivered { instance, nonce }
                if instance == self.instance && nonce == self.nonce =>
            {
                Ok(())
            }
            _ => Err(invalid("private invitation acknowledgement mismatch")),
        }
    }
}

impl HostControl {
    pub fn take_invitation_request(&self) -> Option<InvitationRequest> {
        self.0.invitation.lock().unwrap().take()
    }

    /// A pending `rdx devices forget` request for the host loop to answer.
    pub fn take_forget_request(&self) -> Option<crate::ForgetRequest> {
        self.0.forget.lock().unwrap().take()
    }

    /// As [`Self::take_forget_request`], for a host loop that cannot answer every request at
    /// once: one that `is_due` says is not to be answered yet stays pending, and another
    /// command's request is refused meanwhile, as it is while this one is being answered.
    pub fn take_forget_request_if(
        &self,
        is_due: impl FnOnce(&crate::ForgetRequest) -> bool,
    ) -> Option<crate::ForgetRequest> {
        let mut pending = self.0.forget.lock().unwrap();
        pending.take_if(|request| is_due(request))
    }

    /// A pending reset of the daily pairing starts, taken as a forget request is
    /// ([`Self::take_forget_request_if`]).
    pub fn take_starts_reset_if(
        &self,
        is_due: impl FnOnce(&crate::StartsResetRequest) -> bool,
    ) -> Option<crate::StartsResetRequest> {
        let mut pending = self.0.starts_reset.lock().unwrap();
        pending.take_if(|request| is_due(request))
    }

    /// Says that this host's loop answers requests to show its permission setup window
    /// ([`Self::take_permission_setup`]). A host that never calls this refuses each one.
    pub fn serve_permission_setup(&self) {
        self.0
            .serves_permission_setup
            .store(true, Ordering::Release);
    }

    /// A held request to show the permission setup window, for the host loop to answer once
    /// it showed the window, or found nothing to set up.
    pub fn take_permission_setup(&self) -> Option<crate::PermissionSetupRequest> {
        self.0.permission_setup.lock().unwrap().take()
    }

    /// Why the pairing code the host opened last takes no more starts, for the commands that
    /// ask before they would open the next one by themselves. The host loop says it each pass.
    pub fn set_pairing_limit(&self, limit: Option<crate::PairingLimit>) {
        *self.0.pairing_limit.lock().unwrap() = limit;
    }

    pub fn instance(&self) -> &HostInstance {
        &self.0.instance
    }

    pub fn start(
        bootstrap: &Path,
        request_nonce: &str,
        session: crate::GuiSessionSource,
    ) -> io::Result<Self> {
        if !valid_nonce(request_nonce) || bootstrap.parent() != Some(runtime_dir()?.as_path()) {
            return Err(invalid("invalid host bootstrap"));
        }
        Self::start_in(
            Some((bootstrap, request_nonce)),
            &runtime_dir()?,
            false,
            Some(session),
        )
    }

    #[cfg(target_os = "linux")]
    pub fn start_foreground(bootstrap: &Path, request_nonce: &str) -> io::Result<Self> {
        if !valid_nonce(request_nonce) || bootstrap.parent() != Some(runtime_dir()?.as_path()) {
            return Err(invalid("invalid host bootstrap"));
        }
        Self::start_in(
            Some((bootstrap, request_nonce)),
            &runtime_dir()?,
            false,
            None,
        )
    }

    pub fn start_native(session: crate::GuiSessionSource) -> io::Result<Self> {
        Self::start_in(None, &runtime_dir()?, false, Some(session))
    }

    #[cfg(target_os = "linux")]
    pub fn start_linux_managed() -> io::Result<Self> {
        Self::start_in(None, &runtime_dir()?, false, None)
    }

    pub fn start_resume(
        bootstrap: &Path,
        request_nonce: &str,
        session: crate::GuiSessionSource,
    ) -> io::Result<Self> {
        if !valid_nonce(request_nonce) || bootstrap.parent() != Some(runtime_dir()?.as_path()) {
            return Err(invalid("invalid resume bootstrap"));
        }
        Self::start_in(
            Some((bootstrap, request_nonce)),
            &runtime_dir()?,
            true,
            Some(session),
        )
    }

    pub fn start_native_resumed(session: crate::GuiSessionSource) -> io::Result<Self> {
        Self::start_in(None, &runtime_dir()?, true, Some(session))
    }

    fn start_in(
        bootstrap: Option<(&Path, &str)>,
        directory: &Path,
        resumed: bool,
        session: Option<crate::GuiSessionSource>,
    ) -> io::Result<Self> {
        let mut lease = match bootstrap {
            Some((path, _)) => {
                let stream = UnixStream::connect(path)?;
                same_user(&stream)?;
                socket_timeout(&stream, Duration::from_secs(5))?;
                Some(stream)
            }
            None => None,
        };
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(directory.join("host.lock"))?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            if let Some(lease) = &mut lease {
                let _ = write(
                    lease,
                    Message::Error {
                        code: "host_already_running".into(),
                    },
                );
            }
            return Err(invalid("host already running"));
        }
        let path = directory.join("host.sock");
        remove_owned_socket(&path)?;
        let listener = UnixListener::bind(&path)?;
        let mut socket_guard = SocketGuard(Some(path));
        fs::set_permissions(socket_guard.path(), fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let instance = HostInstance::try_from(nonce()?)?;
        let mut command_nonce = None;
        let mut resume_ticket = None;
        if let (Some(lease), Some((_, request_nonce))) = (&mut lease, bootstrap) {
            write(
                lease,
                Message::HostHello {
                    nonce: request_nonce.into(),
                    instance: instance.to_string(),
                },
            )?;
            match read_socket(lease, Duration::from_secs(5))? {
                // A lease that says it keeps the host in the background is a Windows one:
                // a host here keeps its own lifetime and refuses it.
                Message::Lease {
                    nonce,
                    instance: selected,
                    command_nonce: command,
                    background: false,
                } if !resumed
                    && nonce == request_nonce
                    && selected == instance.as_str()
                    && valid_nonce(&command) =>
                {
                    command_nonce = Some(command);
                }
                Message::ResumeLease {
                    nonce,
                    instance: selected,
                    ticket,
                } if resumed && nonce == request_nonce && selected == instance.as_str() => {
                    ticket.validate()?;
                    let ResumeAuthority::Foreground {
                        command_nonce: command,
                    } = &ticket.authority
                    else {
                        return Err(invalid("native reservation cannot become foreground"));
                    };
                    write(
                        lease,
                        Message::ResumeReady {
                            nonce: request_nonce.into(),
                            ticket: ticket.clone(),
                        },
                    )?;
                    match read_socket(lease, Duration::from_secs(5))? {
                        Message::ResumeReady {
                            nonce,
                            ticket: actual,
                        } if nonce == request_nonce && actual == ticket => (),
                        _ => {
                            return Err(invalid("foreground resume owner acknowledgement missing"))
                        }
                    }
                    command_nonce = Some(command.clone());
                    resume_ticket = Some(ticket);
                }
                _ => return Err(invalid("foreground lease rejected")),
            }
        }
        let shared = Arc::new(HostShared {
            instance,
            lifetime: Mutex::new(if lease.is_some() {
                HostLifetime::Terminal {
                    transfer_ready: false,
                }
            } else {
                HostLifetime::Native {}
            }),
            adoption: Mutex::new(None),
            invitation: Mutex::new(None),
            invitation_busy: Arc::new(AtomicBool::new(false)),
            forget: Mutex::new(None),
            starts_reset: Mutex::new(None),
            permission_setup: Mutex::new(None),
            serves_permission_setup: AtomicBool::new(false),
            pairing_limit: Mutex::new(None),
            guest_links: Mutex::new(None),
            restart: Mutex::new(None),
            command_nonce,
            resume_ticket,
            resume_committed: AtomicBool::new(!resumed || bootstrap.is_none()),
            restart_attempted: resumed,
            restart_preparing: AtomicBool::new(false),
            restart_preparation_failed: AtomicBool::new(false),
            directory: directory.to_owned(),
            lifecycle_session: Mutex::new(session),
            stop_fence: Mutex::new(if session.is_some() {
                StopFenceState::Needed
            } else {
                StopFenceState::Unbound
            }),
            stop_worker: Mutex::new(None),
            closing: AtomicBool::new(false),
            snapshot: Mutex::new(HostSnapshot::default()),
            finished: Mutex::new(None),
            changed: Condvar::new(),
            _lock: lock,
            path: socket_guard.take(),
        });
        let mut workers = Vec::new();
        if let Some(mut lease) = lease {
            let owner = shared.clone();
            workers.push(
                thread::Builder::new()
                    .name("rdx-terminal-lease".into())
                    .spawn(move || {
                        if lease_loop(&owner, &mut lease).is_err() {
                            owner.end_terminal();
                        }
                    })?,
            );
        }
        let control = shared.clone();
        let control_worker = thread::Builder::new()
            .name("rdx-host-control".into())
            .spawn(move || {
                let mut workers = Vec::new();
                let clients = Arc::new(AtomicUsize::new(0));
                while !control.closing.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            if clients.load(Ordering::Acquire) >= 4 || same_user(&stream).is_err() {
                                continue;
                            }
                            if socket_timeout(&stream, Duration::from_secs(5)).is_err() {
                                continue;
                            }
                            clients.fetch_add(1, Ordering::AcqRel);
                            let owned = control.clone();
                            let clients = clients.clone();
                            workers.push(thread::spawn(move || {
                                let _ = control_request(&owned, &mut stream);
                                clients.fetch_sub(1, Ordering::AcqRel);
                            }));
                            let mut index = 0;
                            while index < workers.len() {
                                if workers[index].is_finished() {
                                    let _ = workers.swap_remove(index).join();
                                } else {
                                    index += 1;
                                }
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(20))
                        }
                        Err(_) => {
                            control.request_stop();
                            break;
                        }
                    }
                }
                for worker in workers {
                    let _ = worker.join();
                }
            });
        let control_worker = match control_worker {
            Ok(worker) => worker,
            Err(error) => {
                shared.request_stop();
                shared.closing.store(true, Ordering::Release);
                *shared.finished.lock().unwrap() = Some(false);
                shared.changed.notify_all();
                for worker in workers {
                    let _ = worker.join();
                }
                return Err(error);
            }
        };
        workers.push(control_worker);
        let workers = Arc::new(Mutex::new(workers));
        let owner = Arc::new(OwnerGuard {
            shared: Arc::clone(&shared),
            workers: Arc::clone(&workers),
        });
        Ok(Self(shared, workers, Some(owner)))
    }
    pub fn native_lifetime(&self) -> bool {
        *self.0.lifetime.lock().unwrap() == (HostLifetime::Native {})
    }

    pub fn request_stop(&self) {
        self.0.request_stop();
    }

    /// Hands every guest-link request this host's control socket reads to `deliver`, which
    /// must not block: the request carries its connection, and the part of the host that
    /// serves guest links answers it. A host that never calls this refuses each one as not
    /// served.
    pub fn serve_guest_links(
        &self,
        deliver: impl Fn(crate::guest::GuestLinkRequest) + Send + Sync + 'static,
    ) {
        *self.0.guest_links.lock().unwrap() = Some(Arc::new(deliver));
    }

    pub fn start_restart_worker<F>(&self, work: F) -> io::Result<()>
    where
        F: FnOnce(HostControl) -> io::Result<()> + Send + 'static,
    {
        if self.0.restart_attempted
            || self.0.restart_preparation_failed.load(Ordering::Acquire)
            || self.0.restart_preparing.swap(true, Ordering::AcqRel)
        {
            return Err(invalid("permission restart already attempted"));
        }
        // Worker handle without owner drop guard so dropping the last owner stops the host and
        // joins this worker instead of skipping cleanup or causing a self-join panic.
        let control = Self(Arc::clone(&self.0), Arc::clone(&self.1), None);
        match thread::Builder::new()
            .name("rdx-permission-restart".into())
            .spawn(move || {
                if work(control.clone()).is_err() {
                    control.abort_restart_preparation();
                    control
                        .0
                        .restart_preparation_failed
                        .store(true, Ordering::Release);
                }
                control.0.restart_preparing.store(false, Ordering::Release);
            }) {
            Ok(worker) => {
                let mut guard = self.1.lock().unwrap();
                if self.0.closing.load(Ordering::Acquire) {
                    drop(guard);
                    let _ = worker.join();
                } else {
                    guard.push(worker);
                }
                Ok(())
            }
            Err(error) => {
                self.0.restart_preparing.store(false, Ordering::Release);
                self.0
                    .restart_preparation_failed
                    .store(true, Ordering::Release);
                Err(error)
            }
        }
    }
    pub fn restart_preparing(&self) -> bool {
        self.0.restart_preparing.load(Ordering::Acquire)
            || matches!(
                *self.0.restart.lock().unwrap(),
                Some(RestartState::Prepared(_))
            )
    }
    pub fn restart_preparation_failed(&self) -> bool {
        self.0.restart_preparation_failed.load(Ordering::Acquire)
    }
    pub fn abort_restart_preparation(&self) {
        self.0.request_stop();
    }

    #[cfg(test)]
    fn bind_lifecycle(&self, session: crate::GuiSessionSource) {
        *self.0.lifecycle_session.lock().unwrap() = Some(session);
        *self.0.stop_fence.lock().unwrap() = StopFenceState::Needed;
    }
    pub fn request_stop_fenced(&self, fence: &crate::LifecycleStopFence) -> io::Result<()> {
        self.0.request_stop_fenced(fence)
    }

    pub fn command_nonce(&self) -> Option<String> {
        self.0.command_nonce.clone()
    }
    pub fn confirm_resume(&self) {
        self.0.resume_committed.store(true, Ordering::Release);
    }
    pub fn resume_ticket(&self) -> Option<RestartTicket> {
        self.0.resume_ticket.clone()
    }
    pub fn restart_attempted(&self) -> bool {
        self.0.restart_attempted
    }
    pub fn restarting(&self) -> bool {
        matches!(
            *self.0.restart.lock().unwrap(),
            Some(RestartState::Draining { .. })
        )
    }
    pub fn restart_ticket(&self) -> Option<RestartTicket> {
        self.0
            .restart
            .lock()
            .unwrap()
            .as_ref()
            .map(|state| state.ticket().clone())
    }
    pub fn cancel_restart(&self) {
        self.0.request_stop();
    }

    /// Reserves a restart under `guard` when nothing forbids it: no stop, no interrupted
    /// startup removal and, for a native host, a detached run or sign-in registration.
    /// `registered` is called last, only for a native host that is not detached, and
    /// with no host lock held: on macOS it waits for the main thread, which takes them.
    pub fn prepare_restart_checked(
        &self,
        guard: &LifecycleGuard,
        registered: impl FnOnce() -> io::Result<bool>,
    ) -> Result<RestartTicket, (RestartCheck, io::Error)> {
        let refused = || invalid("startup registration does not allow this restart");
        if self.stopping() {
            return Err((
                RestartCheck::Stopping,
                invalid("host stopped before restart preparation"),
            ));
        }
        if guard
            .pending_unregistration()
            .map_err(RestartCheck::Unregistration.failed())?
        {
            return Err((RestartCheck::Unregistration, refused()));
        }
        if self.native_lifetime()
            && !guard
                .detached_run()
                .map_err(RestartCheck::Registration.failed())?
            && !registered().map_err(RestartCheck::Registration.failed())?
        {
            return Err((RestartCheck::Registration, refused()));
        }
        self.prepare_restart(guard)
            .map_err(RestartCheck::Reserve.failed())
    }

    fn prepare_restart(&self, guard: &LifecycleGuard) -> io::Result<RestartTicket> {
        let lifetime = self.0.lifetime.lock().unwrap();
        let mut restart = self.0.restart.lock().unwrap();
        if self.0.restart_attempted || restart.is_some() {
            return Err(invalid("permission restart already attempted"));
        }
        let authority = match *lifetime {
            HostLifetime::Native {} => ResumeAuthority::Native {},
            HostLifetime::Terminal { .. } => ResumeAuthority::Foreground {
                command_nonce: self
                    .0
                    .command_nonce
                    .clone()
                    .ok_or_else(|| invalid("foreground restart owner unavailable"))?,
            },
            HostLifetime::Stopping {} => return Err(invalid("host is stopping")),
        };
        let ticket = guard.reserve_restart(self.0.instance.clone(), *lifetime, authority)?;
        *restart = Some(RestartState::Prepared(ticket.clone()));
        Ok(ticket)
    }

    pub fn arm_native_restart(&self, ticket: &RestartTicket, stream: UnixStream) -> io::Result<()> {
        let lifetime = self.0.lifetime.lock().unwrap();
        let mut restart = self.0.restart.lock().unwrap();
        if *lifetime != (HostLifetime::Native {})
            || !matches!(&*restart, Some(RestartState::Prepared(actual)) if actual == ticket)
        {
            return Err(invalid("native restart reservation changed"));
        }
        *restart = Some(RestartState::Draining {
            ticket: ticket.clone(),
            native_peer: Some(stream),
        });
        Ok(())
    }

    pub fn has_pending_native_adoption(&self) -> bool {
        self.0.adoption.lock().unwrap().is_some()
    }

    /// `native_allowed`: sign-in startup is registered, or `host --detach` allows
    /// native hosting in this GUI session.
    pub fn process_native_adoption(&self, native_allowed: bool) {
        let Some(request) = self.0.adoption.lock().unwrap().take() else {
            return;
        };
        let mut state = request.state.lock().unwrap();
        if let AdoptionState::Pending { deadline, peer } = &*state {
            let mut descriptor = libc::pollfd {
                fd: peer.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let status = unsafe { libc::poll(&mut descriptor, 1, 0) };
            let outcome = if Instant::now() >= *deadline
                || status < 0
                || descriptor.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
            {
                NativeAdoption::Expired
            } else if native_allowed {
                self.0.adopt_native()
            } else {
                NativeAdoption::Denied
            };
            *state = AdoptionState::Completed(outcome);
            request.changed.notify_all();
        }
    }

    pub fn update(&self, snapshot: HostSnapshot) {
        *self.0.snapshot.lock().unwrap() = snapshot;
    }
    pub fn stop_fence_failed(&self) -> bool {
        *self.0.stop_fence.lock().unwrap() == StopFenceState::Failed
    }
    pub fn stopping(&self) -> bool {
        *self.0.lifetime.lock().unwrap() == (HostLifetime::Stopping {}) || self.restarting()
    }
    pub fn finish(&self, cleanup_confirmed: bool) -> bool {
        if !cleanup_confirmed || !self.restarting() {
            self.0.request_stop();
        }
        if cleanup_confirmed && !self.restarting() {
            let fence = *self.0.stop_fence.lock().unwrap();
            match fence {
                StopFenceState::Needed | StopFenceState::Pending => return false,
                StopFenceState::Failed => {
                    *self.0.finished.lock().unwrap() = Some(false);
                    self.0.changed.notify_all();
                    return false;
                }
                StopFenceState::Unbound | StopFenceState::Confirmed => (),
            }
        }
        *self.0.finished.lock().unwrap() = Some(cleanup_confirmed);
        if cleanup_confirmed {
            if let Some(RestartState::Draining {
                ticket,
                native_peer: Some(peer),
            }) = self.0.restart.lock().unwrap().as_mut()
            {
                let _ = write(
                    peer,
                    Message::RestartDrained {
                        ticket: ticket.clone(),
                        cleanup_confirmed: true,
                    },
                );
            }
        }
        self.0.changed.notify_all();
        if cleanup_confirmed {
            self.0.closing.store(true, Ordering::Release);
            join_workers(&self.0, &self.1);
        }
        cleanup_confirmed
    }

    /// The host is about to exit with only its capture cleanup unconfirmed, without joining
    /// or freeing capture: the process exit ends the capture stream's client side. An armed
    /// native restart learns this through `RestartDrained` with `cleanup_confirmed: false`,
    /// and its coordinator starts the replacement only once this process has exited.
    /// Otherwise pending stop requests are answered with cleanup pending, and a stop fence
    /// in flight gets a bounded chance to record the stop. Returns whether it drained.
    pub fn capture_exit(&self) -> bool {
        let drained = match self.0.restart.lock().unwrap().as_mut() {
            Some(RestartState::Draining {
                ticket,
                native_peer: Some(peer),
            }) if ticket.authority == (ResumeAuthority::Native {}) => write(
                peer,
                Message::RestartDrained {
                    ticket: ticket.clone(),
                    cleanup_confirmed: false,
                },
            )
            .is_ok(),
            _ => false,
        };
        self.0.finished.lock().unwrap().get_or_insert(false);
        self.0.changed.notify_all();
        if drained {
            return true;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while *self.0.stop_fence.lock().unwrap() == StopFenceState::Pending
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(20));
        }
        self.0.closing.store(true, Ordering::Release);
        join_workers(&self.0, &self.1);
        false
    }
}

fn state(shared: &HostShared, stream: &mut UnixStream) -> io::Result<()> {
    write(
        stream,
        Message::HostState {
            instance: shared.instance.to_string(),
            snapshot: shared.snapshot.lock().unwrap().clone(),
        },
    )
}

fn stopped(shared: &HostShared, stream: &mut UnixStream) -> io::Result<()> {
    let finished = shared.finished.lock().unwrap();
    let (finished, _) = shared
        .changed
        .wait_timeout_while(finished, Duration::from_secs(45), |state| state.is_none())
        .unwrap();
    if *finished == Some(true) {
        if let Some(RestartState::Draining { ticket, .. }) = shared.restart.lock().unwrap().as_ref()
        {
            return write(
                stream,
                Message::RestartDrained {
                    ticket: ticket.clone(),
                    cleanup_confirmed: true,
                },
            );
        }
    }
    write(
        stream,
        if *finished == Some(true) {
            Message::Stopped {
                instance: shared.instance.to_string(),
                cleanup_confirmed: true,
                snapshot: shared.snapshot.lock().unwrap().clone(),
            }
        } else {
            Message::CleanupPending {
                instance: shared.instance.to_string(),
            }
        },
    )
}

fn transferred(shared: &HostShared, stream: &mut UnixStream) -> io::Result<()> {
    write(
        stream,
        Message::HostTransferred {
            instance: shared.instance.clone(),
        },
    )
}

fn lease_loop(shared: &Arc<HostShared>, stream: &mut UnixStream) -> io::Result<()> {
    if let Some(ticket) = &shared.resume_ticket {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !shared.resume_committed.load(Ordering::Acquire) {
            if *shared.lifetime.lock().unwrap() == (HostLifetime::Stopping {})
                || Instant::now() >= deadline
            {
                return Err(invalid("foreground resume was not committed"));
            }
            thread::sleep(Duration::from_millis(10));
        }
        write(
            stream,
            Message::ResumeCommitted {
                instance: shared.instance.clone(),
                ticket: ticket.clone(),
            },
        )?;
    }
    state(shared, stream)?;
    loop {
        match read_socket(stream, Duration::from_secs(5))? {
            Message::EnableNativeTransfer { instance } if instance == shared.instance => {
                let mut lifetime = shared.lifetime.lock().unwrap();
                match *lifetime {
                    HostLifetime::Terminal { .. } => {
                        write(stream, Message::LeaseTransferReady { instance })?;
                        *lifetime = HostLifetime::Terminal {
                            transfer_ready: true,
                        };
                    }
                    HostLifetime::Native {} => return transferred(shared, stream),
                    HostLifetime::Stopping {} => {
                        drop(lifetime);
                        return stopped(shared, stream);
                    }
                }
            }
            Message::Renew { instance } if instance == shared.instance.as_str() => {
                if shared.finished.lock().unwrap().is_some() {
                    return stopped(shared, stream);
                }
                let lifetime = *shared.lifetime.lock().unwrap();
                match lifetime {
                    HostLifetime::Terminal { .. } => {
                        let ticket = match shared.restart.lock().unwrap().as_ref() {
                            Some(RestartState::Prepared(ticket)) => Some(ticket.clone()),
                            _ => None,
                        };
                        if let Some(ticket) = ticket {
                            write(stream, Message::RestartPrepared { ticket })?;
                        } else {
                            state(shared, stream)?;
                        }
                    }
                    HostLifetime::Native {} => return transferred(shared, stream),
                    HostLifetime::Stopping {} => return stopped(shared, stream),
                }
            }
            Message::RestartAccepted { ticket } => {
                let lifetime = shared.lifetime.lock().unwrap();
                let mut restart = shared.restart.lock().unwrap();
                if !matches!(*lifetime, HostLifetime::Terminal { .. })
                    || !matches!(&*restart, Some(RestartState::Prepared(actual)) if actual == &ticket)
                {
                    return Err(invalid("restart acknowledgement mismatch"));
                }
                *restart = Some(RestartState::Draining {
                    ticket,
                    native_peer: None,
                });
                drop(restart);
                drop(lifetime);
                state(shared, stream)?;
            }
            Message::Stop { instance } if instance == shared.instance.as_str() => {
                return if shared.end_terminal() == (HostLifetime::Native {}) {
                    transferred(shared, stream)
                } else {
                    stopped(shared, stream)
                };
            }
            _ => return Err(invalid("invalid foreground lease message")),
        }
    }
}

fn control_request(shared: &Arc<HostShared>, stream: &mut UnixStream) -> io::Result<()> {
    match read_socket(stream, Duration::from_secs(5))? {
        Message::OpenInvitation {
            instance,
            nonce,
            owner_nonce,
            mode,
        } if instance == shared.instance && valid_nonce(&nonce) => {
            let authorized = match *shared.lifetime.lock().unwrap() {
                HostLifetime::Terminal { .. } => owner_nonce
                    .as_ref()
                    .is_some_and(|nonce| Some(nonce) == shared.command_nonce.as_ref()),
                HostLifetime::Native {} => {
                    owner_nonce.is_none() || owner_nonce == shared.command_nonce
                }
                HostLifetime::Stopping {} => false,
            };
            if !authorized
                || shared.closing.load(Ordering::Acquire)
                || shared.restart_preparing.load(Ordering::Acquire)
                || matches!(*shared.lifetime.lock().unwrap(), HostLifetime::Stopping {})
                || shared.invitation_busy.swap(true, Ordering::AcqRel)
            {
                return Err(invalid("invitation unavailable"));
            }
            let request = InvitationRequest {
                mode,
                initial_allowed: owner_nonce.is_some() || shared.command_nonce.is_none(),
                nonce,
                instance,
                stream: match stream.try_clone() {
                    Ok(stream) => stream,
                    Err(error) => {
                        shared.invitation_busy.store(false, Ordering::Release);
                        return Err(error);
                    }
                },
                busy: Arc::clone(&shared.invitation_busy),
            };
            *shared.invitation.lock().unwrap() = Some(request);
            Ok(())
        }
        Message::Inspect {} => state(shared, stream),
        Message::InspectCapabilities {} => write(
            stream,
            Message::HostCapabilities {
                instance: shared.instance.clone(),
                native_lifetime_transfer: cfg!(target_os = "macos"),
                permission_restart: cfg!(target_os = "macos"),
                lease_transfer: false,
            },
        ),
        Message::InspectLifetime {} => write(
            stream,
            Message::HostLifetime {
                instance: shared.instance.clone(),
                lifetime: *shared.lifetime.lock().unwrap(),
            },
        ),
        Message::AdoptNative { instance } if instance == shared.instance => {
            let deadline = Instant::now() + Duration::from_secs(3);
            let request = Arc::new(AdoptionRequest {
                state: Mutex::new(AdoptionState::Pending {
                    deadline,
                    peer: stream.try_clone()?,
                }),
                changed: Condvar::new(),
            });
            {
                let mut pending = shared.adoption.lock().unwrap();
                if pending.is_some() {
                    return Err(invalid("another adoption request is pending"));
                }
                *pending = Some(request.clone());
            }
            let state = request.state.lock().unwrap();
            let (mut state, _) = request
                .changed
                .wait_timeout_while(state, Duration::from_secs(3), |state| {
                    matches!(state, AdoptionState::Pending { .. })
                })
                .unwrap();
            let outcome = match *state {
                AdoptionState::Completed(outcome) => outcome,
                _ => {
                    *state = AdoptionState::Cancelled;
                    NativeAdoption::Expired
                }
            };
            drop(state);
            {
                let mut pending = shared.adoption.lock().unwrap();
                if pending
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &request))
                {
                    *pending = None;
                }
            }
            write(stream, Message::NativeAdoption { instance, outcome })
        }
        Message::StopFenced { instance, fence } if instance == shared.instance.as_str() => {
            shared.request_stop_fenced(&fence)?;
            stopped(shared, stream)
        }
        Message::Stop { instance } if instance == shared.instance.as_str() => {
            shared.request_stop();
            stopped(shared, stream)
        }
        Message::ForgetPairing {
            peer_key,
            generation,
        } => {
            let mut pending = shared.forget.lock().unwrap();
            if pending.is_some()
                || shared.closing.load(Ordering::Acquire)
                || matches!(*shared.lifetime.lock().unwrap(), HostLifetime::Stopping {})
            {
                return crate::forget::reject(stream, crate::ForgetOutcome::Failed);
            }
            *pending = Some(crate::ForgetRequest::new(
                &peer_key,
                generation,
                stream.try_clone()?,
            )?);
            Ok(())
        }
        Message::InspectPairing { instance } if instance == shared.instance => {
            let limit = *shared.pairing_limit.lock().unwrap();
            write(stream, Message::PairingWindow { instance, limit })
        }
        // Answered with an error, which says which host this is not.
        Message::InspectPairing { .. } => crate::pairing_starts::mismatch(stream),
        Message::ResetPairingStarts {} => {
            let mut pending = shared.starts_reset.lock().unwrap();
            if pending.is_some()
                || shared.closing.load(Ordering::Acquire)
                || matches!(*shared.lifetime.lock().unwrap(), HostLifetime::Stopping {})
            {
                drop(pending);
                return crate::pairing_starts::reject(stream);
            }
            *pending = Some(crate::StartsResetRequest::new(stream.try_clone()?));
            Ok(())
        }
        Message::ShowPermissionSetup {} => {
            let mut pending = shared.permission_setup.lock().unwrap();
            if pending.is_some()
                || !shared.serves_permission_setup.load(Ordering::Acquire)
                || shared.closing.load(Ordering::Acquire)
                || shared.restart_preparing.load(Ordering::Acquire)
                || matches!(*shared.lifetime.lock().unwrap(), HostLifetime::Stopping {})
            {
                drop(pending);
                return crate::permission_setup::reject(stream);
            }
            *pending = Some(crate::PermissionSetupRequest::new(stream.try_clone()?));
            Ok(())
        }
        message @ Message::GuestLinkOpen { .. } => guest_link(shared, message, stream),
        _ => Err(invalid("invalid host control request")),
    }
}

/// A guest-link request goes to the part of the host that serves them, which answers it on
/// the connection. Nothing is called under a lock.
fn guest_link(shared: &HostShared, message: Message, stream: &mut UnixStream) -> io::Result<()> {
    use crate::guest::{GuestLinkRequest, GuestOpenRefusal};
    let request = GuestLinkRequest::of(message, stream.try_clone()?)?;
    let is_stopping = shared.closing.load(Ordering::Acquire)
        || shared.restart_preparing.load(Ordering::Acquire)
        || matches!(*shared.lifetime.lock().unwrap(), HostLifetime::Stopping {});
    if is_stopping {
        return request.refuse(GuestOpenRefusal::Stopping);
    }
    let sink = shared.guest_links.lock().unwrap().clone();
    match sink {
        Some(deliver) => {
            deliver(request);
            Ok(())
        }
        None => request.refuse(GuestOpenRefusal::NotServed),
    }
}

fn remove_owned_socket(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.file_type().is_socket() && metadata.uid() == unsafe { libc::geteuid() } =>
        {
            fs::remove_file(path)
        }
        Ok(_) => Err(invalid("RDX runtime endpoint is not an owned socket")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub(crate) struct DeadlineReader<'a> {
    stream: &'a mut UnixStream,
    deadline: Instant,
}
impl Read for DeadlineReader<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let remaining = self
            .deadline
            .checked_duration_since(Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::TimedOut, "local control deadline exceeded")
            })?;
        if bytes.is_empty() {
            return Ok(0);
        }
        let mut descriptor = libc::pollfd {
            fd: self.stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let milliseconds = remaining
            .as_millis()
            .saturating_add(1)
            .min(i32::MAX as u128) as i32;
        let ready = unsafe { libc::poll(&mut descriptor, 1, milliseconds) };
        if ready < 0 {
            return Err(io::Error::last_os_error());
        }
        if ready == 0 || Instant::now() >= self.deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "local control deadline exceeded",
            ));
        }
        if descriptor.revents & libc::POLLNVAL != 0 {
            return Err(invalid("invalid local control socket"));
        }
        self.stream.read(bytes)
    }
}
impl<'a> DeadlineReader<'a> {
    pub(crate) fn new(stream: &'a mut UnixStream, timeout: Duration) -> Self {
        Self {
            stream,
            deadline: Instant::now() + timeout,
        }
    }
}

pub fn read_socket(stream: &mut UnixStream, timeout: Duration) -> io::Result<Message> {
    read(&mut DeadlineReader::new(stream, timeout))
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod lifetime_tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    struct RunningHost {
        control: Option<HostControl>,
        lease: Option<UnixStream>,
        directory: PathBuf,
    }

    impl RunningHost {
        fn new(terminal: bool) -> Self {
            let directory =
                PathBuf::from("/tmp").join(format!("rdx-lifetime-{}", &nonce().unwrap()[..24]));
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&directory)
                .unwrap();
            let (control, lease) = if terminal {
                let path = directory.join("bootstrap.sock");
                let listener = UnixListener::bind(&path).unwrap();
                listener.set_nonblocking(true).unwrap();
                let token = nonce().unwrap();
                let host_directory = directory.clone();
                let host_token = token.clone();
                let worker = thread::spawn(move || {
                    HostControl::start_in(Some((&path, &host_token)), &host_directory, false, None)
                        .unwrap()
                });
                let deadline = Instant::now() + Duration::from_secs(3);
                let mut lease = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "host bootstrap timed out");
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("{error}"),
                    }
                };
                socket_timeout(&lease, Duration::from_secs(2)).unwrap();
                let instance = match read_socket(&mut lease, Duration::from_secs(2)).unwrap() {
                    Message::HostHello { nonce, instance } => {
                        assert_eq!(nonce, token);
                        instance
                    }
                    message => panic!("unexpected hello {message:?}"),
                };
                write(
                    &mut lease,
                    Message::Lease {
                        nonce: token,
                        instance,
                        command_nonce: "c".repeat(64),
                        background: false,
                    },
                )
                .unwrap();
                let control = worker.join().unwrap();
                assert!(matches!(
                    read_socket(&mut lease, Duration::from_secs(2)).unwrap(),
                    Message::HostState { .. }
                ));
                (control, Some(lease))
            } else {
                (
                    HostControl::start_in(None, &directory, false, None).unwrap(),
                    None,
                )
            };
            Self {
                control: Some(control),
                lease,
                directory,
            }
        }

        fn host(&self) -> &HostControl {
            self.control.as_ref().unwrap()
        }

        fn request(&self, message: Message) -> UnixStream {
            let mut stream = UnixStream::connect(self.directory.join("host.sock")).unwrap();
            socket_timeout(&stream, Duration::from_secs(2)).unwrap();
            write(&mut stream, message).unwrap();
            stream
        }

        fn negotiate(&mut self) {
            let instance = self.host().instance().clone();
            let mut capability = self.request(Message::InspectCapabilities {});
            assert!(
                matches!(read_socket(&mut capability, Duration::from_secs(2)).unwrap(),
                Message::HostCapabilities { instance: actual, native_lifetime_transfer, permission_restart, lease_transfer: false }
                    if actual == instance
                        && native_lifetime_transfer == cfg!(target_os = "macos")
                        && permission_restart == cfg!(target_os = "macos"))
            );
            let lease = self.lease.as_mut().unwrap();
            write(
                lease,
                Message::EnableNativeTransfer {
                    instance: instance.clone(),
                },
            )
            .unwrap();
            assert!(
                matches!(read_socket(lease, Duration::from_secs(2)).unwrap(),
                Message::LeaseTransferReady { instance: actual } if actual == instance)
            );
        }

        fn adopt(&self) -> NativeAdoption {
            let instance = self.host().instance().clone();
            let mut stream = self.request(Message::AdoptNative {
                instance: instance.clone(),
            });
            self.wait_for(|| self.host().0.adoption.lock().unwrap().is_some());
            self.host().process_native_adoption(true);
            match read_socket(&mut stream, Duration::from_secs(2)).unwrap() {
                Message::NativeAdoption {
                    instance: actual,
                    outcome,
                } => {
                    assert_eq!(actual, instance);
                    outcome
                }
                message => panic!("unexpected adoption {message:?}"),
            }
        }

        fn lock_available(&self) -> bool {
            let lock = File::open(self.directory.join("host.lock")).unwrap();
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
        }

        fn wait_for(&self, predicate: impl Fn() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(7);
            while !predicate() {
                assert!(Instant::now() < deadline, "host transition timed out");
                thread::sleep(Duration::from_millis(5));
            }
        }

        /// Ends the host and keeps its folder, as an ended host leaves it.
        fn end(&mut self) {
            self.lease.take();
            if let Some(host) = self.control.take() {
                host.finish(true);
            }
        }

        fn finish_and_check_lock(&mut self) {
            assert!(!self.lock_available());
            self.lease.take();
            self.host().finish(true);
            assert!(
                !self.lock_available(),
                "cleanup must not release a live instance lock"
            );
            self.control.take();
            assert!(self.lock_available());
            assert!(!self.directory.join("host.sock").exists());
        }
    }

    impl Drop for RunningHost {
        fn drop(&mut self) {
            self.lease.take();
            if let Some(host) = self.control.take() {
                host.finish(true);
            }
            fs::remove_dir_all(&self.directory).unwrap();
        }
    }

    /// A host of an earlier build is seen by the lock it holds in its folder while it runs,
    /// and no longer once it has ended, though it leaves its lock file behind.
    #[test]
    fn a_host_is_seen_in_its_folder_while_it_runs_and_not_once_it_ends() {
        let mut host = RunningHost::new(false);
        assert!(host_lock_held_in(&host.directory));
        host.end();
        assert!(host.directory.join("host.lock").exists());
        assert!(!host_lock_held_in(&host.directory));
    }

    /// Nothing is made in a folder without a lock, and a held lock counts only in a real
    /// directory of this account that no other account may enter or write to.
    #[test]
    fn a_held_lock_counts_only_in_a_private_folder_and_a_probe_makes_nothing() {
        let host = RunningHost::new(false);
        let root = host
            .directory
            .parent()
            .unwrap()
            .join(format!("rdx-earlier-{}", &nonce().unwrap()[..24]));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let empty = root.join("empty");
        fs::DirBuilder::new().mode(0o700).create(&empty).unwrap();
        assert!(!host_lock_held_in(&empty));
        assert_eq!(
            fs::read_dir(&empty).unwrap().count(),
            0,
            "the probe made a file"
        );
        let link = root.join("link");
        std::os::unix::fs::symlink(&host.directory, &link).unwrap();
        assert!(!host_lock_held_in(&link), "a link to a host's folder");
        fs::set_permissions(&host.directory, fs::Permissions::from_mode(0o755)).unwrap();
        let widened = host_lock_held_in(&host.directory);
        fs::set_permissions(&host.directory, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!widened, "a folder others may enter");
        assert!(host_lock_held_in(&host.directory));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn private_invitation_requests_bind_terminal_owner_and_preserve_adoption_mode() {
        let mut run = RunningHost::new(true);
        let instance = run.host().instance().clone();
        for wrong in [None, Some("d".repeat(64))] {
            let mut rejected = run.request(Message::OpenInvitation {
                instance: instance.clone(),
                nonce: nonce().unwrap(),
                owner_nonce: wrong,
                mode: crate::invitation::Mode::Initial,
            });
            assert!(crate::invitation::read_socket(&mut rejected, Duration::from_secs(2)).is_err());
            assert!(run.host().take_invitation_request().is_none());
        }
        let request_nonce = nonce().unwrap();
        let mut terminal = run.request(Message::OpenInvitation {
            instance: instance.clone(),
            nonce: request_nonce.clone(),
            owner_nonce: Some("c".repeat(64)),
            mode: crate::invitation::Mode::Initial,
        });
        run.wait_for(|| run.host().0.invitation.lock().unwrap().is_some());
        let request = run.host().take_invitation_request().unwrap();
        assert!(request.initial_allowed);
        request.unchanged().unwrap();
        assert!(
            matches!(crate::invitation::read_socket(&mut terminal, Duration::from_secs(2)).unwrap(), crate::invitation::Reply::Unchanged { instance: actual, nonce } if actual == instance && nonce == request_nonce)
        );
        run.negotiate();
        assert_eq!(run.adopt(), NativeAdoption::Adopted);
        for mode in [
            crate::invitation::Mode::Initial,
            crate::invitation::Mode::Renew,
        ] {
            let _native = run.request(Message::OpenInvitation {
                instance: instance.clone(),
                nonce: nonce().unwrap(),
                owner_nonce: None,
                mode,
            });
            run.wait_for(|| run.host().0.invitation.lock().unwrap().is_some());
            let request = run.host().take_invitation_request().unwrap();
            assert!(!request.initial_allowed);
            assert_eq!(request.mode, mode);
            assert_eq!(request.instance, instance);
        }
        assert_eq!(run.host().instance(), &instance);
        assert!(run.host().native_lifetime());
    }

    #[test]
    fn private_delivery_requires_exact_ack_and_never_publishes_code_in_status() {
        let run = RunningHost::new(false);
        let instance = run.host().instance().clone();
        for correct in [false, true] {
            let attempt = nonce().unwrap();
            let mut peer = run.request(Message::OpenInvitation {
                instance: instance.clone(),
                nonce: attempt.clone(),
                owner_nonce: None,
                mode: crate::invitation::Mode::Renew,
            });
            run.wait_for(|| run.host().0.invitation.lock().unwrap().is_some());
            let request = run.host().take_invitation_request().unwrap();
            let mut key = vec![
                0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
            ];
            key.extend([7; 32]);
            let value = crate::invitation::Invitation {
                instance: instance.clone(),
                nonce: attempt.clone(),
                pairing_instance: [9; 16],
                address: std::net::SocketAddr::new(
                    std::net::Ipv4Addr::new(10, 0, 0, 20).into(),
                    crate::PUBLIC_PORT,
                ),
                host_key: key,
                code: *b"ABCD2345",
                expires_after_seconds: 120,
            };
            let delivery = thread::spawn(move || request.deliver(value));
            assert!(
                matches!(crate::invitation::read_socket(&mut peer, Duration::from_secs(2)).unwrap(), crate::invitation::Reply::Invitation { invitation } if invitation.code == *b"ABCD2345")
            );
            write(
                &mut peer,
                Message::InvitationDelivered {
                    instance: instance.clone(),
                    nonce: if correct { attempt } else { nonce().unwrap() },
                },
            )
            .unwrap();
            assert_eq!(delivery.join().unwrap().is_ok(), correct);
            let mut status = run.request(Message::Inspect {});
            let Message::HostState { snapshot, .. } =
                read_socket(&mut status, Duration::from_secs(2)).unwrap()
            else {
                panic!("expected status");
            };
            let json = serde_json::to_string(&snapshot).unwrap();
            assert!(!json.contains("ABCD"));
            assert!(!json.contains("code"));
        }
    }

    fn guest_link_open() -> Message {
        Message::GuestLinkOpen {
            splice: "wss://splice.example.test".into(),
            page: "https://guest.example.test".into(),
            plan: zeroize::Zeroizing::new("00ff".into()),
            seconds: 60,
            input: false,
            audio: true,
            mic: false,
            billing: None,
        }
    }

    fn guest_refusal(stream: &mut UnixStream) -> crate::guest::GuestOpenRefusal {
        match read_socket(stream, Duration::from_secs(2)).unwrap() {
            Message::GuestLinkRefused { refusal } => refusal,
            message => panic!("unexpected guest link answer {message:?}"),
        }
    }

    /// A guest link is asked of the part of the host that serves them, and of nothing else:
    /// a host that serves none says so, and a stopping host takes none.
    #[test]
    fn a_guest_link_request_reaches_only_a_host_that_serves_them_and_not_while_it_stops() {
        use crate::guest::GuestOpenRefusal;
        let run = RunningHost::new(false);
        let mut unserved = run.request(guest_link_open());
        assert_eq!(guest_refusal(&mut unserved), GuestOpenRefusal::NotServed);

        let (sent, received) = std::sync::mpsc::channel();
        run.host().serve_guest_links(move |request| {
            let _ = sent.send(request);
        });
        let mut served = run.request(guest_link_open());
        let request = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            (request.plan.as_slice(), request.seconds, request.audio),
            (&[0, 0xff][..], 60, true)
        );
        request.refuse(GuestOpenRefusal::Full).unwrap();
        assert_eq!(guest_refusal(&mut served), GuestOpenRefusal::Full);

        run.host().request_stop();
        let mut stopping = run.request(guest_link_open());
        assert_eq!(guest_refusal(&mut stopping), GuestOpenRefusal::Stopping);
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn forget_requests_reach_the_host_loop_one_at_a_time() {
        let run = RunningHost::new(false);
        let key = "ab".repeat(44);
        let forget = || {
            run.request(Message::ForgetPairing {
                peer_key: key.clone(),
                generation: 5,
            })
        };
        let mut first = forget();
        run.wait_for(|| run.host().0.forget.lock().unwrap().is_some());
        // A request the host loop does not answer yet stays pending, and keeps the next out.
        assert!(run.host().take_forget_request_if(|_| false).is_none());
        let mut second = forget();
        assert!(matches!(
            read_socket(&mut second, Duration::from_secs(2)).unwrap(),
            Message::Error { code } if code == "pairing_failed"
        ));
        let request = run.host().take_forget_request_if(|_| true).unwrap();
        assert_eq!(request.peer_key(), [0xab; 44]);
        assert_eq!(request.generation(), 5);
        request.respond(crate::ForgetOutcome::Forgotten(6)).unwrap();
        assert!(matches!(
            read_socket(&mut first, Duration::from_secs(2)).unwrap(),
            Message::PairingForgotten { generation: 6 }
        ));
        assert!(run.host().take_forget_request().is_none());
    }

    /// A reset of the daily pairing starts reaches the host loop over the control socket as a
    /// forget request does: one at a time, and answered by the loop on the asker's connection.
    #[test]
    fn starts_resets_reach_the_host_loop_one_at_a_time() {
        let run = RunningHost::new(false);
        let mut first = run.request(Message::ResetPairingStarts {});
        run.wait_for(|| run.host().0.starts_reset.lock().unwrap().is_some());
        assert!(run.host().take_starts_reset_if(|_| false).is_none());
        let mut second = run.request(Message::ResetPairingStarts {});
        assert!(matches!(
            read_socket(&mut second, Duration::from_secs(2)).unwrap(),
            Message::Error { code } if code == "pairing_failed"
        ));
        let request = run.host().take_starts_reset_if(|_| true).unwrap();
        request.respond(crate::ResetOutcome::Reset).unwrap();
        assert!(matches!(
            read_socket(&mut first, Duration::from_secs(2)).unwrap(),
            Message::PairingStartsReset {}
        ));
        assert!(run.host().take_starts_reset_if(|_| true).is_none());
    }

    /// A request to show the permission setup window is refused by a host whose loop does
    /// not answer it, so a Linux host never holds one it would leave unanswered. A host that
    /// serves it holds one at a time and its loop answers on the asker's connection.
    #[test]
    fn permission_setup_is_held_only_by_a_host_that_serves_it_and_one_at_a_time() {
        let unavailable = |stream: &mut UnixStream| {
            matches!(
                read_socket(stream, Duration::from_secs(2)).unwrap(),
                Message::Error { code } if code == crate::permission_setup::UNAVAILABLE
            )
        };
        let run = RunningHost::new(false);
        let mut refused = run.request(Message::ShowPermissionSetup {});
        assert!(unavailable(&mut refused));
        assert!(run.host().take_permission_setup().is_none());

        run.host().serve_permission_setup();
        let mut first = run.request(Message::ShowPermissionSetup {});
        run.wait_for(|| run.host().0.permission_setup.lock().unwrap().is_some());
        let mut second = run.request(Message::ShowPermissionSetup {});
        assert!(unavailable(&mut second));
        let request = run.host().take_permission_setup().unwrap();
        request.respond(true).unwrap();
        assert!(matches!(
            read_socket(&mut first, Duration::from_secs(2)).unwrap(),
            Message::PermissionSetupShown { shown: true }
        ));
        assert!(run.host().take_permission_setup().is_none());
    }

    /// Why the host's last code takes no more starts is what its loop last said, answered on
    /// the control socket for the host that is asked. A question for another host is answered
    /// with an error.
    #[test]
    fn the_pairing_limit_is_what_the_host_loop_last_said() {
        let run = RunningHost::new(false);
        let instance = run.host().instance().clone();
        let ask = |instance: &HostInstance| {
            let mut stream = run.request(Message::InspectPairing {
                instance: instance.clone(),
            });
            read_socket(&mut stream, Duration::from_secs(2))
        };
        for limit in [
            None,
            Some(crate::PairingLimit::Code),
            Some(crate::PairingLimit::Daily),
        ] {
            run.host().set_pairing_limit(limit);
            assert!(matches!(
                ask(&instance).unwrap(),
                Message::PairingWindow { instance: actual, limit: said }
                    if actual == instance && said == limit
            ));
        }
        let other: HostInstance = "d".repeat(64).parse().unwrap();
        assert!(matches!(ask(&other), Ok(Message::Error { .. })));
    }

    #[test]
    fn adoption_preserves_instance_and_stale_terminal_stop_cannot_end_native_host() {
        let mut run = RunningHost::new(true);
        run.negotiate();
        let instance = run.host().instance().clone();
        assert_eq!(run.adopt(), NativeAdoption::Adopted);
        assert_eq!(run.adopt(), NativeAdoption::AlreadyNative);
        let lease = run.lease.as_mut().unwrap();
        write(
            lease,
            Message::Stop {
                instance: instance.to_string(),
            },
        )
        .unwrap();
        assert!(
            matches!(read_socket(lease, Duration::from_secs(2)).unwrap(),
            Message::HostTransferred { instance: actual } if actual == instance)
        );
        run.lease.take();
        run.wait_for(|| run.host().1.lock().unwrap()[0].is_finished());
        assert!(!run.host().stopping());
        assert_eq!(run.host().instance(), &instance);
        run.finish_and_check_lock();
    }

    #[test]
    fn adopted_host_survives_terminal_eof_and_timeout() {
        for close_terminal in [true, false] {
            let mut run = RunningHost::new(true);
            run.negotiate();
            assert_eq!(run.adopt(), NativeAdoption::Adopted);
            if close_terminal {
                run.lease.take();
            }
            run.wait_for(|| run.host().1.lock().unwrap()[0].is_finished());
            assert!(!run.host().stopping());
            run.finish_and_check_lock();
        }
    }

    #[test]
    fn legacy_owner_rejects_adoption_and_eof_still_stops_host() {
        let mut run = RunningHost::new(true);
        assert_eq!(run.adopt(), NativeAdoption::LegacyOwner);
        assert!(!run.host().stopping());
        run.lease.take();
        run.wait_for(|| run.host().stopping());
        assert_eq!(run.adopt(), NativeAdoption::Stopping);
        run.finish_and_check_lock();
    }

    #[test]
    fn terminal_stop_winning_first_cannot_be_adopted() {
        let mut run = RunningHost::new(true);
        run.negotiate();
        let instance = run.host().instance().to_string();
        write(run.lease.as_mut().unwrap(), Message::Stop { instance }).unwrap();
        run.wait_for(|| run.host().stopping());
        assert_eq!(run.adopt(), NativeAdoption::Stopping);
        run.host().finish(true);
        assert!(matches!(
            read_socket(run.lease.as_mut().unwrap(), Duration::from_secs(2)).unwrap(),
            Message::Stopped {
                cleanup_confirmed: true,
                ..
            }
        ));
        run.finish_and_check_lock();
    }

    #[test]
    fn explicit_stop_wins_before_or_after_adoption_and_waits_for_cleanup() {
        for adopt_first in [true, false] {
            let mut run = RunningHost::new(true);
            run.negotiate();
            if adopt_first {
                assert_eq!(run.adopt(), NativeAdoption::Adopted);
            }
            let instance = run.host().instance().to_string();
            let mut stop = run.request(Message::Stop {
                instance: instance.clone(),
            });
            run.wait_for(|| run.host().stopping());
            assert_eq!(run.adopt(), NativeAdoption::Stopping);
            assert!(!run.lock_available());
            run.lease.take();
            run.host().finish(true);
            assert!(
                matches!(read_socket(&mut stop, Duration::from_secs(2)).unwrap(),
                Message::Stopped { instance: actual, cleanup_confirmed: true, .. } if actual == instance)
            );
            run.finish_and_check_lock();
        }
    }

    #[test]
    fn native_policy_denial_disconnect_and_expiry_never_adopt() {
        for outcome in [NativeAdoption::Denied, NativeAdoption::Expired] {
            let mut run = RunningHost::new(true);
            run.negotiate();
            let mut request = run.request(Message::AdoptNative {
                instance: run.host().instance().clone(),
            });
            run.wait_for(|| run.host().has_pending_native_adoption());
            if outcome == NativeAdoption::Denied {
                run.host().process_native_adoption(false);
            }
            assert!(
                matches!(read_socket(&mut request, Duration::from_secs(4)).unwrap(),
                Message::NativeAdoption { outcome: actual, .. } if actual == outcome)
            );
            run.host().process_native_adoption(true);
            assert!(!run.host().native_lifetime());
            assert!(!run.host().stopping());
            run.finish_and_check_lock();
        }
        let mut run = RunningHost::new(true);
        run.negotiate();
        let request = run.request(Message::AdoptNative {
            instance: run.host().instance().clone(),
        });
        run.wait_for(|| run.host().has_pending_native_adoption());
        drop(request);
        run.host().process_native_adoption(true);
        assert!(!run.host().native_lifetime());
        run.finish_and_check_lock();
    }

    #[test]
    fn native_entry_uses_the_same_singleton_and_public_stop() {
        let mut run = RunningHost::new(false);
        assert_eq!(run.adopt(), NativeAdoption::AlreadyNative);
        assert!(!run.host().stopping());
        assert!(HostControl::start_in(None, &run.directory, false, None).is_err());
        let mut stop = run.request(Message::Stop {
            instance: run.host().instance().to_string(),
        });
        run.wait_for(|| run.host().stopping());
        run.host().finish(false);
        assert!(matches!(
            read_socket(&mut stop, Duration::from_secs(2)).unwrap(),
            Message::CleanupPending { .. }
        ));
        assert!(!run.lock_available());
        assert_eq!(run.adopt(), NativeAdoption::Stopping);
        run.finish_and_check_lock();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_managed_stop_reports_only_confirmed_cleanup() {
        let mut run = RunningHost::new(false);
        let instance = run.host().instance().to_string();
        assert!(run.host().native_lifetime());
        assert!(run.host().0.lifecycle_session.lock().unwrap().is_none());
        assert!(matches!(
            *run.host().0.stop_fence.lock().unwrap(),
            StopFenceState::Unbound
        ));

        let mut stop = run.request(Message::Stop {
            instance: instance.clone(),
        });
        run.wait_for(|| run.host().stopping());
        assert!(!run.lock_available());
        assert!(run.directory.join("host.sock").exists());
        assert_eq!(
            read_socket(&mut stop, Duration::from_millis(50))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        assert!(run.host().finish(true));
        assert!(matches!(
            read_socket(&mut stop, Duration::from_secs(2)).unwrap(),
            Message::Stopped { instance: actual, cleanup_confirmed: true, .. } if actual == instance
        ));
        run.finish_and_check_lock();
    }
    fn test_session() -> io::Result<crate::GuiSessionKey> {
        Ok(crate::GuiSessionKey {
            boot_seconds: 1234,
            boot_microseconds: 5,
            audit_session: 77,
        })
    }

    fn bind_test_lifecycle(run: &RunningHost) -> LifecycleGuard {
        let guard = LifecycleGuard::acquire_in(
            run.directory.clone(),
            test_session().unwrap(),
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        guard.write(SessionIntent::Run).unwrap();
        run.host().bind_lifecycle(test_session);
        guard
    }

    /// The boot time macOS reports for the session of [`stepping_session`]; only
    /// the wall-clock step test moves it.
    static STEPPING_BOOT_MICROSECONDS: AtomicU32 = AtomicU32::new(5);

    fn stepping_session() -> io::Result<crate::GuiSessionKey> {
        Ok(crate::GuiSessionKey {
            boot_seconds: 1234,
            boot_microseconds: STEPPING_BOOT_MICROSECONDS.load(Ordering::SeqCst),
            audit_session: 78,
        })
    }

    #[test]
    fn stop_never_confirms_before_durable_fence_and_does_not_join_a_blocked_guard() {
        let mut run = RunningHost::new(false);
        let guard = bind_test_lifecycle(&run);
        let ticket = run.host().prepare_restart(&guard).unwrap();
        let (peer, mut coordinator) = UnixStream::pair().unwrap();
        socket_timeout(&coordinator, Duration::from_millis(100)).unwrap();
        run.host().arm_native_restart(&ticket, peer).unwrap();
        run.host().request_stop();
        let started = Instant::now();
        assert!(!run.host().finish(true));
        assert!(started.elapsed() < Duration::from_millis(100));
        assert_eq!(guard.restart_reservation().unwrap(), Some(ticket));
        assert!(read_socket(&mut coordinator, Duration::from_millis(30)).is_err());
        guard.write(SessionIntent::Stopped).unwrap();
        run.host()
            .request_stop_fenced(&guard.stop_fence().unwrap())
            .unwrap();
        let started = Instant::now();
        assert!(run.host().finish(true));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(guard.restart_reservation().unwrap().is_none());
        drop(guard);
        run.finish_and_check_lock();
    }

    /// The boot time in a GUI session key is the one macOS reports, and macOS moves it when
    /// it steps the wall clock: a host that started before a step of -89 ms once refused
    /// every `rdx host --daemon-remove` after it. A stop that its own session fences after a
    /// step stops the host; one that another sign-in fences is still refused.
    #[test]
    fn a_fenced_stop_after_a_wall_clock_step_stops_the_host_only_for_its_own_session() {
        let mut run = RunningHost::new(false);
        run.host().bind_lifecycle(stepping_session);
        let started = stepping_session().unwrap();
        let fenced_stop = |session| {
            let guard = LifecycleGuard::acquire_in(
                run.directory.clone(),
                session,
                Instant::now() + Duration::from_secs(1),
            )
            .unwrap();
            guard.write(SessionIntent::Stopped).unwrap();
            run.request(Message::StopFenced {
                instance: run.host().instance().to_string(),
                fence: guard.stop_fence().unwrap(),
            })
        };
        let guard = LifecycleGuard::acquire_in(
            run.directory.clone(),
            started,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        guard.write(SessionIntent::Run).unwrap();
        drop(guard);
        STEPPING_BOOT_MICROSECONDS.store(started.boot_microseconds + 89_354, Ordering::SeqCst);
        let stepped = stepping_session().unwrap();

        let other_sign_in = crate::GuiSessionKey {
            audit_session: stepped.audit_session + 1,
            ..stepped
        };
        let mut refused = fenced_stop(other_sign_in);
        assert_eq!(
            read_socket(&mut refused, Duration::from_secs(2))
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert!(!run.host().stopping());

        let mut stop = fenced_stop(stepped);
        run.wait_for(|| run.host().stopping());
        assert!(run.host().finish(true));
        assert!(matches!(
            read_socket(&mut stop, Duration::from_secs(2)).unwrap(),
            Message::Stopped {
                cleanup_confirmed: true,
                ..
            }
        ));
        run.finish_and_check_lock();
    }

    /// The boot time macOS reports for the session of [`worker_stepping_session`]; only the
    /// test of the stop worker's record moves it.
    static WORKER_STEPPING_BOOT_MICROSECONDS: AtomicU32 = AtomicU32::new(5);

    fn worker_stepping_session() -> io::Result<crate::GuiSessionKey> {
        Ok(crate::GuiSessionKey {
            boot_seconds: 1234,
            boot_microseconds: WORKER_STEPPING_BOOT_MICROSECONDS.load(Ordering::SeqCst),
            audit_session: 79,
        })
    }

    /// A stop that no fence carries is recorded by the host's own worker, which may wait up
    /// to 75 s for the lifecycle lock. A wall-clock step during that wait must not leave a
    /// record under the boot time from before it, or the host's next controller reads its
    /// own stop as another session's.
    #[test]
    fn an_unfenced_stop_records_the_session_as_named_once_the_lock_is_held() {
        let mut run = RunningHost::new(false);
        run.host().bind_lifecycle(worker_stepping_session);
        let started = worker_stepping_session().unwrap();
        let held = LifecycleGuard::acquire_in(
            run.directory.clone(),
            started,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        held.write(SessionIntent::Run).unwrap();
        let mut stop = run.request(Message::Stop {
            instance: run.host().instance().to_string(),
        });
        run.wait_for(|| run.host().stopping());
        WORKER_STEPPING_BOOT_MICROSECONDS
            .store(started.boot_microseconds + 89_354, Ordering::SeqCst);
        drop(held);
        run.wait_for(|| *run.host().0.stop_fence.lock().unwrap() == StopFenceState::Confirmed);
        assert!(run.host().finish(true));
        assert!(matches!(
            read_socket(&mut stop, Duration::from_secs(2)).unwrap(),
            Message::Stopped {
                cleanup_confirmed: true,
                ..
            }
        ));
        let stepped = LifecycleGuard::acquire_in(
            run.directory.clone(),
            worker_stepping_session().unwrap(),
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        assert!(stepped.stop_fence().is_ok());
        drop(stepped);
        run.finish_and_check_lock();
    }

    /// The boot time macOS reports for the session of [`waiting_cli_session`]; only the test
    /// of a fence written under a key read before a step moves it.
    #[cfg(target_os = "macos")]
    static WAITING_CLI_BOOT_MICROSECONDS: AtomicU32 = AtomicU32::new(5);

    #[cfg(target_os = "macos")]
    fn waiting_cli_session() -> io::Result<crate::GuiSessionKey> {
        Ok(crate::GuiSessionKey {
            boot_seconds: 1234,
            boot_microseconds: WAITING_CLI_BOOT_MICROSECONDS.load(Ordering::SeqCst),
            audit_session: 81,
        })
    }

    /// `rdx host down` and `--daemon-remove` read the session key before they wait, up to
    /// 75 s, for the lifecycle lock, and fence the stop with that key. A wall-clock step in
    /// that wait must not leave the host refusing the fence; a fence whose record another
    /// boot wrote is still refused.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_fence_under_the_key_read_before_a_wall_clock_step_stops_the_host() {
        let before_step = waiting_cli_session().unwrap();
        let fenced_stop = |run: &RunningHost| {
            let guard = LifecycleGuard::acquire_in(
                run.directory.clone(),
                before_step,
                Instant::now() + Duration::from_secs(1),
            )
            .unwrap();
            guard.write(SessionIntent::Stopped).unwrap();
            let fence = guard.stop_fence().unwrap();
            (fence, guard)
        };
        let request = |run: &RunningHost, fence: crate::LifecycleStopFence| {
            run.request(Message::StopFenced {
                instance: run.host().instance().to_string(),
                fence,
            })
        };
        WAITING_CLI_BOOT_MICROSECONDS
            .store(before_step.boot_microseconds + 89_354, Ordering::SeqCst);

        let mut run = RunningHost::new(false);
        run.host().bind_lifecycle(waiting_cli_session);
        let (fence, guard) = fenced_stop(&run);
        drop(guard);
        let mut stop = request(&run, fence);
        run.wait_for(|| run.host().stopping());
        assert!(run.host().finish(true));
        assert!(matches!(
            read_socket(&mut stop, Duration::from_secs(2)).unwrap(),
            Message::Stopped {
                cleanup_confirmed: true,
                ..
            }
        ));
        run.finish_and_check_lock();

        let run = RunningHost::new(false);
        run.host().bind_lifecycle(waiting_cli_session);
        let (fence, guard) = fenced_stop(&run);
        drop(guard);
        let earlier_boot = serde_json::json!({"first_generation":fence.generation,
            "boot_session":"6F1E0D2C-3B4A-4958-8776-655443322110"});
        fs::write(
            run.directory.join("startup-boot.json"),
            earlier_boot.to_string(),
        )
        .unwrap();
        let mut refused = request(&run, fence);
        assert_eq!(
            read_socket(&mut refused, Duration::from_secs(2))
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert!(!run.host().stopping());
        stop_and_release(run);
    }

    /// Whether [`unreadable_session`] fails, as the native read of the session key can.
    static SESSION_UNREADABLE: AtomicBool = AtomicBool::new(true);

    fn unreadable_session() -> io::Result<crate::GuiSessionKey> {
        if SESSION_UNREADABLE.load(Ordering::SeqCst) {
            return Err(invalid("GUI session identity unavailable"));
        }
        Ok(crate::GuiSessionKey {
            boot_seconds: 1234,
            boot_microseconds: 5,
            audit_session: 80,
        })
    }

    /// A host that cannot read its own session key cannot judge a fence, so it refuses it;
    /// the same fence stops it once the key reads again.
    #[test]
    fn a_host_that_cannot_read_its_session_key_refuses_a_fenced_stop() {
        let mut run = RunningHost::new(false);
        run.host().bind_lifecycle(unreadable_session);
        SESSION_UNREADABLE.store(false, Ordering::SeqCst);
        let session = unreadable_session().unwrap();
        SESSION_UNREADABLE.store(true, Ordering::SeqCst);
        let guard = LifecycleGuard::acquire_in(
            run.directory.clone(),
            session,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        guard.write(SessionIntent::Stopped).unwrap();
        let fence = guard.stop_fence().unwrap();
        drop(guard);
        let fenced_stop = || {
            run.request(Message::StopFenced {
                instance: run.host().instance().to_string(),
                fence: fence.clone(),
            })
        };

        let mut refused = fenced_stop();
        assert_eq!(
            read_socket(&mut refused, Duration::from_secs(2))
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert!(!run.host().stopping());

        SESSION_UNREADABLE.store(false, Ordering::SeqCst);
        let mut stop = fenced_stop();
        run.wait_for(|| run.host().stopping());
        assert!(run.host().finish(true));
        assert!(matches!(
            read_socket(&mut stop, Duration::from_secs(2)).unwrap(),
            Message::Stopped {
                cleanup_confirmed: true,
                ..
            }
        ));
        run.finish_and_check_lock();
    }

    #[test]
    fn unfenced_stop_waits_for_guard_then_cancels_reserved_restart() {
        let mut run = RunningHost::new(false);
        let guard = bind_test_lifecycle(&run);
        let ticket = run.host().prepare_restart(&guard).unwrap();
        run.host().request_stop();
        assert!(!run.host().finish(true));
        drop(guard);
        run.wait_for(|| *run.host().0.stop_fence.lock().unwrap() == StopFenceState::Confirmed);
        assert!(run.host().finish(true));
        let guard = LifecycleGuard::acquire_in(
            run.directory.clone(),
            ticket.session,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        assert!(!guard.automatic_allowed().unwrap());
        assert!(guard.consume_restart(&ticket).is_err());
        drop(guard);
        run.finish_and_check_lock();
    }

    #[test]
    fn foreground_restart_requires_exact_ack_and_old_lease_renews_until_drain() {
        let mut run = RunningHost::new(true);
        run.negotiate();
        let guard = bind_test_lifecycle(&run);
        let ticket = run.host().prepare_restart(&guard).unwrap();
        drop(guard);
        assert_eq!(run.adopt(), NativeAdoption::Stopping);
        let instance = run.host().instance().to_string();
        let lease = run.lease.as_mut().unwrap();
        write(
            lease,
            Message::Renew {
                instance: instance.clone(),
            },
        )
        .unwrap();
        assert!(
            matches!(read_socket(lease, Duration::from_secs(2)).unwrap(), Message::RestartPrepared { ticket: actual } if actual == ticket)
        );
        assert!(!run.host().restarting());
        write(
            run.lease.as_mut().unwrap(),
            Message::RestartAccepted {
                ticket: ticket.clone(),
            },
        )
        .unwrap();
        assert!(matches!(
            read_socket(run.lease.as_mut().unwrap(), Duration::from_secs(2)).unwrap(),
            Message::HostState { .. }
        ));
        assert!(run.host().restarting());
        let mut lease = run.lease.take().unwrap();
        let expected = ticket.clone();
        let owner = thread::spawn(move || {
            write(&mut lease, Message::Renew { instance }).unwrap();
            loop {
                match read_socket(&mut lease, Duration::from_secs(2)).unwrap() {
                    Message::HostState { instance, .. } => {
                        write(&mut lease, Message::Renew { instance }).unwrap()
                    }
                    Message::RestartDrained {
                        ticket,
                        cleanup_confirmed: true,
                    } => {
                        assert_eq!(ticket, expected);
                        break;
                    }
                    other => panic!("unexpected restart reply {other:?}"),
                }
            }
        });
        assert!(run.host().finish(true));
        owner.join().unwrap();
        let guard = LifecycleGuard::acquire_in(
            run.directory.clone(),
            ticket.session,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(guard.restart_reservation().unwrap(), Some(ticket));
        assert!(!run.lock_available());
        drop(guard);
        run.finish_and_check_lock();
    }

    fn armed_native_restart(run: &RunningHost) -> (LifecycleGuard, RestartTicket, UnixStream) {
        let guard = bind_test_lifecycle(run);
        let ticket = run.host().prepare_restart(&guard).unwrap();
        let (peer, coordinator) = UnixStream::pair().unwrap();
        socket_timeout(&coordinator, Duration::from_secs(2)).unwrap();
        run.host().arm_native_restart(&ticket, peer).unwrap();
        (guard, ticket, coordinator)
    }

    fn next_sign_in(run: &RunningHost, ticket: &RestartTicket) -> LifecycleGuard {
        LifecycleGuard::acquire_in(
            run.directory.clone(),
            crate::GuiSessionKey {
                audit_session: ticket.session.audit_session + 1,
                ..ticket.session
            },
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap()
    }

    #[test]
    fn capture_exit_drains_an_armed_native_restart_as_unconfirmed() {
        let mut run = RunningHost::new(false);
        let (guard, ticket, mut coordinator) = armed_native_restart(&run);
        drop(guard);
        assert!(run.host().capture_exit());
        assert!(matches!(
            read_socket(&mut coordinator, Duration::from_secs(2)).unwrap(),
            Message::RestartDrained { ticket: actual, cleanup_confirmed: false } if actual == ticket
        ));
        // The reservation stays for the coordinator, which consumes it after this exit.
        let guard = LifecycleGuard::acquire_in(
            run.directory.clone(),
            ticket.session,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(guard.restart_reservation().unwrap(), Some(ticket.clone()));
        // A stop after the drain clears it, so the replacement cannot consume it.
        guard.write(SessionIntent::Stopped).unwrap();
        assert!(guard.consume_restart(&ticket).is_err());
        drop(guard);
        assert!(next_sign_in(&run, &ticket).automatic_allowed().unwrap());
        run.finish_and_check_lock();
    }

    #[test]
    fn capture_exit_never_drains_without_an_armed_native_peer() {
        let mut run = RunningHost::new(false);
        let guard = bind_test_lifecycle(&run);
        run.host().prepare_restart(&guard).unwrap();
        drop(guard);
        assert!(!run.host().capture_exit());
        run.host().request_stop();
        run.wait_for(|| *run.host().0.stop_fence.lock().unwrap() == StopFenceState::Confirmed);
        run.finish_and_check_lock();

        // A foreground restart drains through its terminal owner, never as a native peer;
        // the owner learns that cleanup is pending.
        let mut run = RunningHost::new(true);
        let guard = bind_test_lifecycle(&run);
        let ticket = run.host().prepare_restart(&guard).unwrap();
        drop(guard);
        let instance = run.host().instance().to_string();
        let mut lease = run.lease.take().unwrap();
        write(&mut lease, Message::RestartAccepted { ticket }).unwrap();
        assert!(matches!(
            read_socket(&mut lease, Duration::from_secs(2)).unwrap(),
            Message::HostState { .. }
        ));
        assert!(run.host().restarting());
        let host = run.host().clone();
        let exiting = thread::spawn(move || host.capture_exit());
        loop {
            write(
                &mut lease,
                Message::Renew {
                    instance: instance.clone(),
                },
            )
            .unwrap();
            match read_socket(&mut lease, Duration::from_secs(2)).unwrap() {
                Message::HostState { .. } => thread::sleep(Duration::from_millis(5)),
                Message::CleanupPending { instance: actual } if actual == instance => break,
                other => panic!("unexpected lease reply {other:?}"),
            }
        }
        assert!(!exiting.join().unwrap());
        run.finish_and_check_lock();
    }

    #[test]
    fn a_stop_before_or_after_arming_leaves_no_drain_and_no_reservation() {
        let mut run = RunningHost::new(false);
        let guard = bind_test_lifecycle(&run);
        run.host().request_stop();
        assert!(run.host().prepare_restart(&guard).is_err());
        drop(guard);
        run.wait_for(|| *run.host().0.stop_fence.lock().unwrap() == StopFenceState::Confirmed);
        run.finish_and_check_lock();

        let mut run = RunningHost::new(false);
        let (guard, ticket, mut coordinator) = armed_native_restart(&run);
        drop(guard);
        run.host().request_stop();
        assert!(!run.host().capture_exit());
        assert!(read_socket(&mut coordinator, Duration::from_secs(2)).is_err());
        run.wait_for(|| *run.host().0.stop_fence.lock().unwrap() == StopFenceState::Confirmed);
        let guard = LifecycleGuard::acquire_in(
            run.directory.clone(),
            ticket.session,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        assert!(guard.restart_reservation().unwrap().is_none());
        assert!(guard.consume_restart(&ticket).is_err());
        drop(guard);
        assert!(next_sign_in(&run, &ticket).automatic_allowed().unwrap());
        run.finish_and_check_lock();
    }

    #[test]
    fn capture_exit_answers_a_waiting_stop_as_cleanup_pending() {
        let mut run = RunningHost::new(false);
        let instance = run.host().instance().to_string();
        let mut stop = run.request(Message::Stop {
            instance: instance.clone(),
        });
        run.wait_for(|| run.host().stopping());
        assert!(!run.host().capture_exit());
        assert!(matches!(
            read_socket(&mut stop, Duration::from_millis(100)).unwrap(),
            Message::CleanupPending { instance: actual } if actual == instance
        ));
        run.finish_and_check_lock();
    }

    /// Stops the host through its stop fence, which also clears an unarmed reservation.
    fn stop_and_release(mut run: RunningHost) {
        run.host().request_stop();
        run.wait_for(|| *run.host().0.stop_fence.lock().unwrap() == StopFenceState::Confirmed);
        run.finish_and_check_lock();
    }

    #[test]
    fn a_native_host_that_is_not_detached_restarts_only_when_registered() {
        let run = RunningHost::new(false);
        let guard = bind_test_lifecycle(&run);
        let ticket = run
            .host()
            .prepare_restart_checked(&guard, || Ok(true))
            .unwrap();
        assert_eq!(ticket.authority, ResumeAuthority::Native {});
        assert_eq!(guard.restart_reservation().unwrap(), Some(ticket));
        drop(guard);
        stop_and_release(run);

        for read in [Ok(false), Err(invalid("registration unreadable"))] {
            let run = RunningHost::new(false);
            let guard = bind_test_lifecycle(&run);
            let (check, _) = run
                .host()
                .prepare_restart_checked(&guard, || read)
                .unwrap_err();
            assert_eq!(check, RestartCheck::Registration);
            assert!(guard.restart_reservation().unwrap().is_none());
            drop(guard);
            stop_and_release(run);
        }
    }

    #[test]
    fn a_restart_reads_registration_only_for_a_native_host_with_no_other_allowance() {
        let unread = || -> io::Result<bool> { panic!("registration read for this restart") };

        // A detached run allows native hosting on its own.
        let run = RunningHost::new(false);
        let guard = bind_test_lifecycle(&run);
        guard.write_detached_run().unwrap();
        let ticket = run.host().prepare_restart_checked(&guard, unread).unwrap();
        assert_eq!(ticket.authority, ResumeAuthority::Native {});
        drop(guard);
        stop_and_release(run);

        // A terminal host restarts through its owner, whatever the registration.
        let run = RunningHost::new(true);
        let guard = bind_test_lifecycle(&run);
        let ticket = run.host().prepare_restart_checked(&guard, unread).unwrap();
        assert!(matches!(
            ticket.authority,
            ResumeAuthority::Foreground { .. }
        ));
        drop(guard);
        stop_and_release(run);

        // A stop or an interrupted startup removal refuses before the read.
        let run = RunningHost::new(false);
        let guard = bind_test_lifecycle(&run);
        guard.write(SessionIntent::UnregisterPending).unwrap();
        let (check, _) = run
            .host()
            .prepare_restart_checked(&guard, unread)
            .unwrap_err();
        assert_eq!(check, RestartCheck::Unregistration);
        run.host().request_stop();
        let (check, _) = run
            .host()
            .prepare_restart_checked(&guard, unread)
            .unwrap_err();
        assert_eq!(check, RestartCheck::Stopping);
        assert!(guard.restart_reservation().unwrap().is_none());
        drop(guard);
        stop_and_release(run);
    }

    #[test]
    fn terminal_owner_loss_invalidates_prepared_restart_without_restart_eof() {
        let mut run = RunningHost::new(true);
        let guard = bind_test_lifecycle(&run);
        let ticket = run.host().prepare_restart(&guard).unwrap();
        drop(guard);
        run.lease.take();
        run.wait_for(|| run.host().stopping());
        run.wait_for(|| *run.host().0.stop_fence.lock().unwrap() == StopFenceState::Confirmed);
        assert!(run.host().restart_ticket().is_none());
        assert!(run.host().finish(true));
        let guard = LifecycleGuard::acquire_in(
            run.directory.clone(),
            ticket.session,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        assert!(guard.consume_restart(&ticket).is_err());
        drop(guard);
        run.finish_and_check_lock();
    }

    /// Dropping the owner while a permission-restart worker is running stops the host, joins
    /// the worker without self-joining, and removes the host socket cleanly.
    #[test]
    fn dropping_owner_while_restart_worker_runs_joins_cleanly_without_self_join() {
        let mut run = RunningHost::new(false);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        run.host()
            .start_restart_worker(move |worker_control| {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                assert!(worker_control.stopping());
                Ok(())
            })
            .unwrap();
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("restart worker started");
        let owner = run.control.take().unwrap();
        let dropper = thread::spawn(move || drop(owner));
        thread::sleep(Duration::from_millis(50));
        let _ = release_tx.send(());
        dropper.join().expect("owner drop joined cleanly");
        assert!(
            !run.directory.join("host.sock").exists(),
            "host.sock removed on owner drop"
        );
    }

    #[test]
    fn adopt_native_timeout_clears_pending_slot() {
        let mut run = RunningHost::new(true);
        let instance = run.host().instance().clone();
        let mut stream = run.request(Message::AdoptNative {
            instance: instance.clone(),
        });
        socket_timeout(&stream, Duration::from_secs(5)).unwrap();
        assert!(matches!(
            read_socket(&mut stream, Duration::from_secs(5)).unwrap(),
            Message::NativeAdoption {
                instance: actual,
                outcome: NativeAdoption::Expired,
            } if actual == instance
        ));
        assert!(!run.host().has_pending_native_adoption());
        run.negotiate();
        assert_eq!(run.adopt(), NativeAdoption::Adopted);
    }

    #[test]
    fn failed_bootstrap_handshake_removes_bound_host_socket() {
        let directory =
            PathBuf::from("/tmp").join(format!("rdx-bootstrap-fail-{}", &nonce().unwrap()[..24]));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let bootstrap = directory.join("bootstrap.sock");
        let listener = UnixListener::bind(&bootstrap).unwrap();
        listener.set_nonblocking(true).unwrap();
        let token = nonce().unwrap();
        let host_directory = directory.clone();
        let host_token = token.clone();
        let worker = thread::spawn(move || {
            HostControl::start_in(
                Some((&bootstrap, &host_token)),
                &host_directory,
                false,
                None,
            )
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut lease = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "bootstrap accept timed out");
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("{error}"),
            }
        };
        socket_timeout(&lease, Duration::from_secs(2)).unwrap();
        assert!(matches!(
            read_socket(&mut lease, Duration::from_secs(2)).unwrap(),
            Message::HostHello { nonce, .. } if nonce == token
        ));
        drop(lease);
        assert!(worker.join().unwrap().is_err());
        assert!(
            !directory.join("host.sock").exists(),
            "failed bootstrap must not leave stale host.sock"
        );
        fs::remove_dir_all(&directory).unwrap();
    }
}

pub fn account_home() -> io::Result<PathBuf> {
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut storage = vec![0u8; 16384];
    let mut result = std::ptr::null_mut();
    let status = unsafe {
        libc::getpwuid_r(
            libc::geteuid(),
            entry.as_mut_ptr(),
            storage.as_mut_ptr().cast(),
            storage.len(),
            &mut result,
        )
    };
    if status != 0 || result.is_null() {
        return Err(invalid("account home unavailable"));
    }
    let entry = unsafe { entry.assume_init() };
    if entry.pw_dir.is_null() {
        return Err(invalid("account home unavailable"));
    }
    use std::os::unix::ffi::OsStrExt;
    let home = PathBuf::from(std::ffi::OsStr::from_bytes(
        unsafe { std::ffi::CStr::from_ptr(entry.pw_dir) }.to_bytes(),
    ));
    if !home.is_absolute() {
        return Err(invalid("account home is not absolute"));
    }
    Ok(home)
}

/// Trusted identity storage is fixed to the OS account home and build channel.
pub fn installed_lan_root() -> io::Result<PathBuf> {
    if !matches!(CHANNEL, "development" | "release") {
        return Err(invalid("unsupported RDX build channel"));
    }
    let home = account_home()?;
    #[cfg(target_os = "macos")]
    let root = home.join("Library/Application Support/RDX");
    #[cfg(target_os = "linux")]
    let root = home.join(".local/share/rdx");
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        Ok(root.join(CHANNEL).join("LAN"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = home;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "installed LAN storage is unsupported",
        ))
    }
}

#[cfg(all(test, target_os = "macos"))]
mod runtime_dir_tests {
    use super::*;

    /// A directory of this account's name in a folder every account may write to, such as
    /// `/tmp`, can be made first by another account, which locks this account out of every
    /// RDX socket, lock and fence. On macOS the runtime directory is in the account's own
    /// temporary folder, which only the account may write to.
    #[test]
    fn the_runtime_directory_is_in_a_folder_only_this_account_may_write_to() {
        let directory = runtime_dir().unwrap();
        let parent = fs::metadata(directory.parent().unwrap()).unwrap();
        assert!(parent.is_dir());
        assert_eq!(parent.uid(), unsafe { libc::geteuid() });
        assert_eq!(parent.mode() & 0o022, 0, "others may write to the folder");
    }
}
