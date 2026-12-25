//! The viewer-owner worker. One thread owns the viewer discovery connection and the active
//! managed viewer, so a slow install, a status check or a stuck owner never blocks drawing.
//! It only performs what the reducer asks and reports what the viewer says; every deadline and
//! retry decision lives in the reducer, where it can be tested.
//!
//! Managed sessions are opened the way the owner accepts them: from an authenticated status
//! observation (`JoinTarget::Tailscale`, which names the hosting instance it expects; a listed
//! device, `JoinTarget::Device`, and a typed name are checked first to get one), from a
//! saved LAN pairing whose owner-side check named the instance (`JoinTarget::SavedLan`), or from
//! a row of the owner's own LAN discovery (`JoinTarget::Observed`, which is how an unpaired host
//! first asks for a code), or from a typed LAN address whose unauthenticated status answer named
//! the instance (`JoinTarget::TypedLan`). Discovery is asked to browse: to list every available
//! host on this network and let a row be opened again. An installed viewer from before browse
//! mode cannot, so the worker falls back to its plain watch, remembers that for the run, and
//! tells the interface which kind of list it has. The same start asks the viewer to report the
//! steps inside a join's phases. A viewer from before them refuses that the way it refuses
//! browse: the worker then asks for less, remembers that for the run as well, and passes on
//! the phases alone. A join on a connection of its own, and the watch listening reads, ask for
//! steps only when the list's watch got them. The worker also keeps discovery running while
//! the viewer is installed, because the owner closes a discovery connection that is not polled,
//! and it keeps renewing it during any step that would otherwise leave it unpolled for long.
//!
//! A session can also be opened in a window of its own (`SessionCommand::JoinDirect`): a Direct
//! join, as `rdx join` makes, which the viewer takes over as soon as the desktop shows and which
//! then outlives the interface. The owner refuses a Direct join on the connection that holds the
//! discovery watch, so it runs on a second connection (`Owner::handoff`) while discovery is
//! polled as before. A managed session can never be released to the viewer, so keeping its
//! window means closing it and opening it again this way.
//!
//! Listening (`session/listen.rs`) needs a watch that offers only hosts that became available
//! after it began, which a browse watch is not. It therefore gets a second, plain watch on a
//! connection of its own, beside the browse watch that feeds the network list. Either watch
//! lends its connection to a viewer, and whichever is not lent is still polled.
mod listen;

use super::app::Msg;
use super::effects::panic_text;
use super::model::{Incomplete, NearbyRow, SilentRow};
use super::progress::Step;
use super::target;
use crate::component::{self, Component, InstallStage};
use crate::installed_viewer::{
    closing, is_direct_unavailable, messages, owner_reason, policy, require_app, saved_handle_for,
    Declined, DirectEvent, DirectTarget, DirectViewer, InstalledDiscovery, ManagedTarget,
    ManagedViewer, ViewerEvent, NO_APP_ON_CHANNEL,
};
#[cfg(target_os = "macos")]
use crate::local_network::{Recorder, Search, Viewer};
use crate::owner_client::{Connection, OwnerEndpoint};
use crate::{refusal, this_computer};
#[cfg(target_os = "macos")]
use rdx_control::client_owner::wire::LocalNetworkAnswer;
use rdx_control::client_owner::wire::{AttemptStep, DiscoveryRow, ErrorCode, PairingCode};
use rdx_control::client_owner::{AttemptPhase, SelectionId};
use rdx_control::{invalid, HostInstance, ViewerOutcome};
use rdx_session::{HostIdentity, PublicTarget, SelfDevice};
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// How often an open viewer is polled; it renews its own leases on each poll.
const ACTIVE_POLL: Duration = Duration::from_millis(50);
/// Discovery renews a five second lease on each poll and must be polled at least once a second
/// while it is started but idle.
const IDLE_POLL: Duration = Duration::from_millis(250);
/// Most nearby computers shown; the owner bounds its own snapshot well below this.
const MAX_NEARBY: usize = 64;
const LAN_NO_VIEWER: &str = "the viewer is not installed yet (joining a device installs it)";
const LAN_UNREACHABLE: &str = "the viewer could not be started";
const LAN_STOPPED: &str = "the viewer connection ended";
const LAN_PAUSED: &str = "paused while a saved pairing is forgotten";
const LAN_BLOCKED: &str = "a viewer session could not be confirmed closed";
const NEVER_STARTED: &str = "The viewer connection ended before the session started.";
const ALREADY_ACTIVE: &str = "A session is already active.";
/// Said by the worker only if the reducer ever asks for it; the reducer turns such a row away.
const NEARBY_NOT_DIRECT: &str = "A nearby computer is joined with Enter; it can be opened in its own window once it shows as paired.";
/// How long the list waits for the row a session was opened from to be reported again. The
/// owner asks each host every three seconds and gives it four to answer, so by then a host
/// that answers promptly has been asked after the session ended.
const ROW_HOLD: Duration = Duration::from_secs(8);
/// How long after the list's watch began a list with nothing on it says nothing of this
/// network, while the watch has told nothing else. The viewer's browser hears of a refusal
/// by macOS within two seconds of its start, and a host that is found at once and gives no
/// answer is known as silent four seconds after it was found.
const SEARCH_SETTLE: Duration = Duration::from_secs(6);
/// How long a viewer from before explained lists is left to end before a search is started
/// over on it. Its owner stays up for five seconds after its last terminal left, and takes
/// the questions that were called off with the last watch for failed ones in a watch that
/// begins in that time: such a list is incomplete for as long as its watch lasts. The rest is
/// for the viewer to quit, so that the start launches a new one.
const VIEWER_ENDS: Duration = Duration::from_secs(8);
/// What an installed viewer is launched from; each platform's installer names it its own way.
#[cfg(target_os = "windows")]
type ViewerBundle = std::path::PathBuf;
#[cfg(not(target_os = "windows"))]
type ViewerBundle = component::InstalledComponent;
/// The network list's watch on a viewer that was just launched for it.
struct Started {
    source: InstalledDiscovery,
    /// The viewer app that was launched. macOS decides for each app what its search of the
    /// local network may find, so what the watch tells is kept for this app.
    #[cfg(target_os = "macos")]
    app: std::path::PathBuf,
}
/// Events taken from one viewer per wake-up, so a burst cannot starve the commands.
const EVENTS_PER_POLL: usize = 16;

/// Where the viewer this worker started can be asked about saved LAN computers. The viewer holds
/// the pairing store, so while it is up the device list reads them from it instead of opening
/// the store itself; empty while no viewer is up, and the list then reads the store directly.
#[derive(Clone, Default)]
pub struct OwnerListing(Arc<Mutex<Option<OwnerEndpoint>>>);

impl OwnerListing {
    fn set(&self, endpoint: Option<OwnerEndpoint>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = endpoint;
    }

    pub fn get(&self) -> Option<OwnerEndpoint> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Why no other viewer may be opened once a cleanup could not be confirmed.
pub fn cleanup_blocked() -> String {
    format!(
        "{} Restart rdx tui before joining again.",
        messages::CLEANUP_UNCONFIRMED
    )
}

/// A pairing code on its way to the viewer. It has no `Debug` that shows the code, and two
/// are equal only when their bytes are, which only tests ask.
pub struct SecretCode(pub PairingCode);

impl std::fmt::Debug for SecretCode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SecretCode(..)")
    }
}

impl PartialEq for SecretCode {
    fn eq(&self, other: &Self) -> bool {
        self.0.as_bytes() == other.0.as_bytes()
    }
}

impl Eq for SecretCode {}

/// A pairing invitation as a QR code, which holds the pairing code. Like `SecretCode` it has
/// no `Debug` that shows it. It cannot be compared without exposing it, so one equals only
/// itself.
pub struct SecretQr(pub rdx_control::invitation::qr::QrInvitation);

impl std::fmt::Debug for SecretQr {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SecretQr(..)")
    }
}

impl PartialEq for SecretQr {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for SecretQr {}

/// What a session is opened from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JoinTarget {
    /// A device whose hosting instance a status check just observed.
    Tailscale {
        address: SocketAddr,
        host: HostIdentity,
    },
    /// A paired computer on this network, from the viewer owner's own check of the saved
    /// pairing, which named the hosting instance to expect.
    SavedLan {
        route: SocketAddr,
        handle: [u8; 16],
        instance: HostInstance,
    },
    /// A computer the viewer owner lists on this network.
    Observed(SelectionId),
    /// A computer the listening watch offers on this network; only that watch can open it.
    Listened(SelectionId),
    /// A listed Tailscale device, by its node and its addresses. The worker checks it first
    /// as `/join` does, waiting for every address, and joins the instance that answers. What
    /// the list's own check observed is not reused: that check gives up on a device whose
    /// IPv4 address refuses, where a host may still serve at its IPv6 address.
    Device(PublicTarget),
    /// A Tailscale name or address typed by the person; the worker looks up its instance.
    Typed(String),
    /// A typed address on this network that is not a listed saved pairing; the worker asks it
    /// which instance is hosting there.
    TypedLan(SocketAddr),
    /// A saved host named by its id (`rdx devices`): its last saved address, joined with that
    /// pairing and no other. The address is a hint that goes stale, so a host that answers
    /// there without being the pairing fails to authenticate where a typed address would
    /// have joined whichever saved pairing answers. The worker asks the address which
    /// instance is hosting there, as for a typed one.
    SavedHost {
        route: SocketAddr,
        handle: [u8; 16],
        id: String,
    },
}

/// What `rdx update` and `rdx join` take to reach the host of `target`: the saved id or the
/// name it was typed as, and otherwise its address. None for a row the owner listed, whose
/// announced name is not one.
fn machine_word(target: &JoinTarget) -> Option<String> {
    match target {
        JoinTarget::Typed(value) => Some(value.clone()),
        JoinTarget::SavedHost { id, .. } => Some(id.clone()),
        JoinTarget::Tailscale { address, .. } => Some(address.ip().to_string()),
        JoinTarget::SavedLan { route, .. } | JoinTarget::TypedLan(route) => {
            Some(route.ip().to_string())
        }
        JoinTarget::Device(device) => device
            .endpoints()
            .first()
            .map(|address| address.socket_addr().ip().to_string()),
        JoinTarget::Observed(_) | JoinTarget::Listened(_) => None,
    }
}

