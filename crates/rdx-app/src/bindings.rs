//! What the macOS shell calls through the generated Swift bindings to read its launch, claim
//! the channel's instance and drive it. These are adapters over [`crate::args`] and
//! [`crate::instance`], which a Rust shell (Windows) uses as they are: nothing here decides
//! anything, and the objects below only keep what the bindings cannot carry by value.
//!
//! The CLI's nonce is secret. [`AppLaunch`] holds it inside Rust and the shell can ask only
//! what kind of launch it is, so the nonce never becomes a Swift string the shell keeps.
//!
//! The shell also asks here where the GPUI interface is, which it opens as the home window,
//! the shell having none of its own ([`interface_bundle`]), and watches that launch
//! ([`interface_watch_begin`]): where the window does not open it shows the alert
//! [`launch_alert_words`] words, as [`LaunchRecovery`] allows, and Repair asks the bundled `rdx`
//! ([`repair_app`]).

use crate::app::SessionWindows;
use crate::args::{self, Launch};
use crate::instance::{self, AppLifetime, Claimed, Instance, Served};
use crate::interface_launch::{self, NotStarted, Offer, Recovery, Repair, Verdict, Watch};
use rdx_viewer_core::facade::{PlatformServices, SessionEvents, StartOptions, ViewerSession};
use std::fmt;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

/// What a launch asks for, as [`args::Launch`] without its nonce.
#[derive(uniffi::Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchKind {
    /// No arguments: the home window, which the interface shows.
    Home,
    /// A CLI's bootstrap: no home window.
    Bootstrap,
}

/// A launch read from the command line. It holds the launch until [`ClaimedApp::start`]
/// hands it to the instance, which keeps the CLI's nonce only until its bootstrap is
/// answered: the shell's reference to this object holds none after that. Its `Debug` is
/// [`args::Launch`]'s, which redacts the nonce.
#[derive(uniffi::Object, Debug)]
pub struct AppLaunch {
    kind: LaunchKind,
    launch: Mutex<Option<Launch>>,
}

impl AppLaunch {
    fn held(&self) -> Option<Launch> {
        self.launch
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[uniffi::export]
impl AppLaunch {
    pub fn kind(&self) -> LaunchKind {
        self.kind
    }
}

/// The command line is not a launch the instance serves. It names no argument.
#[derive(uniffi::Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchError {
    Unsupported,
}

impl fmt::Display for LaunchError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("unsupported app launch")
    }
}

impl std::error::Error for LaunchError {}

/// Why the instance could not be claimed or started: the sentence of the instance's own
/// error, which names no argument and no path.
#[derive(uniffi::Error, Debug, Clone, PartialEq, Eq)]
pub enum ClaimError {
    Failed { message: String },
}

impl fmt::Display for ClaimError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self::Failed { message } = self;
        out.write_str(message)
    }
}

impl std::error::Error for ClaimError {}

fn started_already() -> ClaimError {
    ClaimError::Failed {
        message: "the instance was started already".to_owned(),
    }
}

fn failed(error: &io::Error) -> ClaimError {
    ClaimError::Failed {
        message: error.to_string(),
    }
}

/// Reads the arguments after the program's name ([`args::launch`]).
#[uniffi::export]
pub fn read_launch(arguments: Vec<String>) -> Result<Arc<AppLaunch>, LaunchError> {
    let launch = args::launch(&arguments).map_err(|_| LaunchError::Unsupported)?;
    let kind = match launch {
        Launch::Home => LaunchKind::Home,
        Launch::Bootstrap(_) => LaunchKind::Bootstrap,
        // The system hands the macOS app its links by Apple Event, never in argv.
        Launch::Guest(_) | Launch::GuestPending => return Err(LaunchError::Unsupported),
    };
    Ok(Arc::new(AppLaunch {
        kind,
        launch: Mutex::new(Some(launch)),
    }))
}

/// The GPUI interface's bundle in this app's own, for the shell to open through LaunchServices
/// in place of its home window ([`interface_launch`]), or why there is none to open.
#[derive(uniffi::Enum, Debug, Clone, PartialEq, Eq)]
pub enum InterfaceBundle {
    Found {
        path: String,
    },
    /// The shell logs `reason` in one line and shows the launch alert of issue #722 in the
    /// words of `launch_alert_words`, after writing `failed` to the launch record
    /// (`InterfaceWatch::not_opened`); the app ends unless a session keeps it. `reason` names
    /// no path: it is for the log alone, never for a window.
    Missing {
        reason: String,
    },
}

