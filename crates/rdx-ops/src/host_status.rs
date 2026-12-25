//! What the Host tab shows: the running host's own report over its local control socket
//! (macOS and Linux) or pipe (Windows).
use crate::own_host::{Elevation, SignIn};
use rdx_control::{HostLifetime, HostSnapshot, HostTransport, PairingAvailability};
use rdx_devices::rows::Tone;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostMode {
    /// Some terminal's `rdx host`, or another interface, owns it.
    Terminal,
    Native,
    Stopping,
    /// The host answered but its lifetime could not be read, so nothing is claimed about who
    /// owns it. The next poll asks again.
    Unknown,
    /// This interface started it and keeps it alive.
    Interface,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostInfo {
    /// Names the host that answered, for asking it for a pairing code. Never rendered or logged.
    instance: String,
    pub mode: HostMode,
    pub listener: String,
    pub screen_capture: String,
    pub accessibility: String,
    pub event_posting: String,
    pub desktop: String,
    pub occupancy: String,
    pub pairing: PairingAvailability,
    /// Open and closed are both fine for renewing: closed only means no code window is open now,
    /// which is the normal idle state. The other states are faults that stop a code.
    pub is_pairing_usable: bool,
    pub has_lan_endpoint: bool,
    pub has_tailscale_endpoint: bool,
    /// Transport label and address. Addresses are shown, never logged.
    pub endpoints: Vec<(&'static str, String)>,
    /// What a Windows host's process token says of administrator rights, read while its pipe
    /// was open. None where it is not asked (every macOS host).
    pub elevation: Option<Elevation>,
    /// The guest links the host says it holds, and whether a guest is in; None from a host
    /// that holds none or does not serve them.
    pub guest_links: Option<rdx_control::guest::GuestLinks>,
    /// The number of the session in use, as the host says it beside `in_use`. Never shown;
    /// it only matches the host's saved peer record.
    pub session: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostStatus {
    Checking,
    NotHosting,
    /// The host could not be read; shown dimly and retried on the next poll.
    Unreachable(String),
    Hosting(Box<HostInfo>),
}

impl HostStatus {
    /// Glyph, word and tone for the header chip.
    pub fn chip(&self) -> (&'static str, &'static str, Tone) {
        match self {
            Self::Checking => ("?", "checking…", Tone::Muted),
            Self::NotHosting => ("◌", "not hosting", Tone::Muted),
            Self::Unreachable(_) => ("?", "unknown", Tone::Muted),
            Self::Hosting(info) if info.mode == HostMode::Stopping => ("◐", "stopping", Tone::Warn),
            Self::Hosting(_) => ("●", "hosting", Tone::Good),
        }
    }
}

fn transport_label(transport: HostTransport) -> &'static str {
    match transport {
        HostTransport::Tailscale => "Tailscale",
        HostTransport::Lan => "LAN",
    }
}

impl HostInfo {
    pub fn instance(&self) -> &str {
        &self.instance
    }

    /// Whether the host reported a viewer: one that is connected, or one it is letting in.
    pub fn has_viewer(&self) -> bool {
        matches!(self.occupancy.as_str(), "in_use" | "admitting")
    }

    /// A lifetime that could not be read is `Unknown`, never a terminal host: the read is a second
    /// connection that can fail or time out while the host is a healthy native one.
    // A macOS and a Linux host report a lifetime; on Windows the mode is worked out by the poll.
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    pub fn new(instance: &str, snapshot: &HostSnapshot, lifetime: Option<HostLifetime>) -> Self {
        let mode = match lifetime {
            Some(HostLifetime::Native {}) => HostMode::Native,
            Some(HostLifetime::Stopping {}) => HostMode::Stopping,
            Some(HostLifetime::Terminal { .. }) => HostMode::Terminal,
            None => HostMode::Unknown,
        };
        Self::with_mode(instance, snapshot, mode)
    }

    pub fn with_mode(instance: &str, snapshot: &HostSnapshot, mode: HostMode) -> Self {
        Self {
            instance: instance.to_owned(),
            mode,
            listener: snapshot.listener.clone(),
            screen_capture: snapshot.screen_capture.clone(),
            accessibility: snapshot.accessibility.clone(),
            event_posting: snapshot.event_posting.clone(),
            desktop: snapshot.desktop.clone(),
            occupancy: snapshot.occupancy.clone(),
            pairing: snapshot.pairing,
            is_pairing_usable: matches!(
                snapshot.pairing,
                PairingAvailability::Open | PairingAvailability::Closed
            ),
            has_lan_endpoint: snapshot
                .endpoints
                .iter()
                .any(|endpoint| endpoint.transport == HostTransport::Lan),
            has_tailscale_endpoint: snapshot
                .endpoints
                .iter()
                .any(|endpoint| endpoint.transport == HostTransport::Tailscale),
            endpoints: snapshot
                .endpoints
                .iter()
                .map(|endpoint| {
                    (
                        transport_label(endpoint.transport),
                        endpoint.address.to_string(),
                    )
                })
                .collect(),
            elevation: None,
            guest_links: snapshot.guest_links,
            session: snapshot.session,
        }
    }
}

/// What a read of sign-in startup was made for: the host that answered, or there being none.
/// Only that: how the host is kept alive changes with the commands that mark the read stale.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Found {
    NoHost,
    Host(String),
}

impl Found {
    /// None for a poll that found nothing to tell: it timed out or has not asked yet, which
    /// is neither a host nor the lack of one.
    fn of(status: &HostStatus) -> Option<Self> {
        match status {
            HostStatus::Hosting(info) => Some(Self::Host(info.instance.clone())),
            HostStatus::NotHosting => Some(Self::NoHost),
            HostStatus::Checking | HostStatus::Unreachable(_) => None,
        }
    }
}

/// Marks that something which can change whether the host starts at sign-in has just
/// finished, so the next poll reads it again: a command that was run, or a refresh asked for.
/// Shared between the interface's workers and the host loader.
#[derive(Debug, Clone, Default)]
pub struct SignInStale(Arc<AtomicBool>);

impl SignInStale {
    pub fn mark(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    fn take(&self) -> bool {
        self.0.swap(false, Ordering::SeqCst)
    }
}

/// The last read of sign-in startup and what the poll found when it was made. Reading it asks
/// the installed host app (macOS, which launches it) or Task Scheduler (Windows), which is
/// too much for every poll, and a clock would show a change late and a stale answer after
/// the host it was read for is gone.
#[derive(Default)]
struct SignInRead(Mutex<Option<(Found, SignIn)>>);

impl SignInRead {
    /// The sign-in startup read now, or None when the last read stands. A poll that found
    /// nothing readable keeps the kind of the last read, so it reads only when marked stale
    /// or when nothing was read yet.
    fn read_if_due(
        &self,
        status: &HostStatus,
        is_stale: bool,
        read: impl FnOnce() -> SignIn,
    ) -> Option<SignIn> {
        let found = Found::of(status);
        let mut last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let is_changed = match (last.as_ref(), &found) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some((seen, _)), Some(found)) => seen != found,
        };
        if !is_changed && !is_stale {
            return None;
        }
        let sign_in = read();
        let kept = last.take().map(|(seen, _)| seen);
        let kind = found.or(kept).unwrap_or(Found::NoHost);
        *last = Some((kind, sign_in));
        Some(sign_in)
    }
}

