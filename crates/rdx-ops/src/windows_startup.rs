//! Ownership inspection and fenced stopping for the current account's Windows host startup.

#[cfg(feature = "windows-host-catalog")]
use rdx_control::HostTransport;
use rdx_control::{
    windows_package::{
        is_package_folder_name, runs_from_admin_copy, verified_recorded_package, RecordedPackage,
    },
    windows_startup::{
        canonical_task_arguments, canonical_task_name, confirmed_stop_follows,
        confirmed_stop_matches, stopped_target_matches, LogonEpoch, ObservedHost, Sha256Pin,
        StartupDefinition, StartupError, StartupGuard, StartupInspectGuard, StartupReceipt,
        StartupState, StartupStore,
    },
    HostObservation, StopOutcome, WindowsHostClient,
};
#[cfg(feature = "windows-host-catalog")]
use rdx_windows_task::Registration;
use rdx_windows_task::{Privileges, TaskDefinition, TaskName, TaskScheduler, TaskSnapshot};
use rdx_words::host as words;
#[cfg(feature = "windows-host-catalog")]
use std::net::IpAddr;
use std::thread;
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use windows_sys::Win32::Foundation::{GetLastError, ERROR_FILE_NOT_FOUND};
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
use windows_sys::Win32::System::{
    RemoteDesktop::{
        ProcessIdToSessionId, WTSActive, WTSEnumerateSessionsW, WTSFreeMemory, WTSListen,
        WTSQuerySessionInformationW, WTSUserName, WTS_SESSION_INFOW,
    },
    Threading::GetCurrentProcessId,
};

#[cfg(feature = "windows-host-catalog")]
use crate::host_banner::Invitations;
#[cfg(feature = "windows-host-catalog")]
use crate::windows_host_install::{self, StartupPackage};
#[cfg(feature = "windows-host-catalog")]
use crate::windows_task_rights::Rights;
use crate::windows_task_rights::{self, Removed};

const INSPECT_LIMIT: Duration = Duration::from_secs(10);
const HOST_REPLY: Duration = Duration::from_secs(2);
const STOP_REPLY: Duration = Duration::from_secs(50);
#[cfg(feature = "windows-host-catalog")]
const INSTALL_WAIT: Duration = Duration::from_secs(40);
const INSTALL_POLL: Duration = Duration::from_millis(200);
const HOST_EXIT_WAIT: Duration = Duration::from_secs(5);
const OWNER_CONFIRM_WAIT: Duration = Duration::from_secs(15);
const MAX_SESSIONS: u32 = 1024;

#[cfg(feature = "windows-host-catalog")]
struct InstallTarget {
    _package_pin: StartupPackage,
    definition: StartupDefinition,
    task: TaskDefinition,
    /// For a task at the highest run level: the account's package, which the elevated step
    /// copies to the administrator-only folder the definition runs from.
    source: Option<PathBuf>,
}

#[cfg(feature = "windows-host-catalog")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InstallDecision {
    RegisterAndRun,
    ReinstallAndRun,
    RearmAndRun,
    AwaitExisting,
}

#[cfg(feature = "windows-host-catalog")]
fn install_decision(
    receipt: Option<&StartupReceipt>,
    previously_uninstalled: bool,
) -> InstallDecision {
    match receipt.map(StartupReceipt::state) {
        None => InstallDecision::RegisterAndRun,
        Some(StartupState::Stopped) if previously_uninstalled => InstallDecision::ReinstallAndRun,
        Some(StartupState::Stopped) => InstallDecision::RearmAndRun,
        Some(StartupState::Started { .. }) => InstallDecision::AwaitExisting,
    }
}

fn parse_pin(hex: &str) -> io::Result<Sha256Pin> {
    if hex.len() != 64 {
        return Err(unsafe_state("Compiled Windows host pin is invalid."));
    }
    let mut bytes = [0; 32];
    let digits = hex.as_bytes();
    for (index, byte) in bytes.iter_mut().enumerate() {
        let pair = std::str::from_utf8(&digits[index * 2..index * 2 + 2])
            .map_err(|_| unsafe_state("Compiled Windows host pin is invalid."))?;
        *byte = u8::from_str_radix(pair, 16)
            .map_err(|_| unsafe_state("Compiled Windows host pin is invalid."))?;
    }
    Ok(Sha256Pin::from_digest(bytes))
}

#[cfg(feature = "windows-host-catalog")]
impl InstallTarget {
    fn new(
        package: StartupPackage,
        scheduler: &TaskScheduler,
        privileges: Privileges,
    ) -> io::Result<Self> {
        let owned = package
            .host
            .startup_path
            .as_ref()
            .ok_or_else(|| unsafe_state("Verified Windows startup owner is missing."))?;
        let (startup, host, source) = match privileges {
            Privileges::Limited => (owned.clone(), package.host.path.clone(), None),
            Privileges::Highest => {
                let source = owned
                    .parent()
                    .ok_or_else(|| unsafe_state("Verified Windows startup owner is missing."))?;
                let destination =
                    rdx_control::elevated_component_root()
                        .map_err(|_| unsafe_state(words::ELEVATED_FAILED))?
                        .join(source.file_name().ok_or_else(|| {
                            unsafe_state("Verified Windows host path is invalid.")
                        })?);
                (
                    destination.join("rdx-startup.exe"),
                    destination.join("rdx-host.exe"),
                    Some(source.to_path_buf()),
                )
            }
        };
        let name = canonical_task_name()
            .map_err(|_| unsafe_state("Canonical Windows startup task is unavailable."))?;
        let host_pin = parse_pin(&package.host_sha256)?;
        let media_pin = parse_pin(&package.media_sha256)?;
        let arguments = canonical_task_arguments(&host, host_pin, media_pin)
            .map_err(|_| unsafe_state("Verified Windows host path is invalid."))?;
        let definition = StartupDefinition::new(
            name,
            &arguments,
            startup.clone(),
            parse_pin(&package.startup_sha256)?,
            host,
            host_pin,
            media_pin,
        )
        .map_err(|_| unsafe_state("Verified Windows startup definition is invalid."))?;
        let path = startup
            .to_str()
            .ok_or_else(|| unsafe_state("Verified Windows startup path is invalid."))?;
        let task = TaskDefinition::new(
            TaskName::new(name).map_err(|_| unsafe_state("Canonical task name is invalid."))?,
            path,
            &arguments,
            scheduler.account_sid().clone(),
        )
        .map_err(|_| unsafe_state("Verified Windows startup task is invalid."))?
        .with_privileges(privileges);
        Ok(Self {
            _package_pin: package,
            definition,
            task,
            source,
        })
    }

    /// The folder its definition runs from.
    fn destination(&self) -> io::Result<&Path> {
        self.definition
            .startup_path()
            .parent()
            .ok_or_else(|| unsafe_state("Verified Windows startup definition is invalid."))
    }

    /// Copies the package to the administrator-only folder and registers the task at the
    /// highest run level, with administrator rights, before the protected state is touched.
    fn register_elevated(
        &self,
        scheduler: &TaskScheduler,
        rights: Rights,
        output: &mut impl Write,
    ) -> io::Result<()> {
        let source = self
            .source
            .as_deref()
            .ok_or_else(|| unsafe_state(words::ELEVATED_FAILED))?;
        let copy = windows_task_rights::AdminCopy {
            source,
            destination: self.destination()?,
            startup_sha256: hex(self.definition.startup_pin()),
            host_sha256: hex(self.definition.host_pin()),
            media_sha256: hex(self.definition.media_pin()),
        };
        windows_task_rights::install(scheduler, &self.task, &copy, rights, output, || {
            self.recheck(scheduler).is_ok()
        })
    }

    fn recheck(&self, scheduler: &TaskScheduler) -> io::Result<()> {
        let held = verified_recorded_package(&self.definition).map_err(|_| {
            unsafe_state("Windows host package changed. Startup was not confirmed.")
        })?;
        held.recheck().map_err(|_| {
            unsafe_state("Windows host package changed. Startup was not confirmed.")
        })?;
        let task = scheduler
            .read(self.task.name())
            .map_err(|_| unsafe_state("Windows startup task cannot be inspected."))?;
        if !task
            .as_ref()
            .is_some_and(|snapshot| self.task.matches(snapshot))
        {
            return Err(unsafe_state(
                "Windows startup task changed. Startup was not confirmed.",
            ));
        }
        Ok(())
    }
}

fn no_live_host() -> io::Result<()> {
    if WindowsHostClient::connect().is_ok() {
        return Err(unsafe_state(
            "A Windows host already runs in this session. No host was launched.",
        ));
    }
    let name: Vec<u16> = rdx_control::host_pipe_name()
        .map_err(|_| {
            unsafe_state("Windows host absence could not be established. No host was launched.")
        })?
        .encode_utf16()
        .chain(Some(0))
        .collect();
    if unsafe { WaitNamedPipeW(name.as_ptr(), 0) } != 0 {
        return Err(unsafe_state(
            "A Windows host pipe exists. No host was launched.",
        ));
    }
    if unsafe { GetLastError() } != ERROR_FILE_NOT_FOUND {
        return Err(unsafe_state(
            "Windows host absence could not be established. No host was launched.",
        ));
    }
    Ok(())
}