/// Where the interface is beside the running app ([`interface_launch::locate`]).
#[uniffi::export]
pub fn interface_bundle() -> InterfaceBundle {
    let reason = match interface_launch::locate() {
        Ok(path) => match path.into_os_string().into_string() {
            Ok(path) => return InterfaceBundle::Found { path },
            Err(_) => "the interface's path is not text".to_owned(),
        },
        Err(reason) => reason.to_string(),
    };
    InterfaceBundle::Missing { reason }
}

/// How a repair the shell asked for ended ([`repair_app`]), and the outcome a launch after one
/// is begun with ([`interface_watch_begin`]).
#[derive(uniffi::Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppRepair {
    Done,
    Failed,
}

impl From<AppRepair> for Repair {
    fn from(repair: AppRepair) -> Self {
        match repair {
            AppRepair::Done => Repair::Done,
            AppRepair::Failed => Repair::Failed,
        }
    }
}

/// Where a watched launch stands ([`InterfaceWatch::check`]).
#[derive(uniffi::Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchState {
    /// Look again in about [`interface_launch::WATCH_EVERY`].
    Pending,
    /// The window opened: the watch is over.
    Opened,
    /// The window did not open: offer what [`LaunchRecovery::on_failure`] says.
    Failed,
    /// The watch is over with the interface running and no window confirmed: not a failure.
    Unconfirmed,
}

impl From<Verdict> for WatchState {
    fn from(verdict: Verdict) -> Self {
        match verdict {
            Verdict::Opened => Self::Opened,
            Verdict::Failed(_) => Self::Failed,
            Verdict::Unconfirmed => Self::Unconfirmed,
        }
    }
}

/// Why the shell could not open the interface at all.
#[derive(uniffi::Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterfaceNotOpened {
    /// [`interface_bundle`] found none to open.
    Missing,
    /// LaunchServices did not open it.
    NotStarted,
}

/// One launch of the interface, watched ([`interface_launch::Watch`]). The shell asks
/// [`InterfaceWatch::check`] about every [`interface_launch::WATCH_EVERY`] with whether the
/// interface's `NSRunningApplication` is terminated, until it says anything but `Pending`. The
/// first verdict stays: a later call gives it again and writes nothing.
#[derive(uniffi::Object)]
pub struct InterfaceWatch {
    watch: Watch,
    verdict: Mutex<Option<Verdict>>,
}

/// Writes the launch record's `started`, with the outcome of the repair just run if one was,
/// and begins the watch. Call it just before the shell opens the interface, never after.
#[uniffi::export]
pub fn interface_watch_begin(repair: Option<AppRepair>) -> Arc<InterfaceWatch> {
    Arc::new(InterfaceWatch {
        watch: Watch::begin(repair.map(Repair::from)),
        verdict: Mutex::new(None),
    })
}

impl InterfaceWatch {
    /// Keeps `verdict` where none is kept yet, writing its record outside the lock; gives the
    /// verdict that stays.
    fn settle(&self, verdict: Verdict) -> Verdict {
        let kept = {
            let mut held = self.verdict.lock().unwrap_or_else(PoisonError::into_inner);
            match *held {
                Some(kept) => return kept,
                None => *held.insert(verdict),
            }
        };
        // The record is the doctor's; the shell logs the verdict whether or not it was saved.
        let _ = self.watch.conclude(kept);
        kept
    }

