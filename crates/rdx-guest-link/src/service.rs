//! The one guest-link host a process holds: its links, its screen and the dial of each link.
//! What it reports is only what it did, as [`LinkEvent`]s.

use std::{
    fmt,
    sync::{mpsc as std_mpsc, Arc},
    thread::JoinHandle,
    time::{Instant, SystemTime},
};

use ed25519_dalek::VerifyingKey;
use rdx_control::guest::GuestSound;
use rdx_guest::{Control, GuestLink, LinkId, Now};
use rdx_protocol::HostInstance;
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot},
    time::{sleep, timeout, Duration},
};
use zeroize::Zeroizing;

use crate::{
    dial::{
        dial, Clock, DialOutcome, DialSpec, DirectRoute, GuestPipe, NotAdmitted, Screen,
        CONNECT_LIMIT,
    },
    links::{EndReason, GuestLinks, MintError},
    plan::{Plan, PlanFile},
    relay_claim::RelaySigner,
    route::RelayRoute,
    share::{
        share, DatagramRecord, DesktopWorker, LaneLend, NotBegun, PathSeed, SessionEnd,
        SharedDesktop,
    },
    ticket::Ticket,
    wire::{DialFault, Target},
};

/// The first wait before a link dials again, and the longest.
const MIN_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const RECOVERY_PROBE_LIMIT: Duration = Duration::from_secs(2);
const RECOVERY_BACKOFF_LIMIT: Duration = Duration::from_secs(2);
const RECOVERY_SPAN: Duration = Duration::from_secs(35);
const STABLE_SESSION: Duration = Duration::from_secs(60);
/// How long stopping waits for the links' dials to close on their own.
const STOP_WAIT: Duration = Duration::from_secs(2);

/// The host's clock: the monotonic and the wall clock read together.
pub fn system_clock() -> Clock {
    Arc::new(|| Now {
        mono: Instant::now(),
        wall: SystemTime::now(),
    })
}

pub struct ServiceConfig {
    /// The key plans must be signed with. A build passes [`crate::built_in_key`].
    pub plan_key: VerifyingKey,
    pub clock: Clock,
    /// Whether the host is held for one of its owner's own sessions now, which no guest is
    /// let in beside. The running RDX Host on a Mac answers its occupancy mark. The Linux
    /// CLI's guest-link host cannot see a running `rdx host` and answers `false`, so it lets a
    /// guest in beside an owner's session: that is the G3 gap (`docs/parity.md`, "Guest
    /// links").
    pub owner_session: OwnerGate,
    /// What this host is called where billing lists its links: the system's host name while
    /// the owner shares it (name sharing on), else nothing, which billing lists as "Unnamed
    /// computer". Sent only with a link minted for billing, cut to what billing lists.
    pub host_name: String,
}

/// See [`ServiceConfig::owner_session`]. Read on the dial's runtime, so it must not block.
pub type OwnerGate = Arc<dyn Fn() -> bool + Send + Sync>;

/// What to mint. The splice and the page are named every time; nothing fills one in.
pub struct MintRequest<'a> {
    /// `ws://` or `wss://`, where the host dials out.
    pub splice: &'a str,
    /// `http://` or `https://`, the page the printed link opens.
    pub page: &'a str,
    /// The signed plan file's bytes.
    pub plan: &'a [u8],
    pub seconds: u64,
    pub control: Control,
    /// Whether the link's guest may be offered this computer's sound (`rdx host guest --audio`).
    /// Without it the desktop is never asked for a sound feed for that guest.
    pub sound: bool,
    /// Whether the link's guest may forward microphone audio (`rdx host guest --mic`).
    /// Strictly refused when `control == Control::ViewOnly`.
    pub mic: bool,
    /// Where billing's `guest-links` is reached, for a link it should know of: `https://`, or
    /// `http://` on a loopback address. `None` reports nothing.
    ///
    /// [`GuestService::mint`] returns a billed link's [`Minted::url`] at once, before billing
    /// has answered. The caller must hold it unshown until the link's
    /// [`LinkEventKind::Registered`], and drop it unshown if the link closes first, as the
    /// control broker does: a link billing did not register is turned off.
    pub billing: Option<&'a str>,
}

/// A minted link. `url` carries the secret: show it once, to the person it is for, and
/// never log or save it.
pub struct Minted {
    pub id: LinkId,
    pub url: Zeroizing<String>,
    /// When the link ends on the wall clock: the seconds asked, or the plan's end if sooner.
    pub ends: SystemTime,
    pub control: Control,
}