fn wait_for_host_absence() -> io::Result<()> {
    let deadline = Instant::now() + HOST_EXIT_WAIT;
    loop {
        if no_live_host().is_ok() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(unsafe_state(
                "Windows host departure could not be confirmed.",
            ));
        }
        thread::sleep(INSTALL_POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
}

fn wait_for_owner_confirmation(pending: &StartupReceipt) -> bool {
    if !pending.supports_durable_stop_confirmation() {
        return false;
    }
    let deadline = Instant::now() + OWNER_CONFIRM_WAIT;
    loop {
        let Ok(OwnedInstall::ExactOwned(owned)) = resolve() else {
            return false;
        };
        let current = owned.receipt();
        let confirmed = LogonEpoch::current()
            .is_ok_and(|epoch| confirmed_stop_follows(pending, current, &epoch));
        if confirmed {
            return require_active_gui_owner().is_ok() && no_live_host().is_ok();
        }
        if current != pending || Instant::now() >= deadline {
            return false;
        }
        drop(owned);
        thread::sleep(INSTALL_POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
}

#[cfg(feature = "windows-host-catalog")]
fn readiness(
    receipt: &StartupReceipt,
    live: &HostObservation,
    epoch: &LogonEpoch,
) -> Option<(HostTransport, IpAddr)> {
    if receipt.logon_epoch() != epoch || live.snapshot.listener != "listening" {
        return None;
    }
    let StartupState::Started {
        observed: Some(observed),
    } = receipt.state()
    else {
        return None;
    };
    if !matches_observed_host(observed, live) {
        return None;
    }
    let listening = |transport: HostTransport| {
        live.snapshot.endpoints.iter().find(|endpoint| {
            endpoint.transport == transport && endpoint.address.port() == rdx_control::PUBLIC_PORT
        })
    };
    listening(HostTransport::Tailscale)
        .or_else(|| listening(HostTransport::Lan))
        .map(|endpoint| (endpoint.transport, endpoint.address.ip()))
}

#[cfg(feature = "windows-host-catalog")]
fn receipt_continues(initial: &StartupReceipt, current: &StartupReceipt) -> bool {
    if current.definition() != initial.definition()
        || current.logon_epoch() != initial.logon_epoch()
        || !matches!(current.state(), StartupState::Started { .. })
    {
        return false;
    }
    match initial.state() {
        StartupState::Started { observed: None } => true,
        StartupState::Started { observed: Some(_) } => {
            current.generation() == initial.generation() && current.state() == initial.state()
        }
        StartupState::Stopped => false,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OwnershipMismatch {
    MissingStore,
    MissingReceipt,
    MissingTask,
    InvalidStore,
    InvalidReceipt,
    InvalidDefinition,
    ChangedTask,
    ChangedPackage,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InspectError {
    SchedulerUnavailable,
    StoreUnavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MutationEligibility {
    ActiveGuiOwner,
    TokenUnavailable,
    NotActiveGuiLogon,
    AmbiguousGuiLogon,
}

struct WtsBuffer<T>(*mut T);

impl<T> Drop for WtsBuffer<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { WTSFreeMemory(self.0.cast()) };
        }
    }
}

fn session_has_user(session: u32) -> Result<bool, MutationEligibility> {
    let mut raw = std::ptr::null_mut();
    let mut bytes = 0;
    if unsafe {
        WTSQuerySessionInformationW(
            std::ptr::null_mut(),
            session,
            WTSUserName,
            &mut raw,
            &mut bytes,
        )
    } == 0
    {
        return Err(MutationEligibility::AmbiguousGuiLogon);
    }
    let buffer = WtsBuffer(raw);
    if buffer.0.is_null() || !(2..=1024).contains(&bytes) || bytes % 2 != 0 {
        return Err(MutationEligibility::AmbiguousGuiLogon);
    }
    let units = unsafe { std::slice::from_raw_parts(buffer.0, bytes as usize / 2) };
    if units.last() != Some(&0) || units[..units.len() - 1].contains(&0) {
        return Err(MutationEligibility::AmbiguousGuiLogon);
    }
    Ok(units.len() > 1)
}

fn mutation_eligibility() -> MutationEligibility {
    let epoch = match LogonEpoch::current() {
        Ok(epoch) => epoch,
        Err(_) => return MutationEligibility::TokenUnavailable,
    };
    let mut session = 0;
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) } == 0 {
        return MutationEligibility::TokenUnavailable;
    }
    if session == 0 || session != epoch.session() {
        return MutationEligibility::NotActiveGuiLogon;
    }
    let mut raw = std::ptr::null_mut::<WTS_SESSION_INFOW>();
    let mut count = 0;
    if unsafe { WTSEnumerateSessionsW(std::ptr::null_mut(), 0, 1, &mut raw, &mut count) } == 0 {
        return MutationEligibility::AmbiguousGuiLogon;
    }
    let buffer = WtsBuffer(raw);
    if buffer.0.is_null() || count == 0 || count > MAX_SESSIONS {
        return MutationEligibility::AmbiguousGuiLogon;
    }
    let mut found_current = false;
    for item in unsafe { std::slice::from_raw_parts(buffer.0, count as usize) } {
        if item.SessionId == 0 {
            continue;
        }
        let has_user = match session_has_user(item.SessionId) {
            Ok(has_user) => has_user,
            Err(error) => return error,
        };
        if item.SessionId == session {
            if found_current || item.State != WTSActive || !has_user {
                return MutationEligibility::NotActiveGuiLogon;
            }
            found_current = true;
        } else if has_user || item.State != WTSListen {
            return MutationEligibility::AmbiguousGuiLogon;
        }
    }
    if found_current {
        MutationEligibility::ActiveGuiOwner
    } else {
        MutationEligibility::NotActiveGuiLogon
    }
}

/// The signed-in desktop session of this account where this process runs outside it (over
/// SSH, in session 0): the one active session whose user is this account, for `rdx update` to
/// run its move of the host in. None where this process already runs in the active desktop
/// session of its account, or where no session, or more than one, is this account's active
/// desktop. Task Scheduler runs a task of this account only in a session of this account, so
/// the name compared here only picks the session; it does not admit anything.
pub fn desktop_session_elsewhere() -> Option<u32> {
    use windows_sys::Win32::System::WindowsProgramming::GetUserNameW;
    if matches!(mutation_eligibility(), MutationEligibility::ActiveGuiOwner) {
        return None;
    }
    let mut name = [0u16; 257];
    let mut length = name.len() as u32;
    if unsafe { GetUserNameW(name.as_mut_ptr(), &mut length) } == 0 || length < 2 {
        return None;
    }
    let own = &name[..length as usize - 1];
    let mut raw = std::ptr::null_mut::<WTS_SESSION_INFOW>();
    let mut count = 0;
    if unsafe { WTSEnumerateSessionsW(std::ptr::null_mut(), 0, 1, &mut raw, &mut count) } == 0 {
        return None;
    }
    let buffer = WtsBuffer(raw);
    if buffer.0.is_null() || count == 0 || count > MAX_SESSIONS {
        return None;
    }
    let mut found = None;
    for item in unsafe { std::slice::from_raw_parts(buffer.0, count as usize) } {
        if item.SessionId == 0 || item.State != WTSActive {
            continue;
        }
        if session_user(item.SessionId).is_some_and(|user| same_name(&user, own)) {
            if found.is_some() {
                return None;
            }
            found = Some(item.SessionId);
        }
    }
    found
}

/// The user name of `session`, without its end.
fn session_user(session: u32) -> Option<Vec<u16>> {
    let mut raw = std::ptr::null_mut();
    let mut bytes = 0;
    if unsafe {
        WTSQuerySessionInformationW(
            std::ptr::null_mut(),
            session,
            WTSUserName,
            &mut raw,
            &mut bytes,
        )
    } == 0
    {
        return None;
    }
    let buffer = WtsBuffer(raw);
    if buffer.0.is_null() || !(4..=1024).contains(&bytes) || bytes % 2 != 0 {
        return None;
    }
    let units = unsafe { std::slice::from_raw_parts(buffer.0, bytes as usize / 2) };
    let (last, name) = units.split_last()?;
    (*last == 0 && !name.contains(&0)).then(|| name.to_vec())
}

/// Whether two account names are the same, as Windows compares them for ASCII letters.
fn same_name(one: &[u16], other: &[u16]) -> bool {
    let fold = |unit: u16| match unit {
        0x41..=0x5a => unit + 0x20,
        other => other,
    };
    one.len() == other.len() && one.iter().zip(other).all(|(a, b)| fold(*a) == fold(*b))
}

/// The run level of this account's own sign-in task, where one is installed and owned: the
/// highest one means the host runs with administrator rights, which nothing started without
/// Windows' approval prompt can stop and start again.
pub fn sign_in_privileges() -> Option<Privileges> {
    match resolve().ok()? {
        OwnedInstall::ExactOwned(owned) => Some(owned.privileges()),
        _ => None,
    }
}

/// Checks whether this process can perform an owner-scoped startup mutation.
/// This is independent of the installed-state classification.
pub fn require_active_gui_owner() -> Result<(), MutationEligibility> {
    match mutation_eligibility() {
        MutationEligibility::ActiveGuiOwner => Ok(()),
        blocked => Err(blocked),
    }
}

pub struct PreviouslyUninstalled {
    _guard: StartupInspectGuard,
    receipt: StartupReceipt,
}

impl PreviouslyUninstalled {
    pub fn receipt(&self) -> &StartupReceipt {
        &self.receipt
    }
}

pub struct ExactOwned {
    _guard: StartupInspectGuard,
    receipt: StartupReceipt,
    definition: StartupDefinition,
    package: RecordedPackage,
    /// The run level the sign-in task is registered at.
    privileges: Privileges,
}

impl ExactOwned {
    pub fn receipt(&self) -> &StartupReceipt {
        &self.receipt
    }

    pub fn definition(&self) -> &StartupDefinition {
        &self.definition
    }

    pub fn privileges(&self) -> Privileges {
        self.privileges
    }

    pub fn recheck_package(&self) -> Result<(), OwnershipMismatch> {
        self.package
            .recheck()
            .map_err(|_| OwnershipMismatch::ChangedPackage)
    }
}

pub enum OwnedInstall {
    Absent,
    PreviouslyUninstalled(Box<PreviouslyUninstalled>),
    ExactOwned(Box<ExactOwned>),
    Inconsistent(OwnershipMismatch),
}

fn expected_definition(receipt: &StartupReceipt) -> Option<(StartupDefinition, String)> {
    let stored = receipt.definition();
    let name = canonical_task_name().ok()?;
    let arguments =
        canonical_task_arguments(stored.host_path(), stored.host_pin(), stored.media_pin()).ok()?;
    let expected = StartupDefinition::new(
        name,
        &arguments,
        stored.startup_path().to_path_buf(),
        stored.startup_pin(),
        stored.host_path().to_path_buf(),
        stored.host_pin(),
        stored.media_pin(),
    )
    .ok()?;
    (expected == *stored).then_some((expected, arguments))
}

fn scheduler_definition(
    scheduler: &TaskScheduler,
    definition: &StartupDefinition,
    arguments: &str,
) -> Option<TaskDefinition> {
    let name = TaskName::new(definition.task_name()).ok()?;
    let path = definition.startup_path().to_str()?;
    TaskDefinition::new(name, path, arguments, scheduler.account_sid().clone()).ok()
}

/// The run level of `snapshot` when it is the owned task of `definition`, at either level. A
/// task at the highest run level is owned only while it runs the administrator-only copy (the
/// package verification reads that the copy is administrator-only), and a limited one only
/// while it runs the account's own package.
fn owned_privileges(
    scheduler: &TaskScheduler,
    snapshot: &TaskSnapshot,
    definition: &StartupDefinition,
    arguments: &str,
) -> Option<Privileges> {
    scheduler_definition(scheduler, definition, arguments)?
        .matching_privileges(snapshot)
        .filter(|privileges| {
            (*privileges == Privileges::Highest) == runs_from_admin_copy(definition)
        })
}

#[cfg(feature = "windows-host-catalog")]
/// Whether `definition` runs the package `catalog` pins.
fn runs_catalog_package(
    catalog: &windows_host_install::StartupCatalog,
    definition: &StartupDefinition,
) -> io::Result<bool> {
    let [startup, host, media] = catalog.pins()?;
    Ok(parse_pin(startup)? == definition.startup_pin()
        && parse_pin(host)? == definition.host_pin()
        && parse_pin(media)? == definition.media_pin())
}

#[cfg(feature = "windows-host-catalog")]
fn hex(pin: Sha256Pin) -> String {
    pin.bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn is_task_owned(
    scheduler: &TaskScheduler,
    snapshot: &TaskSnapshot,
    definition: &StartupDefinition,
    arguments: &str,
) -> bool {
    owned_privileges(scheduler, snapshot, definition, arguments).is_some()
}

fn current_task_is_owned(definition: &StartupDefinition, arguments: &str) -> io::Result<bool> {
    let scheduler = TaskScheduler::connect()
        .map_err(|_| unsafe_state("Task Scheduler is unavailable. No host was stopped."))?;
    let name = TaskName::new(definition.task_name())
        .map_err(|_| unsafe_state("Installed task name is invalid. No host was stopped."))?;
    let task = scheduler
        .read(&name)
        .map_err(|_| unsafe_state("Installed task cannot be inspected. No host was stopped."))?;
    Ok(task
        .as_ref()
        .is_some_and(|task| is_task_owned(&scheduler, task, definition, arguments)))
}

fn store_fault(error: StartupError) -> Result<OwnedInstall, InspectError> {
    match error {
        StartupError::Io | StartupError::Timeout => Err(InspectError::StoreUnavailable),
        _ => Ok(OwnedInstall::Inconsistent(OwnershipMismatch::InvalidStore)),
    }
}

/// Inspects the current account's installed startup without changing task or receipt state.
/// This inspection is advisory. Later writes require a fresh write-capable lock and
/// task, receipt, package, and active-GUI-owner validation under that lock.
pub fn resolve() -> Result<OwnedInstall, InspectError> {
    let scheduler = TaskScheduler::connect().map_err(|_| InspectError::SchedulerUnavailable)?;
    let name = canonical_task_name()
        .ok()
        .and_then(|name| TaskName::new(name).ok())
        .ok_or(InspectError::SchedulerUnavailable)?;
    let store = match StartupStore::open_existing() {
        Ok(store) => store,
        Err(error) => return store_fault(error),
    };
    let Some(store) = store else {
        let task = scheduler
            .read(&name)
            .map_err(|_| InspectError::SchedulerUnavailable)?;
        match StartupStore::open_existing() {
            Ok(None) => {}
            Ok(Some(_)) => {
                return Ok(OwnedInstall::Inconsistent(OwnershipMismatch::InvalidStore));
            }
            Err(error) => return store_fault(error),
        }
        return Ok(match task {
            None => OwnedInstall::Absent,
            Some(_) => OwnedInstall::Inconsistent(OwnershipMismatch::MissingStore),
        });
    };
    let guard = match store.inspect(Instant::now() + INSPECT_LIMIT) {
        Ok(guard) => guard,
        Err(error) => return store_fault(error),
    };
    let receipt = match guard.read() {
        Ok(Some(receipt)) => receipt,
        Ok(None) => {
            return Ok(OwnedInstall::Inconsistent(
                OwnershipMismatch::MissingReceipt,
            ))
        }
        Err(_) => {
            return Ok(OwnedInstall::Inconsistent(
                OwnershipMismatch::InvalidReceipt,
            ))
        }
    };
    let Some((definition, arguments)) = expected_definition(&receipt) else {
        return Ok(OwnedInstall::Inconsistent(
            OwnershipMismatch::InvalidDefinition,
        ));
    };
    let task = scheduler
        .read(&name)
        .map_err(|_| InspectError::SchedulerUnavailable)?;
    let Some(task) = task else {
        return Ok(match receipt.state() {
            StartupState::Stopped => {
                OwnedInstall::PreviouslyUninstalled(Box::new(PreviouslyUninstalled {
                    receipt,
                    _guard: guard,
                }))
            }
            StartupState::Started { .. } => {
                OwnedInstall::Inconsistent(OwnershipMismatch::MissingTask)
            }
        });
    };
    if !is_task_owned(&scheduler, &task, &definition, &arguments) {
        return Ok(OwnedInstall::Inconsistent(OwnershipMismatch::ChangedTask));
    }
    let package = match verified_recorded_package(&definition) {
        Ok(package) => package,
        Err(_) => {
            return Ok(OwnedInstall::Inconsistent(
                OwnershipMismatch::ChangedPackage,
            ))
        }
    };
    if guard.read().ok().flatten().as_ref() != Some(&receipt) {
        return Ok(OwnedInstall::Inconsistent(
            OwnershipMismatch::InvalidReceipt,
        ));
    }
    let current_task = scheduler
        .read(&name)
        .map_err(|_| InspectError::SchedulerUnavailable)?;
    let Some(privileges) = current_task
        .as_ref()
        .and_then(|snapshot| owned_privileges(&scheduler, snapshot, &definition, &arguments))
    else {
        return Ok(OwnedInstall::Inconsistent(OwnershipMismatch::ChangedTask));
    };
    if package.recheck().is_err() {
        return Ok(OwnedInstall::Inconsistent(
            OwnershipMismatch::ChangedPackage,
        ));
    }
    Ok(OwnedInstall::ExactOwned(Box::new(ExactOwned {
        receipt,
        definition,
        package,
        privileges,
        _guard: guard,
    })))
}

fn unsafe_state(message: &'static str) -> io::Error {
    io::Error::other(message)
}

#[cfg(feature = "windows-host-catalog")]
fn install_receipt(
    store: &StartupStore,
    scheduler: &TaskScheduler,
    target: &InstallTarget,
    expected: Option<&StartupReceipt>,
    previously_uninstalled: bool,
    pre_registered: bool,
) -> io::Result<(InstallDecision, StartupReceipt)> {
    let guard = store.lock(Instant::now() + INSPECT_LIMIT).map_err(|_| {
        unsafe_state("Protected startup state could not be locked. No host was launched.")
    })?;
    let current = guard
        .read()
        .map_err(|_| unsafe_state("Protected startup receipt is invalid. No host was launched."))?;
    if current.as_ref() != expected {
        return Err(unsafe_state(
            "Windows startup state changed. No host was launched.",
        ));
    }
    require_active_gui_owner()
        .map_err(|_| unsafe_state("Active GUI ownership changed. No host was launched."))?;
    let decision = install_decision(current.as_ref(), previously_uninstalled);
    match decision {
        InstallDecision::RegisterAndRun => {
            ensure_absent_unless(scheduler, target, pre_registered)?;
            no_live_host()?;
            register_unless(scheduler, target, pre_registered)?;
            target.recheck(scheduler)?;
            let receipt = guard
                .new_receipt(target.definition.clone(), StartupState::Started { observed: None })
                .map_err(|_| unsafe_state("Windows startup receipt could not be prepared. Registered task requires inspection."))?;
            guard.write(&receipt)
                .map_err(|_| unsafe_state("Windows startup receipt could not be saved. Registered task requires inspection."))?;
            Ok((decision, receipt))
        }
        InstallDecision::ReinstallAndRun => {
            let previous = current.as_ref().ok_or_else(|| {
                unsafe_state("Protected startup receipt disappeared. No host was launched.")
            })?;
            // A confirmed removal may be followed by any package this catalog pins; the
            // install verifies its own package below.
            if !confirmed_stop_matches(previous, previous.logon_epoch()) {
                return Err(unsafe_state(
                    "Previously removed startup cannot be verified. No host was launched.",
                ));
            }
            ensure_absent_unless(scheduler, target, pre_registered)?;
            no_live_host()?;
            let package = verified_recorded_package(&target.definition).map_err(|_| {
                unsafe_state("Previously installed host package changed. No host was launched.")
            })?;
            package.recheck().map_err(|_| {
                unsafe_state("Previously installed host package changed. No host was launched.")
            })?;
            register_unless(scheduler, target, pre_registered)?;
            target.recheck(scheduler)?;
            let receipt = guard.new_receipt(target.definition.clone(), StartupState::Started { observed: None })
                .map_err(|_| unsafe_state("Windows startup receipt could not be prepared. Registered task requires inspection."))?;
            guard.replace_after_explicit_install(&target.definition, &receipt)
                .map_err(|_| unsafe_state("Previously removed startup could not be registered. Registered task requires inspection."))?;
            Ok((decision, receipt))
        }
        InstallDecision::RearmAndRun | InstallDecision::AwaitExisting => {
            let previous = current.as_ref().ok_or_else(|| {
                unsafe_state("Protected startup receipt disappeared. No host was launched.")
            })?;
            if previous.definition() != &target.definition {
                return Err(unsafe_state(
                    "Installed Windows package differs from this catalog. No host was launched.",
                ));
            }
            target.recheck(scheduler)?;
            if decision == InstallDecision::AwaitExisting {
                return Ok((decision, previous.clone()));
            }
            no_live_host()?;
            target.recheck(scheduler)?;
            let receipt = guard
                .new_receipt(
                    target.definition.clone(),
                    StartupState::Started { observed: None },
                )
                .map_err(|_| {
                    unsafe_state(
                        "Windows startup receipt could not be prepared. No host was launched.",
                    )
                })?;
            guard
                .replace_after_explicit_install(&target.definition, &receipt)
                .map_err(|_| {
                    unsafe_state("Stopped startup could not be rearmed. No host was launched.")
                })?;
            Ok((decision, receipt))
        }
    }
}

/// Before a registration: no task of the canonical name exists, unless this install
/// registered it itself (`pre_registered`, a task at the highest run level, registered with
/// administrator rights before the protected lock was taken); the recheck that follows the
/// registration confirms that task is exactly this install's.
#[cfg(feature = "windows-host-catalog")]
fn ensure_absent_unless(
    scheduler: &TaskScheduler,
    target: &InstallTarget,
    pre_registered: bool,
) -> io::Result<()> {
    if pre_registered {
        return Ok(());
    }
    if scheduler
        .read(target.task.name())
        .map_err(|_| unsafe_state("Windows startup task cannot be inspected."))?
        .is_some()
    {
        return Err(unsafe_state(
            "Canonical Windows startup task appeared. No host was launched.",
        ));
    }
    Ok(())
}

#[cfg(feature = "windows-host-catalog")]
fn register_unless(
    scheduler: &TaskScheduler,
    target: &InstallTarget,
    pre_registered: bool,
) -> io::Result<()> {
    if pre_registered {
        return Ok(());
    }
    if scheduler.register_if_absent(&target.task).map_err(|_| {
        unsafe_state("Windows startup task registration failed. Startup is not confirmed.")
    })? != Registration::Created
    {
        return Err(unsafe_state(
            "Canonical Windows startup task appeared. Startup is not confirmed.",
        ));
    }
    Ok(())
}

/// The run level sign-in startup is to have: the one a flag chose, else the one the
/// installed task has, so a later `--daemon` keeps the choice. A removed task leaves no
/// choice behind: the next install is limited unless it says otherwise.
#[cfg(feature = "windows-host-catalog")]
fn chosen_privileges(elevation: Option<bool>, installed: Option<Privileges>) -> Privileges {
    match elevation {
        Some(true) => Privileges::Highest,
        Some(false) => Privileges::Limited,
        None => installed.unwrap_or(Privileges::Limited),
    }
}

/// Why the installed task is removed and set up again before this install: it runs at the
/// other run level, or another package than this build's catalog.
#[cfg(feature = "windows-host-catalog")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Replacement {
    RunLevel,
    Package,
}

/// What asked for the install: `rdx host --daemon`, which may replace an installed task,
/// or `rdx host --detach`, which only starts the installed one.
#[cfg(feature = "windows-host-catalog")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InstallRequest {
    Daemon,
    StartInstalled,
}

#[cfg(feature = "windows-host-catalog")]
fn replacement(
    installed: Option<Privileges>,
    chosen: Privileges,
    runs_catalog_package: bool,
    request: InstallRequest,
) -> Result<Option<Replacement>, &'static str> {
    match (installed, request) {
        (Some(from), _) if from != chosen => Ok(Some(Replacement::RunLevel)),
        (Some(_), InstallRequest::Daemon) if !runs_catalog_package => {
            Ok(Some(Replacement::Package))
        }
        (Some(_), InstallRequest::StartInstalled) if !runs_catalog_package => {
            Err(words::STARTUP_OTHER_BUILD)
        }
        _ => Ok(None),
    }
}

