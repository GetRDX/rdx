use crate::{invalid, HostInstance, HostSnapshot};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Read},
    path::Path,
};

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StartupCapability {
    pub schema_version: u8,
    pub startup_api: u8,
    pub agent_plist: String,
    pub lifetime_transfer: bool,
    pub minimum_os: String,
}

pub fn startup_capability(bundle: &Path, channel: &str) -> io::Result<Option<StartupCapability>> {
    let path = bundle.join("Contents/Resources/rdx-startup.json");
    #[cfg(not(unix))]
    match fs::symlink_metadata(&path) {
        Ok(metadata) if !metadata.is_file() => {
            return Err(invalid("startup capability is not a regular file"))
        }
        Ok(_) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match options.open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(invalid("startup capability is not a file"));
    }
    let mut bytes = Vec::new();
    file.take(4097).read_to_end(&mut bytes)?;
    if bytes.len() > 4096 {
        return Err(invalid("startup capability too large"));
    }
    let capability: StartupCapability = serde_json::from_slice(&bytes)?;
    if capability.schema_version != 1
        || capability.startup_api != 1
        || capability.agent_plist != format!("{}.plist", startup_job_label(channel))
        || !capability.lifetime_transfer
        || capability.minimum_os != "13.0"
    {
        return Err(invalid("installed host startup capability is incompatible"));
    }
    Ok(Some(capability))
}

/// The launchd label of the sign-in job: the agent plist the capability names, without
/// its extension (the packaged plist's `Label`).
fn startup_job_label(channel: &str) -> String {
    format!("dev.panicisreal.rdx.host.{channel}.startup")
}

/// How a startup controller starts a native host when none is running to adopt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeLaunch {
    /// Start the registered sign-in job, the launchd service `target`, so launchd tracks
    /// the host as that job. A running job instance is left alone, never restarted.
    SignInJob { target: String },
    /// Open the app bundle, outside any job, as a background run does.
    App,
}