impl fmt::Debug for Minted {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("Minted")
            .field("id", &self.id)
            .field("ends", &self.ends)
            .field("control", &self.control)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MintRefusal {
    PlanRejected,
    PlanEnded,
    Empty,
    TooLong,
    Full,
    SpliceAddress,
    PageAddress,
    Random,
    ScreenFailed,
    /// Billing was asked of a bare plan, which has no usage key to sign a ticket with.
    NoUsageKey,
    BillingAddress,
    /// This build reports nothing to billing (feature `billing`).
    BillingNotBuilt,
    /// The billing reports could not start, or could take no more just now.
    BillingUnavailable,
    /// Microphone forwarding was requested on a view-only guest link (`Control::ViewOnly`).
    MicRequiresInput,
}

/// Why billing would not register a link, which the host then turned off unshown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BillingRefusal {
    /// Another plan's issue holds its id: the link is burned. A new mint is a fresh id.
    Forbidden,
    Conflict,
    BadEnd,
    Ended,
    UnknownIssue,
    /// Not reached, no answer in time, or an answer that is none of billing's.
    Unavailable,
}

impl fmt::Display for MintRefusal {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&rdx_control::guest::refusal_line((*self).into()))
    }
}

impl std::error::Error for MintRefusal {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartError {
    Thread,
    Random,
}

impl fmt::Display for StartError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&rdx_control::guest::refusal_line((*self).into()))
    }
}

impl std::error::Error for StartError {}

/// Why a link opens nothing more. The last event of every link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkClose {
    Expired,
    TurnedOff,
    ScreenFailed,
    /// The service stopped, which ends every link it holds.
    HostStopped,
    /// Its owner revoked it where billing lists it, and the host turned it off.
    Revoked,
    /// Billing would not register it, and the host turned it off before it was shown.
    BillingRefused(BillingRefusal),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkEventKind {
    /// The host is dialling the splice.
    Dialing,
    /// The splice took the dial; the host waits for the guest.
    Waiting,
    /// The splice could not be reached; the host dials again after `retry`.
    Unreachable {
        cause: DialFault,
        retry: Duration,
    },
    /// The splice closed the dial before a guest's message 1.
    SpliceClosed,
    NotAdmitted(NotAdmitted),
    /// A guest is in and sees the screen; `input` says whether it may use the pointer, and
    /// `sound` what the host gave it of the desktop's sound.
    Admitted {
        input: bool,
        sound: GuestSound,
    },
    SessionEnded(SessionEnd),
    /// Billing registered the link, which may now be shown.
    Registered,
    /// The host could not ask billing whether the link was revoked; it stays on. Said once
    /// until billing answers again.
    BillingUnreachable,
    Closed(LinkClose),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkEvent {
    pub link: LinkId,
    pub kind: LinkEventKind,
}

impl fmt::Display for LinkEvent {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let link = self.link.short().as_str();
        out.write_str(&rdx_control::guest::report_line(&link, self.kind.into()))
    }
}

pub(crate) struct Shared {
    pub(crate) links: GuestLinks,
    pub(crate) screen: Screen,
    pub(crate) desktop: DesktopWorker,
    events: std_mpsc::Sender<LinkEvent>,
    pub(crate) clock: Clock,
    plan_key: VerifyingKey,
    pub(crate) instance: HostInstance,
    pub(crate) owner_session: OwnerGate,
    /// Whether a Web Connect standby runs (`crate::web_host`): one at most.
    web_running: Arc<std::sync::atomic::AtomicBool>,
    /// Live host-side consent for bilateral Direct UDP P2P on guest links (fail-closed `false`
    /// by default).
    pub(crate) direct_p2p: Arc<std::sync::atomic::AtomicBool>,
    /// Live host-side gate for Web Connect microphone forwarding (fail-closed `false` by default;
    /// `SharedDesktop::mic()` still decides whether a virtual mic is available).
    pub(crate) web_mic: Arc<std::sync::atomic::AtomicBool>,
    /// The running standby's stop, which stopping the service sends too.
    web_stop: std::sync::Mutex<Option<Arc<tokio::sync::watch::Sender<bool>>>>,
    /// The Web Connect grants this service took, kept across standbys (and across broker
    /// restarts when shared via [`GuestService::start_with_seen_grants`]) so that a grant opens
    /// at most one session however often the standby or service starts again.
    pub(crate) seen_grants: Arc<std::sync::Mutex<crate::web_grant::SeenGrants>>,
    #[cfg(feature = "billing")]
    host_name: String,
    /// The billing reports, started at the first link minted for billing.
    #[cfg(feature = "billing")]
    billing: std::sync::OnceLock<Option<crate::billing::Reporter>>,
}