/// `poll` with whether the host starts at sign-in, which `rdx host status` also says. That is
/// read only when it can have changed (`SignInRead::read_if_due`) and given as the second
/// value only when it was. Read on the thread that polls, which the Windows read needs.
pub fn with_sign_in(
    poll: impl Fn() -> HostStatus + Send + 'static,
    stale: SignInStale,
) -> impl Fn() -> (HostStatus, Option<SignIn>) + Send + 'static {
    with_reader(poll, stale, crate::own_host::sign_in)
}

fn with_reader(
    poll: impl Fn() -> HostStatus + Send + 'static,
    stale: SignInStale,
    read: impl Fn() -> SignIn + Send + 'static,
) -> impl Fn() -> (HostStatus, Option<SignIn>) + Send + 'static {
    let memory = SignInRead::default();
    move || {
        let status = poll();
        let sign_in = memory.read_if_due(&status, stale.take(), &read);
        (status, sign_in)
    }
}

/// A macOS and a Linux host answer on the same control socket, and are read the same way:
/// the snapshot that `rdx host down` also asks a Linux host for, and its lifetime.
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod poll {
    use super::{HostInfo, HostStatus};
    use rdx_control::{
        connect_host, invalid, read_socket, socket_timeout, write, HostLifetime, HostSnapshot,
        Message,
    };
    use std::io;
    use std::time::Duration;

    /// Well under the poll interval, so a wedged host cannot stall the next check.
    const READ_LIMIT: Duration = Duration::from_secs(2);

    /// Read-only: connects, asks, and never starts or stops anything.
    pub fn status() -> HostStatus {
        match inspect() {
            Ok(Some((instance, snapshot, lifetime))) => {
                HostStatus::Hosting(Box::new(HostInfo::new(&instance, &snapshot, lifetime)))
            }
            Ok(None) => HostStatus::NotHosting,
            // Only the kind is shown: an OS error text can carry the socket path.
            Err(error) => HostStatus::Unreachable(error.kind().to_string()),
        }
    }

    fn inspect() -> io::Result<Option<(String, HostSnapshot, Option<HostLifetime>)>> {
        let mut stream = match connect_host() {
            Ok(stream) => stream,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(None)
            }
            Err(error) => return Err(error),
        };
        socket_timeout(&stream, READ_LIMIT)?;
        write(&mut stream, Message::Inspect {})?;
        match read_socket(&mut stream, READ_LIMIT)? {
            Message::HostState { instance, snapshot } => {
                let lifetime = lifetime(&instance);
                Ok(Some((instance.to_string(), snapshot, lifetime)))
            }
            _ => Err(invalid("invalid host state")),
        }
    }

    /// Asked on a fresh connection and matched to the instance that answered `Inspect`.
    fn lifetime(instance: &str) -> Option<HostLifetime> {
        let mut stream = connect_host().ok()?;
        socket_timeout(&stream, READ_LIMIT).ok()?;
        write(&mut stream, Message::InspectLifetime {}).ok()?;
        match read_socket(&mut stream, READ_LIMIT).ok()? {
            Message::HostLifetime {
                instance: actual,
                lifetime,
            } if actual.as_str() == instance => Some(lifetime),
            _ => None,
        }
    }
}

