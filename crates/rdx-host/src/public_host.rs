use crate::audio_setting::{self, AudioRuntime, Sharing, SoundSession};
use crate::development_session::{
    SessionDiagnostics, SessionEnd, SessionOwner, SessionProgress, Uncertainty,
};
use crate::direct_paths::Routes;
use crate::identity_retry::IdentityRetry;
use crate::lifecycle_log::log_lifecycle;
use crate::media_route::{self, MediaRuntime};
use crate::mic_setting::{self, Allowing as MicAllowing, MicRuntime, MicSession};
use rdx_control::{HostControl, HostSnapshot, PermissionPhase};
use rdx_session::host_words::served_desktop;
use rdx_session::lan::discovery::{LocalNetwork, LocalNetworkWatch};
use rdx_session::lan::timing::{TimingAnswer, UnpairedAvailability};
use rdx_session::{
    lan::HostIdentity as SigningIdentity, AuthenticatedIntent, DesktopService, Features,
    HostStatus, PeerIdentity, Session, TailnetListener, FEATURE_CURSOR, FEATURE_INPUT,
    FEATURE_QUALITY, FEATURE_VIEWPORT, PUBLIC_PORT,
};
use std::{
    ffi::c_void,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, &'static str>;

struct Shared {
    occupied: Arc<AtomicBool>,
    /// Verified identity of the peer holding `occupied`, set only after full admission checks and
    /// cleared before `occupied` is released so a reconnecting same peer can replace a stale session.
    active_peer: Arc<Mutex<Option<PeerIdentity>>>,
    /// Set by the network loop when the same verified peer reconnects while a session is open.
    replace_session: AtomicBool,
    permission: Mutex<PermissionGate>,
    snapshot: Mutex<HostSnapshot>,
    availability: Mutex<rdx_session::AvailabilityClock>,
    /// What a device that has not paired is told of the host's availability, which never
    /// counts sessions: kept beside `availability`, which a paired viewer's status reads.
    unpaired: Mutex<UnpairedAvailability>,
    control: HostControl,
    /// What this host's sessions without a WebRTC peer are offered by: the network loop
    /// writes it, and each such session's own loop reads it.
    routes: Arc<Routes>,
    /// Whether this host shares sound: the host's audio runtime writes it, admission reads
    /// it for each answer, and each session that may carry sound goes by it.
    sound: Arc<Sharing>,
    /// Whether this host allows viewer microphone forwarding (`host-mic.json`).
    mic: Arc<MicAllowing>,
    /// Whether this host serves a `direct` session, as the network loop last found it at the
    /// top of a turn (`serves_now`). The host is available to nobody while it serves
    /// none, and it says it serves none until the loop has found that it does.
    serves_direct: AtomicBool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Grant {
    Granted,
    Missing,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RawPermissionObservation {
    screen: Grant,
    accessibility: Grant,
    event_posting: Grant,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RequiredPermissions {
    screen: Grant,
    input: Grant,
}

impl RawPermissionObservation {
    fn required(self) -> RequiredPermissions {
        let input = if self.accessibility == Grant::Granted && self.event_posting == Grant::Granted
        {
            Grant::Granted
        } else if self.accessibility == Grant::Missing || self.event_posting == Grant::Missing {
            Grant::Missing
        } else {
            Grant::Unknown
        };
        RequiredPermissions {
            screen: self.screen,
            input,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct PermissionRow {
    status: u32,
    action: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct PermissionView {
    screen: PermissionRow,
    control: PermissionRow,
    presentation: u64,
    visible: u32,
    native_lifetime: u32,
    disabled: u32,
    phase: u32,
    /// What the host's own check found of its use of the local network
    /// (`local_network_row`). It says how things stand and gates nothing: hosting over
    /// Tailscale needs no Local Network access.
    local_network: PermissionRow,
    /// What a restart would let this host read (`PermissionSetup::restart_for`): the
    /// `RESTART_FOR_*` bits, which the guide names in its restart words.
    restart_for: u32,
}

/// Screen Recording, asked for and still missing.
const RESTART_FOR_SCREEN: u32 = 1;
/// Accessibility, switched on while the host ran, with event posting still missing.
const RESTART_FOR_ACCESSIBILITY: u32 = 2;
/// Event posting, asked for beside an Accessibility grant and still missing: it may have been
/// switched on since.
const RESTART_FOR_EVENT_POSTING: u32 = 4;

#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PermissionEffect {
    None = 0,
    RequestScreen = 1,
    RequestAccessibility = 2,
    RequestEventPosting = 3,
    OpenScreenSettings = 4,
    OpenAccessibilitySettings = 5,
    Restart = 6,
    /// Opens System Settings at Local Network, which changes nothing there.
    OpenLocalNetworkSettings = 7,
}

/// The Local Network row: allowed, off in System Settings (`status` 1), not answered yet
/// (`status` 3) or not known (`status` 2: before the first check has an answer, or after one
/// that could not be made). Each but the first offers System Settings, where it is decided.
fn local_network_row(answer: Option<LocalNetwork>) -> PermissionRow {
    let status = match answer {
        Some(LocalNetwork::Allowed) => return PermissionRow::default(),
        Some(LocalNetwork::Denied) => 1,
        None => 2,
        Some(LocalNetwork::Unanswered) => 3,
    };
    PermissionRow { status, action: 2 }
}

/// How the host checks the local network on this turn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LocalNetworkCheck {
    /// Not at all.
    None,
    /// The first check, if none has begun.
    First,
    /// A check at once, as the person asked for one.
    Now,
}

/// The check is what makes macOS ask, so the host checks only while its permission window
/// is on screen, or once it listens on this network, whose own announcement makes macOS ask
/// then anyway: never with nothing shown and LAN hosting off, as at sign-in, and also not
/// when "Check again" comes from an app coming to the front with its window hidden.
fn local_network_check(
    is_check_asked: bool,
    is_window_shown: bool,
    endpoints: &[rdx_control::HostEndpoint],
) -> LocalNetworkCheck {
    let is_lan = |endpoint: &rdx_control::HostEndpoint| {
        endpoint.transport == rdx_control::HostTransport::Lan
    };
    if !is_window_shown && !endpoints.iter().any(is_lan) {
        LocalNetworkCheck::None
    } else if is_check_asked {
        LocalNetworkCheck::Now
    } else {
        LocalNetworkCheck::First
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SetupPresentation {
    Hidden,
    Visible,
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SetupPhase {
    Active = 0,
    Stopping = 1,
    CleanupUncertain = 2,
    Restarting = 3,
    RestartRequired = 4,
    RestartOffered = 5,
    RestartFailed = 6,
    RestartPreparing = 7,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SetupRestart {
    Unused,
    Used,
    Failed,
}

struct PermissionSetup {
    observation: RawPermissionObservation,
    presentation: SetupPresentation,
    generation: u64,
    attempted: [bool; 3],
    phase: SetupPhase,
    restart: SetupRestart,
    /// The person asked the window to check again ("Check again", which is also what the
    /// window sends as the app comes to the front and after it opened System Settings). The
    /// host takes it with the next view and checks the local network then, where
    /// [`local_network_check`] lets it.
    is_check_asked: bool,
    /// This process has read Accessibility as missing. Once it reads it granted, the grant
    /// was made while it ran, and its event-posting check (`CGPreflightPostEventAccess`) keeps
    /// the answer it had until the host relaunches, as Screen Recording's does.
    has_seen_accessibility_missing: bool,
}

impl PermissionSetup {
    fn new(observation: RawPermissionObservation, native_lifetime: bool, restarted: bool) -> Self {
        let mut setup = Self {
            observation,
            presentation: SetupPresentation::Hidden,
            generation: 0,
            attempted: [restarted, false, false],
            phase: SetupPhase::Active,
            restart: if restarted {
                SetupRestart::Used
            } else {
                SetupRestart::Unused
            },
            is_check_asked: false,
            has_seen_accessibility_missing: observation.accessibility == Grant::Missing,
        };
        if (!native_lifetime || restarted) && !setup.granted() {
            setup.reveal();
        }
        setup
    }

    /// Accessibility was switched on while this process ran and event posting still reads
    /// missing: only a relaunched host reads event posting again.
    fn is_event_posting_stale(&self) -> bool {
        self.has_seen_accessibility_missing
            && self.observation.accessibility == Grant::Granted
            && self.observation.event_posting == Grant::Missing
    }

    /// Event posting was asked for beside an Accessibility grant this process read at launch
    /// and still reads missing. Whether the person switched it on since, only a relaunched
    /// host can read.
    fn is_event_posting_asked(&self) -> bool {
        self.attempted[2]
            && !self.has_seen_accessibility_missing
            && self.observation.accessibility == Grant::Granted
            && self.observation.event_posting == Grant::Missing
    }

    /// What a restart would let this host read: Screen Recording asked for and still missing
    /// (its check reads a grant only after a relaunch), event posting that is stale, and event
    /// posting asked for (the same check, which may have been switched on since).
    fn restart_for(&self) -> u32 {
        let mut restart_for = 0;
        if self.observation.screen == Grant::Missing && self.attempted[0] {
            restart_for |= RESTART_FOR_SCREEN;
        }
        if self.is_event_posting_stale() {
            restart_for |= RESTART_FOR_ACCESSIBILITY;
        }
        if self.is_event_posting_asked() {
            restart_for |= RESTART_FOR_EVENT_POSTING;
        }
        restart_for
    }

    /// The one restart is offered once it would pick something up, and not while Screen
    /// Recording has still to be asked for, which would then need a restart of its own.
    fn restart_offered(&self) -> bool {
        let is_screen_unasked = self.observation.screen == Grant::Missing && !self.attempted[0];
        self.phase == SetupPhase::Active
            && self.restart == SetupRestart::Unused
            && self.restart_for() != 0
            && !is_screen_unasked
    }

    fn view_phase(&self) -> SetupPhase {
        if self.phase != SetupPhase::Active {
            self.phase
        } else if self.restart_offered() {
            SetupPhase::RestartOffered
        } else if (self.observation.screen == Grant::Missing
            || self.is_event_posting_stale()
            || self.is_event_posting_asked())
            && self.restart != SetupRestart::Unused
        {
            if self.restart == SetupRestart::Failed {
                SetupPhase::RestartFailed
            } else {
                SetupPhase::RestartRequired
            }
        } else {
            SetupPhase::Active
        }
    }

    fn local_phase(&self) -> PermissionPhase {
        match self.view_phase() {
            SetupPhase::RestartOffered => PermissionPhase::RestartOffered,
            SetupPhase::RestartRequired | SetupPhase::RestartFailed => {
                PermissionPhase::RestartRequired
            }
            SetupPhase::Restarting | SetupPhase::RestartPreparing => PermissionPhase::Restarting,
            SetupPhase::Stopping => PermissionPhase::Stopping,
            SetupPhase::CleanupUncertain => PermissionPhase::CleanupUncertain,
            SetupPhase::Active if self.granted() => PermissionPhase::Ready,
            SetupPhase::Active
                if self.observation.required().screen == Grant::Unknown
                    || self.observation.required().input == Grant::Unknown =>
            {
                PermissionPhase::Checking
            }
            SetupPhase::Active => PermissionPhase::Guiding,
        }
    }

    fn granted(&self) -> bool {
        let required = self.observation.required();
        required.screen == Grant::Granted && required.input == Grant::Granted
    }

    fn observe(&mut self, observation: RawPermissionObservation) {
        self.observation = observation;
        self.has_seen_accessibility_missing |= observation.accessibility == Grant::Missing;
        if self.granted() && self.phase == SetupPhase::Active {
            self.presentation = SetupPresentation::Hidden;
        }
    }

    fn update_phase(&mut self, phase: SetupPhase, native_lifetime: bool) {
        if phase == SetupPhase::CleanupUncertain && self.phase != phase && !native_lifetime {
            self.presentation = SetupPresentation::Visible;
            self.generation = self.generation.wrapping_add(1);
        }
        self.phase = phase;
    }

    /// What a command's request to show this window does (`rdx host permissions`, the RDX
    /// app's Allow): with a permission missing or unknown the window comes to the front, even
    /// for a host started in the background, which keeps it hidden by itself; with both
    /// working there is nothing to set up and it stays as it is. Says whether it was shown.
    fn show_for_request(&mut self) -> bool {
        if self.granted() {
            return false;
        }
        self.reveal();
        true
    }

    fn reveal(&mut self) {
        if !self.granted() || self.phase == SetupPhase::CleanupUncertain {
            self.presentation = SetupPresentation::Visible;
            self.generation = self.generation.wrapping_add(1);
        }
    }

    fn control_request(&self) -> (Grant, usize, PermissionEffect) {
        if self.observation.accessibility != Grant::Granted {
            (
                self.observation.accessibility,
                1,
                PermissionEffect::RequestAccessibility,
            )
        } else if self.is_event_posting_stale() {
            // Accessibility is allowed and a request or System Settings changes nothing more:
            // the row says so and the restart applies it. Input stays closed until then.
            (Grant::Granted, 2, PermissionEffect::None)
        } else {
            (
                self.observation.event_posting,
                2,
                PermissionEffect::RequestEventPosting,
            )
        }
    }

    fn row(grant: Grant, attempted: bool) -> PermissionRow {
        match grant {
            Grant::Granted => PermissionRow {
                status: 0,
                action: 0,
            },
            Grant::Missing => PermissionRow {
                status: 1,
                action: if attempted { 2 } else { 1 },
            },
            Grant::Unknown => PermissionRow {
                status: 2,
                action: 3,
            },
        }
    }

    fn view(&self, native_lifetime: bool, disabled: bool) -> PermissionView {
        let (control, index, _) = self.control_request();
        PermissionView {
            screen: Self::row(self.observation.screen, self.attempted[0]),
            control: Self::row(control, self.attempted[index]),
            presentation: self.generation,
            visible: u32::from(self.presentation == SetupPresentation::Visible),
            native_lifetime: u32::from(native_lifetime),
            disabled: u32::from(disabled || self.phase != SetupPhase::Active),
            phase: self.view_phase() as u32,
            // The host puts in what its check found; until then nothing is known.
            local_network: local_network_row(None),
            restart_for: self.restart_for(),
        }
    }

    fn action(
        &mut self,
        action: u32,
        native_lifetime: bool,
        disabled: bool,
    ) -> (PermissionEffect, bool) {
        if action == 3 && self.phase == SetupPhase::CleanupUncertain {
            self.reveal();
            return (PermissionEffect::None, false);
        }
        if action == 4 && self.phase == SetupPhase::RestartPreparing && !disabled {
            self.presentation = SetupPresentation::Hidden;
            return (PermissionEffect::None, true);
        }
        if disabled || self.phase != SetupPhase::Active {
            return (PermissionEffect::None, false);
        }
        let (grant, index, request, settings) = match action {
            1 => (
                self.observation.screen,
                0,
                PermissionEffect::RequestScreen,
                PermissionEffect::OpenScreenSettings,
            ),
            2 => {
                let (grant, index, effect) = self.control_request();
                (
                    grant,
                    index,
                    effect,
                    PermissionEffect::OpenAccessibilitySettings,
                )
            }
            3 => {
                self.reveal();
                return (PermissionEffect::None, false);
            }
            4 => {
                self.presentation = SetupPresentation::Hidden;
                return (PermissionEffect::None, !native_lifetime);
            }
            5 if self.restart_offered() => {
                self.restart = SetupRestart::Used;
                return (PermissionEffect::Restart, false);
            }
            0 => {
                self.is_check_asked = true;
                return (PermissionEffect::None, false);
            }
            6 => return (PermissionEffect::OpenLocalNetworkSettings, false),
            _ => return (PermissionEffect::None, false),
        };
        let effect = match grant {
            Grant::Missing if self.attempted[index] => settings,
            Grant::Missing => {
                self.attempted[index] = true;
                request
            }
            Grant::Granted | Grant::Unknown => PermissionEffect::None,
        };
        (effect, false)
    }
}

#[derive(Clone, Copy)]
struct PermissionGate {
    epoch: u64,
    required: RequiredPermissions,
}

impl PermissionGate {
    fn open(self) -> bool {
        self.required.screen == Grant::Granted && self.required.input == Grant::Granted
    }

    fn observe(&mut self, required: RequiredPermissions) -> bool {
        let was_open = self.open();
        if self.required != required {
            self.epoch = self.epoch.wrapping_add(1);
            self.required = required;
        }
        was_open && !self.open()
    }
}

struct AdmittedDesktop {
    session: Session,
    permission_epoch: u64,
    reservation: OccupancyReservation,
    /// The host's sound setting as the session goes by it, opened before it was answered.
    sound: SoundSession,
    /// The host's reverse-microphone setting as the session goes by it, opened before answer.
    mic: MicSession,
}

struct OccupancyReservation {
    occupied: Arc<AtomicBool>,
    active_peer: Option<Arc<Mutex<Option<PeerIdentity>>>>,
    committed: bool,
}

impl OccupancyReservation {
    fn acquire(occupied: &Arc<AtomicBool>) -> Option<Self> {
        occupied
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(Self {
            occupied: Arc::clone(occupied),
            active_peer: None,
            committed: false,
        })
    }

    fn with_peer(&mut self, active_peer: &Arc<Mutex<Option<PeerIdentity>>>, peer: PeerIdentity) {
        *active_peer
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(peer);
        self.active_peer = Some(Arc::clone(active_peer));
    }

    fn commit(mut self) {
        self.committed = true;
    }

    fn release(mut self, status: &mut HostSnapshot) {
        if let Some(active_peer) = &self.active_peer {
            *active_peer
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = None;
        }
        self.occupied.store(false, Ordering::Release);
        status.occupancy = "vacant".into();
        self.committed = true;
    }
}

impl Drop for OccupancyReservation {
    fn drop(&mut self) {
        if !self.committed {
            if let Some(active_peer) = &self.active_peer {
                *active_peer
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = None;
            }
            self.occupied.store(false, Ordering::Release);
        }
    }
}

fn remote_available(status: &HostSnapshot) -> bool {
    status.listener == "listening"
        && status.screen_capture == "granted"
        && status.accessibility == "granted"
        && status.event_posting == "granted"
        && status.occupancy == "vacant"
        && status.desktop == "verification_pending"
}

impl Shared {
    fn stopping(&self) -> bool {
        self.control.stopping()
    }

    fn admission_blocked(&self) -> bool {
        self.stopping() || self.control.restart_preparing()
    }

    fn update(&self, change: impl FnOnce(&mut HostSnapshot)) {
        let mut status = self
            .snapshot
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        change(&mut status);
        // The session number is said only beside `in_use`, whatever a change left.
        if status.occupancy != "in_use" {
            status.session = None;
        }
        let serves_direct = self.serves_direct.load(Ordering::Acquire);
        self.availability
            .lock()
            .unwrap()
            .sample(serves_direct && remote_available(&status));
        let (unpaired, is_held) = unpaired_input(&status, serves_direct);
        self.unpaired
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .note(&unpaired, is_held);
        self.control.update(status.clone());
    }

    /// Notes whether this host serves a `direct` session now (`serves_now`), and what that
    /// changes of what it says, so its availability clock goes by it from the first turn of
    /// the network loop rather than from the first viewer that asks.
    fn serve(&self, serves_direct: bool) {
        if self.serves_direct.swap(serves_direct, Ordering::AcqRel) != serves_direct {
            self.update(|_| ());
        }
    }

    /// What a viewer that asks is told of the host, which serves a `direct` session now or
    /// not (`serves_now`).
    fn remote_status(&self, serves_direct: bool) -> HostStatus {
        let status = self
            .snapshot
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        HostStatus {
            availability: self
                .availability
                .lock()
                .unwrap()
                .sample(serves_direct && remote_available(&status)),
            ..wire_status(&status, serves_direct)
        }
    }

    /// The answer to the timing question any device on the network may ask, of a host that
    /// serves a `direct` session now or not (`serves_now`).
    fn unpaired_answer(&self, serves_direct: bool) -> TimingAnswer {
        let status = self
            .snapshot
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (unpaired, is_held) = unpaired_input(&status, serves_direct);
        self.unpaired
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .answer(&unpaired, is_held)
    }
}

/// What a viewer is told of the host, but its availability's timing. A host that serves no
/// `direct` session, the only session any host runs, is available to nobody, and its desktop
/// word says so (`host_words::served_desktop`).
fn wire_status(status: &HostSnapshot, serves_direct: bool) -> HostStatus {
    HostStatus {
        availability: Default::default(),
        listener: status.listener.clone(),
        screen_capture: status.screen_capture.clone(),
        accessibility: if status.accessibility == "granted" && status.event_posting == "granted" {
            "granted"
        } else if status.accessibility == "not_granted" || status.event_posting == "not_granted" {
            "not_granted"
        } else {
            "unknown"
        }
        .into(),
        desktop: served_desktop(&status.desktop, serves_direct).into(),
        occupancy: status.occupancy.clone(),
    }
}

/// What a device that has not paired is told from: the status, and whether a session holds
/// the desktop, from its admission until it has been cleaned up, so that what the status says
/// of the desktop meanwhile is the session's.
fn unpaired_input(status: &HostSnapshot, serves_direct: bool) -> (HostStatus, bool) {
    (
        wire_status(status, serves_direct),
        status.occupancy != "vacant",
    )
}

/// Transport that authenticated the connected viewer, shown in the host menu.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ConnectedPeer {
    Tailscale,
    PairedLan,
}

impl ConnectedPeer {
    fn of(identity: &PeerIdentity) -> Self {
        match identity {
            PeerIdentity::Tailscale(_) => Self::Tailscale,
            PeerIdentity::Lan(_) => Self::PairedLan,
        }
    }
}

const HOST_SESSION_CONNECTED: u32 = 1 << 2;
const HOST_SESSION_LAN_PEER: u32 = 1 << 3;

/// Menu bar bits for an authenticated session; zero when none is connected.
fn session_flags(peer: Option<ConnectedPeer>) -> u32 {
    match peer {
        None => 0,
        Some(ConnectedPeer::Tailscale) => HOST_SESSION_CONNECTED,
        Some(ConnectedPeer::PairedLan) => HOST_SESSION_CONNECTED | HOST_SESSION_LAN_PEER,
    }
}

/// The guide's notice: capture alone is unconfirmed, so stopping the host ends it.
const HOST_CAPTURE_STUCK: u32 = 1 << 4;
/// ... and this host restarts itself to end it.
const HOST_CAPTURE_RECOVERING: u32 = 1 << 5;

/// Exit status of a host that stopped with only capture cleanup unconfirmed. Exiting ends
/// the capture stream's client side; see docs/macos-host.md.
const CAPTURE_UNCONFIRMED_EXIT: i32 = 75;
/// How long capture alone stays unconfirmed, after the reissued stop also went without a
/// completion, before a native host restarts itself.
const CAPTURE_RECOVERY_DELAY: Duration = Duration::from_secs(10);
const WATCHDOG_FIRST: Duration = Duration::from_secs(5);
const WATCHDOG_REPEAT: Duration = Duration::from_secs(60);
/// The tick runs every 20 ms, so a gap this long between two says the process or its main
/// thread was held (App Nap deferring its timers, a call that did not return).
const TICK_STALL: Duration = Duration::from_secs(5);
const STOP_WAIT_FIRST: Duration = Duration::from_secs(5);
const STOP_WAIT_REPEAT: Duration = Duration::from_secs(15);
/// How long an incoming reconnect from the same verified peer waits for its stale session to drain
/// before replying busy.
const SAME_PEER_TAKEOVER_WAIT: Duration = Duration::from_secs(4);

/// Automatic recovery from a capture stop that never completed: the native restart path,
/// at most once per host chain, because a resumed host never prepares another restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Recovery {
    /// A sign-in or detached host that was not started by a restart.
    Available,
    Preparing,
    /// The replacement's coordinator waits for this host's drain.
    Armed,
    /// Preparation ended without arming, or a stop took the armed restart.
    Used,
    /// The restart was refused before it began.
    Refused,
    /// A terminal host, or one started by a restart.
    Unavailable,
}

impl Recovery {
    fn label(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Preparing | Self::Armed | Self::Used => "used",
            Self::Refused | Self::Unavailable => "unavailable",
        }
    }
}

fn next_recovery(
    current: Recovery,
    native: bool,
    resumed: bool,
    preparing: bool,
    armed: bool,
) -> Recovery {
    match current {
        Recovery::Available | Recovery::Unavailable if native && !resumed => Recovery::Available,
        Recovery::Available | Recovery::Unavailable => Recovery::Unavailable,
        Recovery::Preparing | Recovery::Armed if armed => Recovery::Armed,
        Recovery::Preparing | Recovery::Armed if preparing => Recovery::Preparing,
        Recovery::Preparing | Recovery::Armed => Recovery::Used,
        Recovery::Used | Recovery::Refused => current,
    }
}

fn capture_recovery_line(native: bool, resumed: bool) -> &'static str {
    if resumed {
        "capture_recovery=unavailable reason=resumed"
    } else if native {
        "capture_recovery=available reason=native"
    } else {
        "capture_recovery=unavailable reason=terminal"
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UncertainStep {
    /// Stop hosting and keep the process until cleanup is confirmed, as before.
    Hold,
    /// Keep the session; a late completion, a stop or recovery ends the wait.
    Wait,
    Recover,
    /// Exit without freeing capture, after draining an armed restart.
    Exit,
}

/// Capture alone does not justify keeping a process that nobody can reach: the exit ends
/// the capture stream's client side. Input that may still be held does, so that case, and
/// cleanup that is about neither, keeps the host as before. `stop_requested` is a stop
/// this decision did not make (a signal, `rdx host down`, startup removal, the menu), so
/// the capture-only branch never requests a stop itself.
fn uncertain_step(
    uncertainty: Uncertainty,
    stop_requested: bool,
    recovery: Recovery,
    unresolved_for: Duration,
) -> UncertainStep {
    if !uncertainty.capture_only() {
        UncertainStep::Hold
    } else if stop_requested || recovery == Recovery::Armed {
        UncertainStep::Exit
    } else if recovery == Recovery::Available && unresolved_for >= CAPTURE_RECOVERY_DELAY {
        UncertainStep::Recover
    } else {
        UncertainStep::Wait
    }
}

fn capture_flags(uncertainty: Option<Uncertainty>, recovery: Recovery) -> u32 {
    match uncertainty {
        Some(uncertainty) if uncertainty.capture_only() => {
            HOST_CAPTURE_STUCK
                | match recovery {
                    Recovery::Available | Recovery::Preparing | Recovery::Armed => {
                        HOST_CAPTURE_RECOVERING
                    }
                    _ => 0,
                }
        }
        _ => 0,
    }
}

/// The host is stopping (or restarting). The menu-bar app closes an open RDX menu when this
/// first appears: while a menu is open AppKit holds the main thread in the menu's tracking
/// loop, and the app's run loop cannot end until that loop does.
const HOST_STOPPING: u32 = 1 << 6;

/// A guest is in on this host through a guest link, its link allows input, and the host
/// offered it this computer's sound. The menu-bar app says so; it reads the host's own count of
/// its links (`HostSnapshot::guest_links`).
const HOST_GUEST: u32 = 1 << 7;
const HOST_GUEST_INPUT: u32 = 1 << 8;
const HOST_GUEST_SOUND: u32 = 1 << 9;
/// A browser's Web Connect session is open on this host (`docs/web-connect.md`).
const HOST_WEB: u32 = 1 << 10;
/// A connected viewer's microphone is actively forwarding audio to this host's virtual mic.
const HOST_MIC_LIVE: u32 = 1 << 11;

fn guest_flags(links: Option<rdx_control::guest::GuestLinks>) -> u32 {
    let Some(guest) = links.and_then(|links| links.guest) else {
        return 0;
    };
    let input = if guest.input { HOST_GUEST_INPUT } else { 0 };
    let sound = if guest.sound { HOST_GUEST_SOUND } else { 0 };
    HOST_GUEST | input | sound
}

fn stop_flags(stopping: bool) -> u32 {
    if stopping {
        HOST_STOPPING
    } else {
        0
    }
}

fn web_flags(web_session: bool) -> u32 {
    if web_session {
        HOST_WEB
    } else {
        0
    }
}

fn mic_flags(mic_live: bool) -> u32 {
    if mic_live {
        HOST_MIC_LIVE
    } else {
        0
    }
}

/// Logs a session that stays draining or cleanup-uncertain: first after five seconds,
/// then every minute while it lasts.
struct Watchdog {
    state: &'static str,
    since: Instant,
    next: Instant,
}

impl Watchdog {
    fn new(state: &'static str, now: Instant) -> Self {
        Self {
            state,
            since: now,
            next: now + WATCHDOG_FIRST,
        }
    }

    fn poll(&mut self, state: &'static str, now: Instant) -> Option<u64> {
        self.state = state;
        if now <= self.next {
            return None;
        }
        self.next = now + WATCHDOG_REPEAT;
        Some(now.duration_since(self.since).as_secs())
    }
}

fn watchdog_line(
    state: &str,
    seconds: u64,
    diagnostics: SessionDiagnostics,
    uncertainty: Option<Uncertainty>,
    recovery: Recovery,
) -> String {
    format!(
        "session_watchdog state={state} seconds={seconds} worker_finished={} capture_phase={} \
         cleanup={} updating={} uncertain={} recovery={}",
        u8::from(diagnostics.worker_finished),
        diagnostics.capture_phase,
        diagnostics.cleanup,
        u8::from(diagnostics.updating),
        uncertainty.map_or("none", Uncertainty::label),
        recovery.label(),
    )
}

/// Notes a main thread that stopped ticking. A stop completes on the tick, so a host that
/// is asked to stop and does not leaves this line when it runs again, saying how long it was
/// held; the commands that stop it give up after about a minute. The first tick only starts
/// the count: the time before it is the host's launch.
#[derive(Default)]
struct TickGap {
    last: Option<Instant>,
}

impl TickGap {
    /// The milliseconds since the previous tick, when that was a stall.
    fn poll(&mut self, now: Instant) -> Option<u64> {
        let last = self.last.replace(now)?;
        let gap = now.saturating_duration_since(last);
        (gap >= TICK_STALL).then(|| u64::try_from(gap.as_millis()).unwrap_or(u64::MAX))
    }
}

/// Logs a host that was asked to stop and has not finished: first after five seconds, then
/// every fifteen while that lasts.
struct StopWatch {
    since: Instant,
    next: Instant,
}

impl StopWatch {
    fn new(now: Instant) -> Self {
        Self {
            since: now,
            next: now + STOP_WAIT_FIRST,
        }
    }

    fn poll(&mut self, now: Instant) -> Option<u64> {
        if now <= self.next {
            return None;
        }
        self.next = now + STOP_WAIT_REPEAT;
        Some(now.duration_since(self.since).as_secs())
    }
}

/// What a stopping host still waits on, in the order the tick completes the stop: the
/// session, the guest links (their host and the guest's capture), the network worker, the
/// occupancy mark, and last the record of the stop.
fn stop_wait_on(
    has_session: bool,
    has_guest: bool,
    has_network: bool,
    is_occupied: bool,
) -> &'static str {
    if has_session {
        "session"
    } else if has_guest {
        "guest"
    } else if has_network {
        "network"
    } else if is_occupied {
        "occupancy"
    } else {
        "stop_record"
    }
}

/// Whether a finished session counts as a failed capture or input operation.
/// `has_native_failed` is what the native session said of itself. A session that the access
/// rule ended failed at neither, whatever stage its worker stopped at: the host followed its
/// rule, and is as ready for the next device as after any other close. An end for access
/// that nothing asked for stays a failure: the host's own watch stopped or was not run, or
/// its LAN approval was not kept up.
fn is_operation_failed(has_native_failed: bool, ended: &SessionEnd) -> bool {
    let has_session_failed = match ended.access {
        Some(end) => end.is_fault(),
        None => ended.worker.is_err(),
    };
    has_native_failed || has_session_failed
}

/// Ends a host whose only unconfirmed cleanup is capture, without joining or freeing the
/// capture objects. `_exit` skips exit handlers and static destructors, which could run
/// while media and capture threads still do.
fn exit_capture_unconfirmed(shared: &Shared, generation: u64) -> ! {
    let drained = shared.control.capture_exit();
    log_lifecycle(&format!(
        "capture_exit outcome=stopped_capture_unconfirmed drained={} code={CAPTURE_UNCONFIRMED_EXIT}",
        u8::from(drained)
    ));
    println!(
        "{}",
        serde_json::json!({"schema_version":1,"kind":"session_closed","generation":generation,
        "cleanup":"capture_unconfirmed","operation_failed":true})
    );
    unsafe { libc::_exit(CAPTURE_UNCONFIRMED_EXIT) }
}

/// Says why this host does not listen on Tailscale, when the reason is a `tailscale` it will
/// not ask or the local Tailscale's own endpoint that it will not use. Otherwise it would
/// only go on trying, and nothing would tell the person what to correct. The host tries
/// again for as long as it runs, so a refusal is said once and again only when it changes:
/// `said` is what was said last. The line is fixed words, with a path of the lookup itself
/// for a program and none for the endpoint, so it may go to the log as it is. A host that
/// the CLI starts has no terminal, and the log is where its line can be read. The lookup is
/// made away from this thread, which serves connections: it may wait up to a second for a
/// daemon.
async fn say_refused_tailscale(said: &mut Option<String>) {
    let found = tokio::task::spawn_blocking(rdx_session::find_local_tailscale).await;
    // A lookup that could not be run says nothing new.
    let Ok(found) = found else {
        return;
    };
    let refusal = found.err().and_then(|none| none.refusal());
    if refusal == *said {
        return;
    }
    if let Some(line) = &refusal {
        eprintln!("{line}");
        log_lifecycle(line);
    }
    *said = refusal;
}

/// Says which of the two this host asks its Tailscale through, `tailscale source=api` or
/// `tailscale source=cli`: once, when it first listens on Tailscale, and again only where a
/// later bind chose the other, since the choice is made anew at every bind and held while
/// the listener stays bound. `said` is what was said last. The line is a word and no path.
fn say_tailscale_source(
    said: &mut Option<rdx_session::TailscaleSource>,
    source: rdx_session::TailscaleSource,
) {
    if *said == Some(source) {
        return;
    }
    eprintln!("{}", source.line());
    log_lifecycle(source.line());
    *said = Some(source);
}

struct Host {
    shared: Arc<Shared>,
    incoming: mpsc::Receiver<AdmittedDesktop>,
    network: Option<JoinHandle<Result<()>>>,
    session: Option<SessionOwner>,
    peer: Option<ConnectedPeer>,
    /// The number of the open session in the saved peer record, said beside `in_use`.
    peer_session: Option<u64>,
    generation: u64,
    failure: Option<&'static str>,
    next_permission_check: Instant,
    setup: PermissionSetup,
    recovery: Recovery,
    recovery_line: Option<&'static str>,
    uncertain: Option<Uncertainty>,
    uncertain_since: Option<Instant>,
    watchdog: Option<Watchdog>,
    tick_gap: TickGap,
    stop_watch: Option<StopWatch>,
    /// Whether macOS lets the host use the local network, by its own check: once as its
    /// permission window is first shown or it first listens on this network
    /// ([`local_network_check`]), and again each time the person asks the window on screen
    /// to check again.
    local_network: LocalNetworkWatch,
    /// An owner's session admitted while a guest's capture still held the screen: it starts
    /// once that capture is let go.
    waiting: Option<AdmittedDesktop>,
    #[cfg(feature = "guest-links")]
    guest: crate::guest_mac::GuestLinks,
}

/// How long a host that is stopping waits for a save or a removal of a viewer's name that is
/// still going, and for the save of the devices it refused last. Those wait for the disk, and
/// nothing that stops the host should wait with them.
const NAMES_SAVE_WAIT: Duration = Duration::from_secs(1);

static TERMINATE: AtomicBool = AtomicBool::new(false);
extern "C" fn terminate_signal(_: libc::c_int) {
    TERMINATE.store(true, Ordering::Release);
}

#[derive(Default)]
struct InvitationRequests(std::collections::HashMap<String, Instant>);
impl InvitationRequests {
    fn accept(&mut self, nonce: &str, now: Instant) -> bool {
        self.0.retain(|_, expires| *expires > now);
        if self.0.len() >= 64 || self.0.contains_key(nonce) {
            return false;
        }
        self.0
            .insert(nonce.to_owned(), now + Duration::from_secs(135));
        true
    }
}

/// What this host does for a desktop session it accepts, and the one place that decides it
/// for the macOS host. Nobody is let in or kept out by what this says: it is read only for
/// a viewer that admission already let in.
///
/// A host that can run a session without a WebRTC peer says so, with the features it
/// honours in one, and only where it really can (`direct_media::serves_direct_sessions`: a
/// development build with Direct media not turned off, or a release build once the release
/// switch is on, and a hardware H.264 encoder), which it could when it started
/// (`serves_direct`) and still can now. Any other host, and one whose preference was turned
/// off since, tells a viewer that asks for a `direct` session that it offers none. A
/// `webrtc` request is answered so by every host: none runs one (issue 402).
///
/// With its identity the host's key goes out, signed, in the acceptance of a session over
/// Tailscale; the key admits nobody. A development host without one sends no key and serves
/// the session all the same; a host of any other channel serves no `direct` session without
/// one (`direct_media::answers_direct_now`), as its viewers take none unsigned. `audio` is
/// answered only while the host `shares` sound.
fn desktop_service(
    serves_direct: bool,
    identity: Option<&SigningIdentity>,
    shares: bool,
    allows_mic: bool,
) -> DesktopService {
    let is_signing = identity.is_some();
    if !serves_direct
        || !crate::direct_media::serves_direct_sessions()
        || !crate::direct_media::answers_direct_now(is_signing)
    {
        return DesktopService::unavailable();
    }
    let mut honoured = vec![
        FEATURE_INPUT.to_owned(),
        FEATURE_VIEWPORT.to_owned(),
        FEATURE_CURSOR.to_owned(),
        // The quality policy runs in every session without a WebRTC peer that settles it.
        FEATURE_QUALITY.to_owned(),
        // The display switch, likewise (the display-switch design, section 5).
        rdx_session::FEATURE_DISPLAYS.to_owned(),
        // RFC 9331 L4S/ECT(1) feedback on Direct v2 sessions.
        rdx_session::FEATURE_ECN.to_owned(),
        // Direct v2 low-latency wire extensions (compact PING, unpadded shards, adaptive FEC, 20 ms low-data audio).
        rdx_session::FEATURE_V2_LOW_LATENCY.to_owned(),
    ];
    if crate::direct_media::encoder_codecs().contains(rdx_direct_media::VideoCodec::Hevc444) {
        honoured.push(rdx_session::FEATURE_HEVC_444.to_owned());
    }
    if let Some(feature) = rdx_host::desktop_features::offered_clipboard_feature() {
        honoured.push(feature.to_owned());
    }
    if let Some(feature) = rdx_host::desktop_features::offered_clipboard_change_feature() {
        honoured.push(feature.to_owned());
    }
    if let Some(feature) = rdx_host::desktop_features::offered_clipboard_images_feature() {
        honoured.push(feature.to_owned());
    }
    // Sound only from a host built with the codec (the Direct audio design, §4.3), and only
    // while it shares sound (§5.6).
    if cfg!(feature = "direct-audio") && shares {
        honoured.push(rdx_session::FEATURE_AUDIO.to_owned());
    }
    // Reverse viewer-to-host microphone forwarding: honoured whenever built with `direct-audio`
    // and `host-mic.json` is on — even when the virtual mic driver is not installed yet so the
    // host can immediately reply `MIC_STATE::DriverMissing` with `takes_mic` kept false.
    if let Some(feature) = rdx_host::desktop_features::offered_microphone_feature(allows_mic) {
        honoured.push(feature.to_owned());
    }
    // One application's window in place of the desktop (the app-stream design), on every
    // channel: `rdx stream` and the RDX app ask for it only behind the account's plan, while
    // `rdx mcp` asks without one (docs/app-plans.md).
    honoured.push(rdx_session::FEATURE_APP_WINDOW.to_owned());
    // Native stills of what the session may show (the native-screenshot design), on every
    // channel, where this Mac can take them (macOS 14 or later). Settling it admits nobody.
    let stills = crate::development_session::can_take_stills();
    if let Some(feature) = rdx_host::desktop_features::offered_stills_feature(stills) {
        honoured.push(feature.to_owned());
    }
    let Ok(features) = Features::new(honoured) else {
        return DesktopService::unavailable();
    };
    let service = DesktopService::with_direct(features);
    match identity {
        Some(identity) => service.signed_by(identity.clone()),
        None => service,
    }
}

/// Whether this host serves a `direct` session now, read from the very answer it would give a
/// desktop request (`desktop_service`). Its status goes by this: a host runs no other session,
/// so one that serves none is available to no viewer. Whether it shares sound changes only the
/// features it honours, never whether it serves.
fn serves_now(serves_direct: bool, identity: Option<&SigningIdentity>) -> bool {
    desktop_service(serves_direct, identity, false, false).serves_direct()
}

/// Whether this host lists the applications it can open: one that can show a single
/// application's window, which a host whose sessions may run without a WebRTC peer does
/// (`desktop_service`). Any other answers an apps request as it answers a status one,
/// which its peer reads as a host that lists none.
fn lists_apps(serves_direct: bool) -> bool {
    serves_direct && crate::direct_media::serves_direct_sessions()
}

/// How many apps requests are answered at once. One more is closed unanswered, which its peer
/// reads as a host that lists none: each answer reads the disk.
const MAX_APPS_ANSWERS: usize = 2;

/// One apps answer being read, of [`MAX_APPS_ANSWERS`].
struct AppsAnswering(Arc<AtomicUsize>);

impl AppsAnswering {
    fn take(answering: &Arc<AtomicUsize>) -> Option<Self> {
        let before = answering.fetch_add(1, Ordering::AcqRel);
        // Dropped at once when there is no room, which gives the place back.
        let taken = Self(Arc::clone(answering));
        (before < MAX_APPS_ANSWERS).then_some(taken)
    }
}

impl Drop for AppsAnswering {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Answers a peer that admission let in and that asked for the applications this host can
/// open, off the admission loop: the list is read on a blocking thread, and the peer gets it
/// before the request's own deadline or nothing. The list goes to that peer only and is never
/// logged.
fn answer_apps(request: rdx_session::PendingRequest, answering: &Arc<AtomicUsize>) {
    let Some(answering) = AppsAnswering::take(answering) else {
        return;
    };
    tokio::spawn(async move {
        let _answering = answering;
        let listed = tokio::task::spawn_blocking(crate::development_session::host_apps).await;
        let (apps, has_more) = listed.unwrap_or_default();
        let _ = request.apps(apps, has_more).await;
    });
}

/// How long a host that starts waits for its first word on sound to be saved before it
/// listens: well within the two seconds a command gives a host that answered it.
const AUDIO_ANNOUNCE_WAIT: Duration = Duration::from_secs(1);

/// How often the host's audio runtime turns.
const AUDIO_TURN: Duration = Duration::from_millis(20);

/// How long a host that starts waits for its identity before it listens without one.
const IDENTITY_WAIT: Duration = Duration::from_secs(5);

/// What a host says once, in its own output, when it starts without its identity.
const NO_IDENTITY: &str = "RDX could not open this host's identity key, so it sends none: a \
    viewer that knows a host by its key cannot verify this host over Tailscale. It tries again \
    in the background.";

/// What a host says once, in its own output, when the pairing store turns out to hold
/// another key than the one the host started with.
const IDENTITY_CHANGED: &str = "RDX host fault: the pairing store holds another identity key \
    than this host started with. This host sends no key from here on.";

/// The host's identity: the key the LAN path pins, read through the store's own narrow open,
/// which takes no role of the store, and made there when this computer never hosted over
/// LAN. Opened as the host starts, before it listens on Tailscale. A host that cannot open
/// it says so once and goes on without a key. Neither line names anything of this computer.
async fn open_identity() -> Option<SigningIdentity> {
    let until = tokio::time::Instant::now() + IDENTITY_WAIT;
    match SigningIdentity::open_installed(until).await {
        Ok(identity) => Some(identity),
        Err(_) => {
            eprintln!("{NO_IDENTITY}");
            log_lifecycle("host_identity state=unavailable");
            None
        }
    }
}

/// Says once, in the host's own output, each Tailscale address of this computer that another
/// program holds, which the host does not listen on. The log line names none of them.
fn say_held_addresses(listener: &mut TailnetListener) {
    for address in listener.newly_held() {
        eprintln!("{}", rdx_session::held_address_notice(address));
        log_lifecycle("tailnet_listener address=held");
    }
}

/// Whether a host goes on signing with the identity it holds, given the key of the pairing
/// store that LAN hosting has open, when it has one open. Another key there is a fault of
/// the host: it would sign as an identity that its own LAN listener does not prove.
fn keeps_identity(held: &SigningIdentity, store: Option<&[u8; 44]>) -> bool {
    store.is_none_or(|store| store == held.public_key())
}

/// Consecutive tailnet `Error::Io` failures before dropping and rebinding the listener.
const TAILNET_IO_REBIND_THRESHOLD: u32 = 8;

/// Exponential backoff between tailnet `admit_next_signed` `Error::Io` failures
/// (`50 ms`, `100 ms`, `200 ms`, ..., capped at `1 s`) so a broken listener socket
/// or `EMFILE`/`ENFILE` never spins the admission loop at 100% CPU.
fn tailnet_io_backoff(consecutive_errors: u32) -> Duration {
    let shift = consecutive_errors.saturating_sub(1).min(5);
    Duration::from_millis(50u64 << shift).min(Duration::from_secs(1))
}

/// Ends once a stop of the host was asked for.
async fn wait_for_stop(shared: &Shared) {
    while !shared.stopping() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Ends once admission is blocked by a host stop or restart preparation.
async fn wait_for_admission_blocked(shared: &Shared) {
    while !shared.admission_blocked() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn listen(shared: &Shared, admitted: mpsc::SyncSender<AdmittedDesktop>) -> Result<()> {
    use crate::lan_runtime::{Installed, LanRuntime};
    use rdx_control::{HostEndpoint, HostTransport, PairingAvailability};
    use rdx_session::{
        access::{LanSetting, MediaSetting},
        lan::LanIngress,
    };
    let instance = shared.control.instance();
    // Whether this host runs sessions without a WebRTC peer is settled once, as it starts.
    // Such a host goes by the saved "keep media inside Tailscale" setting; any other host
    // says nothing of that setting. Every host opens its identity (below).
    let serves_direct = crate::direct_media::serves_direct_sessions();
    // A Mac's encoders are probed once per process (hardware sessions); probing them now, away
    // from the accept loop, keeps that work off the first admission, which names them.
    #[cfg(target_os = "macos")]
    if serves_direct {
        std::thread::spawn(crate::direct_media::encoder_codecs);
    }
    let apps_answering = Arc::new(AtomicUsize::new(0));
    let mut media = serves_direct.then(|| {
        let places = media_route::Installed::new(instance.clone());
        MediaRuntime::new(places, Arc::clone(&shared.routes))
    });
    // The host says what is true as it starts, without reading the setting first: it has
    // put nothing wider in effect, so it keeps media inside Tailscale. What it then reads
    // is said by the loop below, before anything wider is put in effect.
    let media_word = media.as_ref().map(MediaRuntime::word);
    let media_setting = media_word.map_or(MediaSetting::NotFollowed, MediaSetting::Followed);
    // A command on this computer tells this host from an older one, which lets in every
    // device of the owner, by this report. It is there before any device is answered over
    // Tailscale: the listener is bound further down. It is also saved before anything this
    // host waits for, because a command takes a host that has no report two seconds after
    // it answered for an older one. The report also says that this host goes by the saved
    // LAN hosting setting while it runs, and that it offers none yet.
    let is_announced =
        rdx_session::access::announce_with(instance, LanSetting::Followed, media_setting).await;
    if !is_announced {
        eprintln!("{}", rdx_session::access::REPORT_NOT_SAVED);
    }
    if let (Some(media), Some(word)) = (&mut media, media_word) {
        media.announced(word, is_announced);
    }
    // The host's word on sound comes next, before it listens: it shares none until it has
    // read the setting and said `on`. The runtime then turns beside this loop, so that no
    // admission this loop waits on holds a change back.
    let mut audio = AudioRuntime::new(
        audio_setting::Installed::new(instance.clone()),
        Arc::clone(&shared.sound),
    );
    audio.announce(AUDIO_ANNOUNCE_WAIT).await;
    let audio = tokio::spawn(async move {
        loop {
            audio.poll().await;
            tokio::time::sleep(AUDIO_TURN).await;
        }
    });
    let mut mic = MicRuntime::new(
        mic_setting::Installed::new(instance.clone()),
        Arc::clone(&shared.mic),
    );
    mic.announce(AUDIO_ANNOUNCE_WAIT).await;
    let mic = tokio::spawn(async move {
        loop {
            mic.poll().await;
            tokio::time::sleep(AUDIO_TURN).await;
        }
    });
    // The identity is opened before the host listens on Tailscale, which the loop does. Every
    // host signs its answers over Tailscale with it, which is what a viewer that pinned its
    // key believes it by.
    let mut identity = open_identity().await;
    // One that did not open is opened again beside the loop until it does: without it a host
    // of any channel but development serves no `direct` session.
    let mut identity_retry = identity
        .is_none()
        .then(|| IdentityRetry::after_failure(Instant::now()));
    // The commands on this computer draw the code-free QR code of the key this host signs
    // with from its word, which is saved before it listens on Tailscale; a host that signs
    // with none says so. One not saved means no such code is drawn, and the host hosts all
    // the same: the record lets nothing in. The code is for the phone, which joins only a
    // host that runs sessions without a WebRTC peer, so no other host names a key in it.
    let key = identity
        .as_ref()
        .filter(|_| serves_direct)
        .map(SigningIdentity::public_key);
    if !rdx_session::access::announce_host_key(instance, key).await {
        log_lifecycle("host_key record=not_saved");
    }
    // LAN hosting starts the way it is turned on later: beside this loop. A device on
    // Tailscale is answered while the pairing store is still being opened. With LAN hosting
    // off, the store's roles are never opened and nothing listens or announces on LAN; a
    // host that runs sessions without a WebRTC peer has read its identity key from the
    // store's place above, through an open that takes no role.
    let mut lan = LanRuntime::new(Installed::new(instance.clone()), is_announced);
    let mut tailnet: Option<TailnetListener> = None;
    // The local Tailscale's word that something may have changed, for as long as the
    // listener stays bound: a reason to ask for this computer's addresses now and not at
    // the next timed pass. It carries nothing, and the timed pass goes on without it.
    let mut tailnet_changes: Option<rdx_session::Changes> = None;
    // Whether a tick asks for a refresh that was not started yet, and whether the refresh
    // under way is a timed one. One that a tick caused and that gets no answer is no
    // failure of the listener's (`TailnetListener::tick_refresh_failed`), and it leaves the
    // timed pass where it was.
    let mut has_tick = false;
    let mut is_timed_refresh = true;
    let mut refresh_at = Instant::now();
    let mut inventory_at = Instant::now();
    enum TailnetUpdate {
        Bound(std::result::Result<Box<TailnetListener>, rdx_session::Error>),
        Refreshed(std::result::Result<rdx_session::TailnetRefresh, rdx_session::Error>),
    }
    let mut refusal_said = None;
    let mut source_said = None;
    let mut refresh: Option<tokio::task::JoinHandle<TailnetUpdate>> = None;
    let mut tailnet_bind_failures = 0u32;
    let mut tailnet_io_errors = 0u32;
    let mut tailnet_backoff_until: Option<Instant> = None;
    let mut permission_epoch = shared.permission.lock().unwrap().epoch;
    let mut invitation_requests = InvitationRequests::default();
    let result = loop {
        if shared.stopping() {
            break Ok(());
        }
        if lan.poll(shared.occupied.load(Ordering::Acquire)).await {
            log_lifecycle(&format!("lan_hosting state={}", lan.state_word()));
            // What the host listens on may have changed, and commands read that here.
            inventory_at = Instant::now();
        }
        if lan.take_left_announced() {
            // The host stopped listening on LAN and may still be announced there. The line
            // names nothing of this computer.
            log_lifecycle("lan_hosting announcement=not_withdrawn");
        }
        if let Some(media) = &mut media {
            let bound = tailnet
                .as_ref()
                .and_then(|listener| listener.bound_addrs().ok());
            let own: Vec<_> = bound.iter().flatten().map(|address| address.ip()).collect();
            media.poll(&own).await;
        }
        if let Some(opened) = identity_retry.as_mut().and_then(IdentityRetry::poll) {
            identity_retry = None;
            let key = serves_direct.then(|| opened.public_key());
            rdx_session::access::note_host_key(instance, key);
            eprintln!("{}", crate::identity_retry::OPENED);
            log_lifecycle("host_identity state=opened");
            identity = Some(opened);
        }
        let store_key = lan.owner().map(|owner| owner.public_key());
        if identity
            .as_ref()
            .is_some_and(|held| !keeps_identity(held, store_key))
        {
            identity = None;
            rdx_session::access::note_host_key(instance, None);
            eprintln!("{IDENTITY_CHANGED}");
            log_lifecycle("host_identity fault=key_changed");
        }
        // What the host says of itself goes by the answer it gives a desktop request now.
        shared.serve(serves_now(serves_direct, identity.as_ref()));
        let epoch = shared.permission.lock().unwrap().epoch;
        if epoch != permission_epoch || shared.control.restart_preparing() {
            if let Some(listener) = &mut tailnet {
                listener.cancel_admissions();
            }
            lan.cancel_admissions();
            permission_epoch = epoch;
        }
        if refresh.as_ref().is_some_and(|task| task.is_finished()) {
            match refresh.take().unwrap().await {
                Ok(TailnetUpdate::Bound(Ok(mut listener))) => {
                    say_tailscale_source(&mut source_said, listener.tailscale_source());
                    say_held_addresses(&mut listener);
                    tailnet_changes = Some(listener.changes());
                    refresh_at = Instant::now()
                        + rdx_host::tailscale_policy::tailnet_refresh_interval(
                            listener.has_live_changes(),
                        );
                    tailnet = Some(*listener);
                    tailnet_bind_failures = 0;
                    tailnet_io_errors = 0;
                    tailnet_backoff_until = None;
                    // A refusal that comes back after this is said again.
                    refusal_said = None;
                }
                Ok(TailnetUpdate::Refreshed(Ok(addresses))) => {
                    if tailnet.as_mut().is_none_or(|listener| {
                        listener.apply_refresh(addresses, PUBLIC_PORT).is_err()
                    }) {
                        tailnet = None;
                    }
                    if let Some(listener) = &mut tailnet {
                        say_held_addresses(listener);
                    }
                }
                // A lone failed identity poll must not tear down a working listener.
                Ok(TailnetUpdate::Refreshed(Err(error))) => {
                    let failed = |listener: &mut TailnetListener| {
                        if is_timed_refresh {
                            listener.refresh_failed(error)
                        } else {
                            listener.tick_refresh_failed(error)
                        }
                    };
                    if tailnet
                        .as_mut()
                        .is_none_or(|listener| failed(listener).is_err())
                    {
                        tailnet = None;
                    }
                }
                Ok(TailnetUpdate::Bound(Err(_))) => {
                    tailnet = None;
                    tailnet_bind_failures = tailnet_bind_failures.saturating_add(1);
                    say_refused_tailscale(&mut refusal_said).await;
                }
                Err(_) => tailnet = None,
            }
            if tailnet.is_none() {
                tailnet_changes = None;
                has_tick = false;
                tailnet_io_errors = 0;
                tailnet_backoff_until = None;
            }
            inventory_at = Instant::now();
        }
        let is_due = Instant::now() >= refresh_at;
        if (is_due || has_tick) && refresh.is_none() {
            is_timed_refresh = is_due;
            has_tick = false;
            refresh = Some(match &tailnet {
                Some(listener) => {
                    let request = listener.refresh_request();
                    tokio::spawn(async move {
                        TailnetUpdate::Refreshed(
                            tokio::time::timeout(
                                rdx_host::tailscale_policy::TAILNET_REFRESH_TIMEOUT,
                                request,
                            )
                            .await
                            .unwrap_or(Err(rdx_session::Error::HandshakeTimeout)),
                        )
                    })
                }
                None => tokio::spawn(async {
                    TailnetUpdate::Bound(
                        tokio::time::timeout(
                            rdx_host::tailscale_policy::TAILNET_REFRESH_TIMEOUT,
                            TailnetListener::bind(PUBLIC_PORT),
                        )
                        .await
                        .unwrap_or(Err(rdx_session::Error::HandshakeTimeout))
                        .map(Box::new),
                    )
                }),
            });
            // Polling continues while Tailscale is absent or still starting, but backs off.
            // A refresh that a tick asked for does not move the timed pass.
            if is_timed_refresh {
                refresh_at = Instant::now()
                    + match &tailnet {
                        Some(listener) => rdx_host::tailscale_policy::tailnet_refresh_interval(
                            listener.has_live_changes(),
                        ),
                        None => TailnetListener::bind_retry_delay(tailnet_bind_failures),
                    };
            }
        }
        if Instant::now() >= inventory_at {
            let tailnet_addresses = tailnet
                .as_ref()
                .and_then(|listener| listener.bound_addrs().ok())
                .unwrap_or_default();
            let excluded: Vec<_> = tailnet_addresses
                .iter()
                .map(|address| address.ip())
                .collect();
            lan.refresh(&excluded, PUBLIC_PORT).await;
            let lan_addresses = lan.bound_addrs();
            shared.update(|status| {
                status.endpoints = tailnet_addresses
                    .iter()
                    .map(|address| HostEndpoint {
                        transport: HostTransport::Tailscale,
                        address: *address,
                    })
                    .chain(lan_addresses.iter().map(|address| HostEndpoint {
                        transport: HostTransport::Lan,
                        address: *address,
                    }))
                    .take(32)
                    .collect();
                status.address = status
                    .endpoints
                    .first()
                    .map(|endpoint| endpoint.address.to_string());
                status.listener = if status.endpoints.is_empty() {
                    "starting"
                } else {
                    "listening"
                }
                .into();
            });
            inventory_at = Instant::now() + Duration::from_secs(3);
        }
        if let Some(request) = shared.control.take_invitation_request() {
            if !shared.admission_blocked()
                && !lan.is_delivering()
                && invitation_requests.accept(&request.nonce, Instant::now())
            {
                lan.invite(request).await;
            }
        }
        // A request to forget a device waits where it is while the store is being opened, as
        // it did when the store was opened before this loop: the host does the revoke once
        // it has the store. Only a host that has none says so.
        let is_store_pending = lan.is_store_pending();
        let forget = shared
            .control
            .take_forget_request_if(|request| crate::lan_forget::is_due(request, is_store_pending));
        match forget {
            // It waited for the store for as long as its command leaves it. Dropped, it is
            // told that nothing was forgotten, and nothing is once the store is open.
            Some(request) if is_store_pending => drop(request),
            Some(request) => {
                let owner = lan.owner().map(|owner| owner.as_ref());
                crate::lan_forget::answer(owner, request).await;
            }
            None => (),
        }
        // A reset of the daily pairing starts waits for the store in the same way.
        let reset = shared
            .control
            .take_starts_reset_if(|request| crate::lan_starts::is_due(request, is_store_pending));
        match reset {
            Some(request) if is_store_pending => drop(request),
            Some(request) => {
                let owner = lan.owner().map(|owner| owner.as_ref());
                crate::lan_starts::answer(owner, request).await;
            }
            None => (),
        }
        // Why a code closed is said before the report that it closed, for whoever asks then.
        shared.control.set_pairing_limit(lan.pairing_limit().await);
        let pairing = lan.pairing().await;
        shared.update(|status| status.pairing = pairing);
        if shared.control.restart_preparing() {
            lan.close_invitation().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            continue;
        }
        let tailnet_ready =
            tailnet.is_some() && tailnet_backoff_until.is_none_or(|until| Instant::now() >= until);
        let request = tokio::select! {
            result = async { tailnet.as_mut().unwrap().admit_next_signed(instance, identity.as_ref()).await }, if tailnet_ready => match result {
                Ok(intent) => {
                    tailnet_io_errors = 0;
                    tailnet_backoff_until = None;
                    Some(intent)
                }
                Err(rdx_session::Error::Io) => {
                    tailnet_io_errors = tailnet_io_errors.saturating_add(1);
                    if tailnet_io_errors >= TAILNET_IO_REBIND_THRESHOLD {
                        log_lifecycle("tailnet_listener fault=persistent_io_error action=rebind");
                        tailnet = None;
                        tailnet_changes = None;
                        has_tick = false;
                        tailnet_io_errors = 0;
                        tailnet_backoff_until = None;
                        refresh_at = Instant::now();
                        inventory_at = Instant::now();
                    } else {
                        tailnet_backoff_until =
                            Some(Instant::now() + tailnet_io_backoff(tailnet_io_errors));
                    }
                    None
                }
                Err(_) => {
                    tailnet_io_errors = 0;
                    tailnet_backoff_until = None;
                    None
                }
            },
            ingress = lan.next(instance) => match ingress {
                Ok(LanIngress::AuthenticatedIntent(intent)) => Some(intent),
                Ok(LanIngress::Timing(request)) => {
                    let answer = shared.unpaired_answer(serves_now(serves_direct, identity.as_ref()));
                    tokio::select! {
                        _ = request.respond(instance.clone(), answer) => {}
                        () = wait_for_stop(shared) => {}
                    }
                    None
                }
                Ok(LanIngress::PairingHandled(_)) => None,
                Err(error) => {
                    if lan.fail(&error) {
                        log_lifecycle(&format!("lan_hosting state={}", lan.state_word()));
                        inventory_at = Instant::now();
                    }
                    None
                }
            },
            _ = async { tailnet_changes.as_mut().unwrap().changed().await }, if tailnet_changes.is_some() => {
                has_tick = true;
                None
            },
            _ = tokio::time::sleep(Duration::from_millis(20)) => None,
        };
        let Some(request) = request else {
            continue;
        };
        match request {
            AuthenticatedIntent::Status(request)
                if request.is_apps() && lists_apps(serves_direct) =>
            {
                answer_apps(request, &apps_answering);
            }
            // A host that is stopping or about to restart takes no picture and answers as for a
            // status, which tells the peer there is none.
            AuthenticatedIntent::Status(request)
                if request.is_thumbnail() && !shared.admission_blocked() =>
            {
                let status = shared.remote_status(serves_now(serves_direct, identity.as_ref()));
                crate::thumbnail::answer(request, status, log_lifecycle);
            }
            AuthenticatedIntent::Status(request) if request.maintenance().is_some() => {
                crate::maintenance::answer(request, instance.clone());
            }
            AuthenticatedIntent::Status(request) => {
                let status = shared.remote_status(serves_now(serves_direct, identity.as_ref()));
                tokio::select! {
                    _ = request.status(status) => {}
                    () = wait_for_stop(shared) => {}
                }
            }
            AuthenticatedIntent::Desktop(request) => {
                let permission_epoch = {
                    let gate = *shared
                        .permission
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    if !gate.open() || shared.admission_blocked() {
                        drop(request);
                        continue;
                    }
                    gate.epoch
                };
                let mut reservation = match OccupancyReservation::acquire(&shared.occupied) {
                    Some(reservation) => reservation,
                    None => {
                        let is_same_peer = shared
                            .active_peer
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .as_ref()
                            == Some(request.peer_identity());
                        if !is_same_peer {
                            tokio::select! {
                                _ = request.busy() => {}
                                () = wait_for_admission_blocked(shared) => {}
                            }
                            continue;
                        }
                        shared.replace_session.store(true, Ordering::Release);
                        let deadline = Instant::now() + SAME_PEER_TAKEOVER_WAIT;
                        let acquired = loop {
                            if shared.admission_blocked() {
                                break None;
                            }
                            let gate = *shared
                                .permission
                                .lock()
                                .unwrap_or_else(|error| error.into_inner());
                            if !gate.open() {
                                break None;
                            }
                            if let Some(reservation) =
                                OccupancyReservation::acquire(&shared.occupied)
                            {
                                break Some(reservation);
                            }
                            if Instant::now() >= deadline {
                                break None;
                            }
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        };
                        shared.replace_session.store(false, Ordering::Release);
                        let Some(reservation) = acquired else {
                            if !shared.admission_blocked() {
                                tokio::select! {
                                    _ = request.busy() => {}
                                    () = wait_for_admission_blocked(shared) => {}
                                }
                            }
                            continue;
                        };
                        reservation
                    }
                };
                reservation.with_peer(&shared.active_peer, request.peer_identity().clone());
                if shared.admission_blocked() {
                    drop(request);
                    continue;
                }
                shared.update(|status| status.occupancy = "admitting".into());
                // Opened before the answer, so that the host does not say `off` while a
                // session it answered `audio` or `microphone` has not gone by that.
                let sound = shared.sound.open();
                let mic_session = shared.mic.open();
                let service = desktop_service(serves_direct, identity.as_ref(), true, true);
                let admission = tokio::select! {
                    result = request.desktop(&service) => Some(result),
                    () = wait_for_admission_blocked(shared) => None,
                };
                match admission {
                    Some(Ok(session)) => {
                        let current = *shared
                            .permission
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        if !current.open()
                            || current.epoch != permission_epoch
                            || shared.admission_blocked()
                        {
                            let mut session = session;
                            let _ = session.close().await;
                            shared.update(|status| reservation.release(status));
                            continue;
                        }
                        // Noted here, before the session is handed on: turning LAN hosting
                        // off has to end a session that was let in and is not started yet.
                        lan.admitted(&session);
                        if let Err(error) = admitted.try_send(AdmittedDesktop {
                            session,
                            permission_epoch,
                            reservation,
                            sound,
                            mic: mic_session,
                        }) {
                            let admitted = match error {
                                mpsc::TrySendError::Full(admitted)
                                | mpsc::TrySendError::Disconnected(admitted) => admitted,
                            };
                            let AdmittedDesktop {
                                mut session,
                                reservation,
                                ..
                            } = admitted;
                            let _ = session.close().await;
                            shared.update(|status| reservation.release(status));
                            break Err("session_handoff_failed");
                        }
                    }
                    Some(Err(_)) | None => {
                        shared.update(|status| reservation.release(status));
                    }
                }
            }
        }
    };
    if result.is_err() {
        shared.control.request_stop();
    }
    if let Some(task) = refresh {
        task.abort();
        let _ = task.await;
    }
    audio.abort();
    let _ = audio.await;
    mic.abort();
    let _ = mic.await;
    drop(tailnet);
    let lan = lan.stop();
    shared.update(|status| {
        status.listener = "stopping".into();
        status.endpoints.clear();
        status.address = None;
        status.pairing = PairingAvailability::Closed;
    });
    lan.finish(|| shared.occupied.load(Ordering::Acquire)).await;
    // The devices refused in the last minute wait for a timer that ends with this runtime.
    rdx_session::access::flush(NAMES_SAVE_WAIT).await;
    result
}

impl Host {
    /// Answers a command that asked for the permission setup window, from a fresh read of
    /// the permissions. Runs on the main thread, before the view the window is drawn from.
    fn answer_permission_setup(&mut self) {
        let Some(request) = self.shared.control.take_permission_setup() else {
            return;
        };
        self.observe_permissions();
        let shown = self.setup.show_for_request();
        let _ = request.respond(shown);
    }

    fn observe_permissions(&mut self) {
        let raw = observe_permissions();
        self.setup.observe(raw);
        let required = raw.required();
        let revoked = {
            let mut gate = self
                .shared
                .permission
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            gate.observe(required)
        };
        self.shared.update(|status| {
            status.screen_capture = grant_state(required.screen).into();
            status.accessibility = grant_state(raw.accessibility).into();
            status.event_posting = grant_state(raw.event_posting).into();
            status.permission_phase = self.setup.local_phase();
        });
        if revoked {
            if let Some(session) = &mut self.session {
                session.stop();
            }
            self.shared.update(|status| {
                status.occupancy = if self.session.is_some() {
                    "draining"
                } else if self.shared.occupied.load(Ordering::Acquire) {
                    "admitting"
                } else {
                    "vacant"
                }
                .into();
                status.desktop = "verification_pending".into();
            });
        } else if required.screen == Grant::Granted && required.input == Grant::Granted {
            self.shared.update(|status| {
                if !self.shared.occupied.load(Ordering::Acquire) {
                    status.occupancy = "vacant".into();
                }
            });
        }
    }

    fn tick(&mut self) -> u32 {
        if let Some(milliseconds) = self.tick_gap.poll(Instant::now()) {
            log_lifecycle(&format!("main_thread stalled_ms={milliseconds}"));
        }
        if TERMINATE.load(Ordering::Acquire) {
            self.shared.control.request_stop();
        }
        self.observe_recovery();
        crate::startup::answer_registration_read();
        if self.shared.control.has_pending_native_adoption() {
            self.shared
                .control
                .process_native_adoption(crate::startup::native_hosting_allowed());
        }
        if Instant::now() >= self.next_permission_check {
            self.next_permission_check = Instant::now() + Duration::from_secs(1);
            if self.shared.control.native_lifetime() && crate::startup::native_hosting_withdrawn() {
                self.shared.control.request_stop();
            }
            self.observe_permissions();
        }
        // Before the returns below: a host that is stopping and never reaches the end of the
        // tick still says what it waits on.
        self.log_stop_progress();
        if self.shared.stopping() {
            if let Some(session) = &mut self.session {
                session.stop_with_host();
            }
        } else if let Some(session) = &mut self.session {
            if self.shared.replace_session.swap(false, Ordering::AcqRel) {
                session.stop();
            }
        }
        // Before an owner's session is started: one admitted since the last tick ends the
        // guest's capture here.
        self.turn_guest();
        if self.session.is_none() {
            if let Some(admitted) = self.next_admitted() {
                self.observe_permissions();
                let gate = *self
                    .shared
                    .permission
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if !gate.open()
                    || gate.epoch != admitted.permission_epoch
                    || self.shared.admission_blocked()
                    || self.shared.replace_session.swap(false, Ordering::AcqRel)
                {
                    self.shared
                        .update(|status| admitted.reservation.release(status));
                    return 0;
                }
                if self.shared.stopping() {
                    drop(admitted);
                    return 0;
                }
                let AdmittedDesktop {
                    session,
                    reservation,
                    sound,
                    mic,
                    ..
                } = admitted;
                let peer = ConnectedPeer::of(session.peer_identity());
                let joined = rdx_session::access::JoinedPeer::of(&session);
                match SessionOwner::start(session, &self.shared.routes, sound, mic) {
                    Ok(mut owner) => {
                        reservation.commit();
                        self.generation += 1;
                        self.peer = Some(peer);
                        self.peer_session = rdx_session::access::note_joined(
                            self.shared.control.instance(),
                            joined,
                        );
                        if self.shared.stopping() {
                            owner.stop_with_host();
                        } else if self.shared.admission_blocked()
                            || self.shared.replace_session.swap(false, Ordering::AcqRel)
                        {
                            owner.stop();
                        }
                        self.session = Some(owner);
                    }
                    Err(error) => {
                        self.failure = Some(error);
                        self.shared.control.request_stop();
                    }
                }
            }
        }
        let mut attention = {
            let snapshot = self
                .shared
                .snapshot
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            snapshot.screen_capture != "granted"
                || snapshot.accessibility != "granted"
                || snapshot.event_posting != "granted"
        };
        if let Some(session) = &mut self.session {
            let progress = session.tick();
            let watched = match progress {
                SessionProgress::Draining => Some("draining"),
                SessionProgress::CleanupUncertain(_) => Some("cleanup_uncertain"),
                _ => None,
            };
            self.uncertain = match progress {
                SessionProgress::CleanupUncertain(uncertainty) => Some(uncertainty),
                _ => None,
            };
            if self.uncertain.is_none() {
                self.uncertain_since = None;
            }
            match watched {
                Some(state) => {
                    let now = Instant::now();
                    let watchdog = self
                        .watchdog
                        .get_or_insert_with(|| Watchdog::new(state, now));
                    if let Some(seconds) = watchdog.poll(state, now) {
                        log_lifecycle(&watchdog_line(
                            state,
                            seconds,
                            session.diagnostics(),
                            self.uncertain,
                            self.recovery,
                        ));
                    }
                }
                None => self.watchdog = None,
            }
            match progress {
                SessionProgress::Active {
                    captured,
                    input_ready,
                } => self.shared.update(|status| {
                    status.occupancy = "in_use".into();
                    status.session = self.peer_session;
                    status.desktop = if captured && input_ready {
                        "capture_observed_input_ready"
                    } else if captured {
                        "capture_observed"
                    } else {
                        "verification_pending"
                    }
                    .into();
                }),
                SessionProgress::Draining => self
                    .shared
                    .update(|status| status.occupancy = "draining".into()),
                SessionProgress::CleanupUncertain(uncertainty) => {
                    attention = true;
                    let since = *self.uncertain_since.get_or_insert_with(Instant::now);
                    let control = &self.shared.control;
                    let stop_requested = control.stopping() && !control.restarting();
                    match uncertain_step(
                        uncertainty,
                        stop_requested,
                        self.recovery,
                        since.elapsed(),
                    ) {
                        UncertainStep::Hold => {
                            self.shared.control.request_stop();
                            self.shared
                                .update(|status| status.occupancy = "cleanup_uncertain".into());
                            self.shared.control.finish(false);
                        }
                        UncertainStep::Wait => self
                            .shared
                            .update(|status| status.occupancy = "cleanup_uncertain".into()),
                        UncertainStep::Recover => {
                            self.shared
                                .update(|status| status.occupancy = "cleanup_uncertain".into());
                            self.recovery = if crate::startup::prepare_restart(control).is_ok() {
                                log_lifecycle("capture_recovery started");
                                Recovery::Preparing
                            } else {
                                log_lifecycle("capture_recovery refused");
                                Recovery::Refused
                            };
                        }
                        UncertainStep::Exit => {
                            exit_capture_unconfirmed(&self.shared, self.generation)
                        }
                    }
                }
                SessionProgress::Finished { operation_failed } => {
                    let ended = match self.session.take().unwrap().finish() {
                        Ok(ended) => ended,
                        Err(owner) => {
                            self.session = Some(owner);
                            self.shared.control.request_stop();
                            self.shared
                                .update(|status| status.occupancy = "cleanup_uncertain".into());
                            self.shared.control.finish(false);
                            return 2;
                        }
                    };
                    self.peer = None;
                    self.peer_session = None;
                    rdx_session::access::note_left(self.shared.control.instance());
                    if let Some(end) = ended.access {
                        log_lifecycle(&format!("session access_ended reason={}", end.word()));
                    }
                    let failed = is_operation_failed(operation_failed, &ended);
                    let permissions_open = self
                        .shared
                        .permission
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .open();
                    self.shared.update(|status| {
                        status.occupancy = "vacant".into();
                        status.desktop = if permissions_open && failed {
                            "operation_failed"
                        } else {
                            "verification_pending"
                        }
                        .into();
                    });
                    println!(
                        "{}",
                        serde_json::json!({"schema_version":1,"kind":"session_closed",
                        "generation":self.generation,"cleanup":"confirmed","operation_failed":failed})
                    );
                    *self
                        .shared
                        .active_peer
                        .lock()
                        .unwrap_or_else(|error| error.into_inner()) = None;
                    self.shared.occupied.store(false, Ordering::Release);
                    attention |= operation_failed;
                }
            }
        }
        if self.session.is_none() {
            self.uncertain = None;
            self.uncertain_since = None;
            self.watchdog = None;
        }
        if self
            .network
            .as_ref()
            .is_some_and(|worker| worker.is_finished())
        {
            let result = self
                .network
                .take()
                .unwrap()
                .join()
                .map_err(|_| "network_panicked")
                .and_then(|value| value);
            if let Err(error) = result {
                self.failure = Some(error);
                self.shared.control.request_stop();
            } else if !self.shared.control.restarting() {
                self.shared.control.request_stop();
            }
        }
        if self.network.is_none()
            && self.session.is_none()
            && self.guest_finished()
            && !self.shared.occupied.load(Ordering::Acquire)
        {
            self.shared.update(|status| {
                status.listener = if self.failure.is_some() {
                    "failed"
                } else {
                    "stopped"
                }
                .into();
                status.occupancy = "vacant".into();
            });
            if self.shared.control.finish(true) {
                return 1;
            }
            if self.shared.control.stop_fence_failed() {
                self.failure = Some("stop_intent_unconfirmed");
                self.shared
                    .update(|status| status.occupancy = "cleanup_uncertain".into());
            }
            return 0;
        }
        u32::from(attention) << 1
    }
}

impl Host {
    /// The owner's next admitted session, unless a guest's capture still holds the screen:
    /// then it waits here, and the network loop admits no other while it holds the mark.
    fn next_admitted(&mut self) -> Option<AdmittedDesktop> {
        let admitted = self
            .waiting
            .take()
            .or_else(|| self.incoming.try_recv().ok())?;
        if self.guest_holds_screen() {
            self.waiting = Some(admitted);
            return None;
        }
        Some(admitted)
    }

    #[cfg(feature = "guest-links")]
    fn turn_guest(&mut self) {
        if self.shared.stopping() {
            self.guest.stop();
        }
        self.guest.turn();
    }

    #[cfg(not(feature = "guest-links"))]
    fn turn_guest(&mut self) {}

    #[cfg(feature = "guest-links")]
    fn guest_holds_screen(&self) -> bool {
        self.guest.holds_screen()
    }

    #[cfg(not(feature = "guest-links"))]
    fn guest_holds_screen(&self) -> bool {
        false
    }

    #[cfg(feature = "guest-links")]
    fn guest_finished(&self) -> bool {
        self.guest.is_finished()
    }

    #[cfg(not(feature = "guest-links"))]
    fn guest_finished(&self) -> bool {
        true
    }

    /// Says in the log that a stop was seen and, while it stays unfinished, what it waits
    /// on, so a stop that a command could not confirm leaves its reason here. A restart is a
    /// stop for these lines.
    fn log_stop_progress(&mut self) {
        if !self.shared.stopping() {
            return;
        }
        let now = Instant::now();
        if self.stop_watch.is_none() {
            log_lifecycle("stop requested");
            self.stop_watch = Some(StopWatch::new(now));
            return;
        }
        let Some(seconds) = self.stop_watch.as_mut().and_then(|watch| watch.poll(now)) else {
            return;
        };
        let on = stop_wait_on(
            self.session.is_some(),
            !self.guest_finished(),
            self.network.is_some(),
            self.shared.occupied.load(Ordering::Acquire),
        );
        log_lifecycle(&format!("stop waiting seconds={seconds} on={on}"));
    }

    /// Follows the restart path and logs whether this host could recover a stuck capture,
    /// at start and whenever that changes (adoption by `host --detach` makes a terminal
    /// host native).
    fn observe_recovery(&mut self) {
        let control = &self.shared.control;
        self.recovery = next_recovery(
            self.recovery,
            control.native_lifetime(),
            control.restart_attempted(),
            control.restart_preparing(),
            control.restarting(),
        );
        if control.stopping() {
            return;
        }
        let line = capture_recovery_line(control.native_lifetime(), control.restart_attempted());
        if self.recovery_line != Some(line) {
            self.recovery_line = Some(line);
            log_lifecycle(line);
        }
    }

    fn update_setup_phase(&mut self) {
        if self.shared.control.restart_preparation_failed() {
            self.setup.restart = SetupRestart::Failed;
        }
        let cleanup_uncertain = self
            .shared
            .snapshot
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .occupancy
            == "cleanup_uncertain";
        let phase = if cleanup_uncertain {
            SetupPhase::CleanupUncertain
        } else if self.shared.control.restarting() {
            SetupPhase::Restarting
        } else if self.shared.stopping() {
            SetupPhase::Stopping
        } else if self.shared.control.restart_preparing() {
            SetupPhase::RestartPreparing
        } else {
            SetupPhase::Active
        };
        self.setup
            .update_phase(phase, self.shared.control.native_lifetime());
        self.shared
            .update(|status| status.permission_phase = self.setup.local_phase());
    }

    fn permission_view(&mut self) -> PermissionView {
        let mut view = self.setup.view(
            self.shared.control.native_lifetime(),
            self.shared.stopping(),
        );
        let is_check_asked = std::mem::take(&mut self.setup.is_check_asked);
        let check = {
            let snapshot = self.shared.snapshot.lock();
            let snapshot = snapshot.unwrap_or_else(|error| error.into_inner());
            local_network_check(is_check_asked, view.visible != 0, &snapshot.endpoints)
        };
        match check {
            LocalNetworkCheck::None => {}
            LocalNetworkCheck::First => self.local_network.begin(),
            // "Check again" asks macOS again at once: the person pressed it to see the
            // answer now.
            LocalNetworkCheck::Now => self.local_network.check_now(),
        }
        view.local_network = local_network_row(self.local_network.answer(None));
        view
    }
}

extern "C" fn tick(context: *mut c_void, view: *mut PermissionView) -> u32 {
    let host = unsafe { &mut *context.cast::<Host>() };
    let flags = host.tick();
    host.update_setup_phase();
    host.answer_permission_setup();
    unsafe { *view = host.permission_view() };
    let guest_links = host
        .shared
        .snapshot
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .guest_links;
    #[cfg(feature = "guest-links")]
    let (is_web_session, guest_mic_live) = (host.guest.web_session(), host.guest.mic_active());
    #[cfg(not(feature = "guest-links"))]
    let (is_web_session, guest_mic_live) = (false, false);
    let is_mic_live = host
        .session
        .as_ref()
        .is_some_and(SessionOwner::is_mic_active)
        || guest_mic_live;
    flags
        | session_flags(host.peer)
        | capture_flags(host.uncertain, host.recovery)
        | stop_flags(host.shared.stopping())
        | guest_flags(guest_links)
        | web_flags(is_web_session)
        | mic_flags(is_mic_live)
}

extern "C" fn permission_action(
    context: *mut c_void,
    action: u32,
    view: *mut PermissionView,
) -> u32 {
    let host = unsafe { &mut *context.cast::<Host>() };
    host.update_setup_phase();
    host.observe_permissions();
    let (effect, stop) = host.setup.action(
        action,
        host.shared.control.native_lifetime(),
        host.shared.stopping(),
    );
    if stop {
        host.shared.control.request_stop();
        host.update_setup_phase();
    }
    let effect = if effect == PermissionEffect::Restart {
        if crate::startup::prepare_restart(&host.shared.control).is_err() {
            host.setup.restart = SetupRestart::Failed;
        }
        host.update_setup_phase();
        PermissionEffect::None
    } else {
        effect
    };
    host.shared
        .update(|status| status.permission_phase = host.setup.local_phase());
    unsafe { *view = host.permission_view() };
    effect as u32
}

extern "C" fn stop(context: *mut c_void) {
    let host = unsafe { &mut *context.cast::<Host>() };
    host.shared.control.request_stop();
}

/// Ends the current viewer session while hosting continues.
extern "C" fn disconnect(context: *mut c_void) {
    let host = unsafe { &mut *context.cast::<Host>() };
    if let Some(session) = &mut host.session {
        session.stop();
    }
}

extern "C" {
    fn rdx_video_installation_allowed() -> i32;
    fn rdx_run_host_app(
        context: *mut c_void,
        tick: extern "C" fn(*mut c_void, *mut PermissionView) -> u32,
        action: extern "C" fn(*mut c_void, u32, *mut PermissionView) -> u32,
        stop: extern "C" fn(*mut c_void),
        disconnect: extern "C" fn(*mut c_void),
    ) -> i32;
    fn rdx_host_app_set_notice_words(
        title: *const std::ffi::c_char,
        pill: *const std::ffi::c_char,
        minimize: *const std::ffi::c_char,
        disconnect: *const std::ffi::c_char,
        details: *const *const std::ffi::c_char,
        disconnects: *const u8,
        count: u32,
    );
    fn rdx_host_app_set_notice_mic_words(
        title_with_mic: *const std::ffi::c_char,
        pill_with_mic: *const std::ffi::c_char,
        details_with_mic: *const *const std::ffi::c_char,
        count: u32,
    );
    fn rdx_host_app_set_mic_words(menu_mic_live: *const std::ffi::c_char);
    #[cfg(feature = "guest-links")]
    fn rdx_host_app_set_guest_words(
        title: *const std::ffi::c_char,
        view_only: *const std::ffi::c_char,
        input: *const std::ffi::c_char,
        sound: *const std::ffi::c_char,
        input_sound: *const std::ffi::c_char,
    );
}

/// Gives the menu-bar app the words of the notice it shows while this screen is viewed,
/// before it runs.
fn set_notice_words() {
    use rdx_words::viewing::{self, Viewer};
    let details = Viewer::ALL.map(|viewer| std::ffi::CString::new(viewing::detail(viewer)));
    let disconnects = Viewer::ALL.map(|viewer| u8::from(viewer.can_disconnect()));
    let words = [
        viewing::TITLE,
        viewing::PILL,
        viewing::MINIMIZE,
        viewing::DISCONNECT,
    ]
    .map(std::ffi::CString::new);
    let (
        [Ok(title), Ok(pill), Ok(minimize), Ok(disconnect)],
        [Ok(d0), Ok(d1), Ok(d2), Ok(d3), Ok(d4)],
    ) = (words, details)
    else {
        return;
    };
    let details = [&d0, &d1, &d2, &d3, &d4].map(|line| line.as_ptr());
    // SAFETY: main thread; the app copies the words before this returns.
    unsafe {
        rdx_host_app_set_notice_words(
            title.as_ptr(),
            pill.as_ptr(),
            minimize.as_ptr(),
            disconnect.as_ptr(),
            details.as_ptr(),
            disconnects.as_ptr(),
            details.len() as u32,
        )
    };
    let mic_details =
        Viewer::ALL.map(|viewer| std::ffi::CString::new(viewing::detail_with_mic(viewer, true)));
    let mic_words = [
        viewing::TITLE_WITH_MIC,
        viewing::PILL_WITH_MIC,
        rdx_words::mic::HOST_MENU_MIC_LIVE,
    ]
    .map(std::ffi::CString::new);
    if let (
        [Ok(mic_title), Ok(mic_pill), Ok(menu_mic_live)],
        [Ok(m0), Ok(m1), Ok(m2), Ok(m3), Ok(m4)],
    ) = (mic_words, mic_details)
    {
        let mic_detail_ptrs = [&m0, &m1, &m2, &m3, &m4].map(|line| line.as_ptr());
        // SAFETY: main thread; the app copies the words before returning.
        unsafe {
            rdx_host_app_set_notice_mic_words(
                mic_title.as_ptr(),
                mic_pill.as_ptr(),
                mic_detail_ptrs.as_ptr(),
                mic_detail_ptrs.len() as u32,
            );
            rdx_host_app_set_mic_words(menu_mic_live.as_ptr());
        }
    }
}

/// Gives the menu-bar app its words for a guest that is in, before it runs.
#[cfg(feature = "guest-links")]
fn set_guest_words() {
    let [view_only, input, sound, input_sound] = guest_menu_lines();
    let words = [
        rdx_words::guest::MENU_TITLE.to_owned(),
        view_only,
        input,
        sound,
        input_sound,
    ]
    .map(std::ffi::CString::new);
    if let [Ok(title), Ok(view_only), Ok(input), Ok(sound), Ok(input_sound)] = words {
        // SAFETY: main thread; the app copies the words.
        unsafe {
            rdx_host_app_set_guest_words(
                title.as_ptr(),
                view_only.as_ptr(),
                input.as_ptr(),
                sound.as_ptr(),
                input_sound.as_ptr(),
            )
        };
    }
}

/// The menu's line for a guest that is in, by what it may do: index 1 is input, 2 sound, as
/// the menu-bar app picks one by its tick's `HOST_GUEST_INPUT` and `HOST_GUEST_SOUND` bits.
#[cfg(feature = "guest-links")]
fn guest_menu_lines() -> [String; 4] {
    use rdx_words::guest::{menu_guest, GuestMay};
    [0, 1, 2, 3].map(|index| {
        menu_guest(GuestMay {
            input: index & 1 != 0,
            sound: index & 2 != 0,
        })
    })
}

pub fn run(bootstrap: &Path, nonce: &str) -> Result<()> {
    installation_allowed()?;
    let control =
        crate::startup::foreground(bootstrap, nonce).map_err(|_| "host_control_start_failed")?;
    run_control(control)
}

pub fn run_resume(bootstrap: &Path, nonce: &str) -> Result<()> {
    installation_allowed()?;
    let control = crate::startup::foreground_resume(bootstrap, nonce)
        .map_err(|_| "host_restart_admission_failed")?;
    run_control(control)
}

pub(crate) fn run_resumed_control(control: HostControl) -> Result<()> {
    installation_allowed()?;
    run_control(control)
}

pub fn run_native() -> Result<()> {
    installation_allowed()?;
    match crate::startup::automatic().map_err(|_| "startup_admission_failed")? {
        Some(control) => run_control(control),
        None => Ok(()),
    }
}

fn installation_allowed() -> Result<()> {
    if unsafe { rdx_video_installation_allowed() } != 1 {
        return Err("public_host_requires_stable_installed_bundle");
    }
    Ok(())
}

fn run_control(control: HostControl) -> Result<()> {
    TERMINATE.store(false, Ordering::Release);
    unsafe {
        libc::signal(
            libc::SIGTERM,
            terminate_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
        );
    }

    let observation = observe_permissions();
    let required = observation.required();
    let setup = PermissionSetup::new(
        observation,
        control.native_lifetime(),
        control.restart_attempted(),
    );
    let snapshot = HostSnapshot {
        screen_capture: grant_state(required.screen).into(),
        accessibility: grant_state(observation.accessibility).into(),
        event_posting: grant_state(observation.event_posting).into(),
        permission_phase: setup.local_phase(),
        desktop: "verification_pending".into(),
        ..HostSnapshot::default()
    };
    control.update(snapshot.clone());
    let shared = Arc::new(Shared {
        occupied: Arc::new(AtomicBool::new(false)),
        active_peer: Arc::new(Mutex::new(None)),
        replace_session: AtomicBool::new(false),
        permission: Mutex::new(PermissionGate { epoch: 1, required }),
        snapshot: Mutex::new(snapshot),
        availability: Mutex::new(Default::default()),
        unpaired: Mutex::new(Default::default()),
        control,
        routes: Routes::new(),
        sound: Sharing::new(),
        mic: MicAllowing::new(),
        serves_direct: AtomicBool::new(false),
    });
    let (admitted, incoming) = mpsc::sync_channel(1);
    let network_shared = Arc::clone(&shared);
    let network = thread::Builder::new()
        .name("rdx-host-admission".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| "runtime")?;
            let result = runtime.block_on(async {
                let result = listen(&network_shared, admitted).await;
                if result.is_err() {
                    network_shared.control.request_stop();
                    network_shared.update(|status| status.listener = "failed".into());
                    while network_shared.occupied.load(Ordering::Acquire) {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
                result
            });
            // A runtime that is just dropped waits for a save or a removal of a viewer's name
            // still going, however long the disk takes, and the host ends only once this
            // thread has. One left going keeps the store's owner until the process is gone.
            runtime.shutdown_timeout(NAMES_SAVE_WAIT);
            result
        })
        .map_err(|_| "network_start_failed")?;
    // One guest-link host for the process, which starts its service at the first request.
    #[cfg(feature = "guest-links")]
    let guest = {
        let reported = Arc::clone(&shared);
        set_guest_words();
        crate::guest_mac::GuestLinks::start(
            &shared.control,
            Arc::clone(&shared.occupied),
            Arc::clone(&shared.mic),
            Box::new(move |links| reported.update(|status| status.guest_links = links)),
        )
    };
    let mut host = Box::new(Host {
        shared,
        incoming,
        network: Some(network),
        session: None,
        peer: None,
        peer_session: None,
        generation: 0,
        failure: None,
        next_permission_check: Instant::now() + Duration::from_secs(1),
        setup,
        recovery: Recovery::Unavailable,
        recovery_line: None,
        uncertain: None,
        uncertain_since: None,
        watchdog: None,
        tick_gap: TickGap::default(),
        stop_watch: None,
        local_network: LocalNetworkWatch::new(),
        waiting: None,
        #[cfg(feature = "guest-links")]
        guest,
    });
    // The loop's tick answers a command that asks for the permission setup window.
    host.shared.control.serve_permission_setup();
    set_notice_words();
    let result = unsafe {
        rdx_run_host_app(
            (&mut *host as *mut Host).cast(),
            tick,
            permission_action,
            stop,
            disconnect,
        )
    };
    if result != 0 {
        host.shared.control.request_stop();
        while host.tick() & 1 == 0 {
            thread::sleep(Duration::from_millis(20));
        }
        return Err("host_app_failed");
    }
    host.failure.map_or(Ok(()), Err)
}

fn raw_grant(value: u8) -> Grant {
    match value {
        1 => Grant::Granted,
        0 => Grant::Missing,
        _ => Grant::Unknown,
    }
}

fn observe_permissions() -> RawPermissionObservation {
    let mut value = crate::native::Permissions::default();
    if unsafe { crate::native::rdx_permissions(&mut value) } != 0 {
        return RawPermissionObservation {
            screen: Grant::Unknown,
            accessibility: Grant::Unknown,
            event_posting: Grant::Unknown,
        };
    }
    RawPermissionObservation {
        screen: raw_grant(value.screen_capture),
        accessibility: raw_grant(value.accessibility),
        event_posting: raw_grant(value.event_posting),
    }
}

fn grant_state(grant: Grant) -> &'static str {
    match grant {
        Grant::Granted => "granted",
        Grant::Missing => "not_granted",
        Grant::Unknown => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listening(occupancy: &str, desktop: &str) -> HostSnapshot {
        HostSnapshot {
            listener: "listening".into(),
            screen_capture: "granted".into(),
            accessibility: "granted".into(),
            event_posting: "granted".into(),
            desktop: desktop.into(),
            occupancy: occupancy.into(),
            ..HostSnapshot::default()
        }
    }

    /// What a device that has not paired is told by this host after it noted `status`, of
    /// the parts that do not run with time, while it serves a `direct` session or not.
    fn told(
        unpaired: &mut UnpairedAvailability,
        status: &HostSnapshot,
        serves_direct: bool,
    ) -> (bool, u64) {
        let (status, is_held) = unpaired_input(status, serves_direct);
        unpaired.note(&status, is_held);
        let answer = unpaired.answer(&status, is_held);
        (answer.available, answer.availability.generation)
    }

    /// Any device on the network may ask the timing question, so a session's life as this
    /// host reports it, with the desktop it observed during the session, says nothing in the
    /// answer; the listener and the grants still do once no session holds the desktop.
    #[test]
    fn the_timing_answer_says_nothing_of_a_session_and_still_follows_the_host() {
        let mut unpaired = UnpairedAvailability::default();
        let vacant = listening("vacant", "verification_pending");
        let before = told(&mut unpaired, &vacant, true);
        assert!(before.0);
        for (occupancy, desktop) in [
            ("admitting", "verification_pending"),
            ("in_use", "verification_pending"),
            ("in_use", "capture_observed"),
            ("in_use", "capture_observed_input_ready"),
            ("draining", "capture_observed_input_ready"),
            ("vacant", "verification_pending"),
        ] {
            let status = listening(occupancy, desktop);
            assert_eq!(
                told(&mut unpaired, &status, true),
                before,
                "{occupancy} {desktop}"
            );
        }
        let mut stopping = listening("in_use", "capture_observed");
        stopping.listener = "stopping".into();
        assert_eq!(told(&mut unpaired, &stopping, true), (false, before.1 + 1));
        assert_eq!(told(&mut unpaired, &vacant, true), (true, before.1 + 2));
        let mut revoked = vacant.clone();
        revoked.event_posting = "not_granted".into();
        assert_eq!(told(&mut unpaired, &revoked, true), (false, before.1 + 3));
        assert_eq!(told(&mut unpaired, &vacant, true), (true, before.1 + 4));
        // A capture that may not have stopped is a fault of the host, which admits nobody
        // until it has recovered, however long that takes: not ready, as every list says.
        let uncertain = listening("cleanup_uncertain", "verification_pending");
        assert_eq!(told(&mut unpaired, &uncertain, true), (false, before.1 + 5));
    }

    /// A host runs only `direct` sessions (issue 402), so one that serves none now (a release
    /// host whose identity has not opened, a development host with Direct media turned off, a
    /// Mac without a hardware encoder) is available to no viewer: its status says that it
    /// serves none, not that its desktop was not checked, and a desktop that failed still says
    /// so. The answer to the timing question any device on the network may ask goes by it too,
    /// and it reads available again once it serves one.
    #[test]
    fn a_host_is_available_only_while_it_serves_a_direct_session() {
        let ready = listening("vacant", "verification_pending");
        assert!(wire_status(&ready, true).available());
        let serving_none = wire_status(&ready, false);
        assert!(!serving_none.available());
        assert_eq!(serving_none.desktop, "not_served");
        let failed = listening("vacant", "operation_failed");
        assert_eq!(wire_status(&failed, false).desktop, "operation_failed");
        let mut unpaired = UnpairedAvailability::default();
        let before = told(&mut unpaired, &ready, true);
        assert!(before.0);
        assert_eq!(told(&mut unpaired, &ready, false), (false, before.1 + 1));
        assert_eq!(told(&mut unpaired, &ready, true), (true, before.1 + 2));
    }

    fn observation(
        screen: Grant,
        accessibility: Grant,
        event_posting: Grant,
    ) -> RawPermissionObservation {
        RawPermissionObservation {
            screen,
            accessibility,
            event_posting,
        }
    }

    /// Removing the capability and forgetting a pairing are things the owner does to a host
    /// that works. Its lists must not say afterwards that capture or input failed. A lease
    /// that nothing renewed and a watch that stopped or was not run are nothing the owner
    /// did, and must not read as a close.
    #[test]
    fn a_session_that_the_access_rule_ended_is_no_failed_operation() {
        use rdx_session::access::AccessEnd::*;
        let stopped = Err("receive_signal");
        for (has_native_failed, worker, access, expected) in [
            (false, Ok(()), None, false),
            (false, stopped, None, true),
            (false, stopped, Some(NotGranted), false),
            (false, stopped, Some(IdentityLost), false),
            (false, stopped, Some(Unverifiable), false),
            (false, stopped, Some(LeaseWithdrawn), false),
            // The host took its LAN hosting down, or stopped: the pairing is kept, and
            // neither is a failed capture or input.
            (false, stopped, Some(LanHostingOff), false),
            (false, stopped, Some(LanStoreClosed), false),
            (false, stopped, Some(LeaseLapsed), true),
            (false, stopped, Some(WatchStopped), true),
            (false, stopped, Some(WatchStalled), true),
            (true, stopped, Some(NotGranted), true),
            (true, Ok(()), None, true),
        ] {
            let is_failed = is_operation_failed(has_native_failed, &SessionEnd { worker, access });
            assert_eq!(
                is_failed, expected,
                "{has_native_failed} {worker:?} {access:?}"
            );
        }
    }

    #[test]
    fn session_flags_report_connection_and_peer_transport_outside_shutdown_bits() {
        assert_eq!(session_flags(None), 0);
        let tailscale = session_flags(Some(ConnectedPeer::Tailscale));
        let lan = session_flags(Some(ConnectedPeer::PairedLan));
        assert_eq!(tailscale, HOST_SESSION_CONNECTED);
        assert_eq!(lan, HOST_SESSION_CONNECTED | HOST_SESSION_LAN_PEER);
        // Bits 0 and 1 are shutdown-confirmed and attention; session bits must not alias them.
        assert_eq!((tailscale | lan) & 0b11, 0);
    }

    #[test]
    fn invitation_replay_window_is_bounded_without_exhausting_native_host_lifetime() {
        let now = Instant::now();
        let mut requests = InvitationRequests::default();
        for index in 0..128 {
            let at = now + Duration::from_secs(index * 136);
            let nonce = format!("{index:064x}");
            assert!(requests.accept(&nonce, at));
            assert!(!requests.accept(&nonce, at + Duration::from_secs(134)));
        }
        assert_eq!(requests.0.len(), 1);
        let mut requests = InvitationRequests::default();
        for index in 0..64 {
            assert!(requests.accept(&format!("{index:064x}"), now));
        }
        assert!(!requests.accept(&"e".repeat(64), now));
        assert!(requests.accept(&"e".repeat(64), now + Duration::from_secs(135)));
    }

    /// "Check again" (action 0, `RDXPermissionRefresh`) asks the host to check the local
    /// network, no other action does, and nothing is asked of a host that stops.
    #[test]
    fn check_again_asks_for_a_check_of_the_local_network_and_nothing_else_does() {
        let missing = observation(Grant::Missing, Grant::Missing, Grant::Missing);
        for action in 0..=6 {
            let mut setup = PermissionSetup::new(missing, false, false);
            setup.action(action, false, false);
            assert_eq!(setup.is_check_asked, action == 0, "action {action}");
        }
        let mut stopping = PermissionSetup::new(missing, false, false);
        stopping.action(0, false, true);
        assert!(
            !stopping.is_check_asked,
            "nothing is asked of a host that stops"
        );
    }

    /// The check begins where macOS would ask anyway or where the person can see the
    /// question: with the window on screen, or once the host listens on this network. A
    /// "Check again" checks at once there, and not at all with nothing shown and LAN off.
    #[test]
    fn the_host_checks_the_local_network_only_while_its_window_is_shown_or_it_hosts_on_lan() {
        use rdx_control::{HostEndpoint, HostTransport};
        use LocalNetworkCheck::{First, None, Now};
        let at = |transport| HostEndpoint {
            transport,
            address: "192.0.2.10:49379".parse().unwrap(),
        };
        let tailscale = [at(HostTransport::Tailscale)];
        let lan = [at(HostTransport::Tailscale), at(HostTransport::Lan)];
        for (is_asked, is_shown, endpoints, expected) in [
            (false, false, &[][..], None),
            (false, false, &tailscale[..], None),
            (false, false, &lan[..], First),
            (false, true, &[][..], First),
            (false, true, &tailscale[..], First),
            (true, false, &[][..], None),
            (true, false, &tailscale[..], None),
            (true, false, &lan[..], Now),
            (true, true, &[][..], Now),
        ] {
            assert_eq!(
                local_network_check(is_asked, is_shown, endpoints),
                expected,
                "{is_asked} {is_shown} {endpoints:?}"
            );
        }
    }

    /// The Local Network row says how the host's own check found things and gates nothing:
    /// allowed offers nothing, and off, not answered or not known offer System Settings,
    /// which the guide's one action opens while setup is active, and only then.
    #[test]
    fn the_local_network_row_says_what_the_check_found_and_only_opens_its_settings() {
        let row = |status, action| PermissionRow { status, action };
        for (answer, expected) in [
            (Some(LocalNetwork::Allowed), row(0, 0)),
            (Some(LocalNetwork::Denied), row(1, 2)),
            (None, row(2, 2)),
            (Some(LocalNetwork::Unanswered), row(3, 2)),
        ] {
            assert_eq!(local_network_row(answer), expected, "{answer:?}");
        }
        let missing = observation(Grant::Missing, Grant::Missing, Grant::Missing);
        let granted = observation(Grant::Granted, Grant::Granted, Grant::Granted);
        for observed in [missing, granted] {
            let mut setup = PermissionSetup::new(observed, false, false);
            let opened = (PermissionEffect::OpenLocalNetworkSettings, false);
            assert_eq!(setup.action(6, false, false), opened);
            assert_eq!(setup.attempted, [false; 3]);
            assert_eq!(
                setup.action(6, false, true),
                (PermissionEffect::None, false)
            );
            setup.update_phase(SetupPhase::Stopping, false);
            assert_eq!(
                setup.action(6, false, false),
                (PermissionEffect::None, false)
            );
        }
    }

    #[test]
    fn setup_initial_grants_skip_guide_and_requests() {
        let granted = observation(Grant::Granted, Grant::Granted, Grant::Granted);
        for native in [true, false] {
            let mut setup = PermissionSetup::new(granted, native, false);
            assert_eq!(setup.view(native, false).visible, 0);
            for action in 0..=3 {
                assert_eq!(
                    setup.action(action, native, false),
                    (PermissionEffect::None, false)
                );
            }
            assert_eq!(setup.view(native, false).visible, 0);
            assert_eq!(setup.attempted, [false; 3]);
        }
    }

    /// A background host keeps its window hidden by itself, so a command's request is what
    /// shows it, with a new presentation each time so that it comes to the front again; with
    /// both permissions working nothing is shown and the request says so. Showing it asks
    /// macOS for nothing: only the window's own Allow does.
    #[test]
    fn a_request_shows_a_background_hosts_window_only_while_a_permission_is_missing() {
        let missing = observation(Grant::Missing, Grant::Missing, Grant::Missing);
        let unknown = observation(Grant::Unknown, Grant::Granted, Grant::Granted);
        for observed in [missing, unknown] {
            let mut setup = PermissionSetup::new(observed, true, false);
            assert_eq!(setup.view(true, false).visible, 0);
            assert!(setup.show_for_request());
            let first = setup.view(true, false);
            assert_eq!(first.visible, 1);
            assert!(setup.show_for_request());
            assert_ne!(setup.view(true, false).presentation, first.presentation);
            assert_eq!(setup.attempted, [false; 3]);
        }
        let granted = observation(Grant::Granted, Grant::Granted, Grant::Granted);
        let mut setup = PermissionSetup::new(granted, true, false);
        let generation = setup.generation;
        assert!(!setup.show_for_request());
        assert_eq!(setup.view(true, false).visible, 0);
        assert_eq!(setup.generation, generation);
    }

    #[test]
    fn foreground_reveals_once_and_recovery_then_revocation_stays_passive() {
        let missing = observation(Grant::Missing, Grant::Missing, Grant::Missing);
        let mut setup = PermissionSetup::new(missing, false, false);
        assert_eq!(setup.view(false, false).visible, 1);
        let generation = setup.generation;
        for _ in 0..5 {
            setup.observe(missing);
            assert_eq!(setup.generation, generation);
        }
        setup.observe(observation(Grant::Granted, Grant::Granted, Grant::Granted));
        assert_eq!(setup.view(false, false).visible, 0);
        setup.observe(missing);
        assert_eq!(setup.view(false, false).visible, 0);
        setup.action(3, false, false);
        assert_eq!(setup.view(false, false).visible, 1);
        assert_ne!(setup.generation, generation);
    }

    #[test]
    fn automatic_setup_defers_and_adoption_preserves_native_lifetime() {
        let missing = observation(Grant::Missing, Grant::Missing, Grant::Missing);
        let mut setup = PermissionSetup::new(missing, true, false);
        assert_eq!(setup.view(true, false).visible, 0);
        setup.action(3, true, false);
        assert_eq!(setup.view(true, false).visible, 1);
        assert_eq!(
            setup.action(4, true, false),
            (PermissionEffect::None, false)
        );
        assert_eq!(setup.view(true, false).visible, 0);
        let mut foreground = PermissionSetup::new(missing, false, false);
        assert_eq!(foreground.view(true, false).native_lifetime, 1);
        assert_eq!(
            foreground.action(4, true, false),
            (PermissionEffect::None, false)
        );
        let mut foreground = PermissionSetup::new(missing, false, false);
        assert_eq!(
            foreground.action(4, false, false),
            (PermissionEffect::None, true)
        );
    }

    #[test]
    fn requests_are_deliberate_and_idempotent_per_underlying_grant() {
        let missing = observation(Grant::Missing, Grant::Missing, Grant::Missing);
        let mut setup = PermissionSetup::new(missing, false, false);
        for _ in 0..3 {
            setup.observe(missing);
            setup.action(0, false, false);
        }
        assert_eq!(setup.attempted, [false; 3]);
        assert_eq!(
            setup.action(1, false, false).0,
            PermissionEffect::RequestScreen
        );
        assert_eq!(
            setup.action(1, false, false).0,
            PermissionEffect::OpenScreenSettings
        );
        assert_eq!(
            setup.action(2, false, false).0,
            PermissionEffect::RequestAccessibility
        );
        assert_eq!(
            setup.action(2, false, false).0,
            PermissionEffect::OpenAccessibilitySettings
        );
        assert_eq!(setup.attempted, [true, true, false]);
        // Event posting missing beside an Accessibility grant read at launch is asked for once,
        // then sent to System Settings: a relaunched host would read the same.
        let launch = observation(Grant::Missing, Grant::Granted, Grant::Missing);
        let mut posting = PermissionSetup::new(launch, false, false);
        assert_eq!(
            posting.action(2, false, false).0,
            PermissionEffect::RequestEventPosting
        );
        assert_eq!(
            posting.action(2, false, false).0,
            PermissionEffect::OpenAccessibilitySettings
        );
        assert_eq!(posting.attempted, [false, false, true]);
    }

    /// Accessibility switched on in System Settings while the host runs reads as granted at
    /// once, but this process's event-posting check keeps the answer it had until the host
    /// relaunches. "Check again" then says Accessibility is allowed and offers the restart, never
    /// "Permission needed" with Open Settings or another request, whether or not the person
    /// pressed Allow first; input stays closed until a relaunched host reads both.
    #[test]
    fn accessibility_switched_on_while_running_offers_the_restart_for_event_posting() {
        let launch = observation(Grant::Granted, Grant::Missing, Grant::Missing);
        let switched_on = observation(Grant::Granted, Grant::Granted, Grant::Missing);
        for is_requested in [false, true] {
            let mut setup = PermissionSetup::new(launch, false, false);
            if is_requested {
                assert_eq!(
                    setup.action(2, false, false).0,
                    PermissionEffect::RequestAccessibility
                );
            }
            setup.observe(switched_on);
            setup.action(0, false, false);
            let view = setup.view(false, false);
            assert_eq!(view.control, PermissionRow::default(), "{is_requested}");
            assert_eq!(view.phase, SetupPhase::RestartOffered as u32);
            assert_eq!(view.restart_for, RESTART_FOR_ACCESSIBILITY);
            assert_eq!(view.visible, 1);
            assert_eq!(setup.local_phase(), PermissionPhase::RestartOffered);
            assert_eq!(setup.observation.required().input, Grant::Missing);
            assert_eq!(setup.action(2, false, false).0, PermissionEffect::None);
            assert_eq!(setup.action(5, false, false).0, PermissionEffect::Restart);
            assert_eq!(setup.local_phase(), PermissionPhase::RestartRequired);
        }
    }

    /// The one restart waits while Screen Recording has still to be asked for, which would
    /// need a restart of its own, and then picks up both. A host that came up through the
    /// restart already has no other, so Accessibility switched on there asks for a manual one.
    #[test]
    fn the_restart_for_event_posting_waits_for_screen_recording_and_is_not_offered_twice() {
        let launch = observation(Grant::Missing, Grant::Missing, Grant::Missing);
        let switched_on = observation(Grant::Missing, Grant::Granted, Grant::Missing);
        let mut setup = PermissionSetup::new(launch, false, false);
        setup.observe(switched_on);
        assert_eq!(setup.view(false, false).control, PermissionRow::default());
        assert!(!setup.restart_offered());
        assert_eq!(setup.action(5, false, false).0, PermissionEffect::None);
        assert_eq!(
            setup.action(1, false, false).0,
            PermissionEffect::RequestScreen
        );
        let view = setup.view(false, false);
        assert_eq!(view.phase, SetupPhase::RestartOffered as u32);
        assert_eq!(
            view.restart_for,
            RESTART_FOR_SCREEN | RESTART_FOR_ACCESSIBILITY
        );
        let restarted = observation(Grant::Granted, Grant::Missing, Grant::Missing);
        for native in [false, true] {
            let mut setup = PermissionSetup::new(restarted, native, true);
            setup.observe(observation(Grant::Granted, Grant::Granted, Grant::Missing));
            let view = setup.view(native, false);
            assert_eq!(view.phase, SetupPhase::RestartRequired as u32);
            assert_eq!(view.restart_for, RESTART_FOR_ACCESSIBILITY);
            assert_eq!(view.control, PermissionRow::default());
            assert_eq!(setup.action(5, native, false).0, PermissionEffect::None);
        }
    }

    /// Accessibility granted at launch with event posting missing: once event posting was
    /// asked for in this process, a switch made in System Settings reads only after a
    /// relaunch, so the guide offers the one restart beside the row's Open Settings (the host
    /// cannot tell whether the person switched it on). Input stays closed meanwhile, and the
    /// restart still waits while Screen Recording has to be asked for.
    #[test]
    fn event_posting_asked_for_beside_a_launch_grant_offers_the_restart_and_keeps_settings() {
        let launch = observation(Grant::Granted, Grant::Granted, Grant::Missing);
        let mut setup = PermissionSetup::new(launch, false, false);
        assert!(!setup.restart_offered());
        assert_eq!(
            setup.action(2, false, false).0,
            PermissionEffect::RequestEventPosting
        );
        setup.observe(launch);
        setup.action(0, false, false);
        let view = setup.view(false, false);
        assert_eq!(
            view.control,
            PermissionRow {
                status: 1,
                action: 2
            }
        );
        assert_eq!(view.phase, SetupPhase::RestartOffered as u32);
        assert_eq!(view.restart_for, RESTART_FOR_EVENT_POSTING);
        assert_eq!(setup.local_phase(), PermissionPhase::RestartOffered);
        assert_eq!(setup.observation.required().input, Grant::Missing);
        assert_eq!(
            setup.action(2, false, false).0,
            PermissionEffect::OpenAccessibilitySettings
        );
        assert_eq!(setup.action(5, false, false).0, PermissionEffect::Restart);
        assert_eq!(setup.action(5, false, false).0, PermissionEffect::None);
        assert_eq!(setup.local_phase(), PermissionPhase::RestartRequired);
        let screen_missing = observation(Grant::Missing, Grant::Granted, Grant::Missing);
        let mut setup = PermissionSetup::new(screen_missing, false, false);
        setup.action(2, false, false);
        assert!(!setup.restart_offered());
        assert_eq!(setup.local_phase(), PermissionPhase::Guiding);
        setup.action(1, false, false);
        assert_eq!(
            setup.view(false, false).restart_for,
            RESTART_FOR_SCREEN | RESTART_FOR_EVENT_POSTING
        );
        assert!(setup.restart_offered());
    }

    #[test]
    fn cleanup_uncertainty_has_distinct_passive_native_status_and_no_requests() {
        let granted = observation(Grant::Granted, Grant::Granted, Grant::Granted);
        let mut setup = PermissionSetup::new(granted, true, false);
        setup.update_phase(SetupPhase::CleanupUncertain, true);
        assert_eq!(setup.view(true, true).phase, 2);
        assert_eq!(setup.view(true, true).visible, 0);
        setup.action(3, true, true);
        setup.observe(granted);
        assert_eq!(setup.view(true, true).visible, 1);
        for action in [0, 1, 2, 4] {
            assert_eq!(
                setup.action(action, true, true),
                (PermissionEffect::None, false)
            );
        }
        let mut foreground = PermissionSetup::new(granted, false, false);
        foreground.update_phase(SetupPhase::CleanupUncertain, false);
        assert_eq!(foreground.view(false, true).visible, 1);
        let generation = foreground.generation;
        foreground.update_phase(SetupPhase::CleanupUncertain, false);
        assert_eq!(foreground.generation, generation);
    }

    #[test]
    fn unknown_and_stopping_never_request_or_reveal() {
        let unknown = observation(Grant::Unknown, Grant::Unknown, Grant::Unknown);
        let mut setup = PermissionSetup::new(unknown, true, false);
        assert_eq!(setup.view(true, false).screen.action, 3);
        assert_eq!(setup.view(true, false).control.action, 3);
        for action in [0, 1, 2] {
            assert_eq!(setup.action(action, true, false).0, PermissionEffect::None);
        }
        setup.observe(observation(Grant::Missing, Grant::Missing, Grant::Missing));
        for action in 0..=4 {
            assert_eq!(
                setup.action(action, false, true),
                (PermissionEffect::None, false)
            );
        }
        assert_eq!(setup.view(false, true).disabled, 1);
        assert_eq!(setup.view(false, true).visible, 0);
        assert_eq!(setup.attempted, [false; 3]);
    }

    #[test]
    fn restart_requires_a_screen_request_and_is_consumed_once() {
        let missing = observation(Grant::Missing, Grant::Granted, Grant::Granted);
        let mut setup = PermissionSetup::new(missing, false, false);
        assert!(!setup.restart_offered());
        assert_eq!(setup.action(5, false, false).0, PermissionEffect::None);
        setup.action(1, false, false);
        assert!(setup.restart_offered());
        assert_eq!(setup.local_phase(), PermissionPhase::RestartOffered);
        assert_eq!(setup.view(false, false).restart_for, RESTART_FOR_SCREEN);
        assert_eq!(setup.action(5, false, false).0, PermissionEffect::Restart);
        assert_eq!(setup.action(5, false, false).0, PermissionEffect::None);
        assert_eq!(setup.local_phase(), PermissionPhase::RestartRequired);
    }

    #[test]
    fn restart_is_never_offered_for_unknown_or_granted_screen_access() {
        let missing = observation(Grant::Missing, Grant::Granted, Grant::Granted);
        let mut setup = PermissionSetup::new(missing, false, false);
        setup.action(1, false, false);
        for screen in [Grant::Unknown, Grant::Granted] {
            setup.observe(observation(screen, Grant::Granted, Grant::Granted));
            assert!(!setup.restart_offered());
            assert_eq!(setup.action(5, false, false).0, PermissionEffect::None);
        }
        assert_eq!(setup.restart, SetupRestart::Unused);
    }

    #[test]
    fn resumed_setup_preserves_the_attempt_and_guides_persistent_missing_access() {
        let missing = observation(Grant::Missing, Grant::Granted, Grant::Granted);
        for native in [false, true] {
            let mut setup = PermissionSetup::new(missing, native, true);
            assert_eq!(setup.view(native, false).visible, 1);
            assert_eq!(setup.attempted, [true, false, false]);
            assert_eq!(setup.local_phase(), PermissionPhase::RestartRequired);
            assert_eq!(
                setup.action(1, native, false).0,
                PermissionEffect::OpenScreenSettings
            );
            assert_eq!(setup.action(5, native, false).0, PermissionEffect::None);
            setup.observe(observation(Grant::Granted, Grant::Granted, Grant::Granted));
            assert_eq!(setup.local_phase(), PermissionPhase::Ready);
            assert_eq!(setup.view(native, false).visible, 0);
            setup.observe(missing);
            assert!(!setup.restart_offered());
        }
    }

    #[test]
    fn restart_preparation_blocks_permission_actions_but_allows_cancel_hosting() {
        let missing = observation(Grant::Missing, Grant::Granted, Grant::Granted);
        for native in [false, true] {
            let mut setup = PermissionSetup::new(missing, native, false);
            setup.action(1, native, false);
            setup.action(5, native, false);
            setup.update_phase(SetupPhase::RestartPreparing, native);
            assert_eq!(setup.local_phase(), PermissionPhase::Restarting);
            assert_eq!(setup.view(native, false).disabled, 1);
            for action in [0, 1, 2, 3, 5] {
                assert_eq!(
                    setup.action(action, native, false),
                    (PermissionEffect::None, false)
                );
            }
            assert_eq!(
                setup.action(4, native, false),
                (PermissionEffect::None, true)
            );
            assert_eq!(setup.view(native, false).visible, 0);
            assert_eq!(
                setup.action(4, native, true),
                (PermissionEffect::None, false)
            );
        }
    }

    #[test]
    fn restarting_disables_actions_and_failed_preparation_has_distinct_guidance() {
        let missing = observation(Grant::Missing, Grant::Granted, Grant::Granted);
        let mut setup = PermissionSetup::new(missing, false, false);
        setup.action(1, false, false);
        setup.action(5, false, false);
        setup.update_phase(SetupPhase::Restarting, false);
        assert_eq!(setup.view(false, false).disabled, 1);
        assert_eq!(setup.local_phase(), PermissionPhase::Restarting);
        for action in 0..=5 {
            assert_eq!(
                setup.action(action, false, false),
                (PermissionEffect::None, false)
            );
        }
        setup.update_phase(SetupPhase::Active, false);
        setup.restart = SetupRestart::Failed;
        assert_eq!(setup.view_phase(), SetupPhase::RestartFailed);
        assert_eq!(setup.local_phase(), PermissionPhase::RestartRequired);
        assert_eq!(setup.action(5, false, false).0, PermissionEffect::None);
    }

    #[test]
    fn raw_permissions_require_screen_ax_and_event_posting() {
        let grants = [Grant::Granted, Grant::Missing, Grant::Unknown];
        for screen in grants {
            for accessibility in grants {
                for event_posting in grants {
                    let expected_input = if accessibility == Grant::Granted
                        && event_posting == Grant::Granted
                    {
                        Grant::Granted
                    } else if accessibility == Grant::Missing || event_posting == Grant::Missing {
                        Grant::Missing
                    } else {
                        Grant::Unknown
                    };
                    assert_eq!(
                        RawPermissionObservation {
                            screen,
                            accessibility,
                            event_posting,
                        }
                        .required(),
                        RequiredPermissions {
                            screen,
                            input: expected_input,
                        }
                    );
                }
            }
        }
        assert_eq!(raw_grant(2), Grant::Unknown);
    }

    #[test]
    fn permission_epoch_invalidates_admission_on_revocation_and_change() {
        let open = RequiredPermissions {
            screen: Grant::Granted,
            input: Grant::Granted,
        };
        let mut gate = PermissionGate {
            epoch: 7,
            required: open,
        };
        assert!(gate.open());
        assert!(!gate.observe(open));
        assert_eq!(gate.epoch, 7);

        assert!(gate.observe(RequiredPermissions {
            screen: Grant::Missing,
            input: Grant::Granted
        }));
        assert!(!gate.open());
        assert_eq!(gate.epoch, 8);

        assert!(!gate.observe(open));
        assert!(gate.open());
        assert_eq!(gate.epoch, 9);

        assert!(gate.observe(RequiredPermissions {
            screen: Grant::Granted,
            input: Grant::Missing,
        }));
        assert!(!gate.observe(RequiredPermissions {
            screen: Grant::Granted,
            input: Grant::Unknown,
        }));
        assert_eq!(gate.epoch, 11);

        gate.epoch = u64::MAX;
        let stale_epoch = gate.epoch;
        assert!(!gate.observe(open));
        assert_eq!(gate.epoch, 0);
        assert_ne!(gate.epoch, stale_epoch);
    }

    #[test]
    fn admission_reservation_releases_occupancy_unless_committed() {
        let occupied = Arc::new(AtomicBool::new(false));
        let reservation = OccupancyReservation::acquire(&occupied).unwrap();
        assert!(occupied.load(Ordering::Acquire));
        assert!(OccupancyReservation::acquire(&occupied).is_none());
        drop(reservation);
        assert!(!occupied.load(Ordering::Acquire));

        OccupancyReservation::acquire(&occupied).unwrap().commit();
        assert!(occupied.load(Ordering::Acquire));
        occupied.store(false, Ordering::Release);
    }

    #[test]
    fn release_snapshot_precedes_a_new_admission_snapshot() {
        let occupied = Arc::new(AtomicBool::new(false));
        let reservation = OccupancyReservation::acquire(&occupied).unwrap();
        let snapshot = Arc::new(Mutex::new(HostSnapshot {
            occupancy: "admitting".into(),
            ..HostSnapshot::default()
        }));
        let held_snapshot = snapshot.lock().unwrap();
        let release_snapshot = Arc::clone(&snapshot);
        let releasing = thread::spawn(move || {
            let mut status = release_snapshot.lock().unwrap();
            reservation.release(&mut status);
        });
        let admitting_occupied = Arc::clone(&occupied);
        let admitting_snapshot = Arc::clone(&snapshot);
        let admitting = thread::spawn(move || {
            while admitting_occupied
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                thread::yield_now();
            }
            admitting_snapshot.lock().unwrap().occupancy = "admitting".into();
        });
        drop(held_snapshot);
        releasing.join().unwrap();
        admitting.join().unwrap();
        assert!(occupied.load(Ordering::Acquire));
        assert_eq!(snapshot.lock().unwrap().occupancy, "admitting");
    }

    const CAPTURE: Uncertainty = Uncertainty {
        capture: true,
        input: false,
    };
    const INPUT: Uncertainty = Uncertainty {
        capture: false,
        input: true,
    };
    const BOTH: Uncertainty = Uncertainty {
        capture: true,
        input: true,
    };
    const NEITHER: Uncertainty = Uncertainty {
        capture: false,
        input: false,
    };
    const DUE: Duration = CAPTURE_RECOVERY_DELAY;
    const EARLY: Duration = Duration::from_secs(9);

    #[test]
    fn a_native_host_restarts_once_capture_alone_stays_unconfirmed_for_ten_seconds() {
        assert_eq!(
            uncertain_step(CAPTURE, false, Recovery::Available, DUE),
            UncertainStep::Recover
        );
        assert_eq!(
            uncertain_step(CAPTURE, false, Recovery::Available, EARLY),
            UncertainStep::Wait
        );
        // While the restart is prepared nothing else happens; once armed the host drains
        // and exits so the replacement can start.
        assert_eq!(
            uncertain_step(CAPTURE, false, Recovery::Preparing, DUE),
            UncertainStep::Wait
        );
        assert_eq!(
            uncertain_step(CAPTURE, false, Recovery::Armed, DUE),
            UncertainStep::Exit
        );
    }

    #[test]
    fn unconfirmed_input_release_keeps_the_host_as_before() {
        for uncertainty in [INPUT, BOTH, NEITHER] {
            for stop in [false, true] {
                for recovery in [Recovery::Available, Recovery::Unavailable, Recovery::Armed] {
                    assert_eq!(
                        uncertain_step(uncertainty, stop, recovery, DUE),
                        UncertainStep::Hold
                    );
                }
            }
        }
    }

    #[test]
    fn terminal_and_resumed_hosts_never_restart_and_end_on_a_stop() {
        assert_eq!(
            next_recovery(Recovery::Available, false, false, false, false),
            Recovery::Unavailable
        );
        assert_eq!(
            next_recovery(Recovery::Available, true, true, false, false),
            Recovery::Unavailable
        );
        assert_eq!(
            uncertain_step(CAPTURE, false, Recovery::Unavailable, DUE * 100),
            UncertainStep::Wait
        );
        assert_eq!(
            uncertain_step(CAPTURE, true, Recovery::Unavailable, Duration::ZERO),
            UncertainStep::Exit
        );
        assert_eq!(
            capture_recovery_line(false, false),
            "capture_recovery=unavailable reason=terminal"
        );
        assert_eq!(
            capture_recovery_line(true, true),
            "capture_recovery=unavailable reason=resumed"
        );
        assert_eq!(
            capture_recovery_line(true, false),
            "capture_recovery=available reason=native"
        );
    }

    #[test]
    fn an_external_stop_always_wins_over_recovery() {
        for recovery in [
            Recovery::Available,
            Recovery::Preparing,
            Recovery::Used,
            Recovery::Refused,
        ] {
            assert_eq!(
                uncertain_step(CAPTURE, true, recovery, Duration::ZERO),
                UncertainStep::Exit
            );
            assert_eq!(
                uncertain_step(CAPTURE, true, recovery, DUE),
                UncertainStep::Exit
            );
        }
    }

    #[test]
    fn recovery_runs_at_most_once_per_host() {
        // A terminal host adopted as native gains recovery.
        assert_eq!(
            next_recovery(Recovery::Unavailable, true, false, false, false),
            Recovery::Available
        );
        assert_eq!(
            next_recovery(Recovery::Preparing, true, false, true, false),
            Recovery::Preparing
        );
        assert_eq!(
            next_recovery(Recovery::Preparing, true, false, false, true),
            Recovery::Armed
        );
        // Preparation that ended without arming, or a stop that took the armed restart.
        assert_eq!(
            next_recovery(Recovery::Preparing, true, false, false, false),
            Recovery::Used
        );
        assert_eq!(
            next_recovery(Recovery::Armed, true, false, false, false),
            Recovery::Used
        );
        for spent in [Recovery::Used, Recovery::Refused] {
            assert_eq!(next_recovery(spent, true, false, false, false), spent);
            assert_eq!(
                uncertain_step(CAPTURE, false, spent, DUE * 100),
                UncertainStep::Wait
            );
        }
    }

    #[test]
    fn capture_flags_tell_the_guide_whether_stopping_or_recovery_ends_the_capture() {
        assert_eq!(capture_flags(None, Recovery::Available), 0);
        assert_eq!(capture_flags(Some(BOTH), Recovery::Available), 0);
        assert_eq!(capture_flags(Some(INPUT), Recovery::Unavailable), 0);
        assert_eq!(
            capture_flags(Some(CAPTURE), Recovery::Unavailable),
            HOST_CAPTURE_STUCK
        );
        for recovery in [Recovery::Available, Recovery::Preparing, Recovery::Armed] {
            assert_eq!(
                capture_flags(Some(CAPTURE), recovery),
                HOST_CAPTURE_STUCK | HOST_CAPTURE_RECOVERING
            );
        }
        let bits = HOST_CAPTURE_STUCK | HOST_CAPTURE_RECOVERING;
        assert_eq!(
            bits & (0b11 | HOST_SESSION_CONNECTED | HOST_SESSION_LAN_PEER),
            0
        );
    }

    /// A stop that came while the RDX menu was open waited for the menu to close: the tick
    /// must say that the host stops, on a bit of its own, for the app to close the menu.
    #[test]
    fn stop_flags_tell_the_app_that_the_host_stops_outside_every_other_tick_bit() {
        assert_eq!(stop_flags(false), 0);
        assert_eq!(stop_flags(true), HOST_STOPPING);
        let others = 0b11
            | HOST_SESSION_CONNECTED
            | HOST_SESSION_LAN_PEER
            | HOST_CAPTURE_STUCK
            | HOST_CAPTURE_RECOVERING;
        assert_eq!(stop_flags(true) & others, 0);
    }

    /// The menu says a guest is in, and whether it may use the pointer, from the host's own
    /// count of its links only, on bits of their own.
    #[test]
    fn guest_flags_say_a_guest_is_in_and_what_it_may_do_outside_every_other_tick_bit() {
        use rdx_control::guest::{GuestLinks, GuestPresence};
        let links = |guest| Some(GuestLinks { live: 1, guest });
        assert_eq!(guest_flags(None), 0);
        assert_eq!(guest_flags(links(None)), 0);
        let guest = |input, sound| Some(GuestPresence { input, sound });
        assert_eq!(guest_flags(links(guest(false, false))), HOST_GUEST);
        assert_eq!(
            guest_flags(links(guest(true, false))),
            HOST_GUEST | HOST_GUEST_INPUT
        );
        assert_eq!(
            guest_flags(links(guest(false, true))),
            HOST_GUEST | HOST_GUEST_SOUND
        );
        assert_eq!(
            guest_flags(links(guest(true, true))),
            HOST_GUEST | HOST_GUEST_INPUT | HOST_GUEST_SOUND
        );
        assert_eq!(web_flags(false), 0);
        assert_eq!(web_flags(true), HOST_WEB);
        let others = 0b11
            | HOST_SESSION_CONNECTED
            | HOST_SESSION_LAN_PEER
            | HOST_CAPTURE_STUCK
            | HOST_CAPTURE_RECOVERING
            | HOST_STOPPING;
        assert_eq!(
            (HOST_GUEST | HOST_GUEST_INPUT | HOST_GUEST_SOUND | HOST_WEB) & others,
            0
        );
        assert_eq!(
            HOST_WEB & (HOST_GUEST | HOST_GUEST_INPUT | HOST_GUEST_SOUND),
            0
        );
    }

    /// The menu-bar app shows the line `guest_menu_lines` gives at the index its tick's input
    /// and sound bits make (`showSession` in `video_session.m`), so a guest offered sound is
    /// never said to see the screen only.
    #[cfg(feature = "guest-links")]
    #[test]
    fn the_menu_says_what_a_guest_may_do_and_only_of_one_that_only_sees() {
        use rdx_control::guest::{GuestLinks, GuestPresence};
        let lines = guest_menu_lines();
        for (input, sound) in [(false, false), (true, false), (false, true), (true, true)] {
            let presence = GuestPresence { input, sound };
            let flags = guest_flags(Some(GuestLinks {
                live: 1,
                guest: Some(presence),
            }));
            let index = usize::from(flags & HOST_GUEST_INPUT != 0)
                | usize::from(flags & HOST_GUEST_SOUND != 0) << 1;
            let line = &lines[index];
            assert_eq!(*line, rdx_words::guest::menu_guest(presence.may()));
            assert_eq!(line.contains("only"), !input && !sound, "{line}");
            assert_eq!(line.contains("hear its sound"), sound, "{line}");
        }
    }

    /// The tick's bits are read by the menu-bar app in `video_session.m`, which declares
    /// each one again: a bit moved on one side only would make the app act on the wrong
    /// state, as closing the menu on a connected session instead of a stop.
    #[test]
    fn the_menu_bar_app_reads_every_tick_bit_where_the_tick_sets_it() {
        let source = include_str!("../native/video_session.m");
        let native = |name: &str| -> u32 {
            let declaration = format!("static const uint32_t RDX_HOST_TICK_{name} = 1 << ");
            let start = source
                .find(&declaration)
                .unwrap_or_else(|| panic!("video_session.m declares RDX_HOST_TICK_{name}"))
                + declaration.len();
            let shift = source[start..].split(';').next().unwrap().trim();
            1 << shift.parse::<u32>().unwrap()
        };
        assert_eq!(native("SHUTDOWN"), 1);
        assert_eq!(native("CONNECTED"), HOST_SESSION_CONNECTED);
        assert_eq!(native("LAN_PEER"), HOST_SESSION_LAN_PEER);
        assert_eq!(native("CAPTURE_STUCK"), HOST_CAPTURE_STUCK);
        assert_eq!(native("CAPTURE_RECOVERING"), HOST_CAPTURE_RECOVERING);
        assert_eq!(native("STOPPING"), HOST_STOPPING);
        assert_eq!(native("GUEST"), HOST_GUEST);
        assert_eq!(native("GUEST_INPUT"), HOST_GUEST_INPUT);
        assert_eq!(native("GUEST_SOUND"), HOST_GUEST_SOUND);
        assert_eq!(native("WEB"), HOST_WEB);
        assert_eq!(native("MIC_LIVE"), HOST_MIC_LIVE);
    }

    /// The viewing notice takes one line for each of `Viewer::ALL`, and picks one by its
    /// index there: a viewer added on one side only would show the wrong line, or none.
    #[test]
    fn the_viewing_notice_has_a_line_for_every_viewer_in_its_order() {
        use rdx_words::viewing::Viewer;
        let header = include_str!("../native/viewing_notice.h");
        let declared = header
            .split("enum { RDX_VIEWING_NOTICE_VIEWERS = ")
            .nth(1)
            .and_then(|rest| rest.split(' ').next())
            .and_then(|count| count.parse::<usize>().ok());
        assert_eq!(declared, Some(Viewer::ALL.len()));
        let source = include_str!("../native/video_session.m");
        let pick = source
            .split("static NSInteger viewingNoticeViewer(uint32_t flags) {")
            .nth(1)
            .and_then(|rest| rest.split('}').next())
            .expect("video_session.m picks the notice's viewer");
        let index = |viewer: Viewer| Viewer::ALL.iter().position(|v| *v == viewer).unwrap();
        let lan = index(Viewer::Lan);
        let tailnet = index(Viewer::Tailnet);
        let web = index(Viewer::Web);
        let guest = index(Viewer::Guest { input: false });
        let guest_input = index(Viewer::Guest { input: true });
        assert!(
            pick.contains(&format!("RDX_HOST_TICK_LAN_PEER) ? {lan} : {tailnet};")),
            "{pick}"
        );
        assert!(
            pick.contains(&format!("RDX_HOST_TICK_WEB) return {web};")),
            "{pick}"
        );
        assert!(
            pick.contains(&format!(
                "RDX_HOST_TICK_GUEST_INPUT) ? {guest_input} : {guest};"
            )),
            "{pick}"
        );
    }

    /// A host up for a day left no line about a stop it never completed. A held main thread
    /// says so once, when it runs again, and a stop that stays unfinished says what it waits
    /// on, first after five seconds and then every fifteen.
    #[test]
    fn a_held_main_thread_and_an_unfinished_stop_leave_a_line_each() {
        let start = Instant::now();
        let mut gap = TickGap::default();
        // The time before the first tick is the host's launch, not a stall.
        let first = start + Duration::from_secs(3600);
        assert_eq!(gap.poll(first), None);
        assert_eq!(gap.poll(first + Duration::from_millis(20)), None);
        assert_eq!(gap.poll(first + Duration::from_secs(5)), None);
        assert_eq!(gap.poll(first + Duration::from_secs(45)), Some(40_000));
        assert_eq!(gap.poll(first + Duration::from_millis(45_020)), None);

        let mut watch = StopWatch::new(start);
        assert_eq!(watch.poll(start + Duration::from_secs(5)), None);
        assert_eq!(watch.poll(start + Duration::from_millis(5001)), Some(5));
        assert_eq!(watch.poll(start + Duration::from_secs(15)), None);
        assert_eq!(watch.poll(start + Duration::from_secs(21)), Some(21));

        assert_eq!(stop_wait_on(true, true, true, true), "session");
        assert_eq!(stop_wait_on(false, true, true, true), "guest");
        assert_eq!(stop_wait_on(false, false, true, true), "network");
        assert_eq!(stop_wait_on(false, false, false, true), "occupancy");
        assert_eq!(stop_wait_on(false, false, false, false), "stop_record");
    }

    #[test]
    fn watchdog_reports_after_five_seconds_then_every_minute() {
        let start = Instant::now();
        let mut watchdog = Watchdog::new("draining", start);
        assert_eq!(
            watchdog.poll("draining", start + Duration::from_secs(5)),
            None
        );
        assert_eq!(
            watchdog.poll("draining", start + Duration::from_millis(5001)),
            Some(5)
        );
        assert_eq!(
            watchdog.poll("cleanup_uncertain", start + Duration::from_secs(30)),
            None
        );
        assert_eq!(
            watchdog.poll("cleanup_uncertain", start + Duration::from_secs(66)),
            Some(66)
        );
        assert_eq!(watchdog.state, "cleanup_uncertain");
        assert_eq!(
            watchdog.poll("cleanup_uncertain", start + Duration::from_secs(100)),
            None
        );
        let diagnostics = SessionDiagnostics {
            worker_finished: true,
            capture_phase: 5,
            cleanup: 2,
            updating: false,
        };
        assert_eq!(
            watchdog_line(
                "cleanup_uncertain",
                66,
                diagnostics,
                Some(CAPTURE),
                Recovery::Preparing
            ),
            "session_watchdog state=cleanup_uncertain seconds=66 worker_finished=1 capture_phase=5 \
             cleanup=2 updating=0 uncertain=capture recovery=used"
        );
        assert_eq!(
            watchdog_line(
                "draining",
                5,
                SessionDiagnostics::default(),
                None,
                Recovery::Available
            ),
            "session_watchdog state=draining seconds=5 worker_finished=0 capture_phase=0 \
             cleanup=0 updating=0 uncertain=none recovery=available"
        );
        assert!(
            watchdog_line("draining", 5, diagnostics, Some(BOTH), Recovery::Refused)
                .ends_with("uncertain=both recovery=unavailable")
        );
    }

    /// A host signs with the identity it opened as it started for as long as the pairing
    /// store, once LAN hosting has it open, holds that same key. Another key there ends the
    /// signing: the host's LAN listener would prove a key that its acceptances do not carry.
    #[test]
    fn a_host_signs_only_while_the_pairing_store_holds_the_key_it_started_with() {
        use crate::lan_runtime::tests::{new_store, soon, Removed, DEVELOPMENT, STORES};
        let _one_at_a_time = STORES.lock().unwrap_or_else(|error| error.into_inner());
        let nonce = rdx_control::nonce().unwrap();
        let (own, mut owned) = new_store(&format!("rdx-host-key-a-{}", &nonce[..20]));
        let (another, more) = new_store(&format!("rdx-host-key-b-{}", &nonce[..20]));
        owned.extend(more);
        let _removed = Removed(owned);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let open = |store| SigningIdentity::open(store, DEVELOPMENT, soon());
            let held = open(own.clone()).await.unwrap();
            assert!(keeps_identity(&held, None), "no store is open");
            // The store as LAN hosting later opens it: the key the host holds.
            let later = open(own).await.unwrap();
            assert!(keeps_identity(&held, Some(later.public_key())));
            let other = open(another).await.unwrap();
            assert!(!keeps_identity(&held, Some(other.public_key())));
        });
    }

    /// The identity a host opens from its store as it starts, opened from `store`, which a
    /// test then hosts over LAN with.
    async fn identity_in(store: &std::path::Path) -> SigningIdentity {
        use crate::lan_runtime::tests::{soon, DEVELOPMENT};
        SigningIdentity::open(store.to_owned(), DEVELOPMENT, soon())
            .await
            .unwrap()
    }

    /// The release review's decision on signed acceptances (docs/direct.md §22.1): a host of
    /// any channel but development answers `direct` only while it holds the identity it signs
    /// with, since a viewer of such a channel takes no unsigned `direct` acceptance. Without
    /// one, as when its identity did not open or was let go of after `IDENTITY_CHANGED`, it
    /// answers as a host that serves none, `Unavailable` at both ends, so the viewer falls back
    /// as from such a host. A development host serves either way. Its status says what it
    /// answers: available only while it serves one.
    #[test]
    fn a_host_serves_direct_without_its_identity_only_on_the_development_channel() {
        assert!(
            crate::direct_media::serves_direct_sessions(),
            "this Mac answers Direct media"
        );
        for is_signing in [true, false] {
            crate::direct_session::tests::desk_test(|store| async move {
                let identity = identity_in(&store).await;
                let held = is_signing.then_some(&identity);
                let service = desktop_service(true, held, true, true);
                // What its status goes by: none once its Direct media is turned off, and what
                // it answers otherwise.
                assert!(!serves_now(false, held));
                let serves = serves_now(true, held);
                let asked = rdx_session::DesktopRequest {
                    transport: rdx_session::Transport::Direct,
                    features: Features::new(vec![FEATURE_INPUT.to_owned()]).unwrap(),
                };
                let (host_end, viewer_end, _host_store, _viewer_store) =
                    crate::direct_session::tests::answered_with(store, asked, &service).await;
                assert_eq!(
                    serves,
                    host_end.is_ok(),
                    "the status says what the host answers"
                );
                if is_signing || rdx_control::CHANNEL == "development" {
                    let (mut host_end, mut viewer_end) = (host_end.unwrap(), viewer_end.unwrap());
                    assert_eq!(viewer_end.transport(), rdx_session::Transport::Direct);
                    host_end.close().await.unwrap();
                    viewer_end.close().await.unwrap();
                } else {
                    let unavailable = rdx_session::Error::DirectUnavailable;
                    assert_eq!(host_end.err(), Some(unavailable), "host");
                    assert_eq!(viewer_end.err(), Some(unavailable), "viewer");
                }
            });
        }
    }

    /// The app-stream design: a host of any channel that serves `direct` sessions lists its
    /// applications and settles `app-window`; the plan that unlocks it is the viewer's to ask
    /// (docs/app-plans.md). A host that serves none answers a `direct` request `Unavailable`,
    /// so it has no session to look at.
    #[test]
    fn a_host_that_serves_direct_lists_applications_and_settles_one_applications_window() {
        let serves = crate::direct_media::serves_direct_sessions();
        assert_eq!(lists_apps(true), serves);
        assert!(
            !lists_apps(false),
            "not without serving `direct` as it started"
        );
        if !serves {
            return;
        }
        crate::direct_session::tests::desk_test(|store| async move {
            let asked = rdx_session::DesktopRequest {
                transport: rdx_session::Transport::Direct,
                features: Features::new(vec![
                    FEATURE_INPUT.to_owned(),
                    rdx_session::FEATURE_APP_WINDOW.to_owned(),
                ])
                .unwrap(),
            };
            let identity = identity_in(&store).await;
            let service = desktop_service(true, Some(&identity), true, true);
            let (mut host, mut viewer, _host_store, _viewer_store) =
                crate::direct_session::tests::joined_with(store, asked, &service).await;
            assert!(host.features().contains(rdx_session::FEATURE_APP_WINDOW));
            host.close().await.unwrap();
            viewer.close().await.unwrap();
        });
    }

    /// The host's own answer (`desktop_service`): a host that serves sessions without a
    /// WebRTC peer settles `quality` on a `direct` session that asks for it, so the quality
    /// policy runs there (quality controls, "Negotiation").
    #[test]
    fn a_host_that_serves_direct_sessions_settles_quality_on_one_that_asks() {
        assert!(
            crate::direct_media::serves_direct_sessions(),
            "this Mac answers Direct media"
        );
        crate::direct_session::tests::desk_test(|store| async move {
            let asked = rdx_session::DesktopRequest {
                transport: rdx_session::Transport::Direct,
                features: Features::new(vec![FEATURE_INPUT.to_owned(), FEATURE_QUALITY.to_owned()])
                    .unwrap(),
            };
            let identity = identity_in(&store).await;
            let service = desktop_service(true, Some(&identity), true, true);
            let (mut host, mut viewer, _host_store, _viewer_store) =
                crate::direct_session::tests::joined_with(store, asked, &service).await;
            assert!(host.features().contains(FEATURE_QUALITY));
            assert!(viewer.features().contains(FEATURE_QUALITY));
            host.close().await.unwrap();
            viewer.close().await.unwrap();
        });
    }

    /// The display-switch design, section 5: a host that serves sessions without a WebRTC peer
    /// settles `displays` on a `direct` session that asks for it, so its viewer can switch.
    #[test]
    fn a_host_that_serves_direct_sessions_settles_displays_on_one_that_asks() {
        assert!(
            crate::direct_media::serves_direct_sessions(),
            "this Mac answers Direct media"
        );
        crate::direct_session::tests::desk_test(|store| async move {
            let asked = rdx_session::DesktopRequest {
                transport: rdx_session::Transport::Direct,
                features: Features::new(vec![
                    FEATURE_INPUT.to_owned(),
                    rdx_session::FEATURE_DISPLAYS.to_owned(),
                ])
                .unwrap(),
            };
            let identity = identity_in(&store).await;
            let service = desktop_service(true, Some(&identity), true, true);
            let (mut host, mut viewer, _host_store, _viewer_store) =
                crate::direct_session::tests::joined_with(store, asked, &service).await;
            assert!(host.features().contains(rdx_session::FEATURE_DISPLAYS));
            assert!(viewer.features().contains(rdx_session::FEATURE_DISPLAYS));
            host.close().await.unwrap();
            viewer.close().await.unwrap();
        });
    }

    /// The Direct audio design, §4.3, §5.6 and §10 "Feature exchange" and "Host setting":
    /// the host answers `audio` to a `direct` session that asks for it only when it was built
    /// to send sound (`direct-audio`) and shares sound now; a host built without the codec
    /// never does, and neither does one whose sharing is off.
    #[test]
    fn a_host_answers_audio_only_when_it_was_built_to_send_sound_and_shares_it() {
        assert!(
            crate::direct_media::serves_direct_sessions(),
            "this Mac answers Direct media"
        );
        for shares in [true, false] {
            crate::direct_session::tests::desk_test(|store| async move {
                let asked = rdx_session::DesktopRequest {
                    transport: rdx_session::Transport::Direct,
                    features: Features::new(vec![
                        FEATURE_INPUT.to_owned(),
                        rdx_session::FEATURE_AUDIO.to_owned(),
                    ])
                    .unwrap(),
                };
                let identity = identity_in(&store).await;
                let service = desktop_service(true, Some(&identity), shares, false);
                let (mut host, mut viewer, _host_store, _viewer_store) =
                    crate::direct_session::tests::joined_with(store, asked, &service).await;
                let answers = cfg!(feature = "direct-audio") && shares;
                assert_eq!(
                    host.features().contains(rdx_session::FEATURE_AUDIO),
                    answers,
                    "shares {shares}"
                );
                assert_eq!(
                    viewer.features().contains(rdx_session::FEATURE_AUDIO),
                    answers,
                    "shares {shares}"
                );
                host.close().await.unwrap();
                viewer.close().await.unwrap();
            });
        }
    }

    /// Reverse microphone forwarding: the host honours `microphone` whenever it was built with
    /// `direct-audio` and `host-mic.json` is on (even if the virtual mic driver is not installed
    /// yet, so the host can reply `MIC_STATE::DriverMissing`), and omits it when `host-mic.json`
    /// is off or the build lacks `direct-audio`.
    #[test]
    fn a_host_answers_microphone_only_when_built_with_direct_audio_and_mic_enabled() {
        assert!(
            crate::direct_media::serves_direct_sessions(),
            "this Mac answers Direct media"
        );
        for allows_mic in [true, false] {
            crate::direct_session::tests::desk_test(|store| async move {
                let asked = rdx_session::DesktopRequest {
                    transport: rdx_session::Transport::Direct,
                    features: Features::new(vec![
                        FEATURE_INPUT.to_owned(),
                        rdx_session::FEATURE_MICROPHONE.to_owned(),
                    ])
                    .unwrap(),
                };
                let identity = identity_in(&store).await;
                let service = desktop_service(true, Some(&identity), false, allows_mic);
                let (mut host, mut viewer, _host_store, _viewer_store) =
                    crate::direct_session::tests::joined_with(store, asked, &service).await;
                let answers = cfg!(feature = "direct-audio") && allows_mic;
                assert_eq!(
                    host.features().contains(rdx_session::FEATURE_MICROPHONE),
                    answers,
                    "allows_mic {allows_mic}"
                );
                assert_eq!(
                    viewer.features().contains(rdx_session::FEATURE_MICROPHONE),
                    answers,
                    "allows_mic {allows_mic}"
                );
                host.close().await.unwrap();
                viewer.close().await.unwrap();
            });
        }
    }
}