impl Shared {
    fn emit(&self, link: LinkId, kind: LinkEventKind) {
        let _ = self.events.send(LinkEvent { link, kind });
    }

    /// A billed link closed: billing hears it ended, if it registered the link.
    #[cfg(feature = "billing")]
    fn report_ended(&self, id: LinkId) {
        if let Some(Some(reporter)) = self.billing.get() {
            reporter.send_ended(id);
        }
    }

    #[cfg(not(feature = "billing"))]
    fn report_ended(&self, _: LinkId) {}

    #[cfg(feature = "billing")]
    fn stop_billing(&self, join: bool) {
        if let Some(Some(reporter)) = self.billing.get() {
            reporter.stop(join);
        }
    }

    #[cfg(not(feature = "billing"))]
    fn stop_billing(&self, _: bool) {}
}

/// Where a link is reported, once its address is checked.
#[cfg(feature = "billing")]
type BillingTarget = reqwest::Url;
/// A build without `billing` reports nowhere, so it has no address to keep.
#[cfg(not(feature = "billing"))]
enum BillingTarget {}

#[cfg(feature = "billing")]
fn billing_target(text: &str) -> Result<BillingTarget, MintRefusal> {
    crate::billing::address(text).ok_or(MintRefusal::BillingAddress)
}

#[cfg(not(feature = "billing"))]
fn billing_target(text: &str) -> Result<BillingTarget, MintRefusal> {
    rdx_control::guest::billing_address(text).map_err(|_| MintRefusal::BillingAddress)?;
    Err(MintRefusal::BillingNotBuilt)
}

/// Hold one for the process. Dropping it turns every link off; [`GuestService::stop`] also
/// waits for the dials to close and the desktop to be released.
pub struct GuestService {
    shared: Arc<Shared>,
    runtime: Handle,
    alive: Option<mpsc::Sender<()>>,
    stop: Option<oneshot::Sender<()>>,
    runtime_thread: Option<JoinHandle<()>>,
    desktop_thread: Option<JoinHandle<()>>,
}

impl GuestService {
    /// `desktop` is already started, so a screen that cannot be captured fails before any
    /// link is offered. The dials run on a runtime of the service's own, on its own thread.
    pub fn start(
        config: ServiceConfig,
        desktop: Box<dyn SharedDesktop>,
    ) -> Result<(Self, std_mpsc::Receiver<LinkEvent>), StartError> {
        Self::start_with_seen_grants(config, desktop, Arc::default())
    }