#[cfg(target_os = "windows")]
mod poll {
    use super::{HostInfo, HostMode, HostStatus};
    use crate::own_host::Elevation;
    use rdx_control::{HostObservation, WindowsHostClient};
    use std::io;
    use std::time::Duration;

    /// Well under the poll interval, so a wedged host cannot stall the next check.
    const READ_LIMIT: Duration = Duration::from_secs(2);

    /// What the poll thread keeps between reads, with the catalog that can host.
    #[cfg(feature = "windows-host-catalog")]
    pub struct Poll {
        /// The host this interface started, if any, to tell it from another by its process.
        owned: std::sync::Arc<std::sync::Mutex<crate::windows_host::Owned>>,
        /// Whether sign-in startup was installed when the last host was first seen, by its
        /// process: reading it asks Task Scheduler, so it is read once for each host.
        startup: std::sync::Mutex<super::StartupRead>,
    }

    #[cfg(feature = "windows-host-catalog")]
    impl Poll {
        pub fn new(owned: std::sync::Arc<std::sync::Mutex<crate::windows_host::Owned>>) -> Self {
            let startup = std::sync::Mutex::default();
            Self { owned, startup }
        }

        /// Read-only: connects, asks once, and never starts or stops anything.
        pub fn status(&self) -> HostStatus {
            read(|observed| self.mode(observed))
        }

        fn mode(&self, observed: &HostObservation) -> HostMode {
            use std::sync::PoisonError;
            let process = observed.process_id;
            let owned = self.owned.lock().unwrap_or_else(PoisonError::into_inner);
            let is_owned = owned.process_id == Some(process);
            drop(owned);
            let mut startup = self.startup.lock().unwrap_or_else(PoisonError::into_inner);
            super::windows_mode(is_owned, &observed.snapshot.listener, || {
                // The mark is looked for on every read: a detached owner takes it a moment
                // after its host begins to answer, and a read in between must not stick.
                let has_owner = crate::windows_host::has_background_owner(process);
                startup.outlives_terminals(
                    process,
                    has_owner,
                    crate::windows_host::starts_at_sign_in,
                )
            })
        }
    }

    /// What `rdx host status` reads. Unlike the Host tab it does not take installed sign-in
    /// startup as proof that the host that answers is a background one: a terminal's host, or
    /// another interface's, can run while startup is installed. Startup's own record says
    /// which host it started.
    #[cfg(feature = "windows-host-catalog")]
    pub fn own_status() -> HostStatus {
        read(|observed| {
            super::own_mode(
                &observed.snapshot.listener,
                crate::windows_host::has_background_owner(observed.process_id),
                || crate::windows_startup::started_host(observed),
            )
        })
    }