/// The line under the join line that says how the host that answered runs, by its own
/// process token: with administrator rights always, and without them or unread only where
/// the task asked for them.
#[cfg(feature = "windows-host-catalog")]
fn rights_line(privileges: Privileges, elevated: Option<bool>) -> Option<&'static str> {
    match (elevated, privileges) {
        (Some(true), _) => Some(rdx_words::host::HOSTING_ELEVATED),
        (Some(false), Privileges::Highest) => Some(rdx_words::host::STATUS_NOT_ELEVATED),
        (None, Privileges::Highest) => Some(rdx_words::host::STATUS_ELEVATION_UNREAD),
        (_, Privileges::Limited) => None,
    }
}

#[cfg(feature = "windows-host-catalog")]
fn exact_install() -> io::Result<ExactOwned> {
    match resolve().map_err(|_| {
        unsafe_state("Windows startup state cannot be inspected. Readiness is unconfirmed.")
    })? {
        OwnedInstall::ExactOwned(exact) => Ok(*exact),
        _ => Err(unsafe_state(
            "Windows startup ownership changed. Readiness is unconfirmed.",
        )),
    }
}

#[cfg(feature = "windows-host-catalog")]
fn wait_for_install(
    receipt: &StartupReceipt,
    target: &InstallTarget,
    scheduler: &TaskScheduler,
) -> io::Result<(
    (HostTransport, IpAddr),
    rdx_control::HostInstance,
    Option<bool>,
)> {
    let deadline = Instant::now() + INSTALL_WAIT;
    loop {
        require_active_gui_owner().map_err(|_| {
            unsafe_state("Active GUI ownership changed. Startup readiness is unconfirmed.")
        })?;
        let epoch = LogonEpoch::current()
            .map_err(|_| unsafe_state("Current Windows logon cannot be verified."))?;
        if receipt.logon_epoch() != &epoch {
            return Err(unsafe_state(
                "Windows logon changed. Startup readiness is unconfirmed.",
            ));
        }
        target.recheck(scheduler)?;
        let current = exact_install()?.receipt().clone();
        if !receipt_continues(receipt, &current) {
            return Err(unsafe_state(
                "Windows startup receipt changed. Readiness is unconfirmed.",
            ));
        }
        if let Ok(mut client) = WindowsHostClient::connect() {
            if let Ok(live) = client.inspect(HOST_REPLY) {
                if let Some(address) = readiness(&current, &live, &epoch) {
                    let latest = exact_install()?;
                    if !receipt_continues(receipt, latest.receipt()) {
                        return Err(unsafe_state(
                            "Windows startup receipt changed. Readiness is unconfirmed.",
                        ));
                    }
                    require_active_gui_owner().map_err(|_| {
                        unsafe_state(
                            "Active GUI ownership changed. Startup readiness is unconfirmed.",
                        )
                    })?;
                    let latest_epoch = LogonEpoch::current()
                        .map_err(|_| unsafe_state("Current Windows logon cannot be verified."))?;
                    if latest_epoch != epoch {
                        return Err(unsafe_state(
                            "Windows logon changed. Startup readiness is unconfirmed.",
                        ));
                    }
                    target.recheck(scheduler)?;
                    if readiness(latest.receipt(), &live, &latest_epoch) == Some(address) {
                        // Read from the very host that answered, over the same connection.
                        let elevated = client.runs_elevated().ok();
                        return Ok((address, live.instance, elevated));
                    }
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(unsafe_state("Windows startup is registered, but an authenticated listening host was not confirmed."));
        }
        thread::sleep(INSTALL_POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// Registers the pinned startup owner and reports success only after its exact host is observed.
/// `elevation` is `--elevated` (true) or `--no-elevated` (false): the run level of the task,
/// changed when one is installed at the other level. None keeps the installed one. An explicit
/// flag is written to `host-elevation.json` immediately before the task changes. A refusal
/// before that leaves the file alone, and a failed write leaves the task as it is. An installed
/// task of another build is replaced by this build's. With `Invitations::Request` it ends with
/// a pairing code of the host it started, which the host gives this command.
#[cfg(feature = "windows-host-catalog")]
pub fn install(
    output: &mut impl Write,
    elevation: Option<bool>,
    invitations: Invitations,
) -> io::Result<()> {
    install_for(output, elevation, InstallRequest::Daemon, invitations)
}

/// Starts the installed sign-in host for `rdx host --detach`, as `rdx host --daemon` does,
/// but never replaces it: a task of another build is refused, naming `--daemon`.
#[cfg(feature = "windows-host-catalog")]
pub fn start_installed(output: &mut impl Write, invitations: Invitations) -> io::Result<()> {
    install_for(output, None, InstallRequest::StartInstalled, invitations)
}

#[cfg(feature = "windows-host-catalog")]
fn install_for(
    output: &mut impl Write,
    elevation: Option<bool>,
    request: InstallRequest,
    invitations: Invitations,
) -> io::Result<()> {
    let catalog = windows_host_install::startup_catalog()?;
    require_active_gui_owner().map_err(|_| unsafe_state(words::STARTUP_NEEDS_DESKTOP_INSTALL))?;
    let scheduler = TaskScheduler::connect().map_err(|_| {
        unsafe_state("Task Scheduler is unavailable. No startup changes were made.")
    })?;
    let inspected = resolve().map_err(|_| {
        unsafe_state("Windows startup ownership cannot be inspected. No startup changes were made.")
    })?;
    let (installed, is_catalog_package) = match &inspected {
        OwnedInstall::ExactOwned(exact) => (
            Some(exact.privileges()),
            runs_catalog_package(&catalog, exact.definition())?,
        ),
        _ => (None, true),
    };
    let privileges = chosen_privileges(elevation, installed);
    let replace =
        replacement(installed, privileges, is_catalog_package, request).map_err(unsafe_state)?;
    // Whether administrator rights can be had is settled before anything changes.
    let rights = if privileges == Privileges::Highest
        && (installed != Some(privileges) || replace.is_some())
    {
        Some(windows_task_rights::rights().map_err(unsafe_state)?)
    } else {
        None
    };
    let chosen = Chosen {
        privileges,
        rights,
        invitations,
        elevation,
    };
    match replace {
        None => install_at(output, catalog, &scheduler, inspected, chosen),
        Some(replace) => {
            drop(inspected);
            replace_installed(output, &catalog, &scheduler, replace, chosen)
        }
    }
}

/// What an install was asked for besides its package: the run level of its task, how to
/// register a task at the highest one where it registers one, and whether it shows a code.
#[cfg(feature = "windows-host-catalog")]
#[derive(Clone, Copy)]
struct Chosen {
    privileges: Privileges,
    rights: Option<Rights>,
    invitations: Invitations,
    elevation: Option<bool>,
}

/// Replaces the installed task, at another run level or of another build: a removal
/// (stopping the host it started) and an install of this catalog's package. Everything that
/// can fail without changing anything comes first, so such a failure leaves the installed
/// task as it was: this catalog's package is published and verified, and the task that runs
/// it is built.
#[cfg(feature = "windows-host-catalog")]
fn replace_installed(
    output: &mut impl Write,
    catalog: &windows_host_install::StartupCatalog,
    scheduler: &TaskScheduler,
    replace: Replacement,
    chosen: Chosen,
) -> io::Result<()> {
    let package = catalog.acquire(&mut || {
        require_active_gui_owner()
            .map_err(|_| unsafe_state("Active GUI ownership changed during host acquisition."))
    })?;
    let target = InstallTarget::new(package, scheduler, chosen.privileges)?;
    let (announce, incomplete) = match replace {
        Replacement::RunLevel => (words::ELEVATED_SWITCHING, words::ELEVATED_SWITCH_INCOMPLETE),
        Replacement::Package => (words::STARTUP_UPDATING, words::STARTUP_UPDATE_INCOMPLETE),
    };
    writeln!(output, "{announce}")?;
    if let Some(on) = chosen.elevation {
        rdx_session::access::elevation::set_installed(on)?;
    }
    let installed = (|| {
        remove_owned(output)?;
        let inspected = resolve().map_err(|_| {
            unsafe_state("Windows startup ownership cannot be inspected. Startup is not confirmed.")
        })?;
        let OwnedInstall::PreviouslyUninstalled(previous) = inspected else {
            return Err(unsafe_state(
                "Windows startup ownership changed. Startup is not confirmed.",
            ));
        };
        let receipt = removed_receipt(*previous)?;
        register_and_run(output, scheduler, target, Some(receipt), true, chosen)
    })();
    installed.map_err(|error| {
        if matches!(resolve(), Ok(OwnedInstall::ExactOwned(_))) {
            error
        } else {
            io::Error::other(format!("{error} {incomplete}"))
        }
    })
}

/// The receipt of a confirmed removal, which an install may follow with any package of its
/// task, once no host runs.
#[cfg(feature = "windows-host-catalog")]
fn removed_receipt(previous: PreviouslyUninstalled) -> io::Result<StartupReceipt> {
    let receipt = previous.receipt().clone();
    drop(previous);
    if !confirmed_stop_matches(&receipt, receipt.logon_epoch()) {
        return Err(unsafe_state(
            "Previously removed startup cannot be verified. No startup changes were made.",
        ));
    }
    no_live_host()?;
    Ok(receipt)
}

/// The install itself, where nothing installed is replaced. `rights` is how to register a
/// task at the highest run level, when this install registers one.
#[cfg(feature = "windows-host-catalog")]
fn install_at(
    output: &mut impl Write,
    catalog: windows_host_install::StartupCatalog,
    scheduler: &TaskScheduler,
    inspected: OwnedInstall,
    chosen: Chosen,
) -> io::Result<()> {
    let (expected, package, previously_uninstalled) = match inspected {
        OwnedInstall::Absent => {
            no_live_host()?;
            let package = catalog.acquire(&mut || {
                require_active_gui_owner().map_err(|_| {
                    unsafe_state("Active GUI ownership changed during host acquisition.")
                })
            })?;
            (None, package, false)
        }
        OwnedInstall::ExactOwned(exact) => {
            let receipt = exact.receipt().clone();
            drop(exact);
            (Some(receipt), catalog.existing()?, false)
        }
        OwnedInstall::PreviouslyUninstalled(previous) => {
            let receipt = removed_receipt(*previous)?;
            let package = catalog.acquire(&mut || {
                require_active_gui_owner().map_err(|_| {
                    unsafe_state("Active GUI ownership changed during host acquisition.")
                })
            })?;
            (Some(receipt), package, true)
        }
        OwnedInstall::Inconsistent(_) => {
            return Err(unsafe_state(
                "Windows startup ownership is inconsistent. No startup changes were made.",
            ));
        }
    };
    let target = InstallTarget::new(package, scheduler, chosen.privileges)?;
    if !previously_uninstalled
        && expected
            .as_ref()
            .is_some_and(|receipt| receipt.definition() != &target.definition)
    {
        return Err(unsafe_state(
            "Installed Windows package differs from this catalog. No startup changes were made.",
        ));
    }
    if let Some(on) = chosen.elevation {
        rdx_session::access::elevation::set_installed(on)?;
    }
    register_and_run(
        output,
        scheduler,
        target,
        expected,
        previously_uninstalled,
        chosen,
    )
}

/// Registers `target` and starts its host, after `expected`, the receipt this install
/// follows: a confirmed removal (`previously_uninstalled`), which any package this catalog
/// pins may follow (the task name is the channel's own either way), or an installed task,
/// which only exactly the same definition may.
#[cfg(feature = "windows-host-catalog")]
fn register_and_run(
    output: &mut impl Write,
    scheduler: &TaskScheduler,
    target: InstallTarget,
    expected: Option<StartupReceipt>,
    previously_uninstalled: bool,
    chosen: Chosen,
) -> io::Result<()> {
    let Chosen {
        privileges,
        rights,
        invitations,
        elevation: _,
    } = chosen;
    // A task at the highest run level is registered before the protected state is touched.
    // A declined approval leaves that state unchanged.
    let pre_registered = match rights {
        Some(rights) if !previously_owned(expected.as_ref(), previously_uninstalled) => {
            target.register_elevated(scheduler, rights, output)?;
            Some(rights)
        }
        _ => None,
    };
    let recorded = (|| {
        super::windows_firewall::admit_before_listening(
            target.definition.host_path(),
            true,
            output,
            &mut || Ok(()),
        )?;
        let store = if expected.is_some() {
            StartupStore::open_existing()
                .map_err(|_| {
                    unsafe_state("Protected startup state cannot be opened. No host was launched.")
                })?
                .ok_or_else(|| {
                    unsafe_state("Protected startup state disappeared. No host was launched.")
                })?
        } else {
            StartupStore::create_installed().map_err(|_| {
                unsafe_state("Protected startup state could not be created. No host was launched.")
            })?
        };
        install_receipt(
            &store,
            scheduler,
            &target,
            expected.as_ref(),
            previously_uninstalled,
            pre_registered.is_some(),
        )
    })();
    // Until the receipt records it, a task this install registered is no install's: it is
    // removed again, and what remains is said.
    let (decision, receipt) = match (recorded, pre_registered) {
        (Ok(recorded), _) => recorded,
        (Err(error), Some(rights)) => {
            return Err(roll_back(error, scheduler, &target, rights, output))
        }
        (Err(error), None) => return Err(error),
    };
    // The protected receipt lock must be released before Task Scheduler runs the owner.
    if decision != InstallDecision::AwaitExisting {
        require_active_gui_owner().map_err(|_| {
            unsafe_state("Active GUI ownership changed. Startup is registered but not launched.")
        })?;
        target.recheck(scheduler)?;
        scheduler
            .run_owned(&target.task, receipt.logon_epoch().session())
            .map_err(|_| {
                unsafe_state(
                    "Windows startup is registered, but Task Scheduler did not confirm launch.",
                )
            })?;
        writeln!(
            output,
            "Startup registered. Waiting for the authenticated host..."
        )?;
    } else {
        writeln!(output, "Checking the existing installed host...")?;
    }
    let ((transport, address), instance, elevated) =
        wait_for_install(&receipt, &target, scheduler)?;
    let join = match transport {
        HostTransport::Tailscale => super::host_banner::SelfName::lookup().target(address),
        HostTransport::Lan => address.to_string(),
    };
    let join_line = super::host_banner::join_line(transport, &join);
    writeln!(
        output,
        "Hosting this PC now and at every sign-in.\n{join_line}"
    )?;
    if let Some(line) = rights_line(privileges, elevated) {
        writeln!(output, "{line}")?;
    }
    // Under a Tailscale join line: who that host lets in over Tailscale.
    if transport == HostTransport::Tailscale {
        writeln!(output, "{}", super::host_access::banner(instance.as_str()))?;
    }
    writeln!(output, "{}", super::windows_host::HOSTED_CAPABILITIES)?;
    match super::windows_firewall::inspect(target.definition.host_path()) {
        Some(inbound) => {
            if let Some(advice) = super::windows_firewall::startup_guidance(&inbound) {
                writeln!(output, "{advice}")?;
            }
        }
        None => writeln!(output, "Windows Defender Firewall settings could not be read; other devices may be unable to connect.")?,
    }
    super::windows_host::installed_code(output, &instance, &join_line, invitations)?;
    writeln!(output, "{INSTALLED_FOOTER}")
}

/// Removes the task at the highest run level, and its administrator-only copy, that
/// `target`'s install registered before its receipt failed, and says so after `error`.
#[cfg(feature = "windows-host-catalog")]
fn roll_back(
    error: io::Error,
    scheduler: &TaskScheduler,
    target: &InstallTarget,
    rights: Rights,
    output: &mut impl Write,
) -> io::Error {
    let undone = target.destination().and_then(|destination| {
        let removed =
            windows_task_rights::remove(scheduler, &target.task, destination, rights, output)?;
        confirm_removed(scheduler, &target.task)?;
        Ok((removed, destination.to_path_buf()))
    });
    let said = match undone {
        Ok((Removed::Fully, _)) => words::ELEVATED_ROLLED_BACK.to_owned(),
        Ok((Removed::CopyRetained, destination)) => format!(
            "{} {}",
            words::ELEVATED_ROLLED_BACK,
            words::copy_retained(&destination.display().to_string())
        ),
        Err(_) => words::ELEVATED_ROLLBACK_FAILED.to_owned(),
    };
    io::Error::other(format!("{error} {said}"))
}

/// Whether the install starts from a task that is registered already: an installed one, of
/// which the receipt is the record. Absent and removed startup have none.
#[cfg(feature = "windows-host-catalog")]
fn previously_owned(expected: Option<&StartupReceipt>, previously_uninstalled: bool) -> bool {
    expected.is_some() && !previously_uninstalled
}

/// The installed host gives a later command a new pairing code (`rdx host up`, `c` in
/// `rdx tui`), as it gave this one.
#[cfg(feature = "windows-host-catalog")]
const INSTALLED_FOOTER: &str = "For a new pairing code later, run rdx host up or press c in rdx tui. Stop with rdx host down; stop starting at sign-in with rdx host --daemon-remove.";

/// Whether sign-in startup is installed, so `host --detach` should run that host instead.
#[cfg(feature = "windows-host-catalog")]
pub fn startup_installed() -> bool {
    matches!(resolve(), Ok(OwnedInstall::ExactOwned(_)))
}

/// For `rdx doctor`, which starts and changes nothing: the host copy sign-in startup runs
/// when it runs the administrator-only one in `Program Files` (the task at the highest run
/// level that `resolve` accepts, which has verified the copy as RDX's own). `None` when startup
/// is not installed, runs the account's own package, or cannot be read as owned: the account's
/// own host is then what a start runs. Otherwise whether the copy is the package this build
/// pins; another build's copy is an error. Reads the task, so call it from the long-lived
/// thread that holds the Task Scheduler connection, as `starts_at_sign_in` is.
#[cfg(feature = "windows-host-catalog")]
pub(crate) fn elevated_host() -> Option<io::Result<()>> {
    let Ok(OwnedInstall::ExactOwned(owned)) = resolve() else {
        return None;
    };
    if owned.privileges() != Privileges::Highest {
        return None;
    }
    let pinned = windows_host_install::startup_catalog()
        .and_then(|catalog| runs_catalog_package(&catalog, owned.definition()));
    Some(match pinned {
        Ok(true) => Ok(()),
        Ok(false) => Err(unsafe_state(
            "Sign-in startup runs the administrator copy of another build of RDX.",
        )),
        Err(error) => Err(error),
    })
}

/// What sign-in startup's own record says of a host that answers on this computer.
#[cfg(feature = "windows-host-catalog")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartedHost {
    /// Startup is not installed for this account, so it started no host.
    NotInstalled,
    /// Startup is installed and its record names this very host, by process and instance:
    /// the one its owner started and saw answer.
    This,
    /// Startup is installed and its record names another host or none: it is stopped, or
    /// it has not seen the host it started answer yet.
    Other,
}

/// Which of them the host `live` is. None when the installation could not be read as
/// either: Task Scheduler or the protected record gave no answer, or the two disagree.
#[cfg(feature = "windows-host-catalog")]
pub fn started_host(live: &HostObservation) -> Option<StartedHost> {
    match resolve().ok()? {
        OwnedInstall::Absent | OwnedInstall::PreviouslyUninstalled(_) => {
            Some(StartedHost::NotInstalled)
        }
        OwnedInstall::ExactOwned(owned) => Some(started_by(owned.receipt().state(), live)),
        OwnedInstall::Inconsistent(_) => None,
    }
}

#[cfg(feature = "windows-host-catalog")]
fn started_by(state: &StartupState, live: &HostObservation) -> StartedHost {
    match state {
        StartupState::Started {
            observed: Some(host),
        } if matches_observed_host(host, live) => StartedHost::This,
        _ => StartedHost::Other,
    }
}

fn locked_exact_receipt(
    inspected: &StartupReceipt,
) -> io::Result<(StartupGuard, StartupDefinition, String, RecordedPackage)> {
    let store = StartupStore::open_existing()
        .map_err(|_| unsafe_state("Protected startup state is unavailable. No host was stopped."))?
        .ok_or_else(|| unsafe_state("Protected startup state disappeared. No host was stopped."))?;
    let guard = store.lock(Instant::now() + INSPECT_LIMIT).map_err(|_| {
        unsafe_state("Protected startup state could not be locked. No host was stopped.")
    })?;
    let receipt = guard
        .read()
        .map_err(|_| unsafe_state("Protected startup receipt is invalid. No host was stopped."))?
        .ok_or_else(|| {
            unsafe_state("Protected startup receipt is missing. No host was stopped.")
        })?;
    if &receipt != inspected {
        return Err(unsafe_state(
            "Installed host state changed. No host was stopped.",
        ));
    }
    let (definition, arguments) = expected_definition(&receipt).ok_or_else(|| {
        unsafe_state("Installed host definition is invalid. No host was stopped.")
    })?;
    if !current_task_is_owned(&definition, &arguments)? {
        return Err(unsafe_state("Installed task changed. No host was stopped."));
    }
    let package = verified_recorded_package(&definition)
        .map_err(|_| unsafe_state("Installed host package changed. No host was stopped."))?;
    if guard.read().ok().flatten().as_ref() != Some(&receipt)
        || !current_task_is_owned(&definition, &arguments)?
        || package.recheck().is_err()
    {
        return Err(unsafe_state(
            "Installed host ownership changed. No host was stopped.",
        ));
    }
    Ok((guard, definition, arguments, package))
}

fn matches_observed_host(observed: &ObservedHost, live: &HostObservation) -> bool {
    observed.pid() == live.process_id && observed.instance() == &live.instance
}

#[derive(Clone, Copy)]
enum StopPlan<'a> {
    RetryStopped,
    FenceOnly,
    MatchHost(&'a ObservedHost),
}

fn stop_plan(state: &StartupState, same_epoch: bool) -> StopPlan<'_> {
    match (state, same_epoch) {
        (StartupState::Stopped, true) => StopPlan::RetryStopped,
        (
            StartupState::Started {
                observed: Some(host),
            },
            true,
        ) => StopPlan::MatchHost(host),
        _ => StopPlan::FenceOnly,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UnmatchedStop {
    /// No live host or pipe exists: confirm the stopped receipt while holding the startup lock.
    ConfirmAbsent,
    /// A live host or pipe still exists for an unconfirmed same-epoch stop: release the lock
    /// and wait for the startup owner to finish confirming cleanup.
    WaitForOwner,
    /// A live host or pipe exists that does not match the installed host: record the stop fence
    /// without confirming cleanup or touching the unverified host.
    LeaveUnconfirmed,
}

fn unmatched_stop(plan: StopPlan<'_>, host_absent: bool) -> UnmatchedStop {
    if host_absent {
        UnmatchedStop::ConfirmAbsent
    } else if matches!(plan, StopPlan::RetryStopped) {
        UnmatchedStop::WaitForOwner
    } else {
        UnmatchedStop::LeaveUnconfirmed
    }
}

fn matches_stop_plan_target(
    plan: StopPlan<'_>,
    receipt: &StartupReceipt,
    live: &HostObservation,
    current_epoch: &LogonEpoch,
) -> bool {
    match plan {
        StopPlan::RetryStopped => {
            stopped_target_matches(receipt, live.process_id, &live.instance, current_epoch)
        }
        StopPlan::MatchHost(observed) => matches_observed_host(observed, live),
        StopPlan::FenceOnly => false,
    }
}

/// Whether sign-in startup is still in the state a terminal or background stop was
/// planned against: never installed (`None`), or the exact confirmed removal.
fn startup_unchanged(removed: Option<&StartupReceipt>) -> bool {
    match (resolve(), removed) {
        (Ok(OwnedInstall::Absent), None) => true,
        (Ok(OwnedInstall::PreviouslyUninstalled(current)), Some(receipt)) => {
            current.receipt() == receipt
        }
        _ => false,
    }
}

/// Stops a host that no sign-in task owns: a foreground host, or one started by
/// `host --detach`. `removed` is the confirmed receipt when startup was uninstalled.
fn stop_foreground(output: &mut impl Write, removed: Option<&StartupReceipt>) -> io::Result<()> {
    let mut client = WindowsHostClient::connect().map_err(|error| {
        if error.kind() == io::ErrorKind::TimedOut {
            unsafe_state("No Windows host answered in this session. No stop was requested.")
        } else {
            error
        }
    })?;
    let live = client.inspect(HOST_REPLY)?;
    if !startup_unchanged(removed) {
        return Err(unsafe_state(
            "Windows startup state changed. No host was stopped.",
        ));
    }
    match client.stop(&live.instance, STOP_REPLY)? {
        StopOutcome::Confirmed(_) => writeln!(output, "Hosting stopped. Cleanup confirmed."),
        StopOutcome::CleanupPending => Err(unsafe_state("Windows host cleanup is not confirmed.")),
    }
}

/// Stops an exact installed host, or a foreground host only when startup is absent.
pub fn down(output: &mut impl Write) -> io::Result<()> {
    let owned = resolve().map_err(|_| {
        unsafe_state("Windows startup ownership could not be inspected. No host was stopped.")
    })?;
    let inspected = match owned {
        OwnedInstall::Absent => return stop_foreground(output, None),
        OwnedInstall::PreviouslyUninstalled(previous) => {
            let receipt = previous.receipt().clone();
            drop(previous);
            if !confirmed_stop_matches(&receipt, receipt.logon_epoch()) {
                return Err(unsafe_state(
                    "Startup was previously uninstalled, but its removal is unconfirmed. No host was stopped.",
                ));
            }
            return stop_foreground(output, Some(&receipt));
        }
        OwnedInstall::Inconsistent(_) => {
            return Err(unsafe_state(
                "Windows startup ownership is inconsistent. No host was stopped.",
            ));
        }
        OwnedInstall::ExactOwned(owned) => owned.receipt().clone(),
    };
    require_active_gui_owner().map_err(|_| unsafe_state(words::STARTUP_NEEDS_DESKTOP_STOP))?;
    let (guard, definition, arguments, package) = locked_exact_receipt(&inspected)?;
    if confirmed_stop_matches(&inspected, guard.logon_epoch()) {
        require_active_gui_owner().map_err(|_| {
            unsafe_state("Active GUI ownership changed. Host state is unconfirmed.")
        })?;
        if !current_task_is_owned(&definition, &arguments)? || package.recheck().is_err() {
            return Err(unsafe_state(
                "Installed host ownership changed. Host state is unconfirmed.",
            ));
        }
        no_live_host().map_err(|_| {
            unsafe_state("Installed startup is stopped, but host absence is unconfirmed.")
        })?;
        return writeln!(
            output,
            "Installed hosting is already stopped. Cleanup confirmed."
        );
    }
    let plan = stop_plan(
        inspected.state(),
        inspected.logon_epoch() == guard.logon_epoch(),
    );
    let matched = match plan {
        StopPlan::RetryStopped | StopPlan::MatchHost(_) => {
            WindowsHostClient::connect().ok().and_then(|mut client| {
                let live = client.inspect(HOST_REPLY).ok()?;
                matches_stop_plan_target(plan, &inspected, &live, guard.logon_epoch())
                    .then_some((client, live))
            })
        }
        StopPlan::FenceOnly => None,
    };
    if matches!(plan, StopPlan::RetryStopped)
        && matched.is_none()
        && unmatched_stop(plan, no_live_host().is_ok()) == UnmatchedStop::WaitForOwner
    {
        drop(guard);
        if wait_for_owner_confirmation(&inspected) {
            return writeln!(
                output,
                "Installed hosting is already stopped. Cleanup confirmed."
            );
        }
        return Err(unsafe_state(
            "Installed startup is stopped. Host cleanup is not confirmed; no unverified host was stopped.",
        ));
    }
    require_active_gui_owner()
        .map_err(|_| unsafe_state("Active GUI ownership changed. No host was stopped."))?;
    if !current_task_is_owned(&definition, &arguments)? {
        return Err(unsafe_state("Installed task changed. No host was stopped."));
    }
    package
        .recheck()
        .map_err(|_| unsafe_state("Installed host package changed. No host was stopped."))?;
    let stopped = if matches!(plan, StopPlan::RetryStopped) {
        let current = guard
            .read()
            .map_err(|_| unsafe_state("Protected startup receipt changed. No host was stopped."))?;
        if current.as_ref() != Some(&inspected)
            || matched.as_ref().is_some_and(|(_, live)| {
                !stopped_target_matches(
                    &inspected,
                    live.process_id,
                    &live.instance,
                    guard.logon_epoch(),
                )
            })
        {
            return Err(unsafe_state(
                "Stopped host identity changed. No host was stopped.",
            ));
        }
        inspected.clone()
    } else {
        guard.stop_same_logon(&definition).map_err(|_| {
            unsafe_state("Startup stop intent could not be recorded. No host was stopped.")
        })?
    };
    let Some((mut client, live)) = matched else {
        if unmatched_stop(plan, no_live_host().is_ok()) == UnmatchedStop::ConfirmAbsent {
            guard.confirm_stop(&definition, &stopped).map_err(|_| {
                unsafe_state(
                    "Installed startup is stopped, but protected cleanup confirmation could not be recorded.",
                )
            })?;
            return writeln!(
                output,
                "Installed hosting is already stopped. Cleanup confirmed."
            );
        }
        return Err(unsafe_state(
            "Installed startup is stopped. Host cleanup is not confirmed; no unverified host was stopped.",
        ));
    };
    let outcome = client.stop(&live.instance, STOP_REPLY);
    drop(client);
    match outcome {
        Ok(StopOutcome::Confirmed(_)) => {
            wait_for_host_absence()?;
            require_active_gui_owner().map_err(|_| {
                unsafe_state("Active GUI ownership changed. Host cleanup could not be recorded.")
            })?;
            if !current_task_is_owned(&definition, &arguments)? || package.recheck().is_err() {
                return Err(unsafe_state(
                    "Installed host ownership changed. Host cleanup could not be recorded.",
                ));
            }
            guard.confirm_stop(&definition, &stopped).map_err(|_| {
                unsafe_state(
                    "Host stopped, but protected cleanup confirmation could not be recorded.",
                )
            })?;
            writeln!(output, "Installed hosting stopped. Cleanup confirmed.")
        }
        _ => {
            drop(guard);
            if wait_for_owner_confirmation(&stopped) {
                writeln!(output, "Installed hosting stopped. Cleanup confirmed.")
            } else {
                Err(unsafe_state(
                    "Installed startup is stopped. Host cleanup is not confirmed.",
                ))
            }
        }
    }
}

/// Stops a foreground or background host that no sign-in task owns, if one runs.
fn stop_unregistered(output: &mut impl Write, removed: Option<&StartupReceipt>) -> io::Result<()> {
    if no_live_host().is_err() {
        stop_foreground(output, removed)?;
        wait_for_host_absence()?;
    }
    if !startup_unchanged(removed) {
        return Err(unsafe_state(
            "Windows startup ownership changed. No startup removal was confirmed.",
        ));
    }
    Ok(())
}

fn confirm_removed(scheduler: &TaskScheduler, task: &TaskDefinition) -> io::Result<()> {
    if scheduler
        .read(task.name())
        .map_err(|_| unsafe_state("Windows startup removal could not be verified."))?
        .is_some()
    {
        return Err(unsafe_state(
            "Windows startup task still exists after removal.",
        ));
    }
    Ok(())
}

/// Stops the exact owned host before removing only its verified sign-in task.
/// Device identity and component packages are preserved.
pub fn uninstall(output: &mut impl Write) -> io::Result<()> {
    match resolve().map_err(|_| unsafe_state("Windows startup ownership could not be inspected. No startup registration was removed."))? {
        OwnedInstall::Absent => {
            stop_unregistered(output, None)?;
            return writeln!(output, "RDX was not set to start at sign-in, so there was nothing to remove.");
        }
        OwnedInstall::PreviouslyUninstalled(previous) => {
            let receipt = previous.receipt().clone();
            drop(previous);
            if !confirmed_stop_matches(&receipt, receipt.logon_epoch()) {
                return Err(unsafe_state("Windows startup removal cannot be confirmed from its protected receipt."));
            }
            stop_unregistered(output, Some(&receipt))?;
            return writeln!(output, "Sign-in startup was already removed.");
        }
        OwnedInstall::Inconsistent(mismatch) => return remove_orphan(mismatch, output),
        OwnedInstall::ExactOwned(owned) => drop(owned),
    }
    remove_owned(output)?;
    writeln!(
        output,
        "Hosting stopped. RDX will no longer start at sign-in. Saved pairings were kept."
    )
}

/// Stops the exact owned host and removes its verified sign-in task, and the
/// administrator-only copy a task at the highest run level runs. Whether that removal can
/// have administrator rights is settled before the host is stopped.
fn remove_owned(output: &mut impl Write) -> io::Result<()> {
    let changed =
        || unsafe_state("Windows startup ownership changed. No startup registration was removed.");
    let (receipt, privileges) = match resolve().map_err(|_| changed())? {
        OwnedInstall::ExactOwned(owned) => (owned.receipt().clone(), owned.privileges()),
        _ => return Err(changed()),
    };
    let rights = match privileges {
        Privileges::Highest => Some(windows_task_rights::rights().map_err(unsafe_state)?),
        Privileges::Limited => None,
    };
    require_active_gui_owner().map_err(|_| unsafe_state(words::STARTUP_NEEDS_DESKTOP_REMOVE))?;
    if !confirmed_stop_matches(
        &receipt,
        &LogonEpoch::current()
            .map_err(|_| unsafe_state("Windows logon identity is unavailable."))?,
    ) {
        down(&mut io::sink())?;
    }

    let inspected = match resolve().map_err(|_| changed())? {
        OwnedInstall::ExactOwned(owned) => owned.receipt().clone(),
        _ => return Err(changed()),
    };
    let (guard, definition, arguments, package) = locked_exact_receipt(&inspected)?;
    if !confirmed_stop_matches(&inspected, guard.logon_epoch()) {
        return Err(unsafe_state(
            "Host cleanup is not confirmed. Startup registration was retained.",
        ));
    }
    no_live_host().map_err(|_| {
        unsafe_state("Host absence is not confirmed. Startup registration was retained.")
    })?;
    let scheduler = TaskScheduler::connect().map_err(|_| {
        unsafe_state("Task Scheduler is unavailable. Startup registration was retained.")
    })?;
    let task = scheduler_definition(&scheduler, &definition, &arguments).ok_or_else(|| {
        unsafe_state("Installed task definition is invalid. Startup registration was retained.")
    })?;
    require_active_gui_owner().map_err(|_| {
        unsafe_state("Active GUI ownership changed. Startup registration was retained.")
    })?;
    let current = scheduler
        .read(task.name())
        .ok()
        .flatten()
        .and_then(|snapshot| owned_privileges(&scheduler, &snapshot, &definition, &arguments));
    if current != Some(privileges)
        || package.recheck().is_err()
        || guard.read().ok().flatten().as_ref() != Some(&inspected)
    {
        return Err(unsafe_state(
            "Installed host ownership changed. Startup registration was retained.",
        ));
    }
    let task = task.with_privileges(privileges);
    match rights {
        None => {
            if !windows_task_rights::remove_limited(&scheduler, &task)? {
                return Err(unsafe_state(
                    "Exact Windows startup task disappeared before removal.",
                ));
            }
            confirm_removed(&scheduler, &task)?;
            if guard.read().ok().flatten().as_ref() != Some(&inspected)
                || package.recheck().is_err()
            {
                return Err(unsafe_state(
                    "Protected startup state changed after task removal.",
                ));
            }
            drop(guard);
        }
        Some(rights) => {
            let destination = definition
                .startup_path()
                .parent()
                .ok_or_else(|| unsafe_state("Installed host definition is invalid."))?
                .to_path_buf();
            // Windows' approval prompt is never waited on under the protected lock, and the
            // copy cannot be deleted while this process holds its files. The removal is read
            // back, and the inspection below compares the receipt.
            drop(package);
            drop(guard);
            let removed =
                windows_task_rights::remove(&scheduler, &task, &destination, rights, output)?;
            confirm_removed(&scheduler, &task)?;
            if removed == Removed::CopyRetained {
                writeln!(
                    output,
                    "{}",
                    words::copy_retained(&destination.display().to_string())
                )?;
            }
        }
    }
    match resolve() {
        Ok(OwnedInstall::PreviouslyUninstalled(previous)) if previous.receipt() == &inspected => {
            Ok(())
        }
        _ => Err(unsafe_state(
            "Windows startup removal could not be verified.",
        )),
    }
}

/// `rdx host --daemon-remove` where the protected record names no task, or another one than
/// the task there: removes a task at the highest run level that only an elevated install of
/// this account can have left (one whose receipt was never written), and its
/// administrator-only copy. Any other inconsistency stays as it is.
fn remove_orphan(mismatch: OwnershipMismatch, output: &mut impl Write) -> io::Result<()> {
    let inconsistent = || {
        unsafe_state(
            "Windows startup ownership is inconsistent. No startup registration was removed.",
        )
    };
    if !matches!(
        mismatch,
        OwnershipMismatch::MissingStore
            | OwnershipMismatch::MissingReceipt
            | OwnershipMismatch::ChangedTask
    ) {
        return Err(inconsistent());
    }
    let scheduler = TaskScheduler::connect().map_err(|_| inconsistent())?;
    let (task, destination) = orphaned_elevated_task(&scheduler).ok_or_else(inconsistent)?;
    require_active_gui_owner().map_err(|_| unsafe_state(words::STARTUP_NEEDS_DESKTOP_REMOVE))?;
    let rights = windows_task_rights::rights().map_err(unsafe_state)?;
    let removed = windows_task_rights::remove(&scheduler, &task, &destination, rights, output)?;
    confirm_removed(&scheduler, &task)?;
    writeln!(output, "{}", words::ELEVATED_ORPHAN_REMOVED)?;
    if removed == Removed::CopyRetained {
        writeln!(
            output,
            "{}",
            words::copy_retained(&destination.display().to_string())
        )?;
    }
    Ok(())
}

/// The canonical task, when it is exactly one an elevated install of this account registers:
/// at the highest run level, as this account, running `rdx-startup.exe` from a folder of the
/// account's administrator-only copies with the canonical arguments for the `rdx-host.exe`
/// beside it. Returns the task and that folder.
fn orphaned_elevated_task(scheduler: &TaskScheduler) -> Option<(TaskDefinition, PathBuf)> {
    let name = TaskName::new(canonical_task_name().ok()?).ok()?;
    let snapshot = scheduler.read(&name).ok()??;
    let [action] = snapshot.actions.as_slice() else {
        return None;
    };
    let root = rdx_control::elevated_component_root().ok()?;
    let destination = elevated_install_folder(&root, &action.path, &action.arguments)?;
    let task = TaskDefinition::new(
        name,
        &action.path,
        &action.arguments,
        scheduler.account_sid().clone(),
    )
    .ok()?
    .with_privileges(Privileges::Highest);
    if !task.matches(&snapshot) {
        return None;
    }
    Some((task, destination))
}

/// The copy an elevated install's task action runs: `rdx-startup.exe` in a package folder
/// directly under `root`, with exactly the canonical arguments for that folder's host. Any
/// other folder name, `..` among them, is not one of RDX's copies.
fn elevated_install_folder(root: &Path, path: &str, arguments: &str) -> Option<PathBuf> {
    let startup = Path::new(path);
    let destination = startup.parent()?;
    let folder = destination.file_name()?.to_str()?;
    if startup.file_name()? != "rdx-startup.exe"
        || destination.parent()? != root
        || !is_package_folder_name(folder)
    {
        return None;
    }
    let host = destination.join("rdx-host.exe");
    let (host_pin, media_pin) = task_pins(arguments)?;
    if canonical_task_arguments(&host, host_pin, media_pin).ok()? != arguments {
        return None;
    }
    Some(destination.to_path_buf())
}

/// The host and media pins of canonical task arguments; the caller renders them again to
/// compare.
fn task_pins(arguments: &str) -> Option<(Sha256Pin, Sha256Pin)> {
    let (_, pins) = arguments.split_once("\" --sha256 ")?;
    let (host, media) = pins.split_once(" --media-sha256 ")?;
    Some((parse_pin(host).ok()?, parse_pin(media).ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_control::windows_startup::{ListenerStatus, Sha256Pin};
    #[cfg(feature = "windows-host-catalog")]
    use rdx_control::HostEndpoint;
    use rdx_control::{HostInstance, HostSnapshot};
    use serde_json::json;
    #[cfg(feature = "windows-host-catalog")]
    use std::net::{Ipv4Addr, SocketAddr};
    use std::path::PathBuf;

    fn observed(pid: u32, digit: char) -> ObservedHost {
        let instance = HostInstance::try_from(digit.to_string().repeat(64)).unwrap();
        ObservedHost::new(pid, instance, ListenerStatus::Listening).unwrap()
    }

    fn uncommitted_stopped_receipt(epoch: &LogonEpoch) -> StartupReceipt {
        let pin = Sha256Pin::from_digest([1; 32]);
        let definition = StartupDefinition::new(
            "RDX Test Task",
            "run",
            PathBuf::from(r"C:\rdx\rdx-startup.exe"),
            pin,
            PathBuf::from(r"C:\rdx\rdx-host.exe"),
            pin,
            pin,
        )
        .unwrap();
        serde_json::from_value(json!({
            "version": 2,
            "channel": rdx_control::CHANNEL,
            "generation": "a".repeat(64),
            "logon_epoch": epoch,
            "definition": definition,
            "state": StartupState::Stopped,
        }))
        .unwrap()
    }

    #[cfg(feature = "windows-host-catalog")]
    fn started_receipt(epoch: &LogonEpoch, observed: Option<ObservedHost>) -> StartupReceipt {
        let mut value = serde_json::to_value(uncommitted_stopped_receipt(epoch)).unwrap();
        value["state"] = serde_json::to_value(StartupState::Started { observed }).unwrap();
        serde_json::from_value(value).unwrap()
    }

    #[cfg(feature = "windows-host-catalog")]
    #[test]
    fn install_decision_never_reruns_an_existing_started_receipt() {
        let epoch = LogonEpoch::current().unwrap();
        assert_eq!(
            install_decision(None, false),
            InstallDecision::RegisterAndRun
        );
        let stopped = uncommitted_stopped_receipt(&epoch);
        assert_eq!(
            install_decision(Some(&stopped), false),
            InstallDecision::RearmAndRun
        );
        assert_eq!(
            install_decision(Some(&stopped), true),
            InstallDecision::ReinstallAndRun
        );
        for host in [None, Some(observed(123, 'a'))] {
            let started = started_receipt(&epoch, host);
            assert_eq!(
                install_decision(Some(&started), false),
                InstallDecision::AwaitExisting
            );
        }
    }

    #[cfg(feature = "windows-host-catalog")]
    #[test]
    fn readiness_requires_exact_observation_and_a_listening_endpoint() {
        let epoch = LogonEpoch::current().unwrap();
        let host = observed(123, 'a');
        let receipt = started_receipt(&epoch, Some(host.clone()));
        let address = SocketAddr::from((Ipv4Addr::new(192, 0, 2, 10), rdx_control::PUBLIC_PORT));
        let mut live = HostObservation {
            instance: host.instance().clone(),
            process_id: host.pid(),
            snapshot: HostSnapshot {
                listener: "listening".to_owned(),
                endpoints: vec![HostEndpoint {
                    transport: HostTransport::Tailscale,
                    address,
                }],
                ..HostSnapshot::default()
            },
        };
        let tailscale = Some((HostTransport::Tailscale, address.ip()));
        assert_eq!(readiness(&receipt, &live, &epoch), tailscale);
        live.process_id += 1;
        assert_eq!(readiness(&receipt, &live, &epoch), None);
        live.process_id = host.pid();
        live.instance = observed(123, 'b').instance().clone();
        assert_eq!(readiness(&receipt, &live, &epoch), None);
        live.instance = host.instance().clone();
        // A LAN-only host is ready too; Tailscale is preferred when both listen.
        live.snapshot.endpoints[0].transport = HostTransport::Lan;
        assert_eq!(
            readiness(&receipt, &live, &epoch),
            Some((HostTransport::Lan, address.ip()))
        );
        live.snapshot.endpoints.push(HostEndpoint {
            transport: HostTransport::Tailscale,
            address,
        });
        assert_eq!(readiness(&receipt, &live, &epoch), tailscale);
        live.snapshot.endpoints.remove(0);
        live.snapshot.listener = "starting".to_owned();
        assert_eq!(readiness(&receipt, &live, &epoch), None);
        let unobserved = started_receipt(&epoch, None);
        assert_eq!(readiness(&unobserved, &live, &epoch), None);
    }

    #[cfg(feature = "windows-host-catalog")]
    #[test]
    fn owner_observation_may_advance_receipt_generation_once() {
        let epoch = LogonEpoch::current().unwrap();
        let initial = started_receipt(&epoch, None);
        let mut next =
            serde_json::to_value(started_receipt(&epoch, Some(observed(123, 'a')))).unwrap();
        next["generation"] = "b".repeat(64).into();
        let observed: StartupReceipt = serde_json::from_value(next).unwrap();
        assert!(receipt_continues(&initial, &observed));
        assert!(receipt_continues(&observed, &observed));
        let mut changed = serde_json::to_value(&observed).unwrap();
        changed["generation"] = "c".repeat(64).into();
        let changed: StartupReceipt = serde_json::from_value(changed).unwrap();
        assert!(!receipt_continues(&observed, &changed));
    }

    #[cfg(feature = "windows-host-catalog")]
    #[test]
    fn compiled_pin_parser_rejects_malformed_digests() {
        assert_eq!(parse_pin(&"a".repeat(64)).unwrap().bytes(), [0xaa; 32]);
        assert!(parse_pin("1234").is_err());
        assert!(parse_pin(&"g".repeat(64)).is_err());
        assert!(parse_pin(&"é".repeat(32)).is_err());
    }

    #[test]
    fn stop_plan_retries_only_same_epoch_stopped_host() {
        let host = observed(123, 'a');
        assert!(matches!(
            stop_plan(&StartupState::Stopped, true),
            StopPlan::RetryStopped
        ));
        assert!(matches!(
            stop_plan(&StartupState::Stopped, false),
            StopPlan::FenceOnly
        ));
        assert!(matches!(
            stop_plan(&StartupState::Started { observed: None }, true),
            StopPlan::FenceOnly
        ));
        assert!(matches!(
            stop_plan(
                &StartupState::Started {
                    observed: Some(host.clone())
                },
                false
            ),
            StopPlan::FenceOnly
        ));
        assert!(matches!(
            stop_plan(
                &StartupState::Started {
                    observed: Some(host)
                },
                true
            ),
            StopPlan::MatchHost(_)
        ));
    }

    #[test]
    fn unmatched_stop_confirms_absent_hosts_and_refuses_unverified_live_hosts() {
        let host = observed(123, 'a');
        for plan in [
            StopPlan::RetryStopped,
            StopPlan::FenceOnly,
            StopPlan::MatchHost(&host),
        ] {
            assert_eq!(unmatched_stop(plan, true), UnmatchedStop::ConfirmAbsent);
        }
        assert_eq!(
            unmatched_stop(StopPlan::RetryStopped, false),
            UnmatchedStop::WaitForOwner
        );
        assert_eq!(
            unmatched_stop(StopPlan::FenceOnly, false),
            UnmatchedStop::LeaveUnconfirmed
        );
        assert_eq!(
            unmatched_stop(StopPlan::MatchHost(&host), false),
            UnmatchedStop::LeaveUnconfirmed
        );
    }

    #[test]
    fn exact_host_match_requires_pid_and_instance() {
        let expected = observed(123, 'a');
        let mut live = HostObservation {
            instance: expected.instance().clone(),
            process_id: 123,
            snapshot: HostSnapshot::default(),
        };
        assert!(matches_observed_host(&expected, &live));
        live.process_id = 124;
        assert!(!matches_observed_host(&expected, &live));
        live.process_id = 123;
        live.instance = observed(123, 'b').instance().clone();
        assert!(!matches_observed_host(&expected, &live));
    }

    /// `rdx host status` calls a host the sign-in one only when startup's record names that
    /// very host. A record that is stopped, that has not seen its host answer yet, or that
    /// names another process or another run leaves the host that answers to someone else:
    /// a terminal's `rdx host` can run while startup is installed.
    #[cfg(feature = "windows-host-catalog")]
    #[test]
    fn a_host_is_the_one_sign_in_startup_started_only_when_its_record_names_it() {
        let live = HostObservation {
            instance: observed(123, 'a').instance().clone(),
            process_id: 123,
            snapshot: HostSnapshot::default(),
        };
        let started = |observed| StartupState::Started { observed };
        for (state, expected) in [
            (started(Some(observed(123, 'a'))), StartedHost::This),
            (started(Some(observed(124, 'a'))), StartedHost::Other),
            (started(Some(observed(123, 'b'))), StartedHost::Other),
            (started(None), StartedHost::Other),
            (StartupState::Stopped, StartedHost::Other),
        ] {
            assert_eq!(started_by(&state, &live), expected);
        }
    }

    #[test]
    fn retry_rejects_uncommitted_stopped_receipt() {
        let epoch = LogonEpoch::current().unwrap();
        let receipt = uncommitted_stopped_receipt(&epoch);
        let expected = observed(123, 'a');
        let mut live = HostObservation {
            instance: expected.instance().clone(),
            process_id: expected.pid(),
            snapshot: HostSnapshot::default(),
        };
        assert!(!matches_stop_plan_target(
            StopPlan::RetryStopped,
            &receipt,
            &live,
            &epoch
        ));
        assert!(matches_stop_plan_target(
            StopPlan::MatchHost(&expected),
            &receipt,
            &live,
            &epoch
        ));
        assert!(!matches_stop_plan_target(
            StopPlan::FenceOnly,
            &receipt,
            &live,
            &epoch
        ));
        live.process_id += 1;
        assert!(!matches_stop_plan_target(
            StopPlan::MatchHost(&expected),
            &receipt,
            &live,
            &epoch
        ));
        live.process_id = expected.pid();
        live.instance = observed(123, 'b').instance().clone();
        assert!(!matches_stop_plan_target(
            StopPlan::MatchHost(&expected),
            &receipt,
            &live,
            &epoch
        ));
    }

    #[test]
    #[ignore = "run from a disposable least-privilege GUI task"]
    fn active_gui_owner_is_eligible() {
        assert_eq!(require_active_gui_owner(), Ok(()));
    }

    #[test]
    #[ignore = "run through SSH without a GUI token"]
    fn ssh_caller_is_not_eligible() {
        assert_ne!(require_active_gui_owner(), Ok(()));
    }

    #[test]
    #[ignore = "inspect the real current-account startup state read-only"]
    fn real_installed_state_is_inspectable() {
        match resolve().expect("startup inspection unavailable") {
            OwnedInstall::ExactOwned(owned) => owned.recheck_package().unwrap(),
            OwnedInstall::Absent
            | OwnedInstall::PreviouslyUninstalled(_)
            | OwnedInstall::Inconsistent(_) => {}
        }
    }

    /// The run level a flag chose wins; without one, a later `rdx host --daemon` keeps the
    /// level of the installed task, and a new install is limited.
    #[cfg(feature = "windows-host-catalog")]
    #[test]
    fn a_later_daemon_keeps_the_chosen_run_level_and_a_flag_changes_it() {
        use Privileges::{Highest, Limited};
        for (elevation, installed, expected) in [
            (None, None, Limited),
            (None, Some(Limited), Limited),
            (None, Some(Highest), Highest),
            (Some(true), None, Highest),
            (Some(true), Some(Limited), Highest),
            (Some(false), None, Limited),
            (Some(false), Some(Highest), Limited),
        ] {
            assert_eq!(
                chosen_privileges(elevation, installed),
                expected,
                "{elevation:?} {installed:?}"
            );
        }
    }

    /// `rdx host --daemon` sets an installed task up again when the run level changes, and
    /// when it runs another package than this build's catalog (any other build, older or
    /// newer); the run level is named when both differ. `rdx host --detach` only starts the
    /// installed task: one of another build is refused with the sentence that names
    /// `--daemon`. Nothing installed, or the same level and package, replaces nothing.
    #[cfg(feature = "windows-host-catalog")]
    #[test]
    fn only_daemon_replaces_an_installed_task_of_another_run_level_or_build() {
        use InstallRequest::{Daemon, StartInstalled};
        use Privileges::{Highest, Limited};
        for (installed, chosen, is_catalog_package, request, expected) in [
            (None, Limited, false, Daemon, Ok(None)),
            (None, Highest, true, Daemon, Ok(None)),
            (Some(Limited), Limited, true, Daemon, Ok(None)),
            (Some(Highest), Highest, true, Daemon, Ok(None)),
            (
                Some(Limited),
                Highest,
                true,
                Daemon,
                Ok(Some(Replacement::RunLevel)),
            ),
            (
                Some(Highest),
                Limited,
                false,
                Daemon,
                Ok(Some(Replacement::RunLevel)),
            ),
            (
                Some(Limited),
                Limited,
                false,
                Daemon,
                Ok(Some(Replacement::Package)),
            ),
            (
                Some(Highest),
                Highest,
                false,
                Daemon,
                Ok(Some(Replacement::Package)),
            ),
            (Some(Limited), Limited, true, StartInstalled, Ok(None)),
            (Some(Highest), Highest, true, StartInstalled, Ok(None)),
            (
                Some(Limited),
                Limited,
                false,
                StartInstalled,
                Err(words::STARTUP_OTHER_BUILD),
            ),
            (
                Some(Highest),
                Highest,
                false,
                StartInstalled,
                Err(words::STARTUP_OTHER_BUILD),
            ),
        ] {
            assert_eq!(
                replacement(installed, chosen, is_catalog_package, request),
                expected,
                "{installed:?} {chosen:?} {is_catalog_package} {request:?}"
            );
        }
    }

    /// The banner warns whenever the host that answered says it runs with administrator
    /// rights, whatever the task asked for; where the task asked for them and the host says
    /// otherwise, or cannot be read, it says that instead; a limited host says nothing.
    #[cfg(feature = "windows-host-catalog")]
    #[test]
    fn the_banner_warns_of_administrator_rights_by_the_host_s_own_word() {
        use rdx_words::host::{HOSTING_ELEVATED, STATUS_ELEVATION_UNREAD, STATUS_NOT_ELEVATED};
        use Privileges::{Highest, Limited};
        for (privileges, elevated, expected) in [
            (Highest, Some(true), Some(HOSTING_ELEVATED)),
            (Limited, Some(true), Some(HOSTING_ELEVATED)),
            (Highest, Some(false), Some(STATUS_NOT_ELEVATED)),
            (Highest, None, Some(STATUS_ELEVATION_UNREAD)),
            (Limited, Some(false), None),
            (Limited, None, None),
        ] {
            assert_eq!(
                rights_line(privileges, elevated),
                expected,
                "{privileges:?} {elevated:?}"
            );
        }
    }

    #[test]
    fn only_a_package_folder_of_the_elevated_root_is_taken_for_an_orphaned_task() {
        let root = Path::new(r"C:\Program Files\RDX\development\elevated-host\S-1-5-21-1");
        let prefix = match rdx_control::CHANNEL {
            "release" => "rdx-host-win32-x64-",
            _ => "rdx-host-development-win32-x64-",
        };
        let package = format!("{prefix}{}", "a".repeat(64));
        let pin = Sha256Pin::from_digest([2; 32]);
        let action = |folder: &Path| {
            let arguments = canonical_task_arguments(&folder.join("rdx-host.exe"), pin, pin);
            (folder.join("rdx-startup.exe"), arguments.unwrap())
        };
        let (path, arguments) = action(&root.join(&package));
        assert_eq!(
            elevated_install_folder(root, path.to_str().unwrap(), &arguments),
            Some(root.join(&package))
        );
        let (_, other_arguments) = action(&root.join(format!("{prefix}{}", "b".repeat(64))));
        assert_eq!(
            elevated_install_folder(root, path.to_str().unwrap(), &other_arguments),
            None
        );
        let climbing = format!(r"{}\..\rdx-startup.exe", root.display());
        assert_eq!(elevated_install_folder(root, &climbing, &arguments), None);
        for folder in [
            "other".to_owned(),
            format!("{prefix}{}", "A".repeat(64)),
            format!("{prefix}{}", "a".repeat(63)),
            format!("rdx-host-other-win32-x64-{}", "a".repeat(64)),
        ] {
            let (path, arguments) = action(&root.join(&folder));
            assert_eq!(
                elevated_install_folder(root, path.to_str().unwrap(), &arguments),
                None,
                "{folder}"
            );
        }
    }
}