impl JoinTarget {
    /// The listed row this target opens, if it is one.
    fn row(&self) -> Option<SelectionId> {
        match self {
            Self::Observed(selection) => Some(*selection),
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum SessionCommand {
    Join(JoinTarget),
    /// Open the target in a window of its own, which the viewer takes over once the desktop
    /// shows. `is_reopen` says a managed session to the same host was closed a moment ago, so
    /// the host is given a moment to notice before it is asked again.
    JoinDirect {
        target: JoinTarget,
        is_reopen: bool,
    },
    /// As `JoinDirect`, for the display named (`/open <target> --display <n>`).
    /// `JoinDirect` names no display.
    JoinDirectOn {
        target: JoinTarget,
        display: Option<u8>,
        /// The application whose window alone the RDX app shows (`/stream`).
        app: Option<String>,
    },
    SupplyCode(SecretCode),
    Retry,
    /// Start LAN discovery again if it stopped and the viewer is installed. It never installs.
    RestartDiscovery,
    /// Drop the discovery connection so the viewer's owner process lets go of the saved
    /// pairings and exits. Only done while no session is open; `RestartDiscovery` undoes it.
    ReleaseDiscovery,
    /// Start the watch listening reads, counting what is new from now. Unlike a discovery
    /// restart it may download and install the viewer, as `rdx join --listen` does.
    Listen {
        run: u64,
    },
    /// Listening was turned off; its watch is no longer needed.
    StopListening,
    /// Never offer this row of the listening watch again.
    Dismiss(SelectionId),
    /// Report the listening watch again, whether or not it changed since it was last
    /// reported: the interface could not use what it was told (`listen::report_again`).
    ReportListening,
    /// Stop the viewer; the host keeps running.
    Disconnect,
    /// Stop the viewer, then end the worker.
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEvent {
    Preparing,
    /// What the worker is about to do, said before a call that can block, or what the viewer
    /// owner reported of the attempt.
    Step(Step),
    /// Why the viewer owner is about to end a managed attempt, in the words `rdx join` prints.
    /// Its word for a stop is never sent: it says that of every stop, whoever asked for it.
    /// A window of its own has its reason in `Failed` or `Busy`, which end it.
    Reason(String),
    /// As `Reason`, for a reason the owner also gives when the host does not allow this
    /// device: it has no word of its own for that (`crate::refusal`). The attempt's end
    /// follows, and the interface asks the host itself before it says why.
    ReasonOrRefusal(String),
    /// The Tailscale hosting instance a typed name was found to be.
    Target(HostIdentity),
    /// The hosting instance that answered at a typed address on this network. Nothing has
    /// authenticated it; it only says which listed machine a pairing made there belongs to.
    LanHost(HostInstance),
    /// The request was sent to the viewer.
    Connecting,
    NeedCode {
        expires: Instant,
    },
    /// The host approved the pairing the code asked for, which is saved from then on. The
    /// desktop is asked for only after this, and may still be refused.
    CodeAccepted,
    Opened,
    Connected,
    Ended(ViewerOutcome),
    Stopped(ViewerOutcome),
    /// The host turned the pairing code down; the attempt ended and can be retried.
    PairingFailed,
    /// The owner turned the request away before an attempt began; the viewer is reusable.
    Rejected,
    /// The session could not start, or was cancelled while starting.
    Failed(String),
    /// As `Failed`, for a window of its own that the owner ended for a reason it also gives
    /// when the host does not allow this device. Nothing of the window is left running.
    FailedOrRefused(String),
    /// A window of its own could not open because the host or the viewer was occupied. Nothing
    /// is left running; asking again a moment later can succeed.
    Busy(String),
    /// The viewer took the session over; its window now runs without this interface.
    HandedOff,
    /// Whether the viewer took the session over could not be confirmed. Nothing may be opened
    /// after this, because the window may be running.
    HandOffUnconfirmed(String),
}

/// The sending half: commands go to the thread, and Disconnect or Shutdown also cancel whatever
/// blocking step the thread is in, such as a download.
pub struct SessionHandle {
    commands: Sender<SessionCommand>,
    cancel: Arc<AtomicBool>,
}

impl SessionHandle {
    pub fn spawn(messages: &Sender<Msg>, listing: OwnerListing) -> Self {
        let (commands, queue) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut owner = Owner {
            source: None,
            viewer: None,
            handoff: None,
            is_blocked: false,
            is_shutting_down: false,
            is_gone: false,
            is_browse_refused: false,
            declined: Declined::default(),
            #[cfg(target_os = "macos")]
            local_network: Recorder::at(crate::discovery::state_dir().ok(), None),
            opened_row: None,
            joining_node: None,
            joining_saved_id: None,
            joining_machine: None,
            hold: None,
            published: None,
            search_settles: None,
            last_reason: None,
            held_start: None,
            listen: None,
            is_viewer_on_listen: false,
            listing,
            cancel: Arc::clone(&cancel),
            messages: messages.clone(),
        };
        let failures = messages.clone();
        thread::spawn(move || {
            let run = AssertUnwindSafe(|| {
                owner.start_discovery();
                owner.run(&queue)
            });
            if let Err(payload) = catch_unwind(run) {
                // Said apart from other workers: a quit must not wait for this one's answers.
                let text = panic_text(payload.as_ref());
                let _ = failures.send(Msg::SessionWorkerFailed(text));
            }
        });
        Self { commands, cancel }
    }

    /// The flag is set here, in request order, so a Disconnect queued behind a Join is seen by
    /// the Join's blocking steps.
    pub fn send(&self, command: SessionCommand) {
        if let Some(cancelled) = cancel_after(&command) {
            self.cancel.store(cancelled, Ordering::SeqCst);
        }
        // The worker only ends when the interface is already leaving.
        let _ = self.commands.send(command);
    }
}

/// What a command does to the cancel flag: a Join, a discovery restart or a listening watch
/// clears it, a Disconnect or Shutdown sets it. A restart or a watch is only asked for while no
/// session is open, so clearing the flag cancels nothing; left set by an earlier Disconnect it
/// would fail them at once.
fn cancel_after(command: &SessionCommand) -> Option<bool> {
    match command {
        SessionCommand::Join(_)
        | SessionCommand::JoinDirect { .. }
        | SessionCommand::JoinDirectOn { .. }
        | SessionCommand::RestartDiscovery
        | SessionCommand::Listen { .. } => Some(false),
        SessionCommand::Disconnect | SessionCommand::Shutdown => Some(true),
        SessionCommand::SupplyCode(_)
        | SessionCommand::Retry
        | SessionCommand::ReleaseDiscovery
        | SessionCommand::StopListening
        | SessionCommand::Dismiss(_)
        | SessionCommand::ReportListening => None,
    }
}

/// Whether the interface has no session any more once it hears this.
fn ends_session(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::Stopped(_)
            | SessionEvent::Rejected
            | SessionEvent::Failed(_)
            | SessionEvent::FailedOrRefused(_)
            | SessionEvent::Busy(_)
            | SessionEvent::HandedOff
            | SessionEvent::HandOffUnconfirmed(_)
    )
}

/// How the interface is told that a window of its own failed for the owner's reason `text`.
fn direct_failure(text: String, is_busy: bool, may_be_refusal: bool) -> SessionEvent {
    if is_busy {
        SessionEvent::Busy(text)
    } else if may_be_refusal {
        SessionEvent::FailedOrRefused(text)
    } else {
        SessionEvent::Failed(text)
    }
}

/// What a dead owner channel means for a viewer. Before the owner bound an attempt there is no
/// session whose cleanup could be unconfirmed, as `rdx join` also holds; only a bound attempt
/// may still be running.
#[derive(Debug, PartialEq, Eq)]
enum Loss {
    NeverStarted,
    CleanupUncertain,
}

fn loss_of(has_attempt: bool) -> Loss {
    if has_attempt {
        Loss::CleanupUncertain
    } else {
        Loss::NeverStarted
    }
}

/// While a session is open its host reports itself occupied, and a browsing owner lists only
/// available hosts. Its first answers after the session still rest on what the host said then,
/// so they lack the row just used. The list is kept as shown until the row is back, or until
/// `until`, when its absence is the host's own current answer.
struct Hold {
    selection: SelectionId,
    until: Instant,
}

/// What the viewer owner says of this network, as the interface is told it.
#[derive(Clone, PartialEq, Eq)]
struct Listed {
    /// The hosts that answered, which can be opened.
    rows: Vec<NearbyRow>,
    /// The hosts that are announced and gave no answer. Only the interface's list is told
    /// of them: nothing that joins a row gets one.
    silent: Vec<SilentRow>,
    incomplete: Option<Incomplete>,
}

impl Listed {
    fn of(rows: &[DiscoveryRow], incomplete: Option<Incomplete>) -> Self {
        let rows = || rows.iter().take(MAX_NEARBY);
        Self {
            rows: rows().filter_map(NearbyRow::from_wire).collect(),
            silent: rows().filter_map(SilentRow::from_wire).collect(),
            incomplete,
        }
    }

    /// No computer on it, and no cause for that from the owner: what a network with nothing
    /// on it gives, and what a search gives that is still under way, whether the owner calls
    /// its list whole by then or not.
    fn is_bare(&self) -> bool {
        let has_cause = self.incomplete == Some(Incomplete::LocalNetworkDenied);
        self.rows.is_empty() && self.silent.is_empty() && !has_cause
    }
}

/// A viewer owner that a join on a connection of its own can be sent to.
struct Reached {
    endpoint: OwnerEndpoint,
    /// The owner took the request for steps on the watch it was reached by. An owner that
    /// takes it there takes it with an open as well; any other would end the join over it.
    has_steps: bool,
    /// The connection an owner was launched on when no watch could be started.
    _launched: Option<Connection>,
}

impl Reached {
    fn by_watch(source: &InstalledDiscovery) -> Self {
        Self {
            endpoint: source.endpoint(),
            has_steps: source.has_steps(),
            _launched: None,
        }
    }
}

struct Owner {
    source: Option<InstalledDiscovery>,
    viewer: Option<ManagedViewer>,
    /// A Direct join on its way to the viewer, on a connection of its own.
    handoff: Option<DirectViewer>,
    /// Cleanup of a viewer, or its taking a session over, could not be confirmed, so no other
    /// client may be opened.
    is_blocked: bool,
    is_shutting_down: bool,
    /// The interface stopped listening.
    is_gone: bool,
    /// The installed viewer did not take a browse watch. It is not asked again in this run, so a
    /// restart of discovery does not probe it every time.
    is_browse_refused: bool,
    /// What the installed viewer did not take of a browse start: the explained list, or the
    /// steps inside a join's phases. Like browse it is not asked again in this run.
    declined: Declined,
    /// Keeps for `rdx doctor` and the next run whether macOS was last seen to refuse the
    /// viewer the local network or to let it search.
    #[cfg(target_os = "macos")]
    local_network: Recorder,
    /// The listed row the open viewer was started from.
    opened_row: Option<SelectionId>,
    /// The Tailscale node of the managed join in progress, for what the local Tailscale
    /// shows if it fails. None for a join that is not over Tailscale.
    joining_node: Option<String>,
    /// The id of the saved host the managed join in progress was typed as, for the words of a
    /// host at its address that is not that pairing. None for any other join.
    joining_saved_id: Option<String>,
    /// The host of the join in progress as `rdx update` and `rdx join` take it, for the words
    /// of a host that offers no Direct session. None where the join knows it by no such name:
    /// a row the owner listed.
    joining_machine: Option<String>,
    /// The row a session just used, while the list waits for the owner to report it again.
    hold: Option<Hold>,
    /// What the interface last heard of this network, so only a change is sent.
    published: Option<Listed>,
    /// When the search of the list's watch is taken to have come to an end (`SEARCH_SETTLE`).
    /// Until then a list with nothing on it says nothing: neither that nothing is on this
    /// network, nor that macOS let the search through. None once the watch has told the
    /// interface anything: from then on every change of its list is told as it comes.
    search_settles: Option<Instant>,
    /// Why discovery is reported unavailable, so a repeated failure is not reported again.
    last_reason: Option<&'static str>,
    /// When the search a restart asked for begins: at once, or once a viewer whose watch was
    /// given up has had time to end (`VIEWER_ENDS`). None while no restart waits to begin.
    held_start: Option<Instant>,
    /// The watch listening reads, while listening is on.
    listen: Option<listen::ListenWatch>,
    /// The open viewer runs on the listening watch's own connection, not on `source`'s.
    is_viewer_on_listen: bool,
    listing: OwnerListing,
    cancel: Arc<AtomicBool>,
    messages: Sender<Msg>,
}

impl Owner {
    fn run(&mut self, queue: &mpsc::Receiver<SessionCommand>) {
        while !self.is_gone {
            let wait = if self.is_session_open() {
                ACTIVE_POLL
            } else {
                IDLE_POLL
            };
            match queue.recv_timeout(wait) {
                Ok(command) => self.handle(command),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    self.stop_viewer();
                    return;
                }
            }
            self.pump();
            self.start_held();
            if self.is_shutting_down && !self.is_session_open() {
                return;
            }
        }
    }

    fn is_session_open(&self) -> bool {
        self.viewer.is_some() || self.handoff.is_some()
    }

    /// Nothing is in hand that a new start of discovery would get in the way of.
    fn is_free(&self) -> bool {
        !self.is_session_open() && !self.is_blocked && !self.is_shutting_down
    }

    fn emit(&mut self, event: SessionEvent) {
        if ends_session(&event) {
            // Listening waits for a report made after the session before it offers anything.
            self.forget_listen_report();
        }
        self.send(Msg::Session(event));
    }

    fn send(&mut self, message: Msg) {
        self.is_gone |= self.messages.send(message).is_err();
    }

    /// Says what comes next, before a call that can block: the interface shows it while the
    /// worker is inside the call and can report nothing.
    fn step(&mut self, step: Step) {
        self.emit(SessionEvent::Step(step));
    }

    /// A phase the viewer owner reported, when there are words for it.
    fn phase(&mut self, phase: AttemptPhase) {
        if let Some(step) = Step::of_phase(phase) {
            self.step(step);
        }
    }

    /// A step the viewer owner reported inside a phase, when there are words for it.
    fn inside(&mut self, step: AttemptStep) {
        if let Some(step) = Step::of_step(step) {
            self.step(step);
        }
    }

    /// The owner's reason for the end of a managed attempt, as `rdx join` words it. `Cancelled`
    /// is none: the owner answers every stop with it, also one at a limit of its own that
    /// nobody here asked for, and the end that follows says which it was. A reason that a
    /// host's refusal hides behind is passed on as one.
    fn reason(&mut self, code: ErrorCode) {
        if code == ErrorCode::Cancelled {
            return;
        }
        if code == ErrorCode::DirectUnavailable {
            return self.emit(SessionEvent::Reason(self.no_direct()));
        }
        // The pairing the join was pinned to was not the host that answered at its address.
        if let (ErrorCode::AuthenticationFailed, Some(id)) = (code, &self.joining_saved_id) {
            let text = crate::devices::not_that_host(id);
            return self.emit(SessionEvent::Reason(text));
        }
        // What the local Tailscale shows follows the reason, for a join over Tailscale whose
        // reason a refusal can hide behind; a refusal replaces the whole text.
        let node = self.joining_node.clone();
        let node = node.filter(|_| refusal::may_be_refusal(code));
        // The read can take a few seconds, so it runs guarded: a cancel (Esc, quit) ends the
        // wait for it and the watches are renewed meanwhile.
        let lines = node.map_or_else(Vec::new, |node| {
            self.guarded(|check| {
                crate::local_facts::lines_while(
                    move || crate::local_facts::join_failure_lines(Some(&node)),
                    &mut || check().is_ok(),
                )
            })
        });
        let text = closing(code, &owner_reason(code), &lines);
        self.emit(if refusal::may_be_refusal(code) {
            SessionEvent::ReasonOrRefusal(text)
        } else {
            SessionEvent::Reason(text)
        });
    }

    fn check(&self) -> impl FnMut() -> io::Result<()> {
        let cancel = Arc::clone(&self.cancel);
        move || {
            if cancel.load(Ordering::SeqCst) {
                Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    target::CANCELLED,
                ))
            } else {
                Ok(())
            }
        }
    }

    /// Starts LAN discovery if the RDX app is already installed. It never downloads or installs
    /// anything: opening the interface must not change the computer.
    fn start_discovery(&mut self) {
        self.step(Step::CheckingViewer);
        if !component::has_app() {
            return self.discovery_unavailable(NO_APP_ON_CHANNEL);
        }
        let Ok(bundle) = component::existing_app() else {
            return self.discovery_unavailable(LAN_NO_VIEWER);
        };
        match self.start_source(&bundle) {
            Ok(started) => {
                self.install_started(started);
                self.poll_idle_source();
            }
            Err(_) => self.discovery_unavailable(LAN_UNREACHABLE),
        }
    }

    /// Launches the viewer from `bundle`, which the caller verified a moment ago and which is
    /// not verified a second time here, and starts the network list's watch on it.
    /// Launching the viewer can take longer than a watch's lease, so a listening watch that
    /// is already running is kept renewed meanwhile.
    fn start_source(&mut self, bundle: &ViewerBundle) -> io::Result<Started> {
        self.step(Step::StartingViewer);
        let connection = self.guarded(|check| Connection::launch(bundle, &mut || check()))?;
        self.step(Step::StartingDiscovery);
        Ok(Started {
            source: self.start_list_watch(connection)?,
            #[cfg(target_os = "macos")]
            app: bundle.path().to_owned(),
        })
    }

    /// Takes for the network list the watch of a viewer that was just launched. What the
    /// watch's searches come to is noted from here on for the app that was launched, as
    /// macOS knows it.
    fn install_started(&mut self, started: Started) {
        #[cfg(target_os = "macos")]
        self.local_network.watch(Viewer::at(&started.app));
        self.install_source(started.source);
    }

    /// Starts the network list's watch on the connection to a viewer that was just launched:
    /// a browse watch that also asks for the steps inside a join's phases. What the
    /// installed viewer has turned down in this run is not asked for again: steps, or
    /// browse, after which the plain watch is started. A refusal of the steps counts from
    /// when it happened, also when the start then fails: the interface repeats a failed
    /// start, and every repeat would otherwise pay for one more refused connection.
    fn start_list_watch(&mut self, connection: Connection) -> io::Result<InstalledDiscovery> {
        let is_browse_refused = self.is_browse_refused;
        let mut declined = self.declined;
        let started = self.guarded(|check| {
            if is_browse_refused {
                InstalledDiscovery::watch_on(connection, None, &mut || check())
            } else {
                InstalledDiscovery::browse_on(connection, &mut declined, &mut || check())
            }
        });
        self.declined = declined;
        let source = started?;
        self.is_browse_refused = !source.is_browse();
        Ok(source)
    }

    /// Verifies the installed RDX app, and downloads and installs it when it is missing, with
    /// every running watch renewed while that takes its time. What comes back is what gets
    /// launched. The app is chosen, or refused, as `rdx join` chooses it.
    fn ensure_viewer(&mut self) -> io::Result<ViewerBundle> {
        self.step(Step::CheckingViewer);
        require_app(component::app_available)?;
        let reports = self.messages.clone();
        // An install reports from inside the step, which holds the worker's watches.
        let mut installing = move |stage: InstallStage| {
            let step = SessionEvent::Step(Step::Installing(stage));
            let _ = reports.send(Msg::Session(step));
        };
        self.guarded(|check| {
            let mut is_cancelled = || check().map(|()| false);
            component::ensure_reporting(Component::App, &mut is_cancelled, &mut installing)
        })
    }

    /// Takes `source` for the network list's watch, and tells the interface that its search
    /// has begun: whatever it showed of this network came from a watch that is gone.
    fn install_source(&mut self, source: InstalledDiscovery) {
        self.source = Some(source);
        self.list_watch_changed();
        self.last_reason = None;
        // Whatever start was waiting to begin, this is the watch it was for.
        self.held_start = None;
        self.search_settles = Some(Instant::now() + SEARCH_SETTLE);
        self.send(Msg::LanSearching);
    }

    /// The network list's watch is another one, or is gone. The device list asks whichever
    /// watch is up now, and what was kept of the one before counts no longer: the row a
    /// session used, and what the interface last heard.
    fn list_watch_changed(&mut self) {
        self.refresh_listing();
        self.hold = None;
        self.published = None;
    }

    /// A restart asked for by the interface, which repeats it while discovery is stopped and
    /// asks on a refresh. Only a worker with nothing else in hand may restart, and one whose
    /// restart has not begun yet takes no other. A watch whose list is incomplete is given up
    /// for a new one: the owner starts its search over once its last watch is gone, which is
    /// all that takes back what made the list incomplete. The search begins when `start_held`
    /// finds it due.
    fn restart_discovery(&mut self) {
        let is_incomplete = matches!(
            &self.published,
            Some(Listed { incomplete: Some(incomplete), .. }) if incomplete.wants_new_search()
        );
        let is_wanted = self.source.is_none() || is_incomplete;
        if !self.is_free() || self.held_start.is_some() || !is_wanted {
            return;
        }
        let wait = self.give_up_watch();
        self.held_start = Some(Instant::now() + wait);
    }

    /// Gives up the list's watch, if there is one, for a search that is started over, and
    /// returns how long that start has to wait. A viewer that takes explained lists starts
    /// over at once. One from before them does only once it has ended (`VIEWER_ENDS`), which
    /// it does when nothing else is connected to it: no watch of auto-join's own, no window
    /// it keeps, no other terminal. The interface is told that a search has begun, so that
    /// it neither shows what the watch last said nor asks for another restart meanwhile.
    fn give_up_watch(&mut self) -> Duration {
        if self.source.take().is_none() {
            return Duration::ZERO;
        }
        self.drop_shared_listen();
        self.list_watch_changed();
        self.send(Msg::LanSearching);
        if self.declined.is_list {
            VIEWER_ENDS
        } else {
            Duration::ZERO
        }
    }

    /// Begins the search a restart asked for once it is due, unless a watch was started for
    /// something else meanwhile. A start that is due while a session is open waits for the
    /// session to end.
    fn start_held(&mut self) {
        let is_due = self.held_start.is_some_and(|due| Instant::now() >= due);
        if !is_due || !self.is_free() {
            return;
        }
        self.held_start = None;
        if self.source.is_none() {
            self.start_discovery();
        }
    }

    /// Closes the discovery connection for a command that needs the pairing store. A session
    /// holds the store itself, so with one open there is nothing to release.
    fn release_discovery(&mut self) {
        if self.is_session_open() {
            return;
        }
        // The owner keeps the store for as long as any connection is open to it.
        self.drop_listen();
        // A start that waits to begin would launch the viewer, which opens the store.
        if self.source.is_some() || self.held_start.is_some() {
            self.discovery_unavailable(LAN_PAUSED);
        }
    }

    /// Discovery is not running: nothing listed can be opened any more, and the reason shows.
    /// The same reason is told once, however often a restart fails the same way.
    fn discovery_unavailable(&mut self, reason: &'static str) {
        self.source = None;
        self.drop_shared_listen();
        self.list_watch_changed();
        // The interface restarts a discovery that stopped by itself.
        self.held_start = None;
        if self.last_reason == Some(reason) {
            return;
        }
        self.last_reason = Some(reason);
        self.send(Msg::LanUnavailable(format!(
            "LAN discovery unavailable: {reason}"
        )));
    }