    /// What started the host `instance` names, for an update a host hands over: a detached
    /// owner's mark on its process, or sign-in startup's own record of the host it started.
    /// Both, neither, or a host that cannot be read is not guessed.
    #[cfg(feature = "windows-host-catalog")]
    pub fn own_keeper(instance: &str) -> crate::own_host::Keeper {
        use crate::own_host::Keeper;
        use crate::windows_startup::StartedHost;
        let Ok(Some((observed, _))) = observe() else {
            return Keeper::Unknown;
        };
        if observed.instance.as_str() != instance {
            return Keeper::Unknown;
        }
        let is_detached = crate::windows_host::has_background_owner(observed.process_id);
        let is_at_sign_in =
            crate::windows_startup::started_host(&observed) == Some(StartedHost::This);
        match (is_detached, is_at_sign_in) {
            (true, false) => Keeper::Detached,
            (false, true) => Keeper::AtSignIn,
            (true, true) | (false, false) => Keeper::Unknown,
        }
    }

    /// Without the host catalog nothing here can tell who keeps the host alive.
    #[cfg(not(feature = "windows-host-catalog"))]
    pub fn status() -> HostStatus {
        read(|_| HostMode::Unknown)
    }

    fn read(mode: impl FnOnce(&HostObservation) -> HostMode) -> HostStatus {
        match observe() {
            Ok(Some((observed, runs_elevated))) => {
                let mode = mode(&observed);
                let instance = observed.instance.to_string();
                let mut info = HostInfo::with_mode(&instance, &observed.snapshot, mode);
                info.elevation = Some(Elevation::of(runs_elevated));
                HostStatus::Hosting(Box::new(info))
            }
            Ok(None) => HostStatus::NotHosting,
            // Only the kind is shown: an OS error text can carry the pipe name.
            Err(error) => HostStatus::Unreachable(error.kind().to_string()),
        }
    }

    /// One connection, one question, and the connection is closed before anything else: the
    /// host serves one local client at a time, and an idle one stalls CLI commands.
    /// With the observation, whether the host's process token is elevated (None when it could
    /// not be read), read on the same connection, from the process that answered.
    fn observe() -> io::Result<Option<(HostObservation, Option<bool>)>> {
        let found = WindowsHostClient::find().or_else(|error| match error.kind() {
            // A host that is busy with other clients is asked once more. One that is busy
            // still could not be read: it is not shown as no host, of which the tab would
            // say what the next host does.
            io::ErrorKind::TimedOut => WindowsHostClient::find(),
            _ => Err(error),
        });
        let Some(mut client) = found? else {
            return Ok(None);
        };
        let observed = client.inspect(READ_LIMIT)?;
        Ok(Some((observed, client.runs_elevated().ok())))
    }
}

/// The sign-in startup answer for one host process. None while it has not been read.
#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
#[derive(Debug, Default)]
struct StartupRead(Option<(u32, bool)>);

#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
impl StartupRead {
    /// Whether the host outlives terminals: a background owner holds its mark now, or sign-in
    /// startup is installed. Only the startup answer is kept, and only one that was read.
    fn outlives_terminals(
        &mut self,
        process: u32,
        has_background_owner: bool,
        read_startup: impl FnOnce() -> Option<bool>,
    ) -> Option<bool> {
        if has_background_owner {
            return Some(true);
        }
        if let Some((_, is_installed)) = self.0.filter(|(seen, _)| *seen == process) {
            return Some(is_installed);
        }
        let is_installed = read_startup()?;
        self.0 = Some((process, is_installed));
        Some(is_installed)
    }
}

/// Who keeps a Windows host alive. A host that is stopping is said to be stopping whoever owns
/// it: it takes no viewer and issues no code, although it can go on answering for a while.
/// Otherwise the interface's own host is recognised by its process, before anything is asked
/// about its owner, because its pipe answers before its lease exists. `outlives_terminals` is
/// asked only when needed; None from it means it could not be read.
#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
fn windows_mode(
    is_owned: bool,
    listener: &str,
    outlives_terminals: impl FnOnce() -> Option<bool>,
) -> HostMode {
    if listener == "stopping" {
        return HostMode::Stopping;
    }
    if is_owned {
        return HostMode::Interface;
    }
    match outlives_terminals() {
        Some(true) => HostMode::Native,
        Some(false) => HostMode::Terminal,
        None => HostMode::Unknown,
    }
}