    pub(crate) fn start_with_seen_grants(
        config: ServiceConfig,
        desktop: Box<dyn SharedDesktop>,
        seen_grants: Arc<std::sync::Mutex<crate::web_grant::SeenGrants>>,
    ) -> Result<(Self, std_mpsc::Receiver<LinkEvent>), StartError> {
        let mut instance = [0u8; 32];
        getrandom::getrandom(&mut instance).map_err(|_| StartError::Random)?;
        let thread_hook = desktop.thread_hook();
        #[cfg(unix)]
        if let Some(socket_hook) = desktop.tcp_socket_hook() {
            crate::wire::install_tcp_socket_hook(socket_hook);
        }
        let (desktop, desktop_thread) =
            DesktopWorker::start(desktop).map_err(|_| StartError::Thread)?;
        let (stop, stopped) = oneshot::channel();
        let (alive, mut alive_rx) = mpsc::channel::<()>(1);
        let (ready, handle) = std_mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("rdx-guest-links-ctrl".into())
            .spawn(move || {
                // Two Tokio worker threads let 24 Mbps Noise sealing/flushing run concurrently
                // with incoming input/ACK reads so input never queues behind crypto writes.
                let mut builder = tokio::runtime::Builder::new_multi_thread();
                builder
                    .worker_threads(2)
                    .thread_name("rdx-guest-links")
                    .enable_all();
                if let Some(hook) = thread_hook {
                    builder.on_thread_start(move || hook());
                }
                let runtime = builder.build();
                let Ok(runtime) = runtime else {
                    let _ = ready.send(None);
                    return;
                };
                let _ = ready.send(Some(runtime.handle().clone()));
                runtime.block_on(async move {
                    let _ = stopped.await;
                    let _ = timeout(STOP_WAIT, alive_rx.recv()).await;
                });
                // Bound blocking-pool teardown so a hung spawn_blocking task (e.g. DNS lookup)
                // cannot stall GuestService::stop() indefinitely past STOP_WAIT.
                runtime.shutdown_timeout(Duration::from_millis(100));
            });
        let runtime_thread = match spawned {
            Ok(thread) => thread,
            Err(_) => {
                desktop.stop();
                return Err(StartError::Thread);
            }
        };
        let Some(runtime) = handle.recv().ok().flatten() else {
            desktop.stop();
            return Err(StartError::Thread);
        };
        let (events, received) = std_mpsc::channel();
        let shared = Arc::new(Shared {
            links: GuestLinks::new(),
            screen: Screen::new(),
            desktop,
            events,
            clock: config.clock,
            plan_key: config.plan_key,
            instance: instance_text(&instance),
            owner_session: config.owner_session,
            web_running: Arc::default(),
            direct_p2p: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            web_mic: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            web_stop: std::sync::Mutex::default(),
            seen_grants,
            #[cfg(feature = "billing")]
            host_name: config.host_name,
            #[cfg(feature = "billing")]
            billing: std::sync::OnceLock::new(),
        });
        let service = Self {
            shared,
            runtime,
            alive: Some(alive),
            stop: Some(stop),
            runtime_thread: Some(runtime_thread),
            desktop_thread: Some(desktop_thread),
        };
        Ok((service, received))
    }

    /// Mints one link and starts its dial. The link lives until its end or until it is
    /// turned off, one guest at a time.
    pub fn mint(&self, request: &MintRequest<'_>) -> Result<Minted, MintRefusal> {
        if request.mic && request.control == Control::ViewOnly {
            return Err(MintRefusal::MicRequiresInput);
        }
        let splice =
            base(request.splice, &["ws://", "wss://"]).ok_or(MintRefusal::SpliceAddress)?;
        let page = base(request.page, &["http://", "https://"]).ok_or(MintRefusal::PageAddress)?;
        let billing = request.billing.map(billing_target).transpose()?;
        if self.shared.screen.has_failed() {
            return Err(MintRefusal::ScreenFailed);
        }
        let file = PlanFile::read(request.plan).map_err(|_| MintRefusal::PlanRejected)?;
        let plan = Plan::verify(file.plan(), &self.shared.plan_key)
            .map_err(|_| MintRefusal::PlanRejected)?;
        let usage = file.usage();
        if billing.is_some() && usage.is_none() {
            return Err(MintRefusal::NoUsageKey);
        }
        let link = GuestLink::mint().map_err(|_| MintRefusal::Random)?;
        let id = link.id();
        let dial_url = format!("{splice}/g/{}?side=host", id.text());
        // An address no WebSocket request can be made for would be dialled again and again
        // until the link ends, so it is refused before anything is held.
        Target::parse(&dial_url).map_err(|_| MintRefusal::SpliceAddress)?;
        let mut session = [0u8; 32];
        getrandom::getrandom(&mut session).map_err(|_| MintRefusal::Random)?;
        let relay_signer = RelaySigner::new().map_err(|_| MintRefusal::Random)?;
        let now = (self.shared.clock)();
        let ends = self
            .shared
            .links
            .mint(&plan, &link, now, request.seconds, request.control)
            .map_err(|error| match error {
                MintError::Ended => MintRefusal::PlanEnded,
                MintError::Empty => MintRefusal::Empty,
                MintError::TooLong => MintRefusal::TooLong,
                MintError::Full => MintRefusal::Full,
                MintError::Held => MintRefusal::Random,
            })?;
        let ticket = usage.map(|usage| usage.ticket(id));
        let is_billed = billing.is_some();
        if let (Some(billing), Some(ticket)) = (billing, &ticket) {
            let created = (billing, ticket.clone(), ends, request.control);
            if let Err(refusal) = self.report_created(id, created) {
                self.shared.links.turn_off(id);
                return Err(refusal);
            }
        }
        let spec = LinkSpec {
            url: dial_url,
            lane_url: format!("{splice}/g/{}?side=lane", id.text()),
            id,
            session,
            relay_signer,
            ticket,
            is_billed,
            sound: request.sound,
            mic: request.mic && request.control == Control::Input,
        };
        let alive = self.alive.clone();
        self.runtime
            .spawn(run_link(Arc::clone(&self.shared), spec, alive));
        let url = Zeroizing::new(format!(
            "{page}/g/{}#{}",
            id.text(),
            link.fragment().as_str()
        ));
        Ok(Minted {
            id,
            url,
            ends,
            control: request.control,
        })
    }