    fn publish(&mut self, listed: Listed, is_browse: bool) {
        if self.published.as_ref() == Some(&listed) {
            return;
        }
        self.published = Some(listed.clone());
        let (rows, silent, incomplete) = (listed.rows, listed.silent, listed.incomplete);
        self.send(Msg::NearbyLan {
            rows,
            silent,
            is_browse,
            incomplete,
        });
    }

    /// Keeps what `rdx doctor` and the next run read at what the owner just said of a search
    /// that has found something or come to an end (`is_unsettled`), and of the viewer's own
    /// Local Network check (`checked`), where the owner said. Only a computer on the list of
    /// the viewer's own search counts as found, one that gave no answer included: the viewer
    /// heard of it on this network, which macOS lets only a viewer it allows.
    #[cfg(target_os = "macos")]
    fn note_local_network(
        &mut self,
        incomplete: Option<Incomplete>,
        has_listed: bool,
        checked: Option<LocalNetworkAnswer>,
    ) {
        use LocalNetworkAnswer::{Allowed, Denied, Unanswered};
        let search = match (incomplete, checked) {
            (Some(Incomplete::LocalNetworkDenied), _) | (_, Some(Denied)) => Search::Refused,
            (None, _) if has_listed => Search::Found,
            // What the check found is macOS's own word, however the list came to an end.
            (_, Some(Allowed)) => Search::Allowed,
            (_, Some(Unanswered)) => Search::Unanswered,
            // Incomplete for another reason: that says nothing of what macOS allows.
            (Some(_), _) => return,
            // A whole and empty list is what macOS gives a viewer it has not answered.
            (None, _) => Search::FoundNothing,
        };
        self.local_network.note(search);
    }

    /// `listed` as the interface is told it: a whole list with nothing on it says that macOS
    /// has not answered where the viewer's own check found so
    /// (`Incomplete::LocalNetworkUnanswered`), and otherwise that nothing is known of what
    /// macOS allows, until macOS is known to let the viewer search
    /// (`Incomplete::NothingFoundYet`).
    #[cfg(target_os = "macos")]
    fn with_unproven(&self, mut listed: Listed, checked: Option<LocalNetworkAnswer>) -> Listed {
        let is_empty = listed.rows.is_empty() && listed.silent.is_empty();
        if is_empty && listed.incomplete.is_none() {
            if checked == Some(LocalNetworkAnswer::Unanswered) {
                listed.incomplete = Some(Incomplete::LocalNetworkUnanswered);
            } else if !self.local_network.was_let_through() {
                listed.incomplete = Some(Incomplete::NothingFoundYet);
            }
        }
        listed
    }

    /// Whether `listed` is the nothing of a search that may not have come to an end. The
    /// owner answers the start of a watch before its search has found anything or was
    /// refused: with a whole and empty list, or with an incomplete one where the viewer's
    /// browser says for its first moments that it is. Only the first thing a watch tells
    /// waits for that: a list that had a computer on it and has none now is the owner's
    /// word that the computer left, or that its list may be missing computers.
    fn is_unsettled(&self, listed: &Listed) -> bool {
        let ends = self.search_settles;
        listed.is_bare() && ends.is_some_and(|ends| Instant::now() < ends)
    }

    fn handle(&mut self, command: SessionCommand) {
        match command {
            SessionCommand::Join(target) => self.join(target),
            SessionCommand::JoinDirect { target, is_reopen } => {
                self.join_direct(target, is_reopen, None, None)
            }
            SessionCommand::JoinDirectOn {
                target,
                display,
                app,
            } => self.join_direct(target, false, display, app),
            SessionCommand::SupplyCode(code) => self.supply_code(code),
            // A Direct join is never retried by the owner, so with one open this does nothing.
            SessionCommand::Retry => {
                let retried = self.viewer.as_mut().map(ManagedViewer::retry);
                if matches!(retried, Some(Err(_))) {
                    self.stop_viewer();
                }
            }
            SessionCommand::RestartDiscovery => self.restart_discovery(),
            SessionCommand::ReleaseDiscovery => self.release_discovery(),
            SessionCommand::Listen { run } => self.start_listening(run),
            SessionCommand::StopListening => self.stop_listening(),
            SessionCommand::Dismiss(selection) => self.dismiss(selection),
            SessionCommand::ReportListening => self.forget_listen_report(),
            SessionCommand::Disconnect => self.stop_viewer(),
            SessionCommand::Shutdown => {
                self.is_shutting_down = true;
                self.stop_viewer();
            }
        }
    }

    /// A refusal here is the viewer's own check (a prompt that expired) and sends nothing, so
    /// the attempt ends; only a failing stop means the channel itself is broken.
    fn supply_code(&mut self, code: SecretCode) {
        let sent = match (&mut self.handoff, &mut self.viewer) {
            (Some(handoff), _) => handoff.supply_code(code.0),
            (None, Some(viewer)) => viewer.supply_code(code.0),
            (None, None) => Ok(()),
        };
        if sent.is_err() {
            self.stop_viewer();
        }
    }

    /// Why no session may be opened now, if none may.
    fn refusal(&self) -> Option<String> {
        if self.is_blocked {
            Some(cleanup_blocked())
        } else if self.is_session_open() {
            Some(ALREADY_ACTIVE.into())
        } else {
            None
        }
    }

    fn join(&mut self, target: JoinTarget) {
        if let Some(text) = self.refusal() {
            return self.emit(SessionEvent::Failed(text));
        }
        self.emit(SessionEvent::Preparing);
        if matches!(target, JoinTarget::Listened(_)) && self.listen.is_none() {
            // The watch that offered the row is gone, and no other can open it.
            return self.emit(SessionEvent::Rejected);
        }
        if let Err(text) = self.open_managed(target) {
            self.emit(SessionEvent::Failed(text));
        }
    }

    /// Opens a managed join on the owner the worker is on.
    fn open_managed(&mut self, target: JoinTarget) -> Result<(), String> {
        self.opened_row = target.row();
        self.joining_machine = machine_word(&target);
        self.joining_saved_id = match &target {
            JoinTarget::SavedHost { id, .. } => Some(id.clone()),
            _ => None,
        };
        let own = this_computer::lan_addresses();
        let managed = self.resolve(target, &own, this_computer::tailscale())?;
        self.is_viewer_on_listen = self.opened_row.is_none() && self.has_own_listen_watch();
        self.joining_node = match &managed {
            ManagedTarget::Tailscale { host, .. } => Some(host.node.clone()),
            _ => None,
        };
        match self.open(managed) {
            Ok(viewer) => {
                self.viewer = Some(viewer);
                self.emit(SessionEvent::Connecting);
                Ok(())
            }
            Err(error) => {
                // A failed open may have consumed the watch's connection, so the next join
                // starts a fresh one, and nothing listed from the old one is openable.
                self.lose_lender();
                Err(error.to_string())
            }
        }
    }

    /// Turns what the person chose into what the owner accepts. A typed name is looked up with
    /// an authenticated status check first, so the owner is told which instance to expect.
    /// `own` holds this computer's addresses on its networks and `this` is the read of its
    /// own Tailscale node, made only for a typed Tailscale address (`this_computer`): a
    /// typed address that is this computer's is refused before it is asked anything.
    fn resolve(
        &mut self,
        target: JoinTarget,
        own: &[IpAddr],
        this: impl Future<Output = Option<SelfDevice>>,
    ) -> Result<ManagedTarget, String> {
        match target {
            JoinTarget::Tailscale { address, host } => {
                Ok(ManagedTarget::Tailscale { address, host })
            }
            JoinTarget::SavedLan {
                route,
                handle,
                instance,
            } => Ok(ManagedTarget::SavedLan {
                route,
                handle,
                instance,
            }),
            JoinTarget::Observed(selection) | JoinTarget::Listened(selection) => {
                Ok(ManagedTarget::Observed(selection))
            }
            JoinTarget::Device(device) => {
                let (address, host) = self.check_device(&device)?;
                Ok(ManagedTarget::Tailscale { address, host })
            }
            JoinTarget::Typed(value) => {
                self.step(Step::CheckingTarget);
                let (address, host) =
                    self.look_up(|cancel, renew| target::lookup(&value, this, cancel, renew))?;
                // Listening remembers the instance, which only this lookup knows.
                self.emit(SessionEvent::Target(host.clone()));
                Ok(ManagedTarget::Tailscale { address, host })
            }
            JoinTarget::TypedLan(route) => {
                self.step(Step::CheckingAddress);
                let instance =
                    self.look_up(|cancel, renew| target::lan_instance(route, own, cancel, renew))?;
                self.emit(SessionEvent::LanHost(instance.clone()));
                Ok(ManagedTarget::UnpairedLan { route, instance })
            }
            JoinTarget::SavedHost { route, handle, .. } => {
                self.step(Step::CheckingAddress);
                let instance =
                    self.look_up(|cancel, renew| target::lan_instance(route, own, cancel, renew))?;
                self.emit(SessionEvent::LanHost(instance.clone()));
                Ok(ManagedTarget::SavedLan {
                    route,
                    handle,
                    instance,
                })
            }
        }
    }

    /// Checks a listed device before a join, as a typed name is checked, and says which
    /// instance answered: listening remembers it, and only this check knows it.
    fn check_device(
        &mut self,
        device: &PublicTarget,
    ) -> Result<(SocketAddr, HostIdentity), String> {
        self.step(Step::CheckingTarget);
        let seen = self.look_up(|cancel, renew| target::check(device, cancel, renew))?;
        self.emit(SessionEvent::Target(seen.1.clone()));
        Ok(seen)
    }

    /// A lookup can take as long as the owner's discovery lease, so discovery is renewed
    /// while it waits; otherwise the owner would close the connection the open needs.
    fn look_up<T>(
        &mut self,
        ask: impl FnOnce(&AtomicBool, &mut dyn FnMut()) -> Result<T, String>,
    ) -> Result<T, String> {
        let cancel = Arc::clone(&self.cancel);
        let mut watches = self.keep_alive();
        let found = ask(&cancel, &mut || watches.renew());
        let lost = watches.lost();
        // The open starts a fresh discovery, as it does when none was running.
        self.drop_lost(lost);
        found
    }

    /// Opens on the listening watch's own connection when that was chosen, so the owner keeps
    /// that watch from offering the host again after the session, as it does for the listener.
    fn open(&mut self, target: ManagedTarget) -> io::Result<ManagedViewer> {
        if self.source.is_none() && !self.is_viewer_on_listen {
            // An explicit join may download and install the viewer the first time.
            let bundle = self.ensure_viewer()?;
            let started = self.start_source(&bundle)?;
            self.install_started(started);
        }
        self.step(Step::Sending);
        let mut check = self.check();
        self.lender()
            .ok_or_else(|| invalid("Viewer discovery is unavailable."))?
            .open(target, &mut check)
    }

    /// The watch whose connection the viewer runs on.
    fn lender(&mut self) -> Option<&mut InstalledDiscovery> {
        if self.is_viewer_on_listen {
            self.listen.as_mut().and_then(|watch| watch.own.as_mut())
        } else {
            self.source.as_mut()
        }
    }

    /// The lender's connection is gone with a viewer that never started.
    fn lose_lender(&mut self) {
        if std::mem::take(&mut self.is_viewer_on_listen) {
            self.drop_listen();
        } else {
            self.discovery_unavailable(LAN_STOPPED);
        }
    }

    fn join_direct(
        &mut self,
        target: JoinTarget,
        is_reopen: bool,
        display: Option<u8>,
        app: Option<String>,
    ) {
        self.joining_node = None;
        self.joining_saved_id = None;
        self.joining_machine = machine_word(&target);
        if let Some(text) = self.refusal() {
            return self.emit(SessionEvent::Failed(text));
        }
        self.emit(SessionEvent::Preparing);
        self.open_here(target, is_reopen, display, app.as_deref());
    }

    /// Opens a window of its own on the owner the worker is on.
    fn open_here(
        &mut self,
        target: JoinTarget,
        is_reopen: bool,
        display: Option<u8>,
        app: Option<&str>,
    ) {
        match self.open_direct(target, is_reopen, display, app) {
            Ok(handoff) => {
                self.handoff = Some(handoff);
                self.emit(SessionEvent::Connecting);
            }
            // Discovery has its own connection, which a failed Direct open never touched.
            Err(text) => self.emit(SessionEvent::Failed(text)),
        }
    }

    /// Sends the Direct open the way `rdx join` does. The owner gives a new connection five
    /// seconds to say what it wants, so the connection is made last, after every step that
    /// can take time.
    fn open_direct(
        &mut self,
        target: JoinTarget,
        is_reopen: bool,
        display: Option<u8>,
        app: Option<&str>,
    ) -> Result<DirectViewer, String> {
        let text = |error: io::Error| error.to_string();
        if is_reopen {
            self.step(Step::WaitingForHost);
            self.pause_before_reopen().map_err(text)?;
        }
        // A typed name is looked up before anything is installed for it, as for a managed join.
        let own = this_computer::lan_addresses();
        let mut target = self.direct_target(target, &own, this_computer::tailscale())?;
        let reached = self.reach_owner().map_err(text)?;
        let (endpoint, has_steps) = (&reached.endpoint, reached.has_steps);
        // A typed address takes the one saved pairing that answers there. A saved host's id
        // already names its pairing, which is not looked up again: its address goes stale.
        if let DirectTarget::LanAddress {
            route,
            saved: saved @ None,
        } = &mut target
        {
            self.step(Step::ReadingPairings);
            *saved = self.guarded(|check| saved_handle_for(endpoint, *route, &mut || check()));
        }
        self.step(Step::Sending);
        let opened = self.guarded(|check| {
            let connection = endpoint.connect(&mut || check())?;
            DirectViewer::open(connection, target, has_steps, display, app, &mut || check())
        });
        opened.map_err(text)
    }

    /// The host may still count the session that was just closed, and would answer that it is
    /// in use.
    fn pause_before_reopen(&mut self) -> io::Result<()> {
        let until = Instant::now() + policy::RETRY_DELAY;
        self.guarded(|check| {
            while Instant::now() < until {
                check()?;
                thread::sleep(ACTIVE_POLL);
            }
            check()
        })
    }

    /// What a Direct join is sent for. A listed device is checked first and expects the
    /// instance that answered, and a listed pairing keeps the instance its check named; a typed
    /// target is sent as `rdx join` sends it, with no instance to expect. A
    /// typed address that is this computer's is not sent at all: one among `own`, its
    /// addresses on its networks, or one of its own Tailscale node, which `this` reads.
    fn direct_target(
        &mut self,
        target: JoinTarget,
        own: &[IpAddr],
        this: impl Future<Output = Option<SelfDevice>>,
    ) -> Result<DirectTarget, String> {
        match target {
            JoinTarget::Tailscale { address, host } => {
                Ok(DirectTarget::Tailscale { address, host })
            }
            JoinTarget::SavedLan {
                route,
                handle,
                instance,
            } => Ok(DirectTarget::SavedLan {
                route,
                handle,
                instance,
            }),
            JoinTarget::Device(device) => {
                let (address, host) = self.check_device(&device)?;
                Ok(DirectTarget::Tailscale { address, host })
            }
            JoinTarget::Typed(value) => {
                self.step(Step::LookingUp);
                self.look_up(|cancel, renew| target::resolve(&value, this, cancel, renew))
                    .map(DirectTarget::Named)
            }
            // The saved pairing that answers there is asked of the owner once it is reached.
            JoinTarget::TypedLan(route) => {
                target::refuse_this_computer(route, own)?;
                Ok(DirectTarget::LanAddress { route, saved: None })
            }
            // Only the pairing the id names is used, whichever saved pairing answers there.
            JoinTarget::SavedHost { route, handle, .. } => {
                target::refuse_this_computer(route, own)?;
                Ok(DirectTarget::LanAddress {
                    route,
                    saved: Some(handle),
                })
            }
            JoinTarget::Observed(_) | JoinTarget::Listened(_) => Err(NEARBY_NOT_DIRECT.into()),
        }
    }