/// Startup installation starts the host through the sign-in job: registration that was
/// already enabled loads no job, and an app opened directly would host outside it, with
/// launchd reporting the job not running (as after a stop with exit status 75).
pub fn native_launch(action: StartupAction, uid: u32, channel: &str) -> NativeLaunch {
    match action {
        StartupAction::Install => NativeLaunch::SignInJob {
            target: format!("gui/{uid}/{}", startup_job_label(channel)),
        },
        _ => NativeLaunch::App,
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StartupAction {
    Inspect,
    Install,
    Stop,
    Uninstall,
    /// Re-drives an interrupted startup removal; a no-op when none is pending.
    Reset,
    /// Hosts independently of any terminal for this GUI session only, without
    /// registering sign-in startup. An older startup controller rejects it.
    Detach,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StartupRegistration {
    NotRegistered,
    Enabled,
    RequiresApproval,
    NotFound,
    Unavailable,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostLifetime {
    Terminal { transfer_ready: bool },
    Native {},
    Stopping {},
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StartupHosting {
    Absent {},
    Live {
        instance: HostInstance,
        lifetime: HostLifetime,
        snapshot: Box<HostSnapshot>,
    },
}

/// Outcome of re-driving an interrupted startup removal.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UnregistrationRecovery {
    NotPending,
    /// macOS already reported no registration, so only the pending record changed.
    Cleared,
    /// The registration was still present and a retried removal was confirmed.
    Unregistered,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StartupReport {
    pub registration: StartupRegistration,
    pub hosting: StartupHosting,
    /// Present only when a reset was requested or a pending removal was re-driven,
    /// so earlier report bytes stay unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<UnregistrationRecovery>,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GuiSessionKey {
    pub boot_seconds: u64,
    pub boot_microseconds: u32,
    pub audit_session: u32,
}

/// Reads the calling process's GUI session key now. Its boot time is the one macOS reports,
/// which macOS moves when it steps the wall clock (a step of -89 ms once left a running host
/// refusing every fenced stop), so a host that runs across a step names its session by
/// asking again, never by the key it started with.
pub type GuiSessionSource = fn() -> io::Result<GuiSessionKey>;

impl GuiSessionKey {
    fn validate(&self) -> io::Result<()> {
        if self.audit_session == 0
            || self.audit_session == u32::MAX
            || self.boot_seconds == 0
            || self.boot_microseconds >= 1_000_000
        {
            return Err(invalid("GUI session identity unavailable"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResumeAuthority {
    Foreground { command_nonce: String },
    Native {},
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RestartTicket {
    pub id: String,
    pub old_instance: HostInstance,
    pub channel: String,
    pub session: GuiSessionKey,
    pub generation: u64,
    pub authority: ResumeAuthority,
}

impl RestartTicket {
    pub fn validate(&self) -> io::Result<()> {
        self.session.validate()?;
        if !crate::valid_nonce(&self.id)
            || !matches!(self.channel.as_str(), "development" | "release")
            || self.generation == 0
            || matches!(&self.authority, ResumeAuthority::Foreground { command_nonce }
                if !crate::valid_nonce(command_nonce))
        {
            return Err(invalid("invalid restart ticket"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LifecycleStopFence {
    pub session: GuiSessionKey,
    pub generation: u64,
    pub channel: String,
}

impl LifecycleStopFence {
    pub fn validate(&self) -> io::Result<()> {
        self.session.validate()?;
        if self.generation == 0 || !matches!(self.channel.as_str(), "development" | "release") {
            return Err(invalid("invalid lifecycle stop fence"));
        }
        Ok(())
    }
}

#[cfg(unix)]
mod intent {
    use super::*;
    use crate::{nonce, runtime_dir};
    use std::{
        fs::{File, OpenOptions},
        io::{Read, Write},
        os::{
            fd::AsRawFd,
            unix::fs::{MetadataExt, OpenOptionsExt},
        },
        path::PathBuf,
        thread,
        time::{Duration, Instant},
    };

    #[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(rename_all = "snake_case")]
    pub enum SessionIntent {
        Run,
        Stopped,
        UnregisterPending,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Record {
        schema_version: u8,
        session: GuiSessionKey,
        intent: SessionIntent,
        generation: u64,
        #[serde(deserialize_with = "Option::deserialize")]
        restart: Option<RestartTicket>,
    }

    /// `host --detach`: native hosting is allowed in this GUI session without sign-in
    /// registration. It lives beside the record because builds before `--detach` reject
    /// any record field they do not know. It holds while the record stays `Run` in the
    /// same session: restart reservations only raise the generation, and every plain
    /// write removes it first.
    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct DetachedRun {
        session: GuiSessionKey,
        generation: u64,
    }

    /// The boot that wrote every record and marker from `first_generation` on, as long as
    /// that boot is still running. The boot time in a [`GuiSessionKey`] is the one macOS
    /// reports, which macOS moves when it steps the wall clock, so a key read after a step
    /// differs from the one a file saved before it; within one boot the audit session alone
    /// names the session. A file of its own, because builds without it reject any record,
    /// marker, ticket or fence field they do not know.
    ///
    /// Why it holds: it is written under the lifecycle lock before a record of
    /// `first_generation`, while every saved generation is lower (a marker that is not is
    /// removed first), and every later write by any build raises the generation, so a file
    /// of `first_generation` or above was written after it. When `boot_session` is still the
    /// running boot, that write and the key it saved belong to this boot. A build that does
    /// not know the file may write after it in a later boot, but then the file names a boot
    /// that has ended. A key that matches exactly is accepted whatever the file says.
    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct BootIdentity {
        first_generation: u64,
        boot_session: String,
    }

    const INTENT_FILE: &str = "startup-intent.json";
    const DETACHED_FILE: &str = "startup-detached.json";
    const BOOT_FILE: &str = "startup-boot.json";

    /// The running boot's identifier, `kern.bootsessionuuid`: a UUID that the kernel's power
    /// management root domain generates once at boot (`IOPMrootDomain::initializeBootSessionUUID`)
    /// and serves read-only, so a wall-clock step never moves it. `None` when it cannot be
    /// read, and on other systems: files are then judged by their exact key.
    #[cfg(target_os = "macos")]
    fn running_boot() -> Option<String> {
        let mut buffer = [0u8; 37];
        let mut size = buffer.len();
        let read = unsafe {
            libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                buffer.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if read != 0 {
            return None;
        }
        let text = std::str::from_utf8(buffer.get(..size)?).ok()?;
        let text = text.strip_suffix('\0').unwrap_or(text);
        valid_boot_session(text).then(|| text.to_owned())
    }

    #[cfg(not(target_os = "macos"))]
    fn running_boot() -> Option<String> {
        None
    }

    /// An upper-case UUID, as the kernel writes it.
    fn valid_boot_session(text: &str) -> bool {
        text.len() == 36
            && text.bytes().enumerate().all(|(index, byte)| {
                if matches!(index, 8 | 13 | 18 | 23) {
                    byte == b'-'
                } else {
                    byte.is_ascii_digit() || (b'A'..=b'F').contains(&byte)
                }
            })
    }

    fn read_boot_identity(directory: &Path) -> io::Result<Option<BootIdentity>> {
        read_owned(directory, BOOT_FILE)?
            .map(|bytes| {
                let identity: BootIdentity = serde_json::from_slice(&bytes)?;
                if identity.first_generation == 0 || !valid_boot_session(&identity.boot_session) {
                    return Err(invalid("invalid lifecycle boot identity"));
                }
                Ok(identity)
            })
            .transpose()
    }

    /// The boot that saved the file of `generation`, when the boot identity says so.
    fn saved_boot(directory: &Path, generation: u64) -> io::Result<Option<String>> {
        Ok(read_boot_identity(directory)?
            .filter(|identity| generation >= identity.first_generation)
            .map(|identity| identity.boot_session))
    }

    /// Whether `saved`, a key that a file of the boot `saved_boot` holds, names the GUI
    /// session `key` of the boot `boot`. A key that matches exactly always does, as it did
    /// before the boot identity: a build that does not know it, or a guard that cannot read
    /// the running boot, writes without changing it. With both boots known, the same boot
    /// and audit session also do, whatever boot time macOS reported after a step. The audit
    /// session alone never names a session, since macOS can give the next boot's sign-in the
    /// same one.
    fn same_session(
        saved: GuiSessionKey,
        saved_boot: Option<&str>,
        key: GuiSessionKey,
        boot: Option<&str>,
    ) -> bool {
        if saved.audit_session != key.audit_session {
            return false;
        }
        match (saved_boot, boot) {
            (Some(saved_boot), Some(boot)) => saved_boot == boot || saved == key,
            _ => saved == key,
        }
    }

    /// Whether the saved file of `generation` holding `saved` names the GUI session `key` of
    /// the boot `boot`.
    fn names_session(
        directory: &Path,
        saved: GuiSessionKey,
        generation: u64,
        key: GuiSessionKey,
        boot: Option<&str>,
    ) -> io::Result<bool> {
        Ok(same_session(
            saved,
            saved_boot(directory, generation)?.as_deref(),
            key,
            boot,
        ))
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct LegacyRecord {
        schema_version: u8,
        session: GuiSessionKey,
        intent: SessionIntent,
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StoredRecord {
        Current(Record),
        Legacy(LegacyRecord),
    }

    const PENDING_REMOVAL: &str =
        "a previous startup removal has no confirmed completion; run rdx host reset";

    fn next_generation(record: Option<&Record>) -> io::Result<u64> {
        record
            .map_or(0, |record| record.generation)
            .checked_add(1)
            .ok_or_else(|| invalid("startup intent generation exhausted"))
    }

    pub struct UnregistrationAttempt<'a>(&'a LifecycleGuard);

    impl UnregistrationAttempt<'_> {
        pub fn complete(self) -> io::Result<()> {
            self.0.write_record(SessionIntent::Stopped)
        }
    }

    pub struct LifecycleGuard {
        directory: PathBuf,
        key: GuiSessionKey,
        /// The running boot, read with the lock; see [`BootIdentity`].
        boot: Option<String>,
        _lock: File,
    }

    fn owned_file(file: &File) -> io::Result<()> {
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o777 != 0o600
            || metadata.nlink() != 1
        {
            return Err(invalid("unsafe lifecycle file"));
        }
        Ok(())
    }

    fn read_owned(directory: &Path, name: &str) -> io::Result<Option<Vec<u8>>> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(directory.join(name))
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        owned_file(&file)?;
        let mut bytes = Vec::new();
        file.take(4097).read_to_end(&mut bytes)?;
        if bytes.len() > 4096 {
            return Err(invalid("startup lifecycle file too large"));
        }
        Ok(Some(bytes))
    }

    fn remove_if_present(path: &Path) -> io::Result<()> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn read_detached(directory: &Path) -> io::Result<Option<DetachedRun>> {
        read_owned(directory, DETACHED_FILE)?
            .map(|bytes| {
                let detached: DetachedRun = serde_json::from_slice(&bytes)?;
                detached.session.validate()?;
                Ok(detached)
            })
            .transpose()
    }

    fn read_record(directory: &Path) -> io::Result<Option<Record>> {
        let Some(bytes) = read_owned(directory, INTENT_FILE)? else {
            return Ok(None);
        };
        let record = match serde_json::from_slice(&bytes)? {
            StoredRecord::Current(record)
                if record.schema_version == 2 && record.generation > 0 =>
            {
                record
            }
            StoredRecord::Legacy(record) if record.schema_version == 1 => Record {
                schema_version: 2,
                session: record.session,
                intent: record.intent,
                generation: 0,
                restart: None,
            },
            _ => return Err(invalid("invalid startup intent schema")),
        };
        record.session.validate()?;
        if let Some(ticket) = &record.restart {
            ticket.validate()?;
            if ticket.session != record.session
                || ticket.generation != record.generation
                || record.intent != SessionIntent::Run
            {
                return Err(invalid("restart reservation does not match startup intent"));
            }
        }
        Ok(Some(record))
    }

    /// Whether `host --detach` allows native hosting in the GUI session `key`. Reads
    /// without the lifecycle lock: records are replaced atomically, and the host's
    /// run loop must not wait behind a lifecycle operation.
    pub fn detached_hosting(key: GuiSessionKey) -> io::Result<bool> {
        detached_hosting_in(&runtime_dir()?, key)
    }

    pub(crate) fn detached_hosting_in(directory: &Path, key: GuiSessionKey) -> io::Result<bool> {
        detached_hosting_for(directory, key, running_boot().as_deref())
    }

    /// The marker holds while the record stays `Run`, and both name the session `key` of the
    /// boot `boot`, each by its own generation: a restart rewrites the record and keeps the
    /// marker.
    fn detached_hosting_for(
        directory: &Path,
        key: GuiSessionKey,
        boot: Option<&str>,
    ) -> io::Result<bool> {
        let Some(record) = read_record(directory)? else {
            return Ok(false);
        };
        let Some(detached) = read_detached(directory)? else {
            return Ok(false);
        };
        if record.intent != SessionIntent::Run || record.generation < detached.generation {
            return Ok(false);
        }
        Ok(
            names_session(directory, detached.session, detached.generation, key, boot)?
                && names_session(directory, record.session, record.generation, key, boot)?,
        )
    }

    pub fn validate_stop_fence(fence: &LifecycleStopFence) -> io::Result<()> {
        validate_stop_fence_in(&runtime_dir()?, fence)
    }

    /// Whether the stop record that `fence` names was saved by the GUI session `key` of the
    /// running boot. The key may have been read before a wall-clock step, as by a controller
    /// that then waited for the lifecycle lock, so the boot identity of the fence's
    /// generation decides. Refuses a fence that no longer matches its record.
    pub(crate) fn stop_fence_names_in(
        directory: &Path,
        fence: &LifecycleStopFence,
        key: GuiSessionKey,
    ) -> io::Result<bool> {
        validate_stop_fence_in(directory, fence)?;
        names_session(
            directory,
            fence.session,
            fence.generation,
            key,
            running_boot().as_deref(),
        )
    }

    pub(crate) fn validate_stop_fence_in(
        directory: &Path,
        fence: &LifecycleStopFence,
    ) -> io::Result<()> {
        fence.validate()?;
        let record =
            read_record(directory)?.ok_or_else(|| invalid("lifecycle stop intent is absent"))?;
        if fence.channel != crate::CHANNEL
            || record.session != fence.session
            || record.generation != fence.generation
            || !matches!(
                record.intent,
                SessionIntent::Stopped | SessionIntent::UnregisterPending
            )
            || record.restart.is_some()
        {
            return Err(invalid("lifecycle stop fence no longer matches"));
        }
        Ok(())
    }

    impl LifecycleGuard {
        pub fn stop_fence(&self) -> io::Result<LifecycleStopFence> {
            let record = self
                .read()?
                .ok_or_else(|| invalid("lifecycle stop intent is absent"))?;
            if record.session != self.key
                || !matches!(
                    record.intent,
                    SessionIntent::Stopped | SessionIntent::UnregisterPending
                )
                || record.restart.is_some()
            {
                return Err(invalid(
                    "lifecycle intent is not stopped in this GUI session",
                ));
            }
            let fence = LifecycleStopFence {
                session: self.key,
                generation: record.generation,
                channel: crate::CHANNEL.to_owned(),
            };
            fence.validate()?;
            Ok(fence)
        }

        /// `key` names this process's GUI session, read in the running boot: a later stop,
        /// restart or sign-in start compares what the guard saves with it.
        pub fn acquire(key: GuiSessionKey, deadline: Instant) -> io::Result<Self> {
            Self::acquire_in(runtime_dir()?, key, deadline)
        }

        pub(crate) fn acquire_in(
            directory: PathBuf,
            key: GuiSessionKey,
            deadline: Instant,
        ) -> io::Result<Self> {
            key.validate()?;
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(directory.join("lifecycle.lock"))?;
            owned_file(&lock)?;
            loop {
                if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                    break;
                }
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::WouldBlock {
                    return Err(error);
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "another host lifecycle operation is still running",
                    ));
                }
                thread::sleep(Duration::from_millis(20));
            }
            let guard = Self {
                directory,
                key,
                boot: running_boot(),
                _lock: lock,
            };
            guard.read()?;
            Ok(guard)
        }

        fn read(&self) -> io::Result<Option<Record>> {
            read_record(&self.directory)
        }

        /// Whether `record` was saved in this guard's GUI session, across any wall-clock step.
        fn holds_session(&self, record: &Record) -> io::Result<bool> {
            names_session(
                &self.directory,
                record.session,
                record.generation,
                self.key,
                self.boot.as_deref(),
            )
        }

        /// A stop holds for the session that recorded it; another session may start.
        pub fn automatic_allowed(&self) -> io::Result<bool> {
            let Some(record) = self.read()? else {
                return Ok(true);
            };
            Ok(record.restart.is_none()
                && record.intent != SessionIntent::UnregisterPending
                && (record.intent == SessionIntent::Run || !self.holds_session(&record)?))
        }

        pub fn pending_unregistration(&self) -> io::Result<bool> {
            Ok(self
                .read()?
                .is_some_and(|record| record.intent == SessionIntent::UnregisterPending))
        }

        pub fn begin_unregistration(&self) -> io::Result<UnregistrationAttempt<'_>> {
            if self.pending_unregistration()? {
                return Err(invalid(PENDING_REMOVAL));
            }
            self.write_record(SessionIntent::UnregisterPending)?;
            Ok(UnregistrationAttempt(self))
        }

        /// Completes a pending removal only after macOS confirms no registration remains.
        /// Any unverifiable or failed step leaves the pending record unchanged.
        pub fn recover_unregistration(
            &self,
            registration: StartupRegistration,
            unregister: impl FnOnce() -> io::Result<StartupRegistration>,
        ) -> io::Result<UnregistrationRecovery> {
            if !self.pending_unregistration()? {
                return Ok(UnregistrationRecovery::NotPending);
            }
            let recovery = match registration {
                StartupRegistration::NotRegistered | StartupRegistration::NotFound => {
                    UnregistrationRecovery::Cleared
                }
                StartupRegistration::Enabled | StartupRegistration::RequiresApproval => {
                    if unregister()? != StartupRegistration::NotRegistered {
                        return Err(invalid(
                            "macOS did not confirm startup removal; the removal is still pending",
                        ));
                    }
                    UnregistrationRecovery::Unregistered
                }
                StartupRegistration::Unavailable => {
                    return Err(invalid(
                        "macOS startup registration status is unavailable; the removal is still pending",
                    ))
                }
            };
            UnregistrationAttempt(self).complete()?;
            Ok(recovery)
        }

        pub fn write(&self, intent: SessionIntent) -> io::Result<()> {
            if intent != SessionIntent::UnregisterPending && self.pending_unregistration()? {
                return Err(invalid(PENDING_REMOVAL));
            }
            self.write_record(intent)
        }

        /// Before sign-in registration: records `Stopped`, so an approval granted later
        /// does not start hosting on its own. A detached run is kept only while its native
        /// host is running, so that host keeps running until registration is confirmed and
        /// `Run` replaces the record. A detached run whose host failed or exited is not
        /// a request to host, so it is replaced by `Stopped` too, as is an unreadable
        /// marker.
        pub fn prepare_registration(&self, detached_host_running: bool) -> io::Result<()> {
            if detached_host_running && self.detached_run().unwrap_or(false) {
                return Ok(());
            }
            self.write(SessionIntent::Stopped)
        }

        /// Records `Run` for this GUI session with detached hosting allowed. Any later
        /// plain `write` (a stop, a foreground start, or confirmed startup installation)
        /// clears it.
        pub fn write_detached_run(&self) -> io::Result<()> {
            if self.pending_unregistration()? {
                return Err(invalid(PENDING_REMOVAL));
            }
            // An existing marker keeps allowing the running host while the record
            // advances; replacing it with a newer generation first would not.
            let was_detached = self.detached_run().unwrap_or(false);
            let generation = next_generation(self.read()?.as_ref())?;
            self.store_record(&Record {
                schema_version: 2,
                session: self.key,
                intent: SessionIntent::Run,
                generation,
                restart: None,
            })?;
            if was_detached {
                return Ok(());
            }
            self.store(
                DETACHED_FILE,
                &DetachedRun {
                    session: self.key,
                    generation,
                },
            )
        }

        pub fn detached_run(&self) -> io::Result<bool> {
            detached_hosting_for(&self.directory, self.key, self.boot.as_deref())
        }

        pub fn reserve_restart(
            &self,
            old_instance: HostInstance,
            lifetime: HostLifetime,
            authority: ResumeAuthority,
        ) -> io::Result<RestartTicket> {
            if !matches!(
                (lifetime, &authority),
                (
                    HostLifetime::Terminal { .. },
                    ResumeAuthority::Foreground { .. }
                ) | (HostLifetime::Native {}, ResumeAuthority::Native {})
            ) {
                return Err(invalid("host lifetime cannot authorize this restart"));
            }
            let record = self.read()?;
            if let Some(record) = &record {
                if record.restart.is_some()
                    || record.intent == SessionIntent::UnregisterPending
                    || (record.intent == SessionIntent::Stopped && self.holds_session(record)?)
                {
                    return Err(invalid(
                        "startup intent does not allow a restart reservation",
                    ));
                }
            }
            let ticket = RestartTicket {
                id: nonce()?,
                old_instance,
                channel: crate::CHANNEL.to_owned(),
                session: self.key,
                generation: next_generation(record.as_ref())?,
                authority,
            };
            ticket.validate()?;
            self.store_record(&Record {
                schema_version: 2,
                session: self.key,
                intent: SessionIntent::Run,
                generation: ticket.generation,
                restart: Some(ticket.clone()),
            })?;
            Ok(ticket)
        }

        pub fn restart_reservation(&self) -> io::Result<Option<RestartTicket>> {
            Ok(self.read()?.and_then(|record| record.restart))
        }

        /// The caller proves coordinator and owner liveness plus old-host lock release,
        /// and keeps this guard held through replacement launch.
        pub fn consume_restart(&self, ticket: &RestartTicket) -> io::Result<()> {
            ticket.validate()?;
            let record = self
                .read()?
                .ok_or_else(|| invalid("restart reservation is absent"))?;
            // The record holds the ticket only with the record's own session.
            if ticket.channel != crate::CHANNEL
                || ticket.generation != record.generation
                || record.intent != SessionIntent::Run
                || record.restart.as_ref() != Some(ticket)
                || !self.holds_session(&record)?
            {
                return Err(invalid("restart reservation no longer matches"));
            }
            self.store_record(&Record {
                schema_version: 2,
                session: self.key,
                intent: SessionIntent::Run,
                generation: next_generation(Some(&record))?,
                restart: None,
            })
        }

        /// Removes the detached marker before the record changes, so an interrupted
        /// write leaves no detached run behind.
        fn write_record(&self, intent: SessionIntent) -> io::Result<()> {
            remove_if_present(&self.directory.join(DETACHED_FILE))?;
            self.store_record(&Record {
                schema_version: 2,
                session: self.key,
                intent,
                generation: next_generation(self.read()?.as_ref())?,
                restart: None,
            })
        }

        fn store_record(&self, record: &Record) -> io::Result<()> {
            self.keep_boot_identity(record.generation)?;
            self.store(INTENT_FILE, record)
        }

        /// Before a record of `generation` is saved, makes the boot identity name the
        /// running boot from a generation no higher. One that already does is kept, so a
        /// reader without the lock never finds it missing between two writes, and an
        /// unreadable one is replaced. With the running boot unknown it is left as it is:
        /// it names this boot or one that ended.
        ///
        /// A marker of `generation` or above predates a generation reset (the record gone
        /// while the marker stayed), and the identity is about to claim it for this boot, so
        /// it is removed first. A marker below `generation` stays.
        fn keep_boot_identity(&self, generation: u64) -> io::Result<()> {
            let Some(boot) = &self.boot else {
                return Ok(());
            };
            let current = read_boot_identity(&self.directory).ok().flatten();
            if current.is_some_and(|identity| {
                identity.boot_session == *boot && identity.first_generation <= generation
            }) {
                return Ok(());
            }
            if read_detached(&self.directory)
                .ok()
                .flatten()
                .is_some_and(|detached| detached.generation >= generation)
            {
                remove_if_present(&self.directory.join(DETACHED_FILE))?;
            }
            self.store(
                BOOT_FILE,
                &BootIdentity {
                    first_generation: generation,
                    boot_session: boot.clone(),
                },
            )
        }

        fn store(&self, name: &str, value: &impl Serialize) -> io::Result<()> {
            let path = self.directory.join(format!("intent-{}.tmp", nonce()?));
            let result = (|| {
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&path)?;
                serde_json::to_writer(&mut file, value)?;
                file.write_all(b"\n")?;
                file.sync_all()?;
                fs::rename(&path, self.directory.join(name))?;
                File::open(&self.directory)?.sync_all()
            })();
            if result.is_err() {
                let _ = fs::remove_file(&path);
            }
            result
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

        struct TestDirectory(PathBuf);

        impl TestDirectory {
            fn new() -> Self {
                let path = std::env::temp_dir().join(format!("rdx-restart-{}", nonce().unwrap()));
                fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
                Self(path)
            }

            fn acquire(&self, key: GuiSessionKey) -> io::Result<LifecycleGuard> {
                LifecycleGuard::acquire_in(
                    self.0.clone(),
                    key,
                    Instant::now() + Duration::from_millis(30),
                )
            }

            fn write_json(&self, json: &str) {
                fs::write(self.0.join("startup-intent.json"), json).unwrap();
                fs::set_permissions(
                    self.0.join("startup-intent.json"),
                    fs::Permissions::from_mode(0o600),
                )
                .unwrap();
            }
        }

        impl TestDirectory {
            fn write_marker(&self, bytes: &[u8]) {
                let path = self.0.join("startup-detached.json");
                fs::write(&path, bytes).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            }

            /// Leaves the boot identity as a boot other than the running one wrote it, first
            /// for `first_generation`.
            fn write_earlier_boot(&self, first_generation: u64) {
                let path = self.0.join("startup-boot.json");
                let value = serde_json::json!({"first_generation":first_generation,
                    "boot_session":EARLIER_BOOT});
                fs::write(&path, value.to_string()).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            }
        }

        /// A boot session identifier that no running Mac reports.
        const EARLIER_BOOT: &str = "6F1E0D2C-3B4A-4958-8776-655443322110";

        /// The same GUI session after macOS stepped the wall clock, which moves the boot
        /// time it reports (by 89 ms on the step seen on 2026-10-15).
        fn stepped(key: GuiSessionKey) -> GuiSessionKey {
            GuiSessionKey {
                boot_microseconds: key.boot_microseconds + 89_354,
                ..key
            }
        }

        impl Drop for TestDirectory {
            fn drop(&mut self) {
                fs::remove_dir_all(&self.0).unwrap();
            }
        }

        fn session() -> GuiSessionKey {
            GuiSessionKey {
                boot_seconds: 1,
                boot_microseconds: 2,
                audit_session: 3,
            }
        }

        fn reserve(guard: &LifecycleGuard) -> RestartTicket {
            guard
                .reserve_restart(
                    nonce().unwrap().try_into().unwrap(),
                    HostLifetime::Terminal {
                        transfer_ready: true,
                    },
                    ResumeAuthority::Foreground {
                        command_nonce: nonce().unwrap(),
                    },
                )
                .unwrap()
        }

        #[test]
        fn detached_run_survives_permission_restart_and_ends_with_any_plain_write() {
            let directory = TestDirectory::new();
            let other = GuiSessionKey {
                audit_session: 10,
                ..session()
            };
            {
                let guard = directory.acquire(session()).unwrap();
                assert!(!guard.detached_run().unwrap());
                guard.write_detached_run().unwrap();
                assert!(guard.detached_run().unwrap());
                assert!(guard.automatic_allowed().unwrap());
                let ticket = guard
                    .reserve_restart(
                        nonce().unwrap().try_into().unwrap(),
                        HostLifetime::Native {},
                        ResumeAuthority::Native {},
                    )
                    .unwrap();
                assert!(guard.detached_run().unwrap());
                guard.consume_restart(&ticket).unwrap();
                assert!(guard.detached_run().unwrap());
                assert!(detached_hosting_in(&directory.0, session()).unwrap());
                assert!(!detached_hosting_in(&directory.0, other).unwrap());
                guard.write(SessionIntent::Stopped).unwrap();
                assert!(!guard.detached_run().unwrap());
                guard.write_detached_run().unwrap();
                guard.write(SessionIntent::Run).unwrap();
                assert!(!guard.detached_run().unwrap());
                assert!(!detached_hosting_in(&directory.0, session()).unwrap());
            }
            let guard = directory.acquire(other).unwrap();
            assert!(!guard.detached_run().unwrap());
        }

        #[test]
        fn startup_installation_keeps_a_detached_run_until_registration_is_confirmed() {
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            guard.write_detached_run().unwrap();
            guard.prepare_registration(true).unwrap();
            assert!(guard.detached_run().unwrap());
            assert!(detached_hosting_in(&directory.0, session()).unwrap());
            guard.write(SessionIntent::Run).unwrap();
            assert!(!detached_hosting_in(&directory.0, session()).unwrap());
        }

        #[test]
        fn startup_installation_drops_a_detached_run_whose_host_is_gone() {
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            guard.write_detached_run().unwrap();
            guard.prepare_registration(false).unwrap();
            assert!(!guard.detached_run().unwrap());
            assert!(!guard.automatic_allowed().unwrap());
        }

        #[test]
        fn startup_installation_without_a_detached_run_records_stopped() {
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            guard.write(SessionIntent::Run).unwrap();
            guard.prepare_registration(true).unwrap();
            assert!(!guard.automatic_allowed().unwrap());
            guard.write(SessionIntent::UnregisterPending).unwrap();
            assert!(guard.prepare_registration(false).is_err());
        }

        /// The shapes that builds before the boot identity parse, frozen here rather than
        /// nested from the live types: every one rejects unknown fields, so the record, the
        /// marker, a ticket and a fence must keep exactly these fields. `PreDetach*` are the
        /// record shapes that builds before `host --detach` parse.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct FrozenSessionKey {
            boot_seconds: u64,
            boot_microseconds: u32,
            audit_session: u32,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        #[allow(dead_code)]
        enum FrozenIntent {
            Run,
            Stopped,
            UnregisterPending,
        }

        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
        #[allow(dead_code)]
        enum FrozenAuthority {
            Foreground { command_nonce: String },
            Native {},
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct FrozenRestartTicket {
            id: String,
            old_instance: String,
            channel: String,
            session: FrozenSessionKey,
            generation: u64,
            authority: FrozenAuthority,
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct FrozenStopFence {
            session: FrozenSessionKey,
            generation: u64,
            channel: String,
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct FrozenDetachedRun {
            session: FrozenSessionKey,
            generation: u64,
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct PreDetachRecord {
            schema_version: u8,
            session: FrozenSessionKey,
            intent: FrozenIntent,
            generation: u64,
            #[serde(deserialize_with = "Option::deserialize")]
            restart: Option<FrozenRestartTicket>,
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct PreDetachLegacyRecord {
            schema_version: u8,
            session: FrozenSessionKey,
            intent: FrozenIntent,
        }

        #[derive(Deserialize)]
        #[serde(untagged)]
        #[allow(dead_code)]
        enum PreDetachStoredRecord {
            Current(PreDetachRecord),
            Legacy(PreDetachLegacyRecord),
        }

        fn readable_by_pre_detach_builds(directory: &TestDirectory) -> bool {
            let bytes = fs::read(directory.0.join("startup-intent.json")).unwrap();
            serde_json::from_slice::<PreDetachStoredRecord>(&bytes).is_ok()
        }

        #[test]
        fn a_detached_run_keeps_the_record_readable_by_earlier_builds() {
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            guard.write_detached_run().unwrap();
            assert!(readable_by_pre_detach_builds(&directory));
            reserve_native(&guard);
            assert!(readable_by_pre_detach_builds(&directory));
            assert!(guard.detached_run().unwrap());
        }

        /// Builds that know nothing of the boot identity read the record, the marker, a
        /// ticket and a fence this build writes: the boot identity is a file of its own,
        /// which they never open.
        #[test]
        fn earlier_builds_read_every_lifecycle_file_this_build_writes() {
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            guard.write_detached_run().unwrap();
            let ticket = reserve_native(&guard);
            assert!(readable_by_pre_detach_builds(&directory));
            let ticket_bytes = serde_json::to_vec(&ticket).unwrap();
            assert!(serde_json::from_slice::<FrozenRestartTicket>(&ticket_bytes).is_ok());
            guard.consume_restart(&ticket).unwrap();
            assert!(readable_by_pre_detach_builds(&directory));
            let marker = fs::read(directory.0.join("startup-detached.json")).unwrap();
            assert!(serde_json::from_slice::<FrozenDetachedRun>(&marker).is_ok());
            guard.write(SessionIntent::Stopped).unwrap();
            assert!(readable_by_pre_detach_builds(&directory));
            let fence = serde_json::to_vec(&guard.stop_fence().unwrap()).unwrap();
            assert!(serde_json::from_slice::<FrozenStopFence>(&fence).is_ok());
        }

        /// macOS moves the boot time it reports when it steps the wall clock. A `host
        /// --detach` host without sign-in registration checks its marker every second, and
        /// once stopped itself about a second after a step; a restart across the step keeps
        /// the marker too, while another sign-in is still refused.
        #[cfg(target_os = "macos")]
        #[test]
        fn a_detached_run_holds_across_a_wall_clock_step() {
            let directory = TestDirectory::new();
            directory
                .acquire(session())
                .unwrap()
                .write_detached_run()
                .unwrap();
            let after = stepped(session());
            assert!(detached_hosting_in(&directory.0, after).unwrap());
            let guard = directory.acquire(after).unwrap();
            let ticket = reserve_native(&guard);
            guard.consume_restart(&ticket).unwrap();
            assert!(guard.detached_run().unwrap());
            assert!(detached_hosting_in(&directory.0, session()).unwrap());
            let other_sign_in = GuiSessionKey {
                audit_session: 10,
                ..after
            };
            assert!(!detached_hosting_in(&directory.0, other_sign_in).unwrap());
        }

        /// A stop holds for its own session across a step: a sign-in start and a restart
        /// reservation are refused, while another sign-in may start.
        #[cfg(target_os = "macos")]
        #[test]
        fn a_stop_holds_for_its_own_session_across_a_wall_clock_step() {
            let directory = TestDirectory::new();
            directory
                .acquire(session())
                .unwrap()
                .write(SessionIntent::Stopped)
                .unwrap();
            let guard = directory.acquire(stepped(session())).unwrap();
            assert!(!guard.automatic_allowed().unwrap());
            assert!(guard
                .reserve_restart(
                    nonce().unwrap().try_into().unwrap(),
                    HostLifetime::Native {},
                    ResumeAuthority::Native {}
                )
                .is_err());
            drop(guard);
            let other_sign_in = GuiSessionKey {
                audit_session: 10,
                ..stepped(session())
            };
            assert!(directory
                .acquire(other_sign_in)
                .unwrap()
                .automatic_allowed()
                .unwrap());
        }

        #[cfg(target_os = "macos")]
        #[test]
        fn a_restart_reserved_before_a_wall_clock_step_is_consumed_after_it() {
            let directory = TestDirectory::new();
            let ticket = reserve(&directory.acquire(session()).unwrap());
            let guard = directory.acquire(stepped(session())).unwrap();
            guard.consume_restart(&ticket).unwrap();
            assert_eq!(guard.restart_reservation().unwrap(), None);
            assert!(guard.automatic_allowed().unwrap());
        }

        /// The audit session alone never names a session: macOS can give the next boot's
        /// sign-in the same one. Files an earlier boot wrote, with its own boot identity, are
        /// another session's, however the record's generations follow on.
        #[test]
        fn files_from_an_earlier_boot_are_another_sessions_with_the_same_audit_session() {
            let next_boot = GuiSessionKey {
                boot_seconds: 50,
                ..session()
            };
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            guard.write(SessionIntent::Stopped).unwrap();
            let generation = guard.read().unwrap().unwrap().generation;
            drop(guard);
            directory.write_earlier_boot(generation);
            assert!(directory
                .acquire(next_boot)
                .unwrap()
                .automatic_allowed()
                .unwrap());

            let directory = TestDirectory::new();
            let ticket = reserve(&directory.acquire(session()).unwrap());
            directory.write_earlier_boot(ticket.generation);
            assert!(directory
                .acquire(next_boot)
                .unwrap()
                .consume_restart(&ticket)
                .is_err());

            // A marker an earlier boot left stays its own even after this boot's restart
            // rewrites the record, which keeps the marker.
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            guard.write_detached_run().unwrap();
            let marker_generation = guard.read().unwrap().unwrap().generation;
            drop(guard);
            directory.write_earlier_boot(marker_generation);
            assert!(!detached_hosting_in(&directory.0, next_boot).unwrap());
            let guard = directory.acquire(next_boot).unwrap();
            let ticket = reserve_native(&guard);
            guard.consume_restart(&ticket).unwrap();
            assert!(!guard.detached_run().unwrap());
        }

        /// A record that a build knowing nothing of the boot identity wrote, with no boot
        /// identity beside it, is judged by its exact key.
        #[test]
        fn a_record_with_no_boot_identity_is_judged_by_its_exact_key() {
            let directory = TestDirectory::new();
            directory.write_json(
                &serde_json::json!({"schema_version":2,"session":session(),
                    "intent":"stopped","generation":4,"restart":null})
                .to_string(),
            );
            assert!(directory
                .acquire(stepped(session()))
                .unwrap()
                .automatic_allowed()
                .unwrap());
            assert!(!directory
                .acquire(session())
                .unwrap()
                .automatic_allowed()
                .unwrap());
        }

        /// A key that matches exactly names its session whatever boot the boot identity
        /// names: a build that does not know the file, or a guard that cannot read the
        /// running boot, writes a record after it and leaves it as it was.
        #[test]
        fn an_exact_key_names_its_session_whatever_boot_the_boot_identity_names() {
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            guard.write(SessionIntent::Run).unwrap();
            let generation = guard.read().unwrap().unwrap().generation;
            drop(guard);
            directory.write_earlier_boot(generation);
            directory.write_json(
                &serde_json::json!({"schema_version":2,"session":session(),
                    "intent":"stopped","generation":generation + 1,"restart":null})
                .to_string(),
            );
            let guard = directory.acquire(session()).unwrap();
            assert!(!guard.automatic_allowed().unwrap());
            assert!(guard
                .reserve_restart(
                    nonce().unwrap().try_into().unwrap(),
                    HostLifetime::Native {},
                    ResumeAuthority::Native {}
                )
                .is_err());
            drop(guard);

            let directory = TestDirectory::new();
            directory.write_earlier_boot(1);
            let mut blind = directory.acquire(session()).unwrap();
            blind.boot = None;
            blind.write(SessionIntent::Stopped).unwrap();
            drop(blind);
            assert!(!directory
                .acquire(session())
                .unwrap()
                .automatic_allowed()
                .unwrap());
        }

        /// The record can be gone while a marker stays (`/tmp` is cleaned of files unused
        /// for three days), and the new record starts again at a low generation. Once it
        /// passes the marker's, that marker must not allow detached hosting; a marker below
        /// the generation written when the boot identity is rewritten stays.
        #[cfg(target_os = "macos")]
        #[test]
        fn a_marker_from_before_a_generation_reset_never_allows_detached_hosting() {
            let directory = TestDirectory::new();
            directory.write_marker(
                serde_json::json!({"session":session(),"generation":7})
                    .to_string()
                    .as_bytes(),
            );
            directory.write_earlier_boot(1);
            let guard = directory.acquire(session()).unwrap();
            while guard.read().unwrap().map_or(0, |record| record.generation) < 7 {
                let ticket = reserve_native(&guard);
                guard.consume_restart(&ticket).unwrap();
            }
            assert!(!guard.detached_run().unwrap());
            assert!(!detached_hosting_in(&directory.0, session()).unwrap());
            drop(guard);

            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            guard.write_detached_run().unwrap();
            fs::remove_file(directory.0.join("startup-boot.json")).unwrap();
            let ticket = reserve_native(&guard);
            guard.consume_restart(&ticket).unwrap();
            assert!(guard.detached_run().unwrap());
        }

        /// An unreadable boot identity is an error in each check that reads it, as an
        /// unreadable marker is, and the next write replaces it.
        #[cfg(target_os = "macos")]
        #[test]
        fn an_unreadable_boot_identity_refuses_until_the_next_write_replaces_it() {
            fn garbled(directory: &TestDirectory, check: impl Fn() -> io::Result<bool>) {
                let path = directory.0.join("startup-boot.json");
                let genuine = fs::read(&path).unwrap();
                fs::write(&path, b"{").unwrap();
                assert!(check().is_err());
                fs::write(&path, genuine).unwrap();
                assert!(check().is_ok());
            }

            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            guard.write(SessionIntent::Stopped).unwrap();
            garbled(&directory, || guard.automatic_allowed());

            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            let ticket = reserve(&guard);
            garbled(&directory, || guard.consume_restart(&ticket).map(|()| true));

            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            guard.write_detached_run().unwrap();
            garbled(&directory, || detached_hosting_in(&directory.0, session()));

            fs::write(directory.0.join("startup-boot.json"), b"{").unwrap();
            guard.write(SessionIntent::Stopped).unwrap();
            assert!(read_boot_identity(&directory.0).unwrap().is_some());
        }

        fn reserve_native(guard: &LifecycleGuard) -> RestartTicket {
            guard
                .reserve_restart(
                    nonce().unwrap().try_into().unwrap(),
                    HostLifetime::Native {},
                    ResumeAuthority::Native {},
                )
                .unwrap()
        }

        #[test]
        fn a_plain_write_removes_the_detached_marker() {
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            guard.write_detached_run().unwrap();
            assert!(directory.0.join("startup-detached.json").exists());
            guard.write(SessionIntent::Run).unwrap();
            assert!(!directory.0.join("startup-detached.json").exists());
            assert!(!guard.detached_run().unwrap());
        }

        #[test]
        fn a_detached_marker_needs_a_run_intent_in_its_own_session() {
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            guard.write_detached_run().unwrap();
            let marker = fs::read(directory.0.join("startup-detached.json")).unwrap();
            guard.write(SessionIntent::Stopped).unwrap();
            directory.write_marker(&marker);
            assert!(!detached_hosting_in(&directory.0, session()).unwrap());
            guard.write(SessionIntent::Run).unwrap();
            let other = GuiSessionKey {
                audit_session: 10,
                ..session()
            };
            directory.write_marker(&marker);
            assert!(detached_hosting_in(&directory.0, session()).unwrap());
            assert!(!detached_hosting_in(&directory.0, other).unwrap());
        }

        #[test]
        fn a_corrupt_detached_marker_never_blocks_lifecycle_commands() {
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            guard.write(SessionIntent::Run).unwrap();
            drop(guard);
            directory.write_marker(b"{");
            assert!(detached_hosting_in(&directory.0, session()).is_err());
            let guard = directory.acquire(session()).unwrap();
            guard.prepare_registration(true).unwrap();
            assert!(!guard.automatic_allowed().unwrap());
            directory.write_marker(b"{");
            guard.write(SessionIntent::Stopped).unwrap();
            assert!(!directory.0.join("startup-detached.json").exists());
            assert!(!detached_hosting_in(&directory.0, session()).unwrap());
        }

        #[test]
        fn pending_removal_blocks_detached_run() {
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            guard.write(SessionIntent::UnregisterPending).unwrap();
            assert!(guard.write_detached_run().is_err());
            assert!(!guard.detached_run().unwrap());
        }

        #[test]
        fn stop_fence_validates_without_reacquiring_the_held_lock() {
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            assert!(guard.stop_fence().is_err());
            guard.write(SessionIntent::Stopped).unwrap();
            let stopped = guard.stop_fence().unwrap();
            assert!(directory.acquire(session()).is_err());
            validate_stop_fence_in(&directory.0, &stopped).unwrap();
            for changed in [
                LifecycleStopFence {
                    generation: stopped.generation + 1,
                    ..stopped.clone()
                },
                LifecycleStopFence {
                    session: GuiSessionKey {
                        audit_session: 10,
                        ..session()
                    },
                    ..stopped.clone()
                },
                LifecycleStopFence {
                    channel: if crate::CHANNEL == "release" {
                        "development"
                    } else {
                        "release"
                    }
                    .into(),
                    ..stopped.clone()
                },
            ] {
                assert!(changed.validate().is_ok());
                assert!(validate_stop_fence_in(&directory.0, &changed).is_err());
            }
            guard.write(SessionIntent::Run).unwrap();
            assert!(guard.stop_fence().is_err());
            assert!(validate_stop_fence_in(&directory.0, &stopped).is_err());
            let run = guard.read().unwrap().unwrap();
            let run_fence = LifecycleStopFence {
                generation: run.generation,
                ..stopped.clone()
            };
            assert!(validate_stop_fence_in(&directory.0, &run_fence).is_err());
            let ticket = reserve(&guard);
            let restart_fence = LifecycleStopFence {
                generation: ticket.generation,
                ..stopped.clone()
            };
            assert!(guard.stop_fence().is_err());
            assert!(validate_stop_fence_in(&directory.0, &restart_fence).is_err());
            let attempt = guard.begin_unregistration().unwrap();
            let pending = guard.stop_fence().unwrap();
            validate_stop_fence_in(&directory.0, &pending).unwrap();
            attempt.complete().unwrap();
            assert!(validate_stop_fence_in(&directory.0, &pending).is_err());
            validate_stop_fence_in(&directory.0, &guard.stop_fence().unwrap()).unwrap();
            drop(guard);
            let next_login = directory
                .acquire(GuiSessionKey {
                    audit_session: 10,
                    ..session()
                })
                .unwrap();
            assert!(next_login.stop_fence().is_err());
        }

        #[test]
        fn stop_fence_reader_rejects_unsafe_or_missing_records() {
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            let fence = LifecycleStopFence {
                session: session(),
                generation: 1,
                channel: crate::CHANNEL.into(),
            };
            assert!(validate_stop_fence_in(&directory.0, &fence).is_err());
            guard.write(SessionIntent::Stopped).unwrap();
            let fence = guard.stop_fence().unwrap();
            let path = directory.0.join("startup-intent.json");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(validate_stop_fence_in(&directory.0, &fence).is_err());
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            let target = directory.0.join("intent-target.json");
            fs::rename(&path, &target).unwrap();
            std::os::unix::fs::symlink(&target, &path).unwrap();
            assert!(validate_stop_fence_in(&directory.0, &fence).is_err());
        }

        #[test]
        fn restart_ticket_requires_exact_match_and_is_consumed_once() {
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            let ticket = reserve(&guard);
            assert!(!guard.automatic_allowed().unwrap());
            let mut candidates = Vec::new();
            let mut changed = ticket.clone();
            changed.id = nonce().unwrap();
            candidates.push(changed);
            let mut changed = ticket.clone();
            changed.old_instance = nonce().unwrap().try_into().unwrap();
            candidates.push(changed);
            let mut changed = ticket.clone();
            changed.channel = if crate::CHANNEL == "release" {
                "development"
            } else {
                "release"
            }
            .into();
            candidates.push(changed);
            for key in [
                GuiSessionKey {
                    boot_seconds: 10,
                    ..session()
                },
                GuiSessionKey {
                    boot_microseconds: 10,
                    ..session()
                },
                GuiSessionKey {
                    audit_session: 10,
                    ..session()
                },
            ] {
                let mut changed = ticket.clone();
                changed.session = key;
                candidates.push(changed);
            }
            let mut changed = ticket.clone();
            changed.generation += 1;
            candidates.push(changed);
            let mut changed = ticket.clone();
            changed.authority = ResumeAuthority::Native {};
            candidates.push(changed);
            let mut changed = ticket.clone();
            changed.authority = ResumeAuthority::Foreground {
                command_nonce: nonce().unwrap(),
            };
            candidates.push(changed);
            for changed in candidates {
                assert!(changed.validate().is_ok());
                assert!(guard.consume_restart(&changed).is_err());
                assert_eq!(guard.restart_reservation().unwrap(), Some(ticket.clone()));
            }
            guard.consume_restart(&ticket).unwrap();
            assert_eq!(guard.restart_reservation().unwrap(), None);
            assert_eq!(
                guard.read().unwrap().unwrap().generation,
                ticket.generation + 1
            );
            assert!(guard.automatic_allowed().unwrap());
            assert!(guard.consume_restart(&ticket).is_err());
            let next = reserve(&guard);
            assert!(next.generation > ticket.generation);
            assert!(guard.consume_restart(&ticket).is_err());
            guard.consume_restart(&next).unwrap();
        }

        #[test]
        fn restart_rejects_lifetime_and_authority_mismatches() {
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            for (lifetime, authority) in [
                (HostLifetime::Stopping {}, ResumeAuthority::Native {}),
                (
                    HostLifetime::Stopping {},
                    ResumeAuthority::Foreground {
                        command_nonce: nonce().unwrap(),
                    },
                ),
                (
                    HostLifetime::Terminal {
                        transfer_ready: true,
                    },
                    ResumeAuthority::Native {},
                ),
                (
                    HostLifetime::Native {},
                    ResumeAuthority::Foreground {
                        command_nonce: nonce().unwrap(),
                    },
                ),
                (
                    HostLifetime::Terminal {
                        transfer_ready: false,
                    },
                    ResumeAuthority::Foreground {
                        command_nonce: "invalid".into(),
                    },
                ),
            ] {
                assert!(guard
                    .reserve_restart(nonce().unwrap().try_into().unwrap(), lifetime, authority)
                    .is_err());
                assert!(guard.read().unwrap().is_none());
            }
            let ticket = guard
                .reserve_restart(
                    nonce().unwrap().try_into().unwrap(),
                    HostLifetime::Native {},
                    ResumeAuthority::Native {},
                )
                .unwrap();
            guard.consume_restart(&ticket).unwrap();
            let ticket = guard
                .reserve_restart(
                    nonce().unwrap().try_into().unwrap(),
                    HostLifetime::Terminal {
                        transfer_ready: false,
                    },
                    ResumeAuthority::Foreground {
                        command_nonce: nonce().unwrap(),
                    },
                )
                .unwrap();
            guard.consume_restart(&ticket).unwrap();
        }

        #[test]
        fn stale_reservation_blocks_automatic_and_reserve_until_explicit_run() {
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            let ticket = reserve(&guard);
            drop(guard);
            let new_session = GuiSessionKey {
                audit_session: 10,
                ..session()
            };
            let guard = directory.acquire(new_session).unwrap();
            assert!(!guard.automatic_allowed().unwrap());
            assert!(guard.consume_restart(&ticket).is_err());
            assert!(guard
                .reserve_restart(
                    nonce().unwrap().try_into().unwrap(),
                    HostLifetime::Native {},
                    ResumeAuthority::Native {}
                )
                .is_err());
            assert_eq!(guard.restart_reservation().unwrap(), Some(ticket.clone()));
            guard.write(SessionIntent::Run).unwrap();
            assert!(guard.automatic_allowed().unwrap());
            assert!(guard.consume_restart(&ticket).is_err());
            let mut record = guard.read().unwrap().unwrap();
            let mut foreign = reserve(&guard);
            foreign.channel = if crate::CHANNEL == "release" {
                "development"
            } else {
                "release"
            }
            .into();
            record.generation = foreign.generation;
            record.restart = Some(foreign.clone());
            guard.store_record(&record).unwrap();
            assert!(!guard.automatic_allowed().unwrap());
            assert!(guard.consume_restart(&foreign).is_err());
            assert!(guard
                .reserve_restart(
                    nonce().unwrap().try_into().unwrap(),
                    HostLifetime::Native {},
                    ResumeAuthority::Native {}
                )
                .is_err());
            guard.write(SessionIntent::Run).unwrap();
            assert!(guard.automatic_allowed().unwrap());
        }

        #[test]
        fn stop_and_unregistration_invalidate_restart_without_clearing_pending() {
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            let ticket = reserve(&guard);
            guard.write(SessionIntent::Stopped).unwrap();
            assert!(guard.consume_restart(&ticket).is_err());
            assert_eq!(guard.restart_reservation().unwrap(), None);
            assert!(!guard.automatic_allowed().unwrap());
            assert!(guard
                .reserve_restart(
                    nonce().unwrap().try_into().unwrap(),
                    HostLifetime::Native {},
                    ResumeAuthority::Native {}
                )
                .is_err());
            guard.write(SessionIntent::Run).unwrap();
            let ticket = reserve(&guard);
            let attempt = guard.begin_unregistration().unwrap();
            assert_eq!(guard.restart_reservation().unwrap(), None);
            assert!(guard.consume_restart(&ticket).is_err());
            assert!(guard.write(SessionIntent::Run).is_err());
            assert!(guard.write(SessionIntent::Stopped).is_err());
            assert!(guard
                .reserve_restart(
                    nonce().unwrap().try_into().unwrap(),
                    HostLifetime::Native {},
                    ResumeAuthority::Native {}
                )
                .is_err());
            attempt.complete().unwrap();
            assert!(!guard.pending_unregistration().unwrap());
            assert!(!guard.automatic_allowed().unwrap());
        }

        #[test]
        fn pending_unregistration_recovery_follows_actual_registration() {
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            let unexpected =
                || -> io::Result<StartupRegistration> { panic!("unregistration must not run") };
            assert_eq!(
                guard
                    .recover_unregistration(StartupRegistration::Enabled, unexpected)
                    .unwrap(),
                UnregistrationRecovery::NotPending
            );
            assert!(guard.read().unwrap().is_none());
            for registration in [
                StartupRegistration::NotRegistered,
                StartupRegistration::NotFound,
            ] {
                let _interrupted = guard.begin_unregistration().unwrap();
                assert_eq!(
                    guard
                        .recover_unregistration(registration, unexpected)
                        .unwrap(),
                    UnregistrationRecovery::Cleared
                );
                assert!(!guard.pending_unregistration().unwrap());
                assert!(!guard.automatic_allowed().unwrap());
                assert_eq!(
                    guard.read().unwrap().unwrap().intent,
                    SessionIntent::Stopped
                );
            }
            for registration in [
                StartupRegistration::Enabled,
                StartupRegistration::RequiresApproval,
            ] {
                let _interrupted = guard.begin_unregistration().unwrap();
                let mut calls = 0;
                assert_eq!(
                    guard
                        .recover_unregistration(registration, || {
                            calls += 1;
                            Ok(StartupRegistration::NotRegistered)
                        })
                        .unwrap(),
                    UnregistrationRecovery::Unregistered
                );
                assert_eq!(calls, 1);
                assert!(!guard.pending_unregistration().unwrap());
                assert!(guard.write(SessionIntent::Run).is_ok());
            }
            assert_eq!(
                guard
                    .recover_unregistration(StartupRegistration::NotRegistered, unexpected)
                    .unwrap(),
                UnregistrationRecovery::NotPending
            );
        }

        #[test]
        fn failed_unregistration_recovery_keeps_the_removal_pending() {
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            let _interrupted = guard.begin_unregistration().unwrap();
            let pending = guard.read().unwrap().unwrap().generation;
            assert!(guard
                .recover_unregistration(StartupRegistration::Unavailable, || {
                    panic!("unverifiable status must not unregister")
                })
                .is_err());
            for outcome in [
                Ok(StartupRegistration::Enabled),
                Ok(StartupRegistration::RequiresApproval),
                Ok(StartupRegistration::Unavailable),
                Err(invalid("service failed")),
            ] {
                assert!(guard
                    .recover_unregistration(StartupRegistration::Enabled, || outcome)
                    .is_err());
                assert!(guard.pending_unregistration().unwrap());
                assert!(!guard.automatic_allowed().unwrap());
            }
            assert_eq!(guard.read().unwrap().unwrap().generation, pending);
            assert_eq!(
                guard
                    .recover_unregistration(StartupRegistration::NotRegistered, || {
                        panic!("already removed")
                    })
                    .unwrap(),
                UnregistrationRecovery::Cleared
            );
        }

        #[test]
        fn legacy_pending_record_is_recoverable() {
            let directory = TestDirectory::new();
            let legacy = serde_json::json!({"schema_version":1,"session":session(),"intent":"unregister_pending"});
            directory.write_json(&legacy.to_string());
            let guard = directory
                .acquire(GuiSessionKey {
                    audit_session: 10,
                    ..session()
                })
                .unwrap();
            assert_eq!(
                guard
                    .recover_unregistration(StartupRegistration::NotFound, || {
                        panic!("already removed")
                    })
                    .unwrap(),
                UnregistrationRecovery::Cleared
            );
            let record = guard.read().unwrap().unwrap();
            assert_eq!(record.schema_version, 2);
            assert_eq!(record.intent, SessionIntent::Stopped);
        }

        #[test]
        fn legacy_pending_migration_stays_pending_in_every_session() {
            let directory = TestDirectory::new();
            let legacy = serde_json::json!({"schema_version":1,"session":session(),"intent":"unregister_pending"});
            directory.write_json(&legacy.to_string());
            let guard = directory
                .acquire(GuiSessionKey {
                    audit_session: 10,
                    ..session()
                })
                .unwrap();
            assert_eq!(guard.read().unwrap().unwrap().generation, 0);
            assert!(guard.pending_unregistration().unwrap());
            assert!(!guard.automatic_allowed().unwrap());
            assert!(guard.write(SessionIntent::Run).is_err());
            assert!(guard.begin_unregistration().is_err());
            assert!(guard
                .reserve_restart(
                    nonce().unwrap().try_into().unwrap(),
                    HostLifetime::Native {},
                    ResumeAuthority::Native {}
                )
                .is_err());
            assert_eq!(
                fs::read_to_string(directory.0.join("startup-intent.json")).unwrap(),
                legacy.to_string()
            );
            guard.write(SessionIntent::UnregisterPending).unwrap();
            let record = guard.read().unwrap().unwrap();
            assert_eq!(record.schema_version, 2);
            assert_eq!(record.generation, 1);
            assert_eq!(record.intent, SessionIntent::UnregisterPending);
            assert!(record.restart.is_none());
        }

        #[test]
        fn lifecycle_records_reject_missing_unknown_duplicate_and_inconsistent_fields() {
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            let ticket = reserve(&guard);
            let current = serde_json::to_value(guard.read().unwrap().unwrap()).unwrap();
            drop(guard);
            let legacy = serde_json::json!({"schema_version":1,"session":session(),"intent":"unregister_pending"});
            for value in [&current, &legacy] {
                for key in value.as_object().unwrap().keys() {
                    let mut missing = value.clone();
                    missing.as_object_mut().unwrap().remove(key);
                    directory.write_json(&missing.to_string());
                    assert!(directory.acquire(session()).is_err(), "missing {key}");
                    let duplicate = format!("{{{key:?}:{},{}", value[key], &value.to_string()[1..]);
                    directory.write_json(&duplicate);
                    assert!(directory.acquire(session()).is_err(), "duplicate {key}");
                }
                let mut unknown = value.clone();
                unknown["unexpected"] = true.into();
                directory.write_json(&unknown.to_string());
                assert!(directory.acquire(session()).is_err());
            }
            for (field, value) in [
                ("schema_version", serde_json::json!(3)),
                ("generation", serde_json::json!(0)),
                ("generation", serde_json::json!(ticket.generation + 1)),
                ("intent", serde_json::json!("stopped")),
                (
                    "session",
                    serde_json::json!(GuiSessionKey {
                        audit_session: 10,
                        ..session()
                    }),
                ),
            ] {
                let mut changed = current.clone();
                changed[field] = value;
                directory.write_json(&changed.to_string());
                assert!(
                    directory.acquire(session()).is_err(),
                    "inconsistent {field}"
                );
            }
            let mut zero_generation = current;
            zero_generation["generation"] = 0.into();
            zero_generation["restart"] = serde_json::Value::Null;
            directory.write_json(&zero_generation.to_string());
            assert!(directory.acquire(session()).is_err());
        }

        #[test]
        fn generation_overflow_preserves_record() {
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            guard
                .store_record(&Record {
                    schema_version: 2,
                    session: session(),
                    intent: SessionIntent::Run,
                    generation: u64::MAX,
                    restart: None,
                })
                .unwrap();
            let before = fs::read(directory.0.join("startup-intent.json")).unwrap();
            assert!(guard.write(SessionIntent::Stopped).is_err());
            assert!(guard.begin_unregistration().is_err());
            assert!(guard
                .reserve_restart(
                    nonce().unwrap().try_into().unwrap(),
                    HostLifetime::Native {},
                    ResumeAuthority::Native {}
                )
                .is_err());
            assert_eq!(
                fs::read(directory.0.join("startup-intent.json")).unwrap(),
                before
            );
            let mut ticket = RestartTicket {
                id: nonce().unwrap(),
                old_instance: nonce().unwrap().try_into().unwrap(),
                channel: crate::CHANNEL.into(),
                session: session(),
                generation: u64::MAX,
                authority: ResumeAuthority::Native {},
            };
            let mut record = guard.read().unwrap().unwrap();
            record.restart = Some(ticket.clone());
            guard.store_record(&record).unwrap();
            assert!(guard.consume_restart(&ticket).is_err());
            assert_eq!(guard.restart_reservation().unwrap(), Some(ticket.clone()));
            ticket.generation -= 1;
            assert!(guard.consume_restart(&ticket).is_err());
        }

        #[test]
        fn competing_reservation_observes_first_after_lock_release() {
            let directory = TestDirectory::new();
            let guard = directory.acquire(session()).unwrap();
            let ticket = reserve(&guard);
            assert!(directory.acquire(session()).is_err());
            drop(guard);
            let competitor = directory.acquire(session()).unwrap();
            assert!(competitor
                .reserve_restart(
                    nonce().unwrap().try_into().unwrap(),
                    HostLifetime::Native {},
                    ResumeAuthority::Native {}
                )
                .is_err());
            assert_eq!(
                competitor.restart_reservation().unwrap(),
                Some(ticket.clone())
            );
            competitor.consume_restart(&ticket).unwrap();
        }

        #[test]
        fn stop_intent_survives_reacquisition_and_new_login_is_distinct() {
            let directory =
                PathBuf::from("/tmp").join(format!("rdx-intent-{}", &nonce().unwrap()[..24]));
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&directory)
                .unwrap();
            let key = GuiSessionKey {
                boot_seconds: 1,
                boot_microseconds: 0,
                audit_session: 2,
            };
            let acquire = |key| {
                LifecycleGuard::acquire_in(
                    directory.clone(),
                    key,
                    Instant::now() + Duration::from_millis(30),
                )
            };
            let guard = acquire(key).unwrap();
            assert!(guard.automatic_allowed().unwrap());
            guard.write(SessionIntent::Stopped).unwrap();
            assert!(!guard.automatic_allowed().unwrap());
            assert!(acquire(key).is_err());
            drop(guard);
            assert!(!acquire(key).unwrap().automatic_allowed().unwrap());
            assert!(acquire(GuiSessionKey {
                audit_session: 3,
                ..key
            })
            .unwrap()
            .automatic_allowed()
            .unwrap());
            acquire(key).unwrap().write(SessionIntent::Run).unwrap();
            assert!(acquire(key).unwrap().automatic_allowed().unwrap());
            let guard = acquire(key).unwrap();
            let attempt = guard.begin_unregistration().unwrap();
            assert!(guard.pending_unregistration().unwrap());
            assert!(guard.write(SessionIntent::Run).is_err());
            attempt.complete().unwrap();
            assert!(!guard.pending_unregistration().unwrap());
            assert!(!guard.automatic_allowed().unwrap());
            drop(guard);
            let guard = acquire(key).unwrap();
            let _unfinished = guard.begin_unregistration().unwrap();
            drop(guard);
            for registration in [
                StartupRegistration::NotRegistered,
                StartupRegistration::Enabled,
            ] {
                for key in [
                    key,
                    GuiSessionKey {
                        audit_session: 3,
                        ..key
                    },
                ] {
                    let guard = acquire(key).unwrap();
                    assert!(guard.pending_unregistration().unwrap(), "{registration:?}");
                    assert!(!guard.automatic_allowed().unwrap());
                    assert!(guard.write(SessionIntent::Run).is_err());
                    assert!(guard.write(SessionIntent::Stopped).is_err());
                    assert!(guard.begin_unregistration().is_err());
                    guard.write(SessionIntent::UnregisterPending).unwrap();
                    assert!(guard.pending_unregistration().unwrap());
                }
            }
            fs::write(directory.join("startup-intent.json"), b"{}").unwrap();
            assert!(acquire(key).is_err());
            fs::set_permissions(
                directory.join("lifecycle.lock"),
                fs::Permissions::from_mode(0o644),
            )
            .unwrap();
            assert!(acquire(key).is_err());
            fs::remove_dir_all(directory).unwrap();
        }
    }
}
#[cfg(unix)]
pub(crate) use intent::stop_fence_names_in;
#[cfg(unix)]
pub use intent::{detached_hosting, validate_stop_fence, LifecycleGuard, SessionIntent};

#[cfg(test)]
mod capability_tests {
    use super::*;

    #[test]
    fn reset_reports_recovery_without_changing_existing_report_bytes() {
        assert_eq!(
            serde_json::to_string(&StartupAction::Reset).unwrap(),
            "\"reset\""
        );
        assert_eq!(
            serde_json::to_string(&StartupAction::Detach).unwrap(),
            "\"detach\""
        );
        let report = StartupReport {
            registration: StartupRegistration::NotRegistered,
            hosting: StartupHosting::Absent {},
            recovery: None,
        };
        let existing = r#"{"registration":"not_registered","hosting":{"kind":"absent"}}"#;
        assert_eq!(serde_json::to_string(&report).unwrap(), existing);
        assert_eq!(
            serde_json::from_str::<StartupReport>(existing).unwrap(),
            report
        );
        for (recovery, wire) in [
            (UnregistrationRecovery::NotPending, "not_pending"),
            (UnregistrationRecovery::Cleared, "cleared"),
            (UnregistrationRecovery::Unregistered, "unregistered"),
        ] {
            let report = StartupReport {
                recovery: Some(recovery),
                ..report.clone()
            };
            let bytes = serde_json::to_string(&report).unwrap();
            assert!(bytes.contains(&format!(r#""recovery":"{wire}""#)));
            assert_eq!(
                serde_json::from_str::<StartupReport>(&bytes).unwrap(),
                report
            );
        }
        assert!(serde_json::from_str::<StartupReport>(
            r#"{"registration":"not_registered","hosting":{"kind":"absent"},"recovery":"other"}"#
        )
        .is_err());
    }

    #[test]
    fn restart_ticket_validation_rejects_invalid_fields_and_non_strict_json() {
        let ticket = RestartTicket {
            id: crate::nonce().unwrap(),
            old_instance: crate::nonce().unwrap().try_into().unwrap(),
            channel: "development".into(),
            session: GuiSessionKey {
                boot_seconds: 1,
                boot_microseconds: 2,
                audit_session: 3,
            },
            generation: 1,
            authority: ResumeAuthority::Foreground {
                command_nonce: crate::nonce().unwrap(),
            },
        };
        let value = serde_json::to_value(&ticket).unwrap();
        assert!(ticket.validate().is_ok());
        for (field, replacement) in [
            ("id", serde_json::json!("invalid")),
            ("old_instance", serde_json::json!("invalid")),
            ("channel", serde_json::json!("other")),
            ("generation", serde_json::json!(0)),
            (
                "authority",
                serde_json::json!({"kind":"foreground","command_nonce":"invalid"}),
            ),
        ] {
            let mut changed = value.clone();
            changed[field] = replacement;
            assert!(serde_json::from_value::<RestartTicket>(changed)
                .map(|ticket| ticket.validate().is_err())
                .unwrap_or(true));
        }
        for (field, replacement) in [
            ("audit_session", 0),
            ("audit_session", u32::MAX as u64),
            ("boot_seconds", 0),
            ("boot_microseconds", 1_000_000),
        ] {
            let mut changed = value.clone();
            changed["session"][field] = replacement.into();
            assert!(serde_json::from_value::<RestartTicket>(changed)
                .unwrap()
                .validate()
                .is_err());
        }
        for object in ["", "session", "authority"] {
            let fields = if object.is_empty() {
                &value
            } else {
                &value[object]
            };
            for key in fields.as_object().unwrap().keys() {
                let mut changed = value.clone();
                let target = if object.is_empty() {
                    &mut changed
                } else {
                    &mut changed[object]
                };
                target.as_object_mut().unwrap().remove(key);
                assert!(serde_json::from_value::<RestartTicket>(changed).is_err());
                let duplicate = format!("{{{key:?}:{},{}", fields[key], &fields.to_string()[1..]);
                let json = if object.is_empty() {
                    duplicate
                } else {
                    value.to_string().replace(&fields.to_string(), &duplicate)
                };
                assert!(serde_json::from_str::<RestartTicket>(&json).is_err());
            }
            let mut changed = value.clone();
            let target = if object.is_empty() {
                &mut changed
            } else {
                &mut changed[object]
            };
            target["unexpected"] = true.into();
            assert!(serde_json::from_value::<RestartTicket>(changed).is_err());
        }
        assert!(serde_json::from_value::<ResumeAuthority>(
            serde_json::json!({"kind":"native","command_nonce":crate::nonce().unwrap()})
        )
        .is_err());
    }

    #[test]
    fn capability_is_optional_for_legacy_but_strict_when_present() {
        let bundle =
            std::env::temp_dir().join(format!("rdx-capability-{}", crate::nonce().unwrap()));
        let directory = bundle.join("Contents/Resources");
        fs::create_dir_all(&directory).unwrap();
        assert_eq!(startup_capability(&bundle, "development").unwrap(), None);
        let value = serde_json::json!({"schema_version":1,"startup_api":1,
            "agent_plist":"dev.panicisreal.rdx.host.development.startup.plist",
            "lifetime_transfer":true,"minimum_os":"13.0"});
        let path = directory.join("rdx-startup.json");
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(startup_capability(&bundle, "development")
            .unwrap()
            .is_some());
        assert!(startup_capability(&bundle, "release").is_err());
        for (field, invalid_value) in [
            ("schema_version", serde_json::json!(2)),
            ("startup_api", serde_json::json!(2)),
            ("agent_plist", serde_json::json!("../other.plist")),
            ("lifetime_transfer", serde_json::json!(false)),
            ("minimum_os", serde_json::json!("12.0")),
            ("unexpected", serde_json::json!(true)),
        ] {
            let mut changed = value.clone();
            changed[field] = invalid_value;
            fs::write(&path, serde_json::to_vec(&changed).unwrap()).unwrap();
            assert!(startup_capability(&bundle, "development").is_err());
        }
        fs::write(&path, vec![b' '; 4097]).unwrap();
        assert!(startup_capability(&bundle, "development").is_err());
        #[cfg(unix)]
        {
            let target = directory.join("capability-target.json");
            fs::write(&target, serde_json::to_vec(&value).unwrap()).unwrap();
            fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(&target, &path).unwrap();
            assert!(startup_capability(&bundle, "development").is_err());
        }
        fs::remove_dir_all(bundle).unwrap();
    }

    /// Round 7: with registration already enabled, `--daemon` started the host with
    /// `open`, outside the sign-in job, so launchd kept reporting the job not running.
    /// The target is the packaged plist's `Label` (pinned by `test_component_manifest.py`)
    /// in the user's GUI domain.
    #[test]
    fn startup_installation_starts_the_host_through_the_sign_in_job() {
        assert_eq!(
            native_launch(StartupAction::Install, 501, "development"),
            NativeLaunch::SignInJob {
                target: "gui/501/dev.panicisreal.rdx.host.development.startup".into()
            }
        );
        assert_eq!(
            native_launch(StartupAction::Detach, 501, "development"),
            NativeLaunch::App
        );
    }
}