    /// Hands the link to the billing reports, starting them at the first, before its dial
    /// starts: the link is shown only once billing has answered.
    #[cfg(feature = "billing")]
    fn report_created(
        &self,
        id: LinkId,
        (url, ticket, ends, control): (BillingTarget, Ticket, SystemTime, Control),
    ) -> Result<(), MintRefusal> {
        use crate::billing::{Created, Reporter};
        let reporter = self.shared.billing.get_or_init(|| {
            let shared = Arc::downgrade(&self.shared);
            Reporter::start(
                Arc::clone(&self.shared.clock),
                Box::new(move |answer| {
                    if let Some(shared) = shared.upgrade() {
                        billing_answer(&shared, answer);
                    }
                }),
            )
        });
        let reporter = reporter.as_ref().ok_or(MintRefusal::BillingUnavailable)?;
        let created = Created {
            id,
            ticket,
            url,
            ends,
            control,
            host_name: self.shared.host_name.clone(),
        };
        if reporter.send_created(created) {
            Ok(())
        } else {
            Err(MintRefusal::BillingUnavailable)
        }
    }

    #[cfg(not(feature = "billing"))]
    fn report_created(
        &self,
        _: LinkId,
        (target, ..): (BillingTarget, Ticket, SystemTime, Control),
    ) -> Result<(), MintRefusal> {
        match target {}
    }

    /// Starts this computer's Web Connect standby (`crate::web_host`), which runs until the
    /// handle is dropped. One at a time.
    pub fn serve_web(
        &self,
        config: crate::web_host::WebConfig,
    ) -> Result<
        (
            crate::web_host::WebHandle,
            std_mpsc::Receiver<crate::web_host::WebEvent>,
        ),
        crate::web_host::WebStartError,
    > {
        use std::sync::atomic::Ordering;

        use crate::web_host::{host_id_text, WebHandle, WebStartError};
        let relay = base(&config.relay, &["ws://", "wss://"]).ok_or(WebStartError::Relay)?;
        let url = format!("{relay}/w/{}?side=host", host_id_text(&config.host_id));
        Target::parse(&url).map_err(|_| WebStartError::Relay)?;
        if self.shared.web_running.swap(true, Ordering::AcqRel) {
            return Err(WebStartError::Running);
        }
        // Reset however the standby ends, a panic included.
        struct Running(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Running {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let running = Running(Arc::clone(&self.shared.web_running));
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let stop = Arc::new(stop);
        *self.shared.web_stop.lock().expect("web stop") = Some(Arc::clone(&stop));
        let (events, received) = std_mpsc::channel();
        let shared = Arc::clone(&self.shared);
        let alive = self.alive.clone();
        self.runtime.spawn(async move {
            let said = events.clone();
            crate::web_host::run_web(shared, url, config, events, stopped, alive).await;
            // Free before it says so, so that whoever hears it can start another.
            drop(running);
            let _ = said.send(crate::web_host::WebEvent::Stopped);
        });
        Ok((WebHandle { stop }, received))
    }

    /// Enables or revokes live host-side consent for bilateral Direct UDP P2P on guest links.
    /// Defaults to `false` (strictly fail-closed).
    pub fn set_direct_p2p(&self, allow: bool) {
        self.shared
            .direct_p2p
            .store(allow, std::sync::atomic::Ordering::Release);
    }

    /// Returns a shared handle to this host's live Direct UDP P2P consent switch.
    pub fn direct_p2p(&self) -> Arc<std::sync::atomic::AtomicBool> {
        Arc::clone(&self.shared.direct_p2p)
    }

    /// Enables or disables viewer-to-host microphone forwarding for Web Connect sessions.
    pub fn set_web_mic(&self, allow: bool) {
        self.shared
            .web_mic
            .store(allow, std::sync::atomic::Ordering::Release);
    }

    /// Returns a shared handle to this host's Web Connect microphone gate.
    pub fn web_mic(&self) -> Arc<std::sync::atomic::AtomicBool> {
        Arc::clone(&self.shared.web_mic)
    }

    /// Turns a link off: its dial closes and a guest it admitted is disconnected, as
    /// `link_off`. Returns whether the host held the link.
    pub fn turn_off(&self, id: LinkId) -> bool {
        self.shared.links.turn_off(id)
    }

    /// Whether the service's screen failed, which it keeps until it is stopped.
    pub(crate) fn has_failed(&self) -> bool {
        self.shared.screen.has_failed()
    }

    /// How many guest links the service holds now, at most [`crate::MAX_LINKS`]. A link turned
    /// off or ended is not among them, though its dial or session may still be closing, and a
    /// Web Connect session is not one.
    pub fn live(&self) -> usize {
        self.shared.links.guest_len()
    }

    /// Turns every link off, waits up to two seconds for their dials to close, then
    /// releases the screen and waits for that. Call it from a thread that is not running
    /// async work.
    pub fn stop(mut self) {
        self.shut(true);
    }

    fn shut(&mut self, join: bool) {
        // Before the links, so the standby does not wait again once its session ends.
        if let Some(stop) = self.shared.web_stop.lock().expect("web stop").take() {
            stop.send_replace(true);
        }
        self.shared.links.turn_off_all();
        drop(self.alive.take());
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let (true, Some(thread)) = (join, self.runtime_thread.take()) {
            let _ = thread.join();
        }
        // After the links' dials, so the ends they reported are made.
        self.shared.stop_billing(join);
        self.shared.desktop.stop();
        if let (true, Some(thread)) = (join, self.desktop_thread.take()) {
            let _ = thread.join();
        }
    }
}

impl Drop for GuestService {
    fn drop(&mut self) {
        self.shut(false);
    }
}

/// The address with any trailing slash removed, if it has one of `schemes` and no query or
/// fragment of its own.
fn base<'a>(address: &'a str, schemes: &[&str]) -> Option<&'a str> {
    let trimmed = address.trim_end_matches('/');
    let rest = schemes
        .iter()
        .find_map(|scheme| trimmed.strip_prefix(scheme))?;
    (!rest.is_empty() && !rest.contains(['?', '#']) && !rest.chars().any(char::is_whitespace))
        .then_some(trimmed)
}