    /// The viewer owner a Direct join is sent to: the one discovery runs on. When discovery
    /// cannot start, the owner is launched as `rdx join` launches it, so a window can be
    /// opened wherever that command works; the launched connection comes back so the owner
    /// stays up until the join's own connection is made. Such an owner was never asked for
    /// steps, so its join does not ask either.
    fn reach_owner(&mut self) -> io::Result<Reached> {
        if let Some(source) = &self.source {
            return Ok(Reached::by_watch(source));
        }
        // An explicit join may download and install the viewer the first time.
        let bundle = self.ensure_viewer()?;
        match self.start_source(&bundle) {
            Ok(started) => {
                let reached = Reached::by_watch(&started.source);
                self.install_started(started);
                Ok(reached)
            }
            Err(_) => {
                self.step(Step::StartingViewer);
                let launched = self.guarded(|check| Connection::launch(&bundle, &mut || check()));
                let connection = launched?;
                Ok(Reached {
                    endpoint: connection.endpoint(),
                    has_steps: false,
                    _launched: Some(connection),
                })
            }
        }
    }

    /// Runs a step that can block, with a check for it to call while it waits: the check ends
    /// the step on a cancel and otherwise keeps every watch renewed, which the owner would close
    /// if it went unpolled for its five second lease.
    fn guarded<T>(&mut self, step: impl FnOnce(&mut dyn FnMut() -> io::Result<()>) -> T) -> T {
        let cancel = Arc::clone(&self.cancel);
        let mut watches = self.keep_alive();
        let result = step(&mut || {
            if cancel.load(Ordering::SeqCst) {
                let kind = io::ErrorKind::Interrupted;
                return Err(io::Error::new(kind, target::CANCELLED));
            }
            watches.renew();
            Ok(())
        });
        let lost = watches.lost();
        self.drop_lost(lost);
        result
    }

    fn pump(&mut self) {
        if self.handoff.is_some() {
            self.pump_handoff();
        } else {
            self.pump_viewer();
        }
        // A viewer renews only the watch whose connection it runs on, and a hand-off runs on a
        // connection of its own, so every watch that is not lent still has to be polled.
        self.poll_sources();
    }

    fn pump_viewer(&mut self) {
        for _ in 0..EVENTS_PER_POLL {
            match self.viewer.as_mut().map(ManagedViewer::poll) {
                Some(Ok(Some(event))) => self.on_viewer_event(event),
                Some(Err(error)) => return self.lose_viewer(&error),
                Some(Ok(None)) | None => return,
            }
        }
    }

    fn pump_handoff(&mut self) {
        for _ in 0..EVENTS_PER_POLL {
            match self.handoff.as_mut().map(DirectViewer::poll) {
                Some(Ok(Some(event))) => self.on_direct_event(event),
                Some(Err(_)) => self.lose_handoff(),
                Some(Ok(None)) | None => break,
            }
        }
    }

    fn on_direct_event(&mut self, event: DirectEvent) {
        let report = match event {
            DirectEvent::NeedCode { expires } => {
                return self.emit(SessionEvent::NeedCode { expires })
            }
            DirectEvent::Opened => return self.emit(SessionEvent::Opened),
            DirectEvent::Bound => return self.step(Step::Accepted),
            DirectEvent::Phase(phase) => return self.phase(phase),
            DirectEvent::Step(step) => return self.inside(step),
            // The poll after this one makes the release, and can block for seconds.
            DirectEvent::Releasing => return self.step(Step::HandingOff),
            DirectEvent::HandedOff => SessionEvent::HandedOff,
            DirectEvent::Failed {
                is_no_direct: true, ..
            } => SessionEvent::Failed(self.no_direct()),
            DirectEvent::Failed {
                text,
                is_busy,
                may_be_refusal,
                ..
            } => direct_failure(text, is_busy, may_be_refusal),
            DirectEvent::Stopped(outcome) => self.direct_stopped(outcome),
            DirectEvent::HandOffUnconfirmed(text) => self.hand_off_unconfirmed(text),
        };
        self.handoff = None;
        self.emit(report);
    }

    fn direct_stopped(&mut self, outcome: ViewerOutcome) -> SessionEvent {
        if outcome == ViewerOutcome::CleanupUncertain {
            self.block();
        }
        SessionEvent::Stopped(outcome)
    }

    /// The window may be running, so nothing else is opened. Discovery is another connection
    /// and stays: dropping it would send the device list to a pairing store the running owner
    /// holds.
    fn hand_off_unconfirmed(&mut self, text: String) -> SessionEvent {
        self.is_blocked = true;
        // Nothing will be joined any more, so nothing is listened for.
        self.stop_listening();
        SessionEvent::HandOffUnconfirmed(text)
    }

    /// The owner channel of a Direct join failed. As for a managed viewer, only a bound attempt
    /// leaves a session whose cleanup is unknown.
    fn lose_handoff(&mut self) {
        let has_attempt = self.handoff.as_ref().is_some_and(DirectViewer::has_attempt);
        match loss_of(has_attempt) {
            Loss::CleanupUncertain => {
                self.block();
                self.emit(SessionEvent::Stopped(ViewerOutcome::CleanupUncertain));
            }
            Loss::NeverStarted => {
                self.handoff = None;
                self.emit(SessionEvent::Failed(NEVER_STARTED.into()));
            }
        }
    }

    fn poll_idle_source(&mut self) {
        let Some(source) = self.source.as_mut() else {
            return;
        };
        // A partial snapshot comes back empty: automatic selection is paused, as in the
        // listener, rather than offering a list that may be missing computers.
        let Ok((rows, is_partial)) = source.poll() else {
            return self.discovery_unavailable(LAN_STOPPED);
        };
        let is_browse = source.is_browse();
        let incomplete = is_partial.then(|| Incomplete::of(source.cause()));
        // A list the owner gave no cause for is refused by macOS where the viewer's own
        // check found it so.
        #[cfg(target_os = "macos")]
        let checked = source.local_network();
        #[cfg(target_os = "macos")]
        let incomplete = incomplete.map(|incomplete| match checked {
            Some(LocalNetworkAnswer::Denied) => Incomplete::LocalNetworkDenied,
            _ => incomplete,
        });
        // After a session the list is unknown until the owner answers again. Until then the
        // interface keeps the rows it has, instead of an empty list that would move the cursor
        // off the computer just used.
        if !source.has_current_snapshot() || self.is_holding(&rows, is_partial) {
            return;
        }
        let listed = Listed::of(&rows, incomplete);
        self.publish_shared_listen(&listed.rows, is_partial);
        // The interface goes on saying that it is checking, and doctor's record stays.
        if self.is_unsettled(&listed) {
            return;
        }
        // The wait is for the first thing a watch tells, and this is it or comes after it.
        self.search_settles = None;
        // Where a search first comes to a computer or to an end is where it is recorded, and
        // the recorder saves only a change, so a list reported on every row writes nothing.
        #[cfg(target_os = "macos")]
        let listed = {
            self.note_local_network(incomplete, !rows.is_empty(), checked);
            self.with_unproven(listed, checked)
        };
        self.publish(listed, is_browse);
    }

    /// Whether the list stays as shown because the row a session just used is not reported
    /// yet. A partial snapshot ends the wait: a list that may be missing computers is never
    /// kept on screen.
    fn is_holding(&mut self, rows: &[DiscoveryRow], is_partial: bool) -> bool {
        let Some(hold) = &self.hold else {
            return false;
        };
        let is_listed = rows.iter().any(|row| row.selection == hold.selection);
        let is_settled = is_partial || is_listed || Instant::now() >= hold.until;
        if is_settled {
            self.hold = None;
        }
        !is_settled
    }

    fn on_viewer_event(&mut self, event: ViewerEvent) {
        match event {
            ViewerEvent::Rejected => {
                let cleanup = self.release_viewer(ViewerOutcome::Fatal);
                self.emit(if cleanup == ViewerOutcome::CleanupUncertain {
                    SessionEvent::Stopped(cleanup)
                } else {
                    SessionEvent::Rejected
                });
            }
            ViewerEvent::NeedCode { expires } => self.emit(SessionEvent::NeedCode { expires }),
            ViewerEvent::CodeAccepted => self.emit(SessionEvent::CodeAccepted),
            ViewerEvent::Opened => self.emit(SessionEvent::Opened),
            ViewerEvent::Connected => self.emit(SessionEvent::Connected),
            ViewerEvent::Ended(outcome) => self.on_viewer_ended(outcome),
            ViewerEvent::Stopped(outcome) => {
                let cleanup = self.release_viewer(outcome);
                self.emit(SessionEvent::Stopped(cleanup));
            }
            ViewerEvent::Bound => self.step(Step::Accepted),
            ViewerEvent::Phase(phase) => self.phase(phase),
            ViewerEvent::Step(step) => self.inside(step),
            // A refused code is reported when the attempt ends, where it is known whether
            // the installed viewer's word for it can be taken (`on_viewer_ended`).
            ViewerEvent::Failure(ErrorCode::PairingFailed) => {}
            ViewerEvent::Failure(code) => self.reason(code),
        }
    }

    /// The owner names a refused code just before an end that by itself only says the
    /// connection was lost, so the interface is told which of the two happened. An installed
    /// viewer from before browse mode names every failed pairing that way, a host that stopped
    /// answering included, so its word is not taken: a refused code would be asked for again
    /// without end.
    fn on_viewer_ended(&mut self, outcome: ViewerOutcome) {
        let was_refused = outcome == ViewerOutcome::ConnectionLost
            && !self.is_browse_refused
            && self
                .viewer
                .as_ref()
                .is_some_and(ManagedViewer::was_pairing_refused);
        if outcome == ViewerOutcome::CleanupUncertain {
            self.block();
        }
        self.emit(if was_refused {
            SessionEvent::PairingFailed
        } else {
            SessionEvent::Ended(outcome)
        });
    }

    /// Hands a stopped viewer's connection back to discovery. Anything but a confirmed-clean
    /// stop blocks further joins, as the listener does.
    fn release_viewer(&mut self, outcome: ViewerOutcome) -> ViewerOutcome {
        let viewer = self.viewer.take();
        let has_attempt = viewer.as_ref().is_some_and(ManagedViewer::has_attempt);
        // The viewer itself refuses to hand back a connection whose cleanup is unconfirmed.
        let resumed = match (viewer, self.lender()) {
            (Some(viewer), Some(lender)) => lender.resume(viewer).is_ok(),
            _ => false,
        };
        if !resumed {
            self.block();
            return ViewerOutcome::CleanupUncertain;
        }
        if std::mem::take(&mut self.is_viewer_on_listen) {
            self.end_listen_session();
        } else {
            self.keep_used_row(has_attempt);
        }
        self.joining_node = None;
        self.joining_saved_id = None;
        outcome
    }

    /// The network list's connection is back from a viewer.
    fn keep_used_row(&mut self, has_attempt: bool) {
        // The owner sends its current view again on the next poll.
        self.published = None;
        // Only an attempt the owner bound can have occupied the host, and only a browse watch
        // lists a row again after it was opened.
        let is_relisted = has_attempt && self.source.as_ref().is_some_and(|s| s.is_browse());
        // An open the owner refused occupied no host, so a wait already running goes on:
        // Enter on the row that is waited for must not make it disappear.
        if let Some(selection) = self.opened_row.take().filter(|_| is_relisted) {
            let until = Instant::now() + ROW_HOLD;
            self.hold = Some(Hold { selection, until });
        }
    }

    /// Stops whichever session is open: the managed viewer, or a Direct join the viewer has
    /// not taken over yet.
    fn stop_viewer(&mut self) {
        let stopped = self.viewer.as_mut().map(ManagedViewer::stop);
        if let Some(Err(error)) = stopped {
            self.lose_viewer(&error);
        }
        let stopped = self.handoff.as_mut().map(DirectViewer::stop);
        if matches!(stopped, Some(Err(_))) {
            self.lose_handoff();
        }
    }

    /// The owner channel failed. With an attempt bound, whether the viewer cleaned up is
    /// unknown; without one nothing was ever started, so this is a failed start and discovery
    /// simply starts over.
    /// The managed viewer failed with `error`. One that never started says so, in the owner's
    /// words where it refused the join because the host offers no Direct session.
    fn lose_viewer(&mut self, error: &io::Error) {
        let has_attempt = self.viewer.as_ref().is_some_and(ManagedViewer::has_attempt);
        match loss_of(has_attempt) {
            Loss::CleanupUncertain => {
                self.block();
                self.emit(SessionEvent::Stopped(ViewerOutcome::CleanupUncertain));
            }
            Loss::NeverStarted => {
                self.viewer = None;
                self.lose_lender();
                let text = if is_direct_unavailable(error) {
                    self.no_direct()
                } else {
                    NEVER_STARTED.into()
                };
                self.emit(SessionEvent::Failed(text));
            }
        }
    }

    /// What the interface says of a host that offers no Direct session, named as the join in
    /// progress knows it.
    fn no_direct(&self) -> String {
        let machine = self.joining_machine.as_deref().unwrap_or("<machine>");
        rdx_words::direct_unavailable(machine)
    }