    fn kept(&self) -> Option<Verdict> {
        *self.verdict.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[uniffi::export]
impl InterfaceWatch {
    /// One look, given whether the interface's process has ended.
    pub fn check(&self, is_ended: bool) -> WatchState {
        if let Some(kept) = self.kept() {
            return kept.into();
        }
        match self.watch.look(Instant::now(), || is_ended) {
            Some(verdict) => self.settle(verdict).into(),
            None => WatchState::Pending,
        }
    }

    /// The shell could not open the interface: the launch failed, and its record says why.
    pub fn not_opened(&self, why: InterfaceNotOpened) -> WatchState {
        let reason = match why {
            InterfaceNotOpened::Missing => NotStarted::Missing,
            InterfaceNotOpened::NotStarted => NotStarted::Failed(io::ErrorKind::Other),
        };
        self.settle(Verdict::Failed(reason.failure())).into()
    }

    /// The repair run after this launch failed did not go through: the record says so.
    pub fn repair_failed(&self) {
        if let Some(Verdict::Failed(failure)) = self.kept() {
            // As in `settle`: the record is the doctor's, and the alert comes back regardless.
            let _ = interface_launch::record_repair_failed(failure);
        }
    }
}

/// What the shell offers after a failed launch ([`interface_launch::Offer`]).
#[derive(uniffi::Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchOffer {
    /// The alert, with Repair and Quit.
    Alert,
    /// Nothing more: log one line and let the app end.
    GiveUp,
}

/// The recovery rule of this app's life ([`interface_launch::Recovery`]).
#[derive(uniffi::Object)]
pub struct LaunchRecovery {
    recovery: Mutex<Recovery>,
}

/// The rule for a process that has offered nothing yet.
#[uniffi::export]
pub fn launch_recovery() -> Arc<LaunchRecovery> {
    Arc::new(LaunchRecovery {
        recovery: Mutex::new(Recovery::new()),
    })
}

#[uniffi::export]
impl LaunchRecovery {
    /// What to offer now that a launch, or the repair after one, failed.
    pub fn on_failure(&self) -> LaunchOffer {
        let recovery = self.recovery.lock().unwrap_or_else(PoisonError::into_inner);
        match recovery.on_failure() {
            Offer::Alert => LaunchOffer::Alert,
            Offer::GiveUp => LaunchOffer::GiveUp,
        }
    }

    /// The person pressed Repair.
    pub fn on_repair(&self) {
        self.recovery
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .on_repair();
    }
}

/// The alert's words (`rdx_words::app_shell`): its one sentence, its two buttons, and the
/// progress line while a repair runs.
#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct LaunchAlertWords {
    pub sentence: String,
    pub repair: String,
    pub quit: String,
    pub repairing: String,
}

#[uniffi::export]
pub fn launch_alert_words() -> LaunchAlertWords {
    use rdx_words::app_shell;
    LaunchAlertWords {
        sentence: app_shell::LAUNCH_FAILED.to_owned(),
        repair: app_shell::REPAIR.to_owned(),
        quit: app_shell::QUIT.to_owned(),
        repairing: app_shell::REPAIRING.to_owned(),
    }
}

/// The arguments the shell opens the interface with ([`interface_launch::development_fault`]):
/// none, but in a development build whose environment asks for the launch fault.
#[uniffi::export]
pub fn development_interface_arguments() -> Vec<String> {
    interface_launch::development_fault()
}

/// Reinstalls the RDX app in-process for this process via `rdx-ops`, and waits: it takes
/// seconds, so never on the main thread. Only whether it went through reaches the shell.
#[uniffi::export]
pub fn repair_app() -> AppRepair {
    if crate::repair_app(Some(std::process::id())) {
        AppRepair::Done
    } else {
        AppRepair::Failed
    }
}

/// Whether this process is the channel's instance or passed its launch on
/// ([`instance::Served`]).
#[derive(uniffi::Enum)]
pub enum ServedLaunch {
    Here { claimed: Arc<ClaimedApp> },
    HandedOver,
}

/// Takes the channel's instance lock, or hands `launch` to the instance that holds it
/// ([`instance::claim`]). It can wait for the running instance's reply for some seconds,
/// so a shell calls it before it shows anything.
#[uniffi::export]
pub fn claim_instance(launch: Arc<AppLaunch>) -> Result<ServedLaunch, ClaimError> {
    let Some(held) = launch.held() else {
        return Err(started_already());
    };
    match instance::claim(&held).map_err(|error| failed(&error))? {
        Served::Here(claimed) => Ok(ServedLaunch::Here {
            claimed: Arc::new(ClaimedApp {
                claimed: Mutex::new(Some(claimed)),
            }),
        }),
        Served::HandedOver => Ok(ServedLaunch::HandedOver),
    }
}

/// The instance lock, held by this process, before the app starts.
#[derive(uniffi::Object)]
pub struct ClaimedApp {
    /// Taken by [`ClaimedApp::start`], which consumes it.
    claimed: Mutex<Option<Claimed>>,
}