struct LinkSpec {
    url: String,
    /// Where the link's datagram lane dials from its protected seat (§10.3 of
    /// `docs/superpowers/specs/2026-11-18-guest-datagram-lane-design.md`): that seat's own relay.
    /// A direct seat's lane dials its own machine.
    lane_url: String,
    id: LinkId,
    session: [u8; 32],
    relay_signer: RelaySigner,
    /// Sent to the splice with every dial: the link's ticket, for a plan bundle's link.
    ticket: Option<Ticket>,
    /// Whether billing was told of the link, and so hears it ended.
    is_billed: bool,
    /// Whether its guests may be offered the desktop's sound.
    sound: bool,
    /// Whether its guests may forward microphone audio (`Control::Input && mic`).
    mic: bool,
}

#[derive(Default)]
struct Recovery {
    episode: RecoveryEpisode,
    probe_pending: bool,
}

#[derive(Default)]
enum RecoveryEpisode {
    #[default]
    Ready,
    Active {
        until: Instant,
    },
    Spent,
}

impl Recovery {
    fn connect_limit(&mut self, now: Instant) -> Duration {
        if matches!(self.episode, RecoveryEpisode::Active { until } if now >= until) {
            self.episode = RecoveryEpisode::Spent;
        }
        if std::mem::take(&mut self.probe_pending) {
            RECOVERY_PROBE_LIMIT
        } else {
            CONNECT_LIMIT
        }
    }

    fn ended(&mut self, end: SessionEnd, admitted_at: Option<Instant>, now: Instant) {
        if admitted_at.is_some_and(|at| now.saturating_duration_since(at) >= STABLE_SESSION) {
            self.episode = RecoveryEpisode::Ready;
        }
        if end == SessionEnd::Stale {
            self.probe_pending = true;
            if matches!(self.episode, RecoveryEpisode::Ready) {
                self.episode = RecoveryEpisode::Active {
                    until: now + RECOVERY_SPAN,
                };
            }
        }
    }

    fn pause(&self, backoff: &mut Duration) -> Duration {
        let limit = if matches!(self.episode, RecoveryEpisode::Active { .. }) {
            RECOVERY_BACKOFF_LIMIT
        } else {
            MAX_BACKOFF
        };
        let pause = (*backoff).min(limit);
        *backoff = (pause * 2).min(limit);
        pause
    }
}