    fn block(&mut self) {
        self.is_blocked = true;
        self.viewer = None;
        self.handoff = None;
        self.is_viewer_on_listen = false;
        self.drop_listen();
        self.discovery_unavailable(LAN_BLOCKED);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "macos")]
    use crate::installed_viewer::owner_error;
    #[cfg(target_os = "macos")]
    use crate::local_network::{seen, Seen};
    #[cfg(target_os = "macos")]
    use rdx_control::client_owner::{
        wire::{self, TerminalCommand as Command, TerminalEvent as Event},
        RequestMode,
    };
    #[cfg(target_os = "macos")]
    use std::{net::Ipv4Addr, os::unix::net::UnixStream, path::PathBuf};

    #[test]
    fn a_discovery_restart_after_a_disconnect_is_not_cancelled_by_it() {
        let mut is_cancelled = false;
        for command in [SessionCommand::Disconnect, SessionCommand::RestartDiscovery] {
            is_cancelled = cancel_after(&command).unwrap_or(is_cancelled);
        }
        assert!(!is_cancelled);
        let shutdown = cancel_after(&SessionCommand::Shutdown);
        assert_eq!(shutdown, Some(true));
        // A watch for listening is asked for after its cancelled predecessor: it must start.
        let listen = SessionCommand::Listen { run: 2 };
        assert_eq!(cancel_after(&listen), Some(false));
        // Turning listening off must not cancel a join that is being prepared.
        assert_eq!(cancel_after(&SessionCommand::StopListening), None);
    }

    #[test]
    fn a_dead_channel_is_unconfirmed_cleanup_only_once_an_attempt_was_bound() {
        assert_eq!(loss_of(true), Loss::CleanupUncertain);
        assert_eq!(loss_of(false), Loss::NeverStarted);
    }

    #[cfg(target_os = "macos")]
    fn synthetic_target() -> wire::Target {
        let address = SocketAddr::new(Ipv4Addr::new(100, 64, 0, 1).into(), 49379);
        wire::Target::Tailscale {
            target: rdx_control::viewer::Target::Selected {
                endpoints: vec![address.to_string()],
                node: "synthetic-node".into(),
            },
            expected_instance: Some("a".repeat(64).parse().unwrap()),
        }
    }

    /// The viewer owner's side of a worker's connection: it answers as the owner would.
    #[cfg(target_os = "macos")]
    struct Peer {
        control: rdx_control::client_owner::Owner,
        server: UnixStream,
    }

    #[cfg(target_os = "macos")]
    impl Peer {
        fn connect() -> (Self, Connection) {
            Self::connect_at(PathBuf::from("/unused-synthetic-owner"))
        }

        /// As `connect`, to an owner that further connections can reach at `path`.
        fn connect_at(path: PathBuf) -> (Self, Connection) {
            let control = rdx_control::client_owner::Owner::new().unwrap();
            let (client, server) = UnixStream::pair().unwrap();
            let connection = Connection::for_test(client, control.incarnation(), path);
            (Self { control, server }, connection)
        }

        fn say(&mut self, event: &Event) {
            wire::write_terminal_event(&mut self.server, event).unwrap();
        }

        /// The owner goes away, as it does when it exits. Dropping the end would close only this
        /// process's descriptor: a child another test spawns meanwhile can hold a copy, and the
        /// connection then stays open until that child exits. A shutdown ends every copy.
        fn hang_up(self) {
            self.server.shutdown(std::net::Shutdown::Both).unwrap();
        }

        /// The next open the worker sent on this connection.
        fn next_open(&mut self) -> Command {
            loop {
                let command = wire::read_terminal_command(&mut self.server).unwrap();
                if matches!(command, Command::Open { .. } | Command::OpenObserved { .. }) {
                    return command;
                }
            }
        }

        /// Binds an attempt to the next open the worker sent, as the owner does on accepting it.
        fn bind(&mut self) -> rdx_control::client_owner::AttemptKey {
            let opened = self.next_open();
            self.accept(&opened)
        }

        /// Binds an attempt to `opened`, as the owner does on accepting it.
        fn accept(&mut self, opened: &Command) -> rdx_control::client_owner::AttemptKey {
            let (request, mode) = match opened {
                Command::Open { request, mode, .. } => (*request, *mode),
                Command::OpenObserved { request, .. } => (*request, RequestMode::Managed),
                _ => panic!("the worker sent something other than an open"),
            };
            let now = Instant::now();
            let terminal = self.control.accept_terminal(now).unwrap();
            let attempt = self.control.open(terminal, request, mode, now).unwrap();
            let owner = self.control.incarnation();
            self.say(&Event::Bound { owner, attempt });
            attempt
        }
    }

    #[cfg(target_os = "macos")]
    fn worker(messages: Sender<Msg>) -> Owner {
        Owner {
            source: None,
            viewer: None,
            handoff: None,
            is_blocked: false,
            is_shutting_down: false,
            is_gone: false,
            is_browse_refused: false,
            declined: Declined::default(),
            #[cfg(target_os = "macos")]
            local_network: Recorder::at(None, None),
            opened_row: None,
            joining_node: None,
            joining_saved_id: None,
            joining_machine: None,
            hold: None,
            published: None,
            search_settles: None,
            last_reason: None,
            held_start: None,
            listen: None,
            is_viewer_on_listen: false,
            listing: OwnerListing::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            messages,
        }
    }

    /// What the interface hears when a bound attempt ends as a lost connection, after the
    /// viewer's owner reported `error` for it, if any. `can_browse` is whether the installed
    /// viewer took a browse watch.
    #[cfg(target_os = "macos")]
    fn lost_attempt_report(error: Option<wire::ErrorCode>, can_browse: bool) -> SessionEvent {
        let (mut peer, connection) = Peer::connect();
        let viewer =
            ManagedViewer::open_for_test(connection, synthetic_target(), &mut || Ok(())).unwrap();
        let (messages, heard) = mpsc::channel();
        let mut worker = worker(messages);
        worker.viewer = Some(viewer);
        worker.is_browse_refused = !can_browse;
        let attempt = peer.bind();
        worker.pump();
        let outcome = ViewerOutcome::ConnectionLost;
        let events = [
            error.map(|code| Event::Error { code }),
            Some(Event::Ended { attempt, outcome }),
        ];
        for event in events.into_iter().flatten() {
            peer.say(&event);
            worker.pump();
        }
        // The last report says how the attempt ended; the steps on the way there come first.
        let last = session_events(&heard).pop();
        last.expect("no session event")
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_lost_attempt_is_a_refused_code_only_when_the_viewer_owner_said_so() {
        let lost = SessionEvent::Ended(ViewerOutcome::ConnectionLost);
        let refused = lost_attempt_report(Some(wire::ErrorCode::PairingFailed), true);
        assert_eq!(refused, SessionEvent::PairingFailed);
        assert_eq!(lost_attempt_report(None, true), lost);
        let failed = lost_attempt_report(Some(wire::ErrorCode::ConnectionFailed), true);
        assert_eq!(failed, lost);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_viewer_from_before_browse_mode_is_not_believed_about_a_refused_code() {
        // It reports every failed pairing as a refused code, an unanswered one included.
        let reported = lost_attempt_report(Some(wire::ErrorCode::PairingFailed), false);
        assert_eq!(reported, SessionEvent::Ended(ViewerOutcome::ConnectionLost));
    }

    /// A worker whose discovery watch is answered by the returned peer.
    #[cfg(target_os = "macos")]
    struct Watching {
        worker: Owner,
        peer: Peer,
        heard: mpsc::Receiver<Msg>,
        watch: rdx_control::client_owner::WatchId,
    }

    #[cfg(target_os = "macos")]
    impl Watching {
        fn start(is_browse: bool) -> Self {
            let (peer, connection) = Peer::connect();
            let watch = rdx_control::client_owner::WatchId::new().unwrap();
            let (messages, heard) = mpsc::channel();
            let mut worker = worker(messages);
            worker.source = Some(InstalledDiscovery::for_test(
                connection, watch, is_browse, false,
            ));
            Self {
                worker,
                peer,
                heard,
                watch,
            }
        }

        /// The owner reports `listed`; returns the list the interface is then sent, if any.
        fn report(&mut self, listed: &[SelectionId]) -> Option<Vec<SelectionId>> {
            let row = |selection: &SelectionId| wire::DiscoveryRow {
                selection: *selection,
                name: "Synthetic host".into(),
                trust: wire::DiscoveryTrust::Unverified,
                saved: None,
            };
            self.peer.say(&Event::DiscoverySnapshot {
                watch: self.watch,
                rows: listed.iter().map(row).collect(),
                partial: false,
                cause: None,
                local_network: None,
            });
            self.worker.pump();
            self.sent()
        }

        /// The last list sent to the interface since this was last asked.
        fn sent(&mut self) -> Option<Vec<SelectionId>> {
            let lists = self.heard.try_iter().filter_map(|message| match message {
                Msg::NearbyLan { rows, .. } => Some(rows),
                _ => None,
            });
            let rows = lists.last()?;
            Some(rows.iter().map(|row| row.selection).collect())
        }

        /// Opens `row`, lets the owner bind the attempt and ends it by a disconnect. Returns
        /// the list sent to the interface before the owner answered again, if any.
        fn use_row(&mut self, row: SelectionId) -> Option<Vec<SelectionId>> {
            let join = SessionCommand::Join(JoinTarget::Observed(row));
            self.worker.handle(join);
            let attempt = self.peer.bind();
            self.worker.pump();
            self.worker.handle(SessionCommand::Disconnect);
            let outcome = ViewerOutcome::IntentionalDisconnect;
            self.peer.say(&Event::Ended { attempt, outcome });
            self.worker.pump();
            assert!(self.worker.viewer.is_none(), "the viewer was not released");
            self.sent()
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn after_a_session_the_list_is_kept_until_the_owner_answers_again() {
        let row = SelectionId::from_bytes([7; 32]);
        let mut plain = Watching::start(false);
        assert_eq!(plain.report(&[row]), Some(vec![row]));
        assert_eq!(plain.use_row(row), None);
        // A plain watch offers a row once, so its absence is the owner's current answer.
        assert_eq!(plain.report(&[]), Some(Vec::new()));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_browse_row_stays_listed_while_the_owner_still_reports_its_host_as_in_use() {
        let row = SelectionId::from_bytes([7; 32]);
        let mut browse = Watching::start(true);
        assert_eq!(browse.report(&[row]), Some(vec![row]));
        assert_eq!(browse.use_row(row), None);
        // The owner's first answer still rests on what the host said during the session.
        assert_eq!(browse.report(&[]), None);
        assert_eq!(browse.report(&[row]), Some(vec![row]));

        // A host that is still not listed once every answer is newer than the session is gone.
        assert_eq!(browse.use_row(row), None);
        browse.worker.hold.as_mut().unwrap().until = Instant::now();
        assert_eq!(browse.report(&[]), Some(Vec::new()));
    }

    /// What the interface is then told of this network: how many computers answered, how
    /// many gave no answer, and whether the list is whole.
    #[cfg(target_os = "macos")]
    fn told(
        watching: &mut Watching,
        rows: Vec<wire::DiscoveryRow>,
        cause: Option<Option<wire::DiscoveryCause>>,
    ) -> Option<(usize, usize, Option<Incomplete>)> {
        told_checked(watching, rows, cause, None)
    }

    /// `told`, from an owner that says what the viewer's own Local Network check found.
    #[cfg(target_os = "macos")]
    fn told_checked(
        watching: &mut Watching,
        rows: Vec<wire::DiscoveryRow>,
        cause: Option<Option<wire::DiscoveryCause>>,
        local_network: Option<wire::LocalNetworkAnswer>,
    ) -> Option<(usize, usize, Option<Incomplete>)> {
        let watch = watching.watch;
        let (partial, cause) = (cause.is_some(), cause.flatten());
        watching.peer.say(&Event::DiscoverySnapshot {
            watch,
            rows,
            partial,
            cause,
            local_network,
        });
        watching.worker.pump();
        let lists = watching
            .heard
            .try_iter()
            .filter_map(|message| match message {
                Msg::NearbyLan {
                    rows,
                    silent,
                    incomplete,
                    ..
                } => Some((rows.len(), silent.len(), incomplete)),
                _ => None,
            });
        lists.last()
    }

    /// An owner that cannot vouch for its list sends no rows. That is not a network with
    /// nothing on it, and the interface can only say so when it is told.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_interface_is_told_when_the_owners_list_is_incomplete_and_why_and_who_gave_no_answer() {
        let mut watching = Watching::start(true);
        let unexplained = Some(Incomplete::Unexplained);
        assert_eq!(
            told(&mut watching, Vec::new(), Some(None)),
            Some((0, 0, unexplained))
        );
        let denied = Some(Some(wire::DiscoveryCause::LocalNetworkDenied));
        assert_eq!(
            told(&mut watching, Vec::new(), denied),
            Some((0, 0, Some(Incomplete::LocalNetworkDenied)))
        );
        let row = |index: u8, trust| wire::DiscoveryRow {
            selection: SelectionId::from_bytes([index; 32]),
            name: "Synthetic host".into(),
            trust,
            saved: None,
        };
        let rows = vec![
            row(1, wire::DiscoveryTrust::Unverified),
            row(2, wire::DiscoveryTrust::Silent),
        ];
        assert_eq!(told(&mut watching, rows, None), Some((1, 1, None)));
        // The list became whole and empty: now nothing is there.
        assert_eq!(told(&mut watching, Vec::new(), None), Some((0, 0, None)));
    }

    /// A worker whose watch of this network has just begun its search.
    #[cfg(target_os = "macos")]
    fn searching() -> Watching {
        let mut watching = Watching::start(true);
        let begun = watching.worker.source.take().unwrap();
        watching.worker.install_source(begun);
        watching
    }

    /// What the worker keeps in `state` of the searches of the viewer macOS knows by `uuid`.
    #[cfg(target_os = "macos")]
    fn recorder(state: &std::path::Path, uuid: u8) -> Recorder {
        let viewer = crate::local_network::test_support::viewer(state, uuid);
        Recorder::at(Some(state.to_path_buf()), viewer)
    }

    /// What `state` keeps for `rdx doctor` of the viewer that `recorder` makes for UUID 1.
    #[cfg(target_os = "macos")]
    fn kept(state: &std::path::Path) -> Seen {
        let viewer = crate::local_network::test_support::viewer(state, 1);
        seen(state, viewer.as_ref())
    }

    /// One computer that answers the viewer's search.
    #[cfg(target_os = "macos")]
    fn one_host() -> Vec<wire::DiscoveryRow> {
        vec![wire::DiscoveryRow {
            selection: SelectionId::from_bytes([3; 32]),
            name: "Synthetic host".into(),
            trust: wire::DiscoveryTrust::Unverified,
            saved: None,
        }]
    }

    /// The owner answers the start of a watch before the viewer's search has found anything
    /// or was refused by macOS, with a whole list that has nothing on it. An earlier run of
    /// the interface saw the viewer refused, and kept that for `rdx doctor`.
    #[cfg(target_os = "macos")]
    #[test]
    fn nothing_found_by_a_search_that_just_began_is_not_said_and_takes_back_no_refusal() {
        let state = crate::state_file::test_support::TempDir::new();
        let is_kept = || matches!(kept(&state.0), Seen::Denied(_));
        recorder(&state.0, 1).note(Search::Refused);
        let mut watching = searching();
        watching.worker.local_network = recorder(&state.0, 1);
        assert!(matches!(watching.heard.try_recv(), Ok(Msg::LanSearching)));

        assert_eq!(told(&mut watching, Vec::new(), None), None);
        assert!(is_kept(), "the answer to the start took the refusal back");
        // A browser that calls its list incomplete for its first moments says no more.
        assert_eq!(told(&mut watching, Vec::new(), Some(None)), None);

        // A search that has had its time and found nothing says no more than that: macOS
        // gives a viewer it has not answered an empty list too, and a refusal that only an
        // earlier run saw proves nothing by being gone. So the interface says that nothing
        // was found and that macOS may not have let it search.
        watching.worker.search_settles = Some(Instant::now());
        let unproven = Some((0, 0, Some(Incomplete::NothingFoundYet)));
        assert_eq!(told(&mut watching, Vec::new(), None), unproven);
        assert!(!is_kept());
    }

    /// A computer on the list was found by a search that macOS let through, however short
    /// a time the search has had.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_computer_found_by_a_search_that_just_began_is_listed_and_takes_a_refusal_back() {
        let state = crate::state_file::test_support::TempDir::new();
        let mut watching = searching();
        watching.worker.local_network = recorder(&state.0, 1);
        watching.worker.local_network.note(Search::Refused);
        let silent = vec![wire::DiscoveryRow {
            selection: SelectionId::from_bytes([2; 32]),
            name: "Synthetic host".into(),
            trust: wire::DiscoveryTrust::Silent,
            saved: None,
        }];
        assert_eq!(told(&mut watching, silent, None), Some((0, 1, None)));
        assert!(matches!(kept(&state.0), Seen::Allowed(_)));
    }

    /// The first search of a viewer that lists a computer shows that macOS let it search, and
    /// from then on a search that finds nothing says what it always said, in this run and in
    /// the next. It shows that of the app that searched: after an update that makes macOS
    /// see another app, macOS asks again and reports no refusal while it does.
    #[cfg(target_os = "macos")]
    #[test]
    fn nothing_found_is_said_plainly_once_this_viewer_was_seen_to_find_a_computer() {
        let state = crate::state_file::test_support::TempDir::new();
        let mut watching = Watching::start(true);
        watching.worker.local_network = recorder(&state.0, 1);
        let unproven = Some((0, 0, Some(Incomplete::NothingFoundYet)));
        assert_eq!(told(&mut watching, Vec::new(), None), unproven);
        assert_eq!(told(&mut watching, one_host(), None), Some((1, 0, None)));
        assert_eq!(told(&mut watching, Vec::new(), None), Some((0, 0, None)));
        // A later run reads that from the file, with no search of its own yet.
        let mut later = Watching::start(true);
        later.worker.local_network = recorder(&state.0, 1);
        assert_eq!(told(&mut later, Vec::new(), None), Some((0, 0, None)));
        let mut updated = Watching::start(true);
        updated.worker.local_network = recorder(&state.0, 2);
        assert_eq!(told(&mut updated, Vec::new(), None), unproven);
    }

    /// macOS decides for each app, so what a watch's searches come to is kept for the viewer
    /// app that was launched for the watch. Kept for no app it would be read for none: every
    /// run would begin unproven, and `rdx doctor` could never say that macOS let the viewer
    /// search.
    #[cfg(target_os = "macos")]
    #[test]
    fn what_a_watch_finds_is_kept_for_the_viewer_app_that_was_launched_for_it() {
        use crate::local_network::test_support::{thin, viewer_app_of};
        let state = crate::state_file::test_support::TempDir::new();
        let [app, other] = [1, 2].map(|uuid| viewer_app_of(&state.0, uuid, &thin(uuid)));
        let mut watching = Watching::start(true);
        // As a worker begins: it keeps in the state directory, and has launched no viewer.
        watching.worker.local_network = Recorder::at(Some(state.0.clone()), None);
        let source = watching.worker.source.take().unwrap();
        let launched = app.clone();
        let started = Started {
            source,
            app: launched,
        };
        watching.worker.install_started(started);
        assert_eq!(told(&mut watching, one_host(), None), Some((1, 0, None)));
        let kept_for = |app: &PathBuf| seen(&state.0, Viewer::at(app).as_ref());
        assert!(matches!(kept_for(&app), Seen::Allowed(_)));
        assert_eq!(kept_for(&other), Seen::Neither);
    }

    /// A refusal seen after a computer was found puts the refusal's words back. When it ends
    /// while the interface runs, the person has allowed the viewer: the whole list that
    /// follows says plainly that nothing was found, and so does the next run, which reads
    /// that from the file. Neither asks for what was just done.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_refusal_puts_its_words_back_and_one_seen_to_end_leaves_nothing_found() {
        let state = crate::state_file::test_support::TempDir::new();
        let denied = Some(Some(wire::DiscoveryCause::LocalNetworkDenied));
        let refused = Some((0, 0, Some(Incomplete::LocalNetworkDenied)));
        let mut watching = Watching::start(true);
        watching.worker.local_network = recorder(&state.0, 1);
        assert_eq!(told(&mut watching, one_host(), None), Some((1, 0, None)));
        assert_eq!(told(&mut watching, Vec::new(), denied), refused);
        assert!(matches!(kept(&state.0), Seen::Denied(_)));
        assert_eq!(told(&mut watching, Vec::new(), None), Some((0, 0, None)));
        assert!(matches!(kept(&state.0), Seen::Allowed(_)));

        let mut later = Watching::start(true);
        later.worker.local_network = recorder(&state.0, 1);
        assert_eq!(told(&mut later, Vec::new(), None), Some((0, 0, None)));
    }

    /// The wait for a search to come to an end is over with the first thing its watch tells:
    /// a computer it found, or that macOS refuses it. What the owner says after that is told
    /// as it comes, however short a time the search has had: a computer that stopped hosting
    /// is gone at once, and a list that may be missing computers is not kept on screen.
    #[cfg(target_os = "macos")]
    #[test]
    fn what_a_search_says_after_the_first_thing_it_told_is_told_at_once() {
        let found = vec![wire::DiscoveryRow {
            selection: SelectionId::from_bytes([1; 32]),
            name: "Synthetic host".into(),
            trust: wire::DiscoveryTrust::Unverified,
            saved: None,
        }];
        let denied = Some(Some(wire::DiscoveryCause::LocalNetworkDenied));
        let refused = (0, 0, Some(Incomplete::LocalNetworkDenied));
        for (rows, cause, first) in [(found, None, (1, 0, None)), (Vec::new(), denied, refused)] {
            let state = crate::state_file::test_support::TempDir::new();
            let is_kept = || matches!(kept(&state.0), Seen::Denied(_));
            let mut watching = searching();
            watching.worker.local_network = recorder(&state.0, 1);
            let is_refusal = cause.is_some();
            assert_eq!(told(&mut watching, rows, cause), Some(first));
            // A refusal is kept for `rdx doctor` when it is told, and until a search is
            // let through: the whole list that follows is the owner's word that one was.
            assert_eq!(is_kept(), is_refusal);
            assert_eq!(told(&mut watching, Vec::new(), None), Some((0, 0, None)));
            assert!(!is_kept());
            let unexplained = Some((0, 0, Some(Incomplete::Unexplained)));
            assert_eq!(told(&mut watching, Vec::new(), Some(None)), unexplained);
        }
    }

    /// The viewer's own check says what macOS answered, so an empty list says that in place
    /// of what may be: plainly that nothing was found once macOS allows the viewer, from
    /// the first run on, that macOS has not been answered where it has not, and that macOS
    /// refuses it where the owner had no cause for an incomplete list. Each is kept for
    /// `rdx doctor`, and a list from an owner that says nothing of a check is told as before.
    #[cfg(target_os = "macos")]
    #[test]
    fn what_the_viewers_own_check_found_is_what_an_empty_list_says_of_macos() {
        use wire::LocalNetworkAnswer::{Allowed, Denied, Unanswered};
        let state = crate::state_file::test_support::TempDir::new();
        let mut watching = Watching::start(true);
        watching.worker.local_network = recorder(&state.0, 1);
        let unanswered = Some((0, 0, Some(Incomplete::LocalNetworkUnanswered)));
        let empty =
            |watching: &mut Watching, checked| told_checked(watching, Vec::new(), None, checked);
        assert_eq!(empty(&mut watching, Some(Unanswered)), unanswered);
        assert!(matches!(kept(&state.0), Seen::Unanswered(_)));
        // An owner that says nothing of a check leaves what this run knows.
        let unproven = Some((0, 0, Some(Incomplete::NothingFoundYet)));
        assert_eq!(empty(&mut watching, None), unproven);
        assert!(matches!(kept(&state.0), Seen::Unanswered(_)));
        assert_eq!(empty(&mut watching, Some(Allowed)), Some((0, 0, None)));
        assert!(matches!(kept(&state.0), Seen::Allowed(_)));
        let refused = Some((0, 0, Some(Incomplete::LocalNetworkDenied)));
        let partial = told_checked(&mut watching, Vec::new(), Some(None), Some(Denied));
        assert_eq!(partial, refused);
        assert!(matches!(kept(&state.0), Seen::Denied(_)));
        // A computer on the list is one macOS let the viewer find, whatever the check said.
        let listed = told_checked(&mut watching, one_host(), None, Some(Unanswered));
        assert_eq!(listed, Some((1, 0, None)));
        assert!(matches!(kept(&state.0), Seen::Allowed(_)));
    }

    /// A whole and empty list that says macOS may not have let the viewer search is the
    /// owner's word that nothing is there: `r` does not give its watch up for a new search.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_list_that_may_not_be_allowed_is_not_searched_again_by_a_refresh() {
        let mut watching = Watching::start(true);
        let unproven = Some((0, 0, Some(Incomplete::NothingFoundYet)));
        assert_eq!(told(&mut watching, Vec::new(), None), unproven);
        watching.worker.handle(SessionCommand::RestartDiscovery);
        assert!(watching.worker.source.is_some());
        assert_eq!(watching.worker.held_start, None);
        assert!(watching.heard.try_recv().is_err());
    }

    /// A worker whose list was incomplete and whose interface then asked for a new search,
    /// with a viewer that takes explained lists or one from before them (`is_older`).
    #[cfg(target_os = "macos")]
    fn searching_again(is_older: bool) -> Watching {
        let mut watching = Watching::start(true);
        watching.worker.declined.is_list = is_older;
        let incomplete = Some((0, 0, Some(Incomplete::Unexplained)));
        assert_eq!(told(&mut watching, Vec::new(), Some(None)), incomplete);
        watching.worker.handle(SessionCommand::RestartDiscovery);
        watching
    }

    /// `r` on an incomplete list gives its watch up for a new one. The owner of a viewer
    /// from before explained lists stays up for five seconds after its last watch, and a
    /// watch that begins on it in that time is incomplete for as long as it lasts.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_search_is_started_over_on_an_older_viewer_only_once_that_viewer_has_ended() {
        let lingers = Duration::from_secs(5);
        for is_older in [false, true] {
            let asked = Instant::now();
            let mut watching = searching_again(is_older);
            // The watch is given up at once, and the interface told that a search began.
            assert!(watching.worker.source.is_none());
            assert!(matches!(watching.heard.try_recv(), Ok(Msg::LanSearching)));
            let begins = watching.worker.held_start.expect("no search is to begin");
            assert_eq!(begins > asked + lingers, is_older);
            assert_eq!(begins > Instant::now(), is_older);
            // Asked again meanwhile, the search begins no sooner and nothing is started.
            watching.worker.handle(SessionCommand::RestartDiscovery);
            assert_eq!(watching.worker.held_start, Some(begins));
            assert!(watching.heard.try_recv().is_err());
        }
    }

    /// A command that needs the pairing store has the worker close its connections first.
    /// A search that began in the middle of it would launch the viewer, which opens the store.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_search_that_waits_to_begin_is_called_off_for_a_command_that_needs_the_store() {
        let mut watching = searching_again(true);
        assert!(matches!(watching.heard.try_recv(), Ok(Msg::LanSearching)));
        watching.worker.handle(SessionCommand::ReleaseDiscovery);
        assert_eq!(watching.worker.held_start, None);
        // The interface starts a discovery that stopped again itself, once the command is done.
        let is_paused = |reason: &String| reason.ends_with(LAN_PAUSED);
        let heard = watching.heard.try_recv();
        assert!(matches!(&heard, Ok(Msg::LanUnavailable(reason)) if is_paused(reason)));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn opening_the_used_row_before_the_owner_lists_it_again_keeps_it_listed() {
        let row = SelectionId::from_bytes([7; 32]);
        let mut browse = Watching::start(true);
        assert_eq!(browse.report(&[row]), Some(vec![row]));
        assert_eq!(browse.use_row(row), None);

        let join = SessionCommand::Join(JoinTarget::Observed(row));
        browse.worker.handle(join);
        // The owner does not offer the row yet, so it refuses the open without binding it.
        let code = wire::ErrorCode::Unavailable;
        browse.peer.say(&Event::Error { code });
        browse.worker.pump();
        assert!(browse.worker.viewer.is_none(), "the refused open was kept");
        assert_eq!(browse.report(&[]), None);
        assert_eq!(browse.report(&[row]), Some(vec![row]));
    }

    /// Gives `worker` a Direct join that the returned peer answers, as `JoinDirect` leaves it
    /// once the open is sent.
    #[cfg(target_os = "macos")]
    fn hand_off(worker: &mut Owner) -> Peer {
        let (peer, connection) = Peer::connect();
        let route = SocketAddr::new(Ipv4Addr::new(10, 0, 0, 7).into(), 49379);
        let target = DirectTarget::LanAddress { route, saved: None };
        let opened = DirectViewer::open(connection, target, false, None, None, &mut || Ok(()));
        worker.handoff = Some(opened.unwrap());
        peer
    }

    #[cfg(target_os = "macos")]
    fn session_events(heard: &mpsc::Receiver<Msg>) -> Vec<SessionEvent> {
        let events = heard.try_iter().filter_map(|message| match message {
            Msg::Session(event) => Some(event),
            _ => None,
        });
        events.collect()
    }

    #[cfg(target_os = "macos")]
    fn transfer(peer: &Peer, attempt: rdx_control::client_owner::AttemptKey) -> Event {
        use rdx_control::client_owner::{ResultToken, TransferId, TransferKey};
        Event::ReadyToTransfer {
            key: TransferKey {
                owner: peer.control.incarnation(),
                attempt,
                transfer: TransferId::from_bytes([3; 32]),
            },
            token: ResultToken::parse(&[4; 32]).unwrap(),
            release_in_ms: 15_000,
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_network_list_keeps_updating_while_a_window_of_its_own_opens_and_after_it_left() {
        let row = SelectionId::from_bytes([7; 32]);
        let mut watching = Watching::start(true);
        let mut peer = hand_off(&mut watching.worker);
        assert_eq!(watching.report(&[row]), Some(vec![row]));
        let attempt = peer.bind();
        watching.worker.pump();
        let ready = transfer(&peer, attempt);
        let Event::ReadyToTransfer { key, .. } = &ready else {
            unreachable!()
        };
        let transferred = Event::Transferred { key: *key };
        peer.say(&ready);
        peer.say(&transferred);
        watching.worker.pump();
        // The release is said before it is made: the worker cannot report from inside it.
        let reported = [
            SessionEvent::Step(Step::Accepted),
            SessionEvent::Step(Step::HandingOff),
            SessionEvent::HandedOff,
        ];
        assert_eq!(session_events(&watching.heard), reported);
        assert!(!watching.worker.is_session_open());
        assert_eq!(watching.report(&[]), Some(Vec::new()));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_reopen_waits_for_the_host_with_discovery_renewed_and_a_cancel_ends_the_wait() {
        let row = SelectionId::from_bytes([7; 32]);
        let reopen = || SessionCommand::JoinDirect {
            target: JoinTarget::Observed(row),
            is_reopen: true,
        };
        let mut watching = Watching::start(true);
        let patience = Some(Duration::from_secs(2));
        watching.peer.server.set_read_timeout(patience).unwrap();
        watching.worker.handle(reopen());
        // The wait lasts as long as a watch may go unasked, so the owner hears from it.
        assert!(matches!(
            wire::read_terminal_command(&mut watching.peer.server).unwrap(),
            Command::DiscoverPoll { watch } if watch == watching.watch
        ));
        // A nearby row is never opened this way, whoever asks.
        let refused = SessionEvent::Failed(NEARBY_NOT_DIRECT.into());
        let waiting = SessionEvent::Step(Step::WaitingForHost);
        let heard = session_events(&watching.heard);
        assert_eq!(heard, [SessionEvent::Preparing, waiting.clone(), refused]);

        let cancel = Arc::clone(&watching.worker.cancel);
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            cancel.store(true, Ordering::SeqCst);
        });
        let began = Instant::now();
        watching.worker.handle(reopen());
        canceller.join().unwrap();
        assert!(began.elapsed() < policy::RETRY_DELAY);
        let cancelled = SessionEvent::Failed(target::CANCELLED.into());
        let heard = session_events(&watching.heard);
        assert_eq!(heard, [SessionEvent::Preparing, waiting, cancelled]);
    }

    /// What the interface hears of a managed attempt whose owner accepts it and then says
    /// `said`, in order.
    #[cfg(target_os = "macos")]
    fn heard_of_attempt(
        said: impl FnOnce(rdx_control::client_owner::AttemptKey) -> Vec<Event>,
    ) -> Vec<SessionEvent> {
        let (mut peer, connection) = Peer::connect();
        let viewer =
            ManagedViewer::open_for_test(connection, synthetic_target(), &mut || Ok(())).unwrap();
        let (messages, heard) = mpsc::channel();
        let mut worker = worker(messages);
        worker.viewer = Some(viewer);
        let attempt = peer.bind();
        for event in said(attempt) {
            peer.say(&event);
        }
        worker.pump();
        session_events(&heard)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_owners_acceptance_its_phases_and_its_reason_reach_the_interface_in_order() {
        let code = ErrorCode::Unavailable;
        let outcome = ViewerOutcome::ConnectionLost;
        let heard = heard_of_attempt(|attempt| {
            let progress = |phase| Event::Progress { attempt, phase };
            vec![
                progress(AttemptPhase::Starting),
                // A phase `rdx join` has no words for is not a step.
                progress(AttemptPhase::WaitingForCode),
                progress(AttemptPhase::Connecting),
                Event::Error { code },
                Event::Ended { attempt, outcome },
            ]
        });
        let reported = [
            SessionEvent::Step(Step::Accepted),
            SessionEvent::Step(Step::Owner(AttemptPhase::Starting)),
            SessionEvent::Step(Step::Owner(AttemptPhase::Connecting)),
            SessionEvent::Reason(owner_error(code).to_string()),
            SessionEvent::Ended(outcome),
        ];
        assert_eq!(heard, reported);
    }

    /// The owner has no code for a host that does not allow this device. A viewer from before
    /// the access rule reports a refused attempt as a failed connection, which it would ask
    /// for again, and this build's as a failed authentication, which ends it. Either reaches
    /// the interface as a reason that may be a refusal, with the end the owner gave it.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_reason_a_refusal_hides_behind_is_passed_on_as_one_with_the_end_the_owner_gave() {
        for (code, outcome) in [
            (ErrorCode::ConnectionFailed, ViewerOutcome::ConnectionLost),
            (ErrorCode::AuthenticationFailed, ViewerOutcome::Fatal),
        ] {
            let heard = heard_of_attempt(|attempt| {
                vec![Event::Error { code }, Event::Ended { attempt, outcome }]
            });
            let reported = [
                SessionEvent::Step(Step::Accepted),
                SessionEvent::ReasonOrRefusal(owner_error(code).to_string()),
                SessionEvent::Ended(outcome),
            ];
            assert_eq!(heard, reported, "{code:?}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_steps_inside_a_phase_reach_the_interface_in_order_and_an_unnamed_one_does_not() {
        use std::io::Write;
        let inside = |step| SessionEvent::Step(Step::Inside(step));
        let (mut peer, connection) = Peer::connect();
        let viewer =
            ManagedViewer::open_for_test(connection, synthetic_target(), &mut || Ok(())).unwrap();
        let (messages, heard) = mpsc::channel();
        let mut worker = worker(messages);
        worker.viewer = Some(viewer);
        let attempt = peer.bind();
        let step = |step| Event::Step { attempt, step };
        let phase = AttemptPhase::Connecting;
        peer.say(&Event::Progress { attempt, phase });
        peer.say(&step(AttemptStep::CheckingStatus));
        // A newer viewer names a step this interface has no words for.
        let later = crate::installed_viewer::later_step_frame(attempt);
        peer.server.write_all(&later).unwrap();
        peer.say(&step(AttemptStep::RequestingDesktop));
        // What is passed over in silence ends a poll, and the worker reads on at its next.
        for _ in 0..2 {
            worker.pump();
        }
        let reported = [
            SessionEvent::Step(Step::Accepted),
            SessionEvent::Step(Step::Owner(phase)),
            inside(AttemptStep::CheckingStatus),
            inside(AttemptStep::RequestingDesktop),
        ];
        assert_eq!(session_events(&heard), reported);

        // A window of its own passes them on the same way.
        let (messages, heard) = mpsc::channel();
        let mut worker = self::worker(messages);
        let mut peer = hand_off(&mut worker);
        let attempt = peer.bind();
        let step = AttemptStep::OfferSent;
        peer.say(&Event::Step { attempt, step });
        worker.pump();
        let reported = [SessionEvent::Step(Step::Accepted), inside(step)];
        assert_eq!(session_events(&heard), reported);
    }

    /// What the owner does with the first command it hears on a second connection.
    #[cfg(target_os = "macos")]
    enum Reply {
        Nothing,
        Says(Event),
        /// Ends the connection without an answer, as an owner that is closing does.
        Closes,
    }

    /// What the worker sends first on a second connection to the owner its list's watch runs
    /// on, as JSON, when it is asked to `command`, and what the interface hears of it.
    /// `has_steps` is whether that watch took the request for steps.
    #[cfg(target_os = "macos")]
    fn beside_the_list(
        has_steps: bool,
        command: SessionCommand,
        reply: Reply,
    ) -> (String, Vec<Msg>) {
        let socket = crate::owner_client::OwnerSocket::bind();
        let (peer, connection) = Peer::connect_at(socket.path.clone());
        let owner = peer.control.incarnation();
        let watch = rdx_control::client_owner::WatchId::new().unwrap();
        let (messages, heard) = mpsc::channel();
        let mut worker = worker(messages);
        let list = InstalledDiscovery::for_test(connection, watch, true, has_steps);
        worker.source = Some(list);
        let owner_side = thread::spawn(move || {
            let (mut stream, json) = socket.hear(owner);
            if let Reply::Says(answer) = &reply {
                wire::write_terminal_event(&mut stream, answer).unwrap();
            }
            let kept = (!matches!(reply, Reply::Closes)).then_some(stream);
            (kept, json)
        });
        worker.handle(command);
        let (_stream, json) = owner_side.join().unwrap();
        (json, heard.try_iter().collect())
    }

    /// The owner's answer to a discovery start: a watch with nothing on it yet.
    #[cfg(target_os = "macos")]
    fn empty_snapshot() -> Event {
        Event::DiscoverySnapshot {
            watch: rdx_control::client_owner::WatchId::new().unwrap(),
            rows: Vec::new(),
            partial: false,
            cause: None,
            local_network: None,
        }
    }

    /// An installed viewer from before steps ends the connection that asks for them, and
    /// with it the join or the watch that asked. On a second connection the worker therefore
    /// asks only an owner that took the request on the list's watch.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_second_connection_asks_for_steps_only_of_an_owner_whose_watch_took_the_request() {
        let open = || SessionCommand::JoinDirect {
            target: tailscale_target(),
            is_reopen: false,
        };
        let (asked, _) = beside_the_list(true, open(), Reply::Nothing);
        assert!(asked.starts_with(r#"{"kind":"open","#), "{asked}");
        assert!(asked.ends_with(r#","detail":"steps"}"#), "{asked}");
        let (plain, _) = beside_the_list(false, open(), Reply::Nothing);
        assert!(plain.starts_with(r#"{"kind":"open","#), "{plain}");
        assert!(!plain.contains("detail"), "{plain}");

        // The joins listening opens run on its own watch, which asks for their steps.
        let listen = || SessionCommand::Listen { run: LISTEN_RUN };
        let snapshot = || Reply::Says(empty_snapshot());
        let (asked, _) = beside_the_list(true, listen(), snapshot());
        assert_eq!(asked, r#"{"kind":"discover_start","detail":"steps"}"#);
        let (plain, _) = beside_the_list(false, listen(), snapshot());
        assert_eq!(plain, r#"{"kind":"discover_start"}"#);
    }

    /// Auto-join's watch asks for steps only of an owner that took the request before, so a
    /// connection that ends under its start is no refusal: nothing less is asked for next,
    /// and the person is told what happened, as with a viewer that knows no steps.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_listening_watch_whose_connection_ends_says_so_whether_or_not_it_asked_for_steps() {
        for has_steps in [true, false] {
            let listen = SessionCommand::Listen { run: LISTEN_RUN };
            let (_, heard) = beside_the_list(has_steps, listen, Reply::Closes);
            let started = heard.into_iter().find_map(|message| match message {
                Msg::ListenWatch { result, .. } => Some(result),
                _ => None,
            });
            let closed = Err("Viewer owner connection closed.".to_owned());
            assert_eq!(started, Some(closed), "asked for steps: {has_steps}");
        }
    }

    /// An installed viewer from before lists were checked ends the connection that asks for
    /// one, and the start can still fail after that: here the owner answers the start that
    /// follows with an error. The interface repeats a failed start, so the refusal has to
    /// hold from the moment it happened, or every repeat would pay for one more refused
    /// connection.
    #[cfg(target_os = "macos")]
    #[test]
    fn what_a_viewer_refused_of_a_start_is_remembered_when_the_start_then_fails() {
        let checked =
            r#"{"kind":"discover_start","mode":"browse","detail":"steps","list":"checked"}"#;
        let explained =
            r#"{"kind":"discover_start","mode":"browse","detail":"steps","list":"explained"}"#;
        let socket = crate::owner_client::OwnerSocket::bind();
        let owner = rdx_control::client_owner::Owner::new().unwrap();
        let (owner, path) = (owner.incarnation(), socket.path.clone());
        let busy = Event::Error {
            code: ErrorCode::Busy,
        };
        let owner_side = thread::spawn(move || {
            [None, Some(busy), Some(empty_snapshot())].map(|answer| {
                let (mut stream, json) = socket.hear(owner);
                if let Some(answer) = answer {
                    wire::write_terminal_event(&mut stream, &answer).unwrap();
                }
                json
            })
        });
        let (messages, _heard) = mpsc::channel();
        let mut worker = worker(messages);
        let launched = || Connection::connect_for_test(&path, owner, &mut || Ok(())).unwrap();
        assert!(worker.start_list_watch(launched()).is_err());
        let source = worker.start_list_watch(launched()).unwrap();
        let started = owner_side.join().unwrap();
        assert_eq!(started, [checked, explained, explained]);
        assert!(source.is_browse() && source.has_steps());
    }

    /// The owner answers every stop of an attempt with `Cancelled`, also a stop nobody here
    /// asked for: one at a limit of its own, or because the host no longer admits the
    /// session, which it reports as a lost connection.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_owners_word_for_a_stop_is_not_passed_on_as_the_reason_for_an_end() {
        let outcome = ViewerOutcome::ConnectionLost;
        let heard = heard_of_attempt(|attempt| {
            let code = ErrorCode::Cancelled;
            vec![Event::Error { code }, Event::Ended { attempt, outcome }]
        });
        let reported = [
            SessionEvent::Step(Step::Accepted),
            SessionEvent::Ended(outcome),
        ];
        assert_eq!(heard, reported);
    }

    /// A window of its own is told the owner's reason with its end and never before. The
    /// owner refuses a renewal that arrives past the attempt's deadline, which is no reason for
    /// an end, and only then reports the stop.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_window_of_its_own_hears_no_reason_before_its_end_and_none_from_a_refused_renewal() {
        let (messages, heard) = mpsc::channel();
        let mut worker = worker(messages);
        let mut peer = hand_off(&mut worker);
        let attempt = peer.bind();
        let phase = AttemptPhase::Stopping;
        let outcome = ViewerOutcome::IntentionalDisconnect;
        for event in [
            Event::Error {
                code: ErrorCode::InvalidRequest,
            },
            Event::Progress { attempt, phase },
            Event::Error {
                code: ErrorCode::Cancelled,
            },
            Event::Ended { attempt, outcome },
        ] {
            peer.say(&event);
        }
        // An error is passed over in silence, and the worker reads on at its next poll.
        for _ in 0..3 {
            worker.pump();
        }
        let reported = [
            SessionEvent::Step(Step::Accepted),
            SessionEvent::Step(Step::Owner(phase)),
            SessionEvent::Failed(owner_error(ErrorCode::Cancelled).to_string()),
        ];
        assert_eq!(session_events(&heard), reported);
    }

    /// An address on this computer that nothing listens at.
    #[cfg(target_os = "macos")]
    fn silent_route() -> SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    }

    /// With the viewer running, as the fixture has it. The steps that check, install and start
    /// the viewer are not driven here: they launch the installed viewer.
    #[cfg(target_os = "macos")]
    #[test]
    fn sending_checking_a_typed_address_and_reading_pairings_are_said_before_they_are_done() {
        let row = SelectionId::from_bytes([7; 32]);
        let mut watching = Watching::start(true);
        watching
            .worker
            .handle(SessionCommand::Join(JoinTarget::Observed(row)));
        let sent = [
            SessionEvent::Preparing,
            SessionEvent::Step(Step::Sending),
            SessionEvent::Connecting,
        ];
        assert_eq!(session_events(&watching.heard), sent);

        // A typed address is asked which host runs there before anything is sent for it.
        let mut watching = Watching::start(true);
        let typed = JoinTarget::TypedLan(silent_route());
        watching.worker.handle(SessionCommand::Join(typed.clone()));
        let asked = [
            SessionEvent::Preparing,
            SessionEvent::Step(Step::CheckingAddress),
            SessionEvent::Failed(target::LAN_SILENT.into()),
        ];
        assert_eq!(session_events(&watching.heard), asked);

        // In a window of its own the viewer is asked for the saved pairing there first. The
        // synthetic owner cannot be reached again, which ends the join after both steps.
        let mut watching = Watching::start(true);
        let is_reopen = false;
        let target = typed;
        let open = SessionCommand::JoinDirect { target, is_reopen };
        watching.worker.handle(open);
        let heard = session_events(&watching.heard);
        let steps = [
            SessionEvent::Preparing,
            SessionEvent::Step(Step::ReadingPairings),
            SessionEvent::Step(Step::Sending),
        ];
        assert_eq!(heard[..3], steps);
        assert!(matches!(heard[3..], [SessionEvent::Failed(_)]), "{heard:?}");
    }

    /// An address of this computer's own, typed for a join in the interface or for a window
    /// of its own, is no target for either. While it is not this computer's, the same
    /// address is asked which host runs there, and is what a window is sent for.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_typed_address_of_this_computers_own_is_a_target_for_neither_kind_of_join() {
        let (messages, _heard) = mpsc::channel();
        let mut worker = worker(messages);
        let route = silent_route();
        let typed = || JoinTarget::TypedLan(route);
        let refused = Err(this_computer::REFUSAL.to_owned());
        let own = [route.ip()];
        let unread = || std::future::ready(None);
        assert_eq!(worker.resolve(typed(), &own, unread()).map(drop), refused);
        let sent = worker.direct_target(typed(), &own, unread());
        assert_eq!(sent.map(drop), refused);

        let asked = worker.resolve(typed(), &[], unread()).map(drop);
        assert_eq!(asked, Err(target::LAN_SILENT.to_owned()));
        let sent = worker.direct_target(typed(), &[], unread());
        assert!(matches!(
            sent,
            Ok(DirectTarget::LanAddress { saved: None, .. })
        ));
    }

    /// A saved host opened by its id in a window of its own is sent with the pairing the id
    /// names, even where the owner's check finds another saved pairing answering at the
    /// address that id last had: that address is only a hint, and goes stale.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_saved_host_opened_by_its_id_keeps_its_pairing_when_another_answers_at_its_address() {
        let route = SocketAddr::new(Ipv4Addr::new(10, 0, 0, 7).into(), 49379);
        let socket = crate::owner_client::OwnerSocket::bind();
        let (peer, connection) = Peer::connect_at(socket.path.clone());
        let owner = peer.control.incarnation();
        let watch = rdx_control::client_owner::WatchId::new().unwrap();
        let (messages, _heard) = mpsc::channel();
        let mut worker = worker(messages);
        worker.source = Some(InstalledDiscovery::for_test(connection, watch, true, true));
        let another = wire::SavedDevice {
            handle: [9; 16],
            route: route.to_string(),
            state: wire::SavedDeviceState::Authenticated {
                instance: "b".repeat(64).parse().unwrap(),
                snapshot: Box::default(),
            },
        };
        // The owner lists the other pairing to whoever asks, and hears the open.
        let owner_side = thread::spawn(move || loop {
            let mut stream = socket.greet(owner);
            match wire::read_terminal_command(&mut stream).unwrap() {
                Command::List { .. } => {
                    let devices = vec![another.clone()];
                    let listed = Event::Devices {
                        devices,
                        next: None,
                        partial: false,
                    };
                    wire::write_terminal_event(&mut stream, &listed).unwrap();
                }
                Command::Open { target, .. } => return (stream, target),
                _ => panic!("the worker sent something other than a list or an open"),
            }
        });
        let target = JoinTarget::SavedHost {
            route,
            handle: [8; 16],
            id: "synthetic-saved-host".into(),
        };
        worker.handle(SessionCommand::JoinDirect {
            target,
            is_reopen: false,
        });
        let (_stream, sent) = owner_side.join().unwrap();
        let wire::Target::Lan { saved, .. } = sent else {
            panic!("the open was not for a LAN host: {sent:?}");
        };
        assert_eq!(saved, Some([8; 16]));
    }

    /// The same for an address of this computer's own Tailscale node, which the local
    /// Tailscale names: typed, it is looked up for neither kind of join. The address of
    /// another node is what a window is sent for.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_typed_address_of_this_computers_own_tailscale_node_is_looked_up_for_no_join() {
        let (messages, _heard) = mpsc::channel();
        let mut worker = worker(messages);
        let node = |last: u8| IpAddr::from(Ipv4Addr::new(100, 64, 0, last));
        let typed = |last: u8| JoinTarget::Typed(node(last).to_string());
        let this = || {
            let (name, addresses) = ("synthetic-host".into(), vec![node(1)]);
            std::future::ready(Some(SelfDevice { name, addresses }))
        };
        let refused = Err(this_computer::REFUSAL.to_owned());
        assert_eq!(worker.resolve(typed(1), &[], this()).map(drop), refused);
        let sent = worker.direct_target(typed(1), &[], this());
        assert_eq!(sent.map(drop), refused);

        let other = worker.direct_target(typed(2), &[], this());
        assert!(matches!(other, Ok(DirectTarget::Named(_))));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_unconfirmed_hand_off_refuses_every_later_join_and_leaves_discovery_running() {
        let mut watching = Watching::start(true);
        let mut peer = hand_off(&mut watching.worker);
        let attempt = peer.bind();
        watching.worker.pump();
        peer.say(&transfer(&peer, attempt));
        // The owner goes away before it acknowledges the release, and cannot be asked again.
        peer.hang_up();
        watching.worker.pump();
        let events = session_events(&watching.heard);
        assert!(
            matches!(events.last(), Some(SessionEvent::HandOffUnconfirmed(_))),
            "{events:?}"
        );
        let row = SelectionId::from_bytes([7; 32]);
        let target = JoinTarget::Observed(row);
        let is_reopen = false;
        for join in [
            SessionCommand::Join(target.clone()),
            SessionCommand::JoinDirect { target, is_reopen },
        ] {
            watching.worker.handle(join);
            let refused = vec![SessionEvent::Failed(cleanup_blocked())];
            assert_eq!(session_events(&watching.heard), refused);
        }
        assert_eq!(watching.report(&[row]), Some(vec![row]));
    }

    /// What the interface hears when the owner turns a window of its own away with `code`.
    #[cfg(target_os = "macos")]
    fn refused_window_report(code: wire::ErrorCode) -> SessionEvent {
        let (messages, heard) = mpsc::channel();
        let mut worker = worker(messages);
        let mut peer = hand_off(&mut worker);
        peer.say(&Event::Error { code });
        worker.pump();
        assert!(!worker.is_session_open());
        let mut events = session_events(&heard);
        assert_eq!(events.len(), 1, "{events:?}");
        events.remove(0)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_occupied_host_is_reported_apart_from_other_failures_so_a_reopen_can_ask_again() {
        let event = refused_window_report(wire::ErrorCode::Busy);
        assert!(
            matches!(&event, SessionEvent::Busy(text) if text.contains("in use")),
            "{event:?}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_window_that_ends_for_a_reason_a_refusal_hides_behind_is_reported_apart() {
        use wire::ErrorCode::{AuthenticationFailed, ConnectionFailed, Internal};
        // What a viewer from before the access rule says of a refused window, and this one.
        for code in [ConnectionFailed, AuthenticationFailed] {
            let words = owner_error(code).to_string();
            let reported = SessionEvent::FailedOrRefused(words);
            assert_eq!(refused_window_report(code), reported, "{code:?}");
        }
        let plain = SessionEvent::Failed(owner_error(Internal).to_string());
        assert_eq!(refused_window_report(Internal), plain);
    }

    /// A worker with the network list's browse watch and a listening watch of its own, each
    /// answered by a peer.
    #[cfg(target_os = "macos")]
    struct Listening {
        watching: Watching,
        peer: Peer,
        watch: rdx_control::client_owner::WatchId,
    }

    #[cfg(target_os = "macos")]
    const LISTEN_RUN: u64 = 4;

    #[cfg(target_os = "macos")]
    impl Listening {
        fn start() -> Self {
            let mut watching = Watching::start(true);
            let (peer, connection) = Peer::connect();
            let patience = Some(Duration::from_secs(5));
            for server in [&peer.server, &watching.peer.server] {
                server.set_read_timeout(patience).unwrap();
            }
            let watch = rdx_control::client_owner::WatchId::new().unwrap();
            let own = InstalledDiscovery::for_test(connection, watch, false, false);
            watching.worker.listen = Some(listen::ListenWatch::for_test(LISTEN_RUN, Some(own)));
            Self {
                watching,
                peer,
                watch,
            }
        }

        /// The listening watch reports `listed`; returns what the interface then hears of it.
        fn report(&mut self, listed: &[SelectionId]) -> Option<Vec<SelectionId>> {
            let row = |selection: &SelectionId| wire::DiscoveryRow {
                selection: *selection,
                name: "Synthetic host".into(),
                trust: wire::DiscoveryTrust::Saved,
                saved: None,
            };
            self.peer.say(&Event::DiscoverySnapshot {
                watch: self.watch,
                rows: listed.iter().map(row).collect(),
                partial: false,
                cause: None,
                local_network: None,
            });
            self.watching.worker.pump();
            let reports = self.watching.heard.try_iter().filter_map(|message| {
                let Msg::ListenLan { run, rows, .. } = message else {
                    return None;
                };
                assert_eq!(run, LISTEN_RUN);
                Some(rows)
            });
            let rows = reports.last()?;
            Some(rows.iter().map(|row| row.selection).collect())
        }

        /// Reads away what the worker has sent on the listening connection so far, so the
        /// next command read from it was sent after this.
        fn skip_queued(&mut self) {
            self.peer.server.set_nonblocking(true).unwrap();
            while wire::read_terminal_command(&mut self.peer.server).is_ok() {}
            self.peer.server.set_nonblocking(false).unwrap();
        }

        /// Ends the open session by a disconnect that the peer `on_listen` names confirms.
        fn end_session(&mut self, on_listen: bool, attempt: rdx_control::client_owner::AttemptKey) {
            self.watching.worker.handle(SessionCommand::Disconnect);
            let outcome = ViewerOutcome::IntentionalDisconnect;
            let ended = Event::Ended { attempt, outcome };
            let peer = if on_listen {
                &mut self.peer
            } else {
                &mut self.watching.peer
            };
            peer.say(&ended);
            self.watching.worker.pump();
            assert!(self.watching.worker.viewer.is_none(), "not released");
        }
    }

    #[cfg(target_os = "macos")]
    fn tailscale_target() -> JoinTarget {
        JoinTarget::Tailscale {
            address: SocketAddr::new(Ipv4Addr::new(100, 64, 0, 1).into(), 49379),
            host: HostIdentity {
                node: "synthetic-node".into(),
                instance: "a".repeat(64).parse().unwrap(),
            },
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_host_listening_found_is_opened_on_its_own_watch_while_the_network_list_stays_alive() {
        let mut listening = Listening::start();
        let found = SelectionId::from_bytes([9; 32]);
        let join = SessionCommand::Join(JoinTarget::Listened(found));
        listening.watching.worker.handle(join);
        // Only the watch that offered the row can open it.
        let opened = listening.peer.next_open();
        assert!(matches!(
            &opened,
            Command::OpenObserved { watch, selection, .. }
                if *watch == listening.watch && *selection == found
        ));
        let attempt = listening.peer.accept(&opened);

        // The viewer renews only the watch it runs on, so the other is still polled: the
        // network list goes on updating, and its lease is renewed within the owner's limit.
        let listed = SelectionId::from_bytes([7; 32]);
        assert_eq!(listening.watching.report(&[listed]), Some(vec![listed]));
        thread::sleep(Duration::from_millis(1100));
        listening.watching.worker.pump();
        let list_watch = listening.watching.watch;
        assert!(matches!(
            wire::read_terminal_command(&mut listening.watching.peer.server).unwrap(),
            Command::DiscoverPoll { watch } if watch == list_watch
        ));

        // The connection goes back to the watch it came from, which reports again.
        listening.end_session(true, attempt);
        assert!(listening.watching.worker.hold.is_none());
        let next = SelectionId::from_bytes([8; 32]);
        assert_eq!(listening.report(&[next]), Some(vec![next]));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn while_listening_a_join_runs_on_the_listening_watch_unless_it_opens_a_listed_row() {
        // The owner keeps a joined host out of the watch its session ran on, which is what
        // stops listening from joining it again when the person disconnects.
        let mut listening = Listening::start();
        listening
            .watching
            .worker
            .handle(SessionCommand::Join(tailscale_target()));
        let opened = listening.peer.next_open();
        assert!(matches!(opened, Command::Open { .. }));
        let attempt = listening.peer.accept(&opened);
        listening.watching.worker.pump();
        listening.end_session(true, attempt);

        // A row of the network list can only be opened by the watch that listed it.
        let row = SelectionId::from_bytes([7; 32]);
        listening.watching.report(&[row]);
        let join = SessionCommand::Join(JoinTarget::Observed(row));
        listening.watching.worker.handle(join);
        let opened = listening.watching.peer.next_open();
        let list_watch = listening.watching.watch;
        assert!(matches!(
            &opened,
            Command::OpenObserved { watch, .. } if *watch == list_watch
        ));
        let attempt = listening.watching.peer.accept(&opened);
        // Meanwhile the listening watch is the one that is polled, and its lease is renewed
        // within the owner's limit: lapsed, listening would start over and miss hosts.
        let found = SelectionId::from_bytes([9; 32]);
        assert_eq!(listening.report(&[found]), Some(vec![found]));
        listening.skip_queued();
        thread::sleep(Duration::from_millis(1100));
        listening.watching.worker.pump();
        let listen_watch = listening.watch;
        assert!(matches!(
            wire::read_terminal_command(&mut listening.peer.server).unwrap(),
            Command::DiscoverPoll { watch } if watch == listen_watch
        ));
        listening.end_session(false, attempt);
        assert!(listening.watching.worker.hold.is_some());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_step_that_blocks_keeps_the_listening_watch_renewed_beside_the_network_list() {
        let mut listening = Listening::start();
        listening.skip_queued();
        // The wait before a reopen lasts as long as a watch may go unasked.
        let reopen = SessionCommand::JoinDirect {
            target: JoinTarget::Observed(SelectionId::from_bytes([7; 32])),
            is_reopen: true,
        };
        listening.watching.worker.handle(reopen);
        let (list_watch, listen_watch) = (listening.watching.watch, listening.watch);
        assert!(matches!(
            wire::read_terminal_command(&mut listening.watching.peer.server).unwrap(),
            Command::DiscoverPoll { watch } if watch == list_watch
        ));
        assert!(matches!(
            wire::read_terminal_command(&mut listening.peer.server).unwrap(),
            Command::DiscoverPoll { watch } if watch == listen_watch
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn listening_turned_off_during_its_session_keeps_the_connection_until_the_viewer_stopped() {
        let mut listening = Listening::start();
        let found = SelectionId::from_bytes([9; 32]);
        let join = SessionCommand::Join(JoinTarget::Listened(found));
        listening.watching.worker.handle(join);
        let attempt = listening.peer.bind();
        listening.watching.worker.pump();
        listening
            .watching
            .worker
            .handle(SessionCommand::StopListening);
        // Dropping the connection now would leave the viewer's cleanup unconfirmed.
        assert!(listening.watching.worker.listen.is_some());
        listening.end_session(true, attempt);
        let worker = &listening.watching.worker;
        assert!(worker.listen.is_none() && !worker.is_blocked);
        let events = session_events(&listening.watching.heard);
        let stopped = SessionEvent::Stopped(ViewerOutcome::IntentionalDisconnect);
        assert_eq!(events.last(), Some(&stopped));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_forget_closes_the_listening_watch_too_and_says_so() {
        let mut listening = Listening::start();
        let worker = &mut listening.watching.worker;
        worker.refresh_listing();
        assert!(worker.listing.get().is_some());
        worker.handle(SessionCommand::ReleaseDiscovery);
        // The owner holds the pairing store for as long as any connection is open to it.
        assert!(worker.source.is_none() && worker.listen.is_none());
        assert!(worker.listing.get().is_none());
        let lost = listening
            .watching
            .heard
            .try_iter()
            .any(|message| matches!(message, Msg::ListenLost { run } if run == LISTEN_RUN));
        assert!(
            lost,
            "the interface was not told to ask for the watch again"
        );
    }

    /// The dismissals the worker has sent to `peer` so far, each with the watch it named.
    #[cfg(target_os = "macos")]
    fn dismissed(peer: &mut Peer) -> Vec<(rdx_control::client_owner::WatchId, SelectionId)> {
        let mut found = Vec::new();
        peer.server.set_nonblocking(true).unwrap();
        while let Ok(command) = wire::read_terminal_command(&mut peer.server) {
            if let Command::DiscoverDismiss { watch, selection } = command {
                found.push((watch, selection));
            }
        }
        peer.server.set_nonblocking(false).unwrap();
        found
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_dismissal_goes_to_the_listening_watch_and_never_to_one_a_viewer_runs_on() {
        // Only the watch that issued a selection knows it: sent to the network list's
        // watch, a dismissal does nothing and the host is offered again.
        let mut listening = Listening::start();
        let skipped = SelectionId::from_bytes([9; 32]);
        let worker = &mut listening.watching.worker;
        worker.handle(SessionCommand::Dismiss(skipped));
        let sent = dismissed(&mut listening.peer);
        assert_eq!(sent, [(listening.watch, skipped)]);
        assert!(dismissed(&mut listening.watching.peer).is_empty());

        let found = SelectionId::from_bytes([8; 32]);
        let join = SessionCommand::Join(JoinTarget::Listened(found));
        listening.watching.worker.handle(join);
        let attempt = listening.peer.bind();
        listening.watching.worker.pump();
        // The viewer has the connection now. Nothing is sent, and the watch is not given
        // up over a dismissal that cannot be delivered.
        let worker = &mut listening.watching.worker;
        worker.handle(SessionCommand::Dismiss(skipped));
        assert!(worker.listen.is_some());
        assert!(dismissed(&mut listening.peer).is_empty());
        assert!(dismissed(&mut listening.watching.peer).is_empty());
        listening.end_session(true, attempt);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn asked_to_report_listening_again_the_worker_says_what_the_watch_has_once_more() {
        let mut listening = Listening::start();
        let found = SelectionId::from_bytes([9; 32]);
        assert_eq!(listening.report(&[found]), Some(vec![found]));
        // Only a change is sent,
        assert_eq!(listening.report(&[found]), None);
        // unless the interface says it could not use what it was sent.
        let worker = &mut listening.watching.worker;
        worker.handle(SessionCommand::ReportListening);
        assert_eq!(listening.report(&[found]), Some(vec![found]));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn with_a_viewer_that_cannot_browse_one_watch_feeds_the_list_and_listening() {
        let Watching {
            mut worker,
            mut peer,
            heard,
            watch,
        } = Watching::start(false);
        worker.listen = Some(listen::ListenWatch::for_test(LISTEN_RUN, None));
        let selection = SelectionId::from_bytes([7; 32]);
        let rows = vec![wire::DiscoveryRow {
            selection,
            name: "Synthetic host".into(),
            trust: wire::DiscoveryTrust::Saved,
            saved: None,
        }];
        let (partial, cause) = (false, None);
        peer.say(&Event::DiscoverySnapshot {
            watch,
            rows,
            partial,
            cause,
            local_network: None,
        });
        worker.pump();
        let is_row = |rows: &[NearbyRow]| matches!(rows, [row] if row.selection == selection);
        let said: Vec<Msg> = heard.try_iter().collect();
        let is_listed =
            |message: &Msg| matches!(message, Msg::NearbyLan { rows, .. } if is_row(rows));
        let is_offered = |message: &Msg| matches!(message, Msg::ListenLan { run, rows, .. } if *run == LISTEN_RUN && is_row(rows));
        assert!(said.iter().any(is_listed), "{said:?}");
        assert!(said.iter().any(is_offered), "{said:?}");

        // The one watch issued the selection, so the dismissal is its to take.
        worker.handle(SessionCommand::Dismiss(selection));
        assert_eq!(dismissed(&mut peer), [(watch, selection)]);

        // Without that watch nothing new can be heard of: listening must ask for another.
        peer.hang_up();
        worker.pump();
        let said: Vec<Msg> = heard.try_iter().collect();
        let is_lost =
            |message: &Msg| matches!(message, Msg::ListenLost { run } if *run == LISTEN_RUN);
        assert!(said.iter().any(is_lost), "{said:?}");
        assert!(worker.listen.is_none() && worker.source.is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_row_that_was_offered_by_a_watch_that_is_gone_is_turned_away() {
        let mut watching = Watching::start(true);
        let found = SelectionId::from_bytes([9; 32]);
        let join = SessionCommand::Join(JoinTarget::Listened(found));
        watching.worker.handle(join);
        let heard = session_events(&watching.heard);
        assert_eq!(heard, [SessionEvent::Preparing, SessionEvent::Rejected]);
        assert!(watching.worker.source.is_some() && watching.worker.viewer.is_none());
    }

    /// What the worker does when the app's owner answers a window of its own with
    /// `direct_unavailable`, before or after binding it.
    #[cfg(target_os = "macos")]
    fn unavailable_answer(is_bound: bool) -> (Owner, Vec<SessionEvent>) {
        let (messages, heard) = mpsc::channel();
        let mut worker = worker(messages);
        let mut peer = hand_off(&mut worker);
        // The address the window was opened for, as `/open` records it.
        let route = SocketAddr::new(Ipv4Addr::new(10, 0, 0, 7).into(), 49379);
        worker.joining_machine = machine_word(&JoinTarget::TypedLan(route));
        let code = wire::ErrorCode::DirectUnavailable;
        if is_bound {
            let attempt = peer.bind();
            worker.pump();
            // The owner gives its reason right before the end, and each is a poll's news.
            peer.say(&Event::Error { code });
            worker.pump();
            let outcome = ViewerOutcome::ConnectionLost;
            peer.say(&Event::Ended { attempt, outcome });
        } else {
            peer.say(&Event::Error { code });
        }
        worker.pump();
        let events = session_events(&heard);
        (worker, events)
    }

    /// What the interface is told of a host that offers no Direct session, `machine` as the
    /// join named it.
    #[cfg(target_os = "macos")]
    fn no_direct(machine: &str) -> String {
        format!(
            "This host does not offer Direct sessions. A host offers them when RDX on it is up \
             to date (rdx update {machine}) and it has an H.264 encoder; a Linux host built from \
             source also needs the linux-direct-session feature."
        )
    }

    /// A window of its own that a host without Direct sessions answered ends with how to fix
    /// that on the host, whether the answer came before the owner bound it or as the reason
    /// it ended: no other viewer makes it.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_host_without_direct_sessions_ends_a_window_with_how_to_update_it() {
        for is_bound in [false, true] {
            let (worker, events) = unavailable_answer(is_bound);
            assert!(worker.handoff.is_none(), "bound: {is_bound}");
            let last = events.last().cloned();
            let machine = Ipv4Addr::new(10, 0, 0, 7).to_string();
            let failed = SessionEvent::Failed(no_direct(&machine));
            assert_eq!(last, Some(failed), "bound: {is_bound}: {events:?}");
        }
    }

    /// A managed join that a host without Direct sessions answered ends with how to fix that
    /// on the host: after the owner bound it, as its reason and then its end; before, as the
    /// failure of the join. No other viewer makes it.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_host_without_direct_sessions_ends_a_managed_join_with_how_to_update_it() {
        let row = SelectionId::from_bytes([7; 32]);
        let route = SocketAddr::new(Ipv4Addr::new(10, 0, 0, 30).into(), 49379);
        let saved = JoinTarget::SavedLan {
            route,
            handle: [3; 16],
            instance: "04".repeat(32).parse().unwrap(),
        };
        let code = wire::ErrorCode::DirectUnavailable;
        // A row the owner listed is known by no name `rdx update` takes.
        let address = route.ip().to_string();
        let cases = [
            (JoinTarget::Observed(row), "<machine>"),
            (saved, address.as_str()),
        ];
        for (is_bound, (target, machine)) in [false, true]
            .into_iter()
            .flat_map(|is_bound| cases.clone().map(|case| (is_bound, case)))
        {
            let mut watching = Watching::start(true);
            watching.report(&[row]);
            let opened = watching.worker.open_managed(target);
            assert_eq!(opened, Ok(()));
            // The app's owner ends such an attempt as fatal, after its reason.
            let outcome = ViewerOutcome::Fatal;
            if is_bound {
                let attempt = watching.peer.bind();
                watching.worker.pump();
                watching.peer.say(&Event::Error { code });
                watching.worker.pump();
                watching.peer.say(&Event::Ended { attempt, outcome });
            } else {
                watching.peer.say(&Event::Error { code });
            }
            watching.worker.pump();
            assert!(!watching.worker.is_blocked);
            let events = session_events(&watching.heard);
            let told = if is_bound {
                vec![
                    SessionEvent::Reason(no_direct(machine)),
                    SessionEvent::Ended(outcome),
                ]
            } else {
                vec![SessionEvent::Failed(no_direct(machine))]
            };
            let is_told = told.iter().all(|event| events.contains(event));
            assert!(is_told, "bound: {is_bound}: {events:?}");
        }
    }
}