/// Who keeps a Windows host alive, for a reader that no interface of this process owns. Two
/// things say it is a background host: the mark of the owner `rdx host --detach` starts, and
/// the record of sign-in startup naming this very host (`started`, asked only when there is
/// no mark; None when it could not be read). With startup not installed and no mark it is
/// a terminal's. With startup installed and another host or none on its record it can be a
/// terminal's or one that startup has not seen answer yet, so that is `Unknown`, as is a
/// record that cannot be read.
#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
fn own_mode(
    listener: &str,
    has_background_owner: bool,
    started: impl FnOnce() -> Option<crate::windows_startup::StartedHost>,
) -> HostMode {
    use crate::windows_startup::StartedHost;
    if listener == "stopping" {
        return HostMode::Stopping;
    }
    if has_background_owner {
        return HostMode::Native;
    }
    match started() {
        Some(StartedHost::This) => HostMode::Native,
        Some(StartedHost::NotInstalled) => HostMode::Terminal,
        Some(StartedHost::Other) | None => HostMode::Unknown,
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use poll::status as poll;
#[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
pub use poll::status as poll;
#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
pub use poll::{own_keeper, own_status, Poll};

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_control::HostEndpoint;

    const INSTANCE: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";

    #[test]
    fn the_snapshot_decides_whether_a_code_can_be_renewed() {
        let lan = HostEndpoint {
            transport: HostTransport::Lan,
            address: "192.0.2.20:49379".parse().unwrap(),
        };
        let tailscale = HostEndpoint {
            transport: HostTransport::Tailscale,
            address: "198.51.100.7:49379".parse().unwrap(),
        };
        for (pairing, is_usable) in [
            (PairingAvailability::Open, true),
            (PairingAvailability::Closed, true),
            (PairingAvailability::Unavailable, false),
            (PairingAvailability::StorageFailed, false),
            (PairingAvailability::WorkerFailed, false),
        ] {
            let snapshot = HostSnapshot {
                pairing,
                endpoints: vec![tailscale.clone(), lan.clone()],
                ..HostSnapshot::default()
            };
            let info = HostInfo::new(INSTANCE, &snapshot, None);
            assert_eq!(
                (info.is_pairing_usable, info.has_lan_endpoint),
                (is_usable, true)
            );
            assert_eq!(info.instance(), INSTANCE);
        }
        let snapshot = HostSnapshot {
            endpoints: vec![tailscale],
            ..HostSnapshot::default()
        };
        assert!(!HostInfo::new(INSTANCE, &snapshot, None).has_lan_endpoint);
    }

    #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
    #[test]
    fn a_stopping_host_is_stopping_whoever_owns_it_and_an_unreadable_owner_is_unknown() {
        let cases = [
            (true, "stopping", Some(true), HostMode::Stopping),
            (true, "starting", None, HostMode::Interface),
            (true, "listening", None, HostMode::Interface),
            (false, "stopping", Some(true), HostMode::Stopping),
            (false, "listening", Some(true), HostMode::Native),
            (false, "starting", Some(false), HostMode::Terminal),
            (false, "listening", None, HostMode::Unknown),
        ];
        for (is_owned, listener, outlives, mode) in cases {
            assert_eq!(
                windows_mode(is_owned, listener, || outlives),
                mode,
                "{is_owned} {listener} {outlives:?}"
            );
        }
    }

    /// The host sign-in startup started is a background one, and so is one whose detached
    /// owner holds its mark. Installed startup alone is no proof: a terminal's `rdx host` can
    /// run beside it, and closing that terminal stops the host.
    #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
    #[test]
    fn a_host_is_a_background_one_for_the_status_command_by_its_owners_mark_or_startups_record() {
        use crate::windows_startup::StartedHost::{NotInstalled, Other, This};
        let cases = [
            ("stopping", true, Some(This), HostMode::Stopping),
            ("stopping", false, Some(This), HostMode::Stopping),
            ("listening", true, Some(Other), HostMode::Native),
            ("listening", true, None, HostMode::Native),
            ("listening", false, Some(This), HostMode::Native),
            ("listening", false, Some(Other), HostMode::Unknown),
            ("listening", false, Some(NotInstalled), HostMode::Terminal),
            ("listening", false, None, HostMode::Unknown),
        ];
        for (listener, has_owner, started, mode) in cases {
            assert_eq!(
                own_mode(listener, has_owner, || started),
                mode,
                "{listener} {has_owner} {started:?}"
            );
        }
    }

    #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
    #[test]
    fn a_background_owner_is_seen_on_a_later_read_and_startup_is_read_once_for_each_host() {
        let unread = || -> Option<bool> { panic!("sign-in startup was read again") };
        let mut startup = StartupRead::default();
        // The first read came before the detached owner took its mark.
        assert_eq!(startup.outlives_terminals(7, false, || None), None);
        assert_eq!(
            startup.outlives_terminals(7, false, || Some(false)),
            Some(false)
        );
        assert_eq!(startup.outlives_terminals(7, true, unread), Some(true));
        assert_eq!(startup.outlives_terminals(7, false, unread), Some(false));
        // Another host is another question.
        assert_eq!(
            startup.outlives_terminals(8, false, || Some(true)),
            Some(true)
        );
        assert_eq!(startup.outlives_terminals(8, false, unread), Some(true));
    }

    fn running(instance: &str, mode: HostMode) -> HostStatus {
        let snapshot = HostSnapshot::default();
        HostStatus::Hosting(Box::new(HostInfo::with_mode(instance, &snapshot, mode)))
    }

    /// Sign-in startup is read when the host that answers changes (a host or none, or another
    /// host), when a command or a refresh marked it stale, and never because time passed. A
    /// host's mode does not count: the commands that change it mark the read stale. A poll that
    /// found nothing readable (a timeout, or no answer yet) is no change and no read, so a host
    /// that answers, times out and answers again is read once.
    #[test]
    fn sign_in_startup_is_read_again_only_when_the_host_changes_or_it_was_marked_stale() {
        use std::collections::VecDeque;
        use std::sync::atomic::AtomicUsize;
        let (a, b) = ("a1", "b2");
        let timed_out = || HostStatus::Unreachable("timed out".into());
        // The status each poll finds, whether a command finished before it, and whether the
        // startup is read for it.
        let polls = [
            (running(a, HostMode::Native), false, true),
            (running(a, HostMode::Native), false, false),
            (running(a, HostMode::Native), true, true),
            (running(a, HostMode::Native), false, false),
            (running(a, HostMode::Terminal), false, false),
            (running(a, HostMode::Unknown), false, false),
            (running(b, HostMode::Terminal), false, true),
            (HostStatus::NotHosting, false, true),
            (HostStatus::NotHosting, false, false),
            (timed_out(), false, false),
            (HostStatus::NotHosting, true, true),
            (running(b, HostMode::Terminal), false, true),
            (timed_out(), false, false),
            (running(b, HostMode::Terminal), false, false),
            (HostStatus::Checking, false, false),
            (timed_out(), true, true),
            (HostStatus::NotHosting, false, true),
        ];
        let script = Arc::new(Mutex::new(
            polls
                .iter()
                .map(|(status, _, _)| status.clone())
                .collect::<VecDeque<_>>(),
        ));
        let reads = Arc::new(AtomicUsize::new(0));
        let stale = SignInStale::default();
        let poll = {
            let script = Arc::clone(&script);
            move || {
                script
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("a poll that was scripted")
            }
        };
        let counted = Arc::clone(&reads);
        let read = move || {
            counted.fetch_add(1, Ordering::SeqCst);
            SignIn::Off
        };
        let read_now = with_reader(poll, stale.clone(), read);
        for (step, (_, was_marked, is_read)) in polls.iter().enumerate() {
            if *was_marked {
                stale.mark();
            }
            let before = reads.load(Ordering::SeqCst);
            let (_, sign_in) = read_now();
            let after = reads.load(Ordering::SeqCst);
            assert_eq!(
                (after - before, sign_in),
                if *is_read {
                    (1, Some(SignIn::Off))
                } else {
                    (0, None)
                },
                "poll {step}"
            );
        }
    }

    #[test]
    fn the_lifetime_picks_the_mode_and_an_unreadable_one_is_unknown() {
        let cases = [
            (Some(HostLifetime::Native {}), HostMode::Native),
            (Some(HostLifetime::Stopping {}), HostMode::Stopping),
            (
                Some(HostLifetime::Terminal {
                    transfer_ready: true,
                }),
                HostMode::Terminal,
            ),
            (None, HostMode::Unknown),
        ];
        for (lifetime, mode) in cases {
            assert_eq!(
                HostInfo::new(INSTANCE, &HostSnapshot::default(), lifetime).mode,
                mode
            );
        }
    }
}