async fn run_link(shared: Arc<Shared>, mut spec: LinkSpec, _alive: Option<mpsc::Sender<()>>) {
    let id = spec.id;
    let mut backoff = MIN_BACKOFF;
    let mut recovery = Recovery::default();
    let mut path = None;
    // `mint` gave the address one of these two schemes exactly.
    let mut direct = DirectRoute::new(
        id,
        spec.url.starts_with("wss://"),
        spec.relay_signer.public_key(),
        spec.ticket.clone(),
        Arc::clone(&shared.clock),
    );
    // The link's datagram attempts, kept across its sessions and reconnects for as long as it
    // runs, and never written anywhere.
    let mut datagrams = DatagramRecord::new((shared.clock)().mono);
    let close = loop {
        if shared.screen.has_failed() {
            break LinkClose::ScreenFailed;
        }
        let Some(relay_claim) = spec.relay_signer.next(id) else {
            break LinkClose::TurnedOff;
        };
        shared.emit(id, LinkEventKind::Dialing);
        let dial_spec = DialSpec {
            connect_limit: recovery.connect_limit((shared.clock)().mono),
            url: spec.url.clone(),
            lane_url: spec.lane_url.clone(),
            id,
            instance: shared.instance.clone(),
            session: spec.session,
            relay_claim,
            signer: &mut spec.relay_signer,
            ticket: spec.ticket.clone(),
            clock: Arc::clone(&shared.clock),
            owner_session: Arc::clone(&shared.owner_session),
            mic: spec.mic,
        };
        let dialled = tokio::time::Instant::now();
        let outcome = dial(
            &shared.links,
            &shared.screen,
            dial_spec,
            &mut direct,
            || shared.emit(id, LinkEventKind::Waiting),
        )
        .await;
        let pause = match outcome {
            DialOutcome::Admitted(pipe) => {
                let kept = (&mut recovery, &mut path, &mut datagrams, &mut direct);
                match serve(&shared, &spec, pipe, &mut backoff, kept).await {
                    Ok(pause) => pause,
                    Err(close) => break close,
                }
            }
            DialOutcome::NotAdmitted(not) => {
                shared.emit(id, LinkEventKind::NotAdmitted(not));
                if not == NotAdmitted::Unavailable {
                    break LinkClose::ScreenFailed;
                }
                recovery.pause(&mut backoff)
            }
            DialOutcome::Unreachable(cause) => {
                let retry = recovery.pause(&mut backoff);
                shared.emit(id, LinkEventKind::Unreachable { cause, retry });
                retry
            }
            DialOutcome::SpliceClosed => {
                shared.emit(id, LinkEventKind::SpliceClosed);
                // A splice that closed a long wait, as one closes an idle seat, is not
                // failing: the next wait starts again from the shortest pause.
                if dialled.elapsed() >= MAX_BACKOFF {
                    backoff = MIN_BACKOFF;
                }
                recovery.pause(&mut backoff)
            }
            DialOutcome::Ended(reason) => break close_of(reason),
        };
        // A handout the session or the dial held is dialled now, beside the protected seat's next
        // dial (§8.6); the pipe that held it is already dropped.
        direct.dial_held(&mut spec.relay_signer);
        let Some(mut watch) = shared.links.watch(id, Arc::clone(&shared.clock)) else {
            break LinkClose::TurnedOff;
        };
        // A direct seat whose guest comes meanwhile ends the pause: the next dial proceeds on it
        // at once (D3).
        tokio::select! {
            biased;
            reason = watch.ended() => break close_of(reason),
            won = direct.delivered() => direct.keep(won),
            () = sleep(pause) => {}
        }
    };
    // An expired link frees its place among the sixteen.
    shared.links.turn_off(id);
    shared.emit(id, LinkEventKind::Closed(close));
    if spec.is_billed {
        shared.report_ended(id);
    }
}

/// What the service does of billing's answer about one of its links. Turning a link off is
/// what its close then reports, so nothing is said of a link before the host has done it.
#[cfg(feature = "billing")]
fn billing_answer(shared: &Shared, answer: crate::billing::Answer) {
    use crate::billing::Answer;
    match answer {
        Answer::Registered(id) => shared.emit(id, LinkEventKind::Registered),
        Answer::Refused(id, refusal) => {
            shared.links.turn_off_for(id, EndReason::Unbilled(refusal));
        }
        Answer::Revoked(id) => {
            shared.links.turn_off_for(id, EndReason::Revoked);
        }
        Answer::Unreachable(ids) => {
            for id in ids {
                shared.emit(id, LinkEventKind::BillingUnreachable);
            }
        }
    }
}