#[uniffi::export]
impl ClaimedApp {
    /// Starts the app as the channel's instance ([`Claimed::start`]), once.
    pub fn start(
        &self,
        launch: Arc<AppLaunch>,
        services: Arc<dyn PlatformServices>,
        windows: Arc<dyn SessionWindows>,
        lifetime: Arc<dyn AppLifetime>,
    ) -> Result<Arc<AppInstance>, ClaimError> {
        let claimed = self
            .claimed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        // The launch moves to the instance: nothing of it stays in this object.
        let handed = launch
            .launch
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let (Some(claimed), Some(handed)) = (claimed, handed) else {
            return Err(started_already());
        };
        let instance = claimed
            .start(handed, services, windows, lifetime, None)
            .map_err(|error| failed(&error))?;
        Ok(Arc::new(AppInstance { instance }))
    }
}

/// The channel's running app ([`Instance`]).
#[derive(uniffi::Object)]
pub struct AppInstance {
    instance: Instance,
}

#[uniffi::export]
impl AppInstance {
    /// See [`Instance::windows`].
    pub fn windows(&self, open: u32, running: u32) {
        self.instance.windows(open, running);
    }

    /// See [`Instance::attach`].
    pub fn attach(
        &self,
        window: u64,
        options: StartOptions,
        events: Arc<dyn SessionEvents>,
    ) -> Option<Arc<ViewerSession>> {
        self.instance.attach(window, options, events)
    }

    /// See [`Instance::window_closed`].
    pub fn window_closed(&self, window: u64) {
        self.instance.window_closed(window);
    }

    /// See [`Instance::quit`].
    pub fn quit(&self) {
        self.instance.quit();
    }
}

/// The headed agent's calls, only in a build with it.
#[cfg(feature = "agent-mcp")]
#[uniffi::export]
impl AppInstance {
    /// See [`Instance::agent_window`].
    pub fn agent_window(&self, window: u64, shell: Arc<dyn crate::app::AgentWindow>) {
        self.instance.agent_window(window, shell);
    }

    /// See [`Instance::agent`].
    pub fn agent(&self, window: u64) -> Option<rdx_viewer_core::facade::AgentPill> {
        self.instance.agent(window)
    }

    /// See [`Instance::mark_local_input`].
    pub fn mark_local_input(&self, window: u64) {
        self.instance.mark_local_input(window);
    }

    /// See [`Instance::resume_agent`].
    pub fn resume_agent(&self, window: u64) {
        self.instance.resume_agent(window);
    }

    /// See [`Instance::stop_agent`].
    pub fn stop_agent(&self, window: u64) {
        self.instance.stop_agent(window);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONCE: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[cfg(unix)]
    fn socket() -> String {
        "/tmp/rdx-501-development/launch-0123456789abcdef.sock".to_owned()
    }
    #[cfg(windows)]
    fn socket() -> String {
        format!(
            "{}0123456789abcdef",
            rdx_control::bootstrap_pipe_prefix().unwrap()
        )
    }

    fn arguments(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    /// The shell learns only the kind of a launch, never its nonce, and a command line the
    /// instance does not serve (step 1's hand forms included) is refused, as is a guest link
    /// on the command line: the system hands the macOS app its links by Apple Event.
    #[test]
    fn the_shell_reads_a_launchs_kind_and_never_its_nonce() {
        let socket = socket();
        let socket = socket.as_str();
        let home = read_launch(Vec::new()).unwrap();
        assert_eq!(home.kind(), LaunchKind::Home);
        let bootstrap = read_launch(arguments(&["--rdx-public", socket, NONCE])).unwrap();
        assert_eq!(bootstrap.kind(), LaunchKind::Bootstrap);
        assert!(!format!("{bootstrap:?}").contains(NONCE));

        for command in [
            arguments(&["Office Mac"]),
            arguments(&["--lan", "192.0.2.1"]),
            arguments(&["--rdx-public", socket]),
            arguments(&[
                "--rdx-guest",
                "rdx://guest/relay.example/g/0123456789abcdef#s",
            ]),
        ] {
            assert_eq!(read_launch(command).unwrap_err(), LaunchError::Unsupported);
        }
    }
}