/// What a link keeps across its sessions: its recovery, the path a stale session measured on its
/// route, its datagram record, and its direct route.
type Kept<'a> = (
    &'a mut Recovery,
    &'a mut Option<(RelayRoute, PathSeed)>,
    &'a mut DatagramRecord,
    &'a mut DirectRoute,
);

/// One session the handshake let in, as what it came to: the pause before the link dials
/// again, or the link's close. The guest is reported in only once the desktop has begun.
async fn serve(
    shared: &Arc<Shared>,
    spec: &LinkSpec,
    mut pipe: Box<GuestPipe>,
    backoff: &mut Duration,
    (recovery, path, datagrams, direct): Kept<'_>,
) -> Result<Duration, LinkClose> {
    let id = spec.id;
    let input = pipe.input();
    let reporter = Arc::clone(shared);
    let is_asked = spec.sound;
    let mut admitted_at = None;
    let begun = |is_given| {
        admitted_at = Some((shared.clock)().mono);
        let sound = GuestSound::of(is_asked, is_given);
        reporter.emit(id, LinkEventKind::Admitted { input, sound });
    };
    // The lane dials the pipe's own relay with the generation of its own seat's claim, which a
    // direct claim made since has passed (§8.5).
    let route = pipe.route();
    let lane_url = pipe.lane_url().to_owned();
    let lane = LaneLend::guest_link(
        datagrams,
        &lane_url,
        id,
        pipe.generation(),
        &spec.relay_signer,
        Arc::clone(&shared.direct_p2p),
    );
    // A path measured on another route says nothing of this one (D5).
    let seed = path
        .take()
        .filter(|(measured, _)| *measured == route)
        .map(|(_, seed)| seed);
    let outcome = share(
        &mut pipe,
        &shared.desktop,
        spec.sound,
        spec.mic,
        &shared.owner_session,
        (seed, Some(lane)),
        begun,
    )
    .await;
    direct.hold(pipe.take_held());
    // The seat is free before the end is reported, and before a held handout is dialled.
    drop(pipe);
    let end = match outcome {
        Ok((end, seed)) => {
            if end == SessionEnd::Stale {
                *path = Some((route, seed));
            }
            end
        }
        Err(NotBegun::Ended(reason)) => return Err(close_of(reason)),
        Err(NotBegun::OwnerSession) => {
            shared.emit(id, LinkEventKind::NotAdmitted(NotAdmitted::OwnerSession));
            return Ok(recovery.pause(backoff));
        }
        Err(NotBegun::ScreenFailed) => {
            shared.screen.fail();
            shared.emit(id, LinkEventKind::NotAdmitted(NotAdmitted::Unavailable));
            return Err(LinkClose::ScreenFailed);
        }
    };
    recovery.ended(end, admitted_at, (shared.clock)().mono);
    shared.emit(id, LinkEventKind::SessionEnded(end));
    match end {
        SessionEnd::LinkOff => Err(LinkClose::TurnedOff),
        SessionEnd::LinkExpired => Err(LinkClose::Expired),
        SessionEnd::HostStopped => Err(LinkClose::HostStopped),
        SessionEnd::ScreenFailed => {
            shared.screen.fail();
            Err(LinkClose::ScreenFailed)
        }
        SessionEnd::GuestLeft
        | SessionEnd::Stale
        | SessionEnd::Damaged
        | SessionEnd::OwnerSession => {
            *backoff = MIN_BACKOFF;
            Ok(MIN_BACKOFF)
        }
    }
}

fn close_of(reason: EndReason) -> LinkClose {
    match reason {
        EndReason::LinkOff => LinkClose::TurnedOff,
        EndReason::LinkExpired => LinkClose::Expired,
        EndReason::HostStopped => LinkClose::HostStopped,
        #[cfg(feature = "billing")]
        EndReason::Revoked => LinkClose::Revoked,
        #[cfg(feature = "billing")]
        EndReason::Unbilled(refusal) => LinkClose::BillingRefused(refusal),
    }
}

fn instance_text(bytes: &[u8; 32]) -> HostInstance {
    let text: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    text.parse().expect("32 bytes are 64 hex characters")
}
