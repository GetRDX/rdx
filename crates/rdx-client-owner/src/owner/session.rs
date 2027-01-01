use super::{SessionEvent, SessionMessage};
use crate::{EventSink, Input, SessionOutput, SessionRun, SessionRunner};
use rdx_control::client_owner::{wire::*, AttemptKey};
use rdx_control::{HostEndpoint, HostSnapshot, HostTransport, ViewerOutcome};
use rdx_session::{
    lan::{
        name_sharing::Setting, ExperimentalLanHelper, LanObservation, PendingHandle, SavedPairing,
        SavedPairingState,
    },
    peer_name::Sharing,
    DesktopRequest, DesktopTarget, PeerIdentity, PublicAddress, PublicTarget, Session,
};
use std::{sync::Arc, time::Duration};
#[cfg(test)]
use tokio::sync::OnceCell;
use tokio::sync::{mpsc, oneshot, watch, Semaphore};
use tokio::time::Instant;

pub(super) use crate::SharedHelper;

/// The pairing store's outbound role as this owner reaches it.
#[derive(Clone)]
pub(crate) enum Store {
    /// The bridge's: opened on first use and kept for the owner's life.
    Kept(SharedHelper),
    /// The app's: a use taken from the process's one holder for each piece of work and
    /// given back as that work ends, so the role is let go of once the app idles.
    Lent(Arc<dyn crate::StoreSource>),
}

impl From<SharedHelper> for Store {
    fn from(helper: SharedHelper) -> Self {
        Self::Kept(helper)
    }
}

impl Store {
    /// Whether the role is held now, so that a join need not open the store.
    pub(super) fn is_held(&self) -> bool {
        match self {
            Self::Kept(helper) => helper.get().is_some(),
            Self::Lent(source) => source.is_held(),
        }
    }
}

/// A use of the store's helper, which lasts as long as any clone of this does.
#[derive(Clone)]
pub(super) struct Held {
    helper: Arc<ExperimentalLanHelper>,
    _lent: Option<Arc<crate::LentStore>>,
}

impl std::ops::Deref for Held {
    type Target = Arc<ExperimentalLanHelper>;

    fn deref(&self) -> &Self::Target {
        &self.helper
    }
}

pub(super) struct Job {
    pub key: AttemptKey,
    /// Whether a terminal keeps this attempt for its whole life, as `rdx tui` does. One that
    /// `rdx join` hands to the viewer is not managed.
    pub is_managed: bool,
    /// Whether the terminal this attempt came from asked for its steps.
    pub has_steps: bool,
    pub target: Target,
    pub baseline: Option<super::discovery::Baseline>,
    pub helper: Store,
    pub events: mpsc::Sender<SessionMessage>,
    pub credits: Arc<Semaphore>,
    pub input: mpsc::Receiver<Result<Input, ()>>,
    pub code: mpsc::Receiver<PairingCode>,
    pub stop: watch::Receiver<bool>,
    pub clipboard: Arc<Semaphore>,
    pub native: Option<crate::native_clipboard::Endpoint>,
    pub runner: SessionRunner,
    pub request: DesktopRequest,
    /// The display the window starts on, as the terminal's open named it.
    pub display: Option<u8>,
    /// The application whose window alone the session shows, as the terminal's open named it.
    pub app: Option<String>,
}

/// What a failed attempt ended on: the owner's code for it, which the attempt's terminal is
/// sent, and the host's refusal of this device where that is what the code stands for. The
/// refusal is for the viewer's window alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Failure {
    pub code: ErrorCode,
    pub reason: Option<EndReason>,
}

impl From<ErrorCode> for Failure {
    fn from(code: ErrorCode) -> Self {
        Self { code, reason: None }
    }
}

pub(super) async fn helper(store: &Store, deadline: Instant) -> Result<Held, ErrorCode> {
    let shared = match store {
        Store::Kept(shared) => shared,
        Store::Lent(source) => {
            let within = deadline.saturating_duration_since(Instant::now());
            let lent = tokio::time::timeout_at(deadline, source.take(within))
                .await
                .map_err(|_| ErrorCode::Unavailable)?
                .map_err(|_| ErrorCode::Unavailable)?;
            let helper = lent.helper.clone();
            let _lent = Some(Arc::new(lent));
            return Ok(Held { helper, _lent });
        }
    };
    let helper = tokio::time::timeout_at(
        deadline,
        shared.get_or_try_init(|| async {
            ExperimentalLanHelper::open_installed(deadline)
                .await
                .map(Arc::new)
                .map_err(|_| ErrorCode::Unavailable)
        }),
    )
    .await
    .map_err(|_| ErrorCode::Unavailable)?
    .cloned()?;
    Ok(Held {
        helper,
        _lent: None,
    })
}

/// How long a join waits to learn what it does about this computer's name.
const NAME_READ: Duration = Duration::from_secs(2);

/// What this computer does about its own name on the LAN join it is about to make: the
/// person's saved choice (`rdx devices share-name`), read anew for every join so that a
/// changed choice holds from the next one, and this computer's name where the choice shares
/// it. Both are read off the owner's one thread, and the join waits for the two together only
/// so long, and not at all once the attempt is stopped. A choice that could not be read in
/// time withholds the name: whether the person chose to keep it private is not known then, so
/// the host drops the name it kept, until a later join reads the choice again. A name that
/// could not be read in time says nothing either way, so the host keeps the one it has.
async fn name_sharing(stop: &mut watch::Receiver<bool>) -> Result<Sharing, ErrorCode> {
    use rdx_session::lan::name_sharing as names;
    let until = Instant::now() + NAME_READ;
    let setting = read_until(stop, until, names::setting).await?;
    let setting = setting.unwrap_or(Setting::Unreadable);
    let name = match setting {
        Setting::On => read_until(stop, until, names::local).await?.flatten(),
        Setting::Off | Setting::Unreadable => None,
    };
    Ok(names::sharing(setting, || name))
}

/// What `read` returns, read off the owner's one thread: None when it failed or is still going
/// at `until`, which it is then left to finish alone. The system's answer for the name has no
/// time limit of its own, and the disk the choice is on may stall.
async fn read_until<T: Send + 'static>(
    stop: &mut watch::Receiver<bool>,
    until: Instant,
    read: impl FnOnce() -> T + Send + 'static,
) -> Result<Option<T>, ErrorCode> {
    let read = tokio::task::spawn_blocking(read);
    tokio::select! {
        biased;
        _ = stop.changed() => Err(ErrorCode::Cancelled),
        read = tokio::time::timeout_at(until, read) => Ok(read.ok().and_then(Result::ok)),
    }
}

fn public_target(target: rdx_control::viewer::Target) -> Result<PublicTarget, ErrorCode> {
    match target {
        rdx_control::viewer::Target::Literal { address } => address
            .parse::<PublicAddress>()
            .map(PublicTarget::Literal)
            .map_err(|_| ErrorCode::InvalidRequest),
        rdx_control::viewer::Target::Selected { endpoints, node } => {
            let endpoints = endpoints
                .iter()
                .map(|address| address.parse::<PublicAddress>())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| ErrorCode::InvalidRequest)?;
            PublicTarget::selected(endpoints, node).map_err(|_| ErrorCode::InvalidRequest)
        }
    }
}

async fn saved_at_route(
    stop: &mut watch::Receiver<bool>,
    helper: &Arc<ExperimentalLanHelper>,
    route: std::net::SocketAddr,
) -> Result<Option<(PendingHandle, LanObservation)>, ErrorCode> {
    if *stop.borrow() {
        return Err(ErrorCode::Cancelled);
    }
    let records = helper
        .saved_pairings(Instant::now() + Duration::from_secs(3))
        .await
        .map_err(|_| ErrorCode::Unavailable)?;
    probe_saved_records(stop, helper, route, records).await
}

async fn probe_saved_records(
    stop: &mut watch::Receiver<bool>,
    helper: &Arc<ExperimentalLanHelper>,
    route: std::net::SocketAddr,
    records: Vec<SavedPairing>,
) -> Result<Option<(PendingHandle, LanObservation)>, ErrorCode> {
    if *stop.borrow() {
        return Err(ErrorCode::Cancelled);
    }
    let mut approved = records
        .into_iter()
        .filter(|record| record.state() == SavedPairingState::Approved)
        .collect::<Vec<_>>();
    approved.sort_by_key(|record| record.route_hint() != route);
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut uncertain = false;
    // The host permits one active connection per source IP.
    for record in approved {
        let handle = record.handle();
        let result = tokio::select! {
            biased;
            _ = stop.changed() => return Err(ErrorCode::Cancelled),
            result = helper.query_status(
                handle,
                route,
                deadline.min(Instant::now() + Duration::from_secs(2)),
            ) => result,
        };
        match result {
            Ok(observed) => return Ok(Some((handle, observed))),
            Err(rdx_session::Error::TargetMismatch) => {}
            Err(_) => uncertain = true,
        }
        if Instant::now() >= deadline {
            return Err(ErrorCode::ConnectionFailed);
        }
    }
    if uncertain {
        Err(ErrorCode::ConnectionFailed)
    } else {
        Ok(None)
    }
}

impl Job {
    async fn permit(
        &self,
        event: impl FnOnce(oneshot::Sender<bool>) -> SessionEvent,
    ) -> Result<(), ErrorCode> {
        if *self.stop.borrow() {
            return Err(ErrorCode::Cancelled);
        }
        let (answer, receive) = oneshot::channel();
        let mut stop = self.stop.clone();
        let operation = async {
            self.notify(event(answer)).await?;
            if receive.await.unwrap_or(false) {
                Ok(())
            } else {
                Err(ErrorCode::Cancelled)
            }
        };
        tokio::select! {
            biased;
            _ = stop.changed() => Err(ErrorCode::Cancelled),
            result = tokio::time::timeout(Duration::from_secs(5), operation) => result.unwrap_or(Err(ErrorCode::Expired)),
        }
    }

    async fn notify(&self, event: SessionEvent) -> Result<(), ErrorCode> {
        let credit = self
            .credits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ErrorCode::Cancelled)?;
        self.events
            .send(SessionMessage {
                key: self.key,
                event,
                _credit: credit,
            })
            .await
            .map_err(|_| ErrorCode::Cancelled)
    }

    /// Says that the attempt is about to take `step`, for a terminal that asked for steps.
    /// It never waits: with no credit or no room left the step is dropped, and the attempt
    /// goes on as if nobody had asked.
    fn step(&self, step: AttemptStep) {
        if !self.has_steps {
            return;
        }
        let Ok(credit) = self.credits.clone().try_acquire_owned() else {
            return;
        };
        let _ = self.events.try_send(SessionMessage {
            key: self.key,
            event: SessionEvent::Step(step),
            _credit: credit,
        });
    }

    async fn until_stopped<T>(
        &mut self,
        future: impl std::future::Future<Output = T>,
    ) -> Result<T, ErrorCode> {
        if *self.stop.borrow() {
            return Err(ErrorCode::Cancelled);
        }
        tokio::select! {
            biased;
            _ = self.stop.changed() => Err(ErrorCode::Cancelled),
            output = future => Ok(output),
        }
    }

    async fn lan_pairing(
        &mut self,
        helper: &Arc<ExperimentalLanHelper>,
        route: std::net::SocketAddr,
        saved: Option<[u8; 16]>,
    ) -> Result<(PendingHandle, Option<LanObservation>), ErrorCode> {
        if let Some(selected) = saved {
            let handle = self
                .until_stopped(helper.saved_pairings(Instant::now() + Duration::from_secs(3)))
                .await?
                .map_err(|_| ErrorCode::Unavailable)?
                .into_iter()
                .find(|record| record.handle().bytes() == &selected)
                .ok_or(ErrorCode::AuthenticationFailed)?
                .handle();
            return Ok((handle, None));
        }
        if let Some((handle, observed)) = saved_at_route(&mut self.stop, helper, route).await? {
            self.notify(SessionEvent::Saved(*handle.bytes())).await?;
            return Ok((handle, Some(observed)));
        }
        self.permit(SessionEvent::PairingRequired).await?;
        let code = tokio::select! {
            biased;
            _ = self.stop.changed() => return Err(ErrorCode::Cancelled),
            code = self.code.recv() => code.ok_or(ErrorCode::Cancelled)?,
        };
        if *self.stop.borrow() {
            return Err(ErrorCode::Cancelled);
        }
        let code = rdx_session::lan::PairingCode::parse(code.as_bytes())
            .map_err(|_| ErrorCode::InvalidRequest)?;
        let approved = self
            .until_stopped(helper.pair(route, code, Instant::now() + Duration::from_secs(15)))
            .await?
            .map_err(|error| self.pairing_error(error))?;
        let handle = approved.handle();
        self.notify(SessionEvent::Saved(*handle.bytes())).await?;
        Ok((handle, None))
    }

    /// Pairs with the host at `route` where no saved pairing answers there, and only then
    /// reports that the attempt is connecting. The order is read: once a code was sent, the
    /// terminal interface takes the next report of connecting as the host's approval of
    /// that code and names the pairing it made. A code the host did not approve must never
    /// be followed by that report.
    async fn pair_then_report_connecting(
        &mut self,
        helper: &Arc<ExperimentalLanHelper>,
        route: std::net::SocketAddr,
        saved: Option<[u8; 16]>,
    ) -> Result<(PendingHandle, Option<LanObservation>), ErrorCode> {
        let paired = self.lan_pairing(helper, route, saved).await?;
        self.permit(SessionEvent::Connecting).await?;
        Ok(paired)
    }

    /// A failed pairing asks the person to check the host's code. For a managed attempt that
    /// is the answer when the host turned the code down, and when it took the request and
    /// then ended the exchange, which is what a host does that has no code open, an expired
    /// one, or one with no tries left. A host that could not be reached or ran out of time is
    /// a failed connection: the code may well have been right. `rdx join` prints one line for
    /// every failed pairing and keeps it, so an attempt it hands off is not told apart.
    fn pairing_error(&self, error: rdx_session::lan::ExchangeError) -> ErrorCode {
        use rdx_session::lan::ExchangeError as Exchange;
        match error {
            Exchange::Authentication
            | Exchange::Declined
            | Exchange::Expired
            | Exchange::Exhausted
            | Exchange::Consumed => ErrorCode::PairingFailed,
            _ if self.is_managed => ErrorCode::ConnectionFailed,
            _ => ErrorCode::PairingFailed,
        }
    }

    /// The admitted session, with the use of the pairing store that a session joined by a
    /// pairing rests on, which lives as long as the session.
    async fn connect(&mut self) -> Result<(Session, Option<Held>), Failure> {
        match self.target.clone() {
            Target::Tailscale {
                target,
                expected_instance,
            } => {
                self.permit(SessionEvent::Connecting).await?;
                let target = public_target(target)?;
                self.step(AttemptStep::CheckingStatus);
                let tailscale = match self
                    .until_stopped(tokio::task::spawn_blocking(
                        rdx_session::find_local_tailscale,
                    ))
                    .await?
                {
                    Ok(Ok(found)) => found.into_local(),
                    Ok(Err(_)) | Err(_) => {
                        return Err(tailscale_failure(rdx_session::Error::DaemonUnavailable));
                    }
                };
                let observed = self
                    .until_stopped(Session::query_status_asking(
                        &target,
                        Arc::clone(&tailscale),
                        rdx_session::StatusCheck::BeforeJoin,
                    ))
                    .await?
                    .map_err(tailscale_failure)?;
                check_instance(expected_instance.as_ref(), &observed.host.instance)?;
                let peer = PeerIdentity::Tailscale(
                    rdx_session::NodeId::try_from(observed.host.node.clone())
                        .map_err(|_| ErrorCode::AuthenticationFailed)?,
                );
                self.permit(|answer| SessionEvent::Observed {
                    peer,
                    instance: observed.host.instance.clone(),
                    answer,
                })
                .await?;
                self.step(AttemptStep::RequestingDesktop);
                let request = self.request.clone();
                self.until_stopped(Session::connect_desktop_asking(
                    DesktopTarget::Observed {
                        address: observed.address,
                        host: observed.host,
                    },
                    request,
                    tailscale,
                ))
                .await?
                .map(|session| (session, None))
                .map_err(tailscale_failure)
            }
            Target::Lan {
                route,
                saved,
                expected_instance,
            } => {
                let route = validate_lan_route(&route).map_err(|_| ErrorCode::InvalidRequest)?;
                if self.baseline.is_some() && !rdx_session::lan::discovery::eligible_route(route) {
                    return Err(ErrorCode::Unavailable.into());
                }
                let connected = self.connect_lan(route, saved, expected_instance.as_ref());
                let (session, held) = connected.await?;
                Ok((session, Some(held)))
            }
        }
    }

    /// Connects to the host at a LAN `route` that `connect` has checked. Each step is said
    /// before the work it names, which is what a terminal that shows it counts the time of.
    async fn connect_lan(
        &mut self,
        route: std::net::SocketAddr,
        saved: Option<[u8; 16]>,
        expected: Option<&rdx_control::HostInstance>,
    ) -> Result<(Session, Held), ErrorCode> {
        if !self.helper.is_held() {
            self.step(AttemptStep::OpeningPairingStore);
        }
        let store = self.helper.clone();
        let helper = self
            .until_stopped(helper(&store, Instant::now() + Duration::from_secs(5)))
            .await??;
        self.step(AttemptStep::CheckingSavedPairings);
        let (handle, probed) = self
            .pair_then_report_connecting(&helper, route, saved)
            .await?;
        let observed = self
            .observe_lan(&helper, handle, route, probed, expected)
            .await?;
        let peer = PeerIdentity::Lan(observed.target().peer().clone());
        self.permit(|answer| SessionEvent::Observed {
            peer,
            instance: observed.target().instance().clone(),
            answer,
        })
        .await?;
        self.step(AttemptStep::RequestingDesktop);
        let sharing = name_sharing(&mut self.stop).await?;
        let deadline = Instant::now() + Duration::from_secs(15);
        let request = self.request.clone();
        let session = self
            .until_stopped(helper.connect_desktop_with(
                handle,
                route,
                Some(observed.target()),
                &sharing,
                request,
                deadline,
            ))
            .await?
            .map_err(session_error)?;
        Ok((session, helper))
    }

    /// The status of the host at `route`: what the check of the saved pairings observed
    /// there, or else the answer to a query of its own. It is refused when the host is not
    /// the instance the attempt expects, and for an attempt opened from a discovery row when
    /// the host is no longer available as that row's watch offered it.
    async fn observe_lan(
        &mut self,
        helper: &Arc<ExperimentalLanHelper>,
        handle: PendingHandle,
        route: std::net::SocketAddr,
        probed: Option<LanObservation>,
        expected: Option<&rdx_control::HostInstance>,
    ) -> Result<LanObservation, ErrorCode> {
        let requested = std::time::Instant::now();
        let observed = match probed {
            Some(observed) => observed,
            None => {
                self.step(AttemptStep::CheckingStatus);
                self.until_stopped(helper.query_status(
                    handle,
                    route,
                    Instant::now() + Duration::from_secs(4),
                ))
                .await?
                .map_err(session_error)?
            }
        };
        check_instance(expected, observed.target().instance())?;
        let is_unavailable = self.baseline.as_ref().is_some_and(|baseline| {
            !observed.status().available()
                || !baseline.permits(
                    observed.target().instance(),
                    &observed.status().availability,
                    requested,
                    std::time::Instant::now(),
                )
        });
        if is_unavailable {
            return Err(ErrorCode::Unavailable);
        }
        Ok(observed)
    }

    pub async fn run(mut self) -> (ViewerOutcome, Option<Failure>) {
        let (mut session, _store) = match self.connect().await {
            Ok(joined) => joined,
            Err(failure) => return (unconnected(failure.code), Some(failure)),
        };
        let peer = session.peer_identity().clone();
        if self
            .permit(|answer| SessionEvent::Admitted { peer, answer })
            .await
            .is_err()
        {
            return (
                if session.close().await.is_ok() {
                    ViewerOutcome::IntentionalDisconnect
                } else {
                    ViewerOutcome::CleanupUncertain
                },
                None,
            );
        }
        let output = session_output(self.key, self.events.clone(), self.credits.clone());
        match (self.runner)(SessionRun {
            attempt: self.key,
            session,
            input: self.input,
            output,
            clipboard: self.clipboard,
            native: self.native,
            public: true,
            stop: Some(self.stop),
            display: self.display,
            app: self.app,
        })
        .await
        {
            Ok(outcome) => (outcome, None),
            Err(error) => (error.outcome, Some(error.code.into())),
        }
    }
}

fn session_output(
    key: AttemptKey,
    events: mpsc::Sender<SessionMessage>,
    credits: Arc<Semaphore>,
) -> SessionOutput {
    let immediate_events = events.clone();
    let immediate_credits = credits.clone();
    let immediate: EventSink = Arc::new(move |value| {
        let event = WindowEvent::from_renderer_json(value).map_err(|_| ())?;
        let credit = immediate_credits
            .clone()
            .try_acquire_owned()
            .map_err(|_| ())?;
        immediate_events
            .try_send(SessionMessage {
                key,
                event: SessionEvent::Window(event),
                _credit: credit,
            })
            .map_err(|_| ())
    });
    SessionOutput {
        immediate,
        signaling: Arc::new(move |value| {
            let events = events.clone();
            let credits = credits.clone();
            Box::pin(async move {
                let event = WindowEvent::from_renderer_json(value).map_err(|_| ())?;
                tokio::select! {
                    biased;
                    _ = events.closed() => Err(()),
                    result = tokio::time::timeout(Duration::from_secs(5), async {
                        let credit = credits.acquire_owned().await.map_err(|_| ())?;
                        events.send(SessionMessage {
                            key,
                            event: SessionEvent::Window(event),
                            _credit: credit,
                        }).await.map_err(|_| ())
                    }) => result.unwrap_or(Err(())),
                }
            })
        }),
    }
}

/// The owner's code for what a session reported. A host that refuses this device is reported
/// as a failed authentication, which ends the attempt for good: the terminal wire has no
/// code for a refusal, and a failed connection would be asked for again until the tries run
/// out, each of them refused. The terminal that opened the attempt asks the host itself to
/// learn which of the two it was. A window that owns its session has nobody to ask, so the
/// viewer is told apart from the code: see `tailscale_failure`.
fn session_error(error: rdx_session::Error) -> ErrorCode {
    use rdx_session::Error;
    match error {
        Error::Busy => ErrorCode::Busy,
        Error::Unauthorized | Error::TargetMismatch | Error::NotPermitted => {
            ErrorCode::AuthenticationFailed
        }
        // Only the app asks for a Direct session, and only a CLI that launched it is told so
        // (`Runtime::direct_unavailable`): anyone else is told a failed connection.
        Error::DirectUnavailable => ErrorCode::DirectUnavailable,
        _ => ErrorCode::ConnectionFailed,
    }
}

/// What a failed connection to a Tailscale host ends its attempt on: the owner's code, and
/// the refusal when the host said that it does not allow this device. Only a Tailscale host
/// says so, and the session believes it only of the device it verified at that address. A
/// refusal comes in place of the host's greeting, so it is believed before the hosting
/// instance can be compared, and for a target typed as an address before the node the owner
/// pinned can be: a restarted host that now refuses is a refusal, and it is no proof that
/// either pin was checked. No other failed authentication is a refusal: a host that greets
/// and then is not the pinned node or instance, a node other than the one the target names,
/// and a device that is not the owner's have said nothing about this device.
fn tailscale_failure(error: rdx_session::Error) -> Failure {
    let is_refused = error == rdx_session::Error::NotPermitted;
    Failure {
        code: session_error(error),
        reason: is_refused.then_some(EndReason::NotPermitted),
    }
}

/// How an attempt ends that never got its session, by the reason. Only a lost connection is
/// asked for again, by a terminal or by a window that recovers.
fn unconnected(error: ErrorCode) -> ViewerOutcome {
    match error {
        ErrorCode::Cancelled => ViewerOutcome::IntentionalDisconnect,
        // Asking again would get the same answer, so it is no lost connection.
        ErrorCode::AuthenticationFailed
        | ErrorCode::InvalidRequest
        | ErrorCode::DirectUnavailable => ViewerOutcome::Fatal,
        ErrorCode::Unavailable
        | ErrorCode::Busy
        | ErrorCode::Expired
        | ErrorCode::ConnectionFailed
        | ErrorCode::PairingFailed
        | ErrorCode::CleanupUncertain
        | ErrorCode::Internal => ViewerOutcome::ConnectionLost,
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
pub(super) mod lan_rejoin_tests {
    use super::*;
    use rdx_session::{
        lan::{ExperimentalLanHost, ExperimentalStoreChannel, LanIngress, PairingCode},
        AuthenticatedIntent, HostInstance, HostStatus,
    };
    use std::{
        os::unix::fs::DirBuilderExt,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    /// The pairing library runs two password computations at a time and turns a third away as
    /// busy, so the tests that pair take turns.
    static PAIRING_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    pub(in crate::owner) struct Root(PathBuf);
    impl Root {
        fn new(label: &str) -> Self {
            let shared = if cfg!(target_os = "macos") {
                "/private/tmp"
            } else {
                "/tmp"
            };
            // The store takes only some file systems, and a machine's shared temporary
            // directory may be on another: a run can name its scratch directory, as it
            // does for the session crate's own store tests.
            let parent = std::env::var_os("RDX_LAN_TEST_ROOT")
                .map_or_else(|| PathBuf::from(shared), PathBuf::from);
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = parent.join(format!(
                "rdx-lan-rejoin-{label}-{}-{unique}",
                std::process::id()
            ));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap();
            Self(path)
        }
    }
    impl Drop for Root {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    /// A helper on a pairing store of its own with nothing saved in it. The runtime's tests
    /// give it to an attempt whose task they run, which would otherwise open the installed
    /// store.
    pub(in crate::owner) async fn empty_helper(label: &str) -> (Root, Arc<ExperimentalLanHelper>) {
        let root = Root::new(label);
        let deadline = Instant::now() + Duration::from_secs(15);
        let channel = ExperimentalStoreChannel::Development;
        let helper = ExperimentalLanHelper::open(root.0.clone(), channel, deadline).await;
        (root, Arc::new(helper.unwrap()))
    }

    fn serve(
        host: Arc<ExperimentalLanHost>,
        listener: tokio::net::TcpListener,
    ) -> tokio::task::JoinHandle<()> {
        let instance: HostInstance = "a".repeat(64).parse().unwrap();
        tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let host = host.clone();
                let instance = instance.clone();
                tokio::spawn(async move {
                    if let Ok(LanIngress::AuthenticatedIntent(AuthenticatedIntent::Status(
                        request,
                    ))) = host
                        .ingress(socket, &instance, Instant::now() + Duration::from_secs(15))
                        .await
                    {
                        let status = HostStatus {
                            availability: Default::default(),
                            listener: "listening".into(),
                            screen_capture: "unverified".into(),
                            accessibility: "unverified".into(),
                            desktop: "unverified".into(),
                            occupancy: "idle".into(),
                        };
                        request.status(status).await.unwrap();
                    }
                });
            }
        })
    }

    /// What a managed pairing at `route` ends with when the person types `typed` and nothing
    /// is saved.
    async fn refused_pairing(
        helper: &Arc<ExperimentalLanHelper>,
        route: std::net::SocketAddr,
        typed: &[u8; 8],
    ) -> ErrorCode {
        failed_pairing(helper, route, typed, true).await
    }

    /// The same for an attempt `rdx join` hands to the viewer when `is_managed` is false.
    async fn failed_pairing(
        helper: &Arc<ExperimentalLanHelper>,
        route: std::net::SocketAddr,
        typed: &[u8; 8],
        is_managed: bool,
    ) -> ErrorCode {
        match attempt(helper, route, typed, is_managed).await {
            (Err(error), _) => error,
            (Ok(()), _) => panic!("the pairing was approved"),
        }
    }

    /// The ends an attempt's job is stopped by losing: its input, its code and its stop.
    type Held = (
        mpsc::Sender<Result<Input, ()>>,
        mpsc::Sender<rdx_control::client_owner::wire::PairingCode>,
        watch::Sender<bool>,
    );

    /// The job of an attempt at `route` on `helper`'s store, with `typed` waiting for its
    /// code prompt, and what it tells its owner.
    async fn job(
        helper: &Arc<ExperimentalLanHelper>,
        route: std::net::SocketAddr,
        typed: &[u8; 8],
        is_managed: bool,
        has_steps: bool,
    ) -> (Job, mpsc::Receiver<SessionMessage>, Held) {
        let key = serde_json::from_value(serde_json::json!({
            "owner": "a".repeat(64), "request": "b".repeat(64), "number": 1
        }))
        .unwrap();
        let (events, messages) = mpsc::channel(8);
        let (input_sender, input) = mpsc::channel(1);
        let (code_sender, code) = mpsc::channel(1);
        let (stop_sender, stop) = watch::channel(false);
        let job = Job {
            key,
            is_managed,
            has_steps,
            target: Target::Lan {
                route: route.to_string(),
                saved: None,
                expected_instance: None,
            },
            baseline: None,
            helper: Arc::new(OnceCell::new_with(Some(helper.clone()))).into(),
            events,
            credits: Arc::new(Semaphore::new(8)),
            input,
            code,
            stop,
            clipboard: Arc::new(Semaphore::new(1)),
            native: None,
            runner: super::super::tests::runner(),
            request: DesktopRequest::default(),
            display: None,
            app: None,
        };
        let typed = rdx_control::client_owner::wire::PairingCode::parse(typed).unwrap();
        code_sender.send(typed).await.unwrap();
        (job, messages, (input_sender, code_sender, stop_sender))
    }

    /// An attempt at `route` whose code prompt is answered with `typed`, up to its report
    /// that it is connecting: how that went, and what it told its owner on the way, in order.
    /// Everything it asks leave for is allowed.
    async fn attempt(
        helper: &Arc<ExperimentalLanHelper>,
        route: std::net::SocketAddr,
        typed: &[u8; 8],
        is_managed: bool,
    ) -> (Result<(), ErrorCode>, Vec<&'static str>) {
        let (mut job, mut messages, _held) = job(helper, route, typed, is_managed, false).await;
        let mut told = Vec::new();
        let running = job.pair_then_report_connecting(helper, route, None);
        tokio::pin!(running);
        let result = loop {
            tokio::select! {
                biased;
                Some(message) = messages.recv() => told.push(allowed(message.event)),
                result = &mut running => break result,
            }
        };
        assert_eq!(told.first(), Some(&"code asked"), "an unpaired host asks");
        (result.map(drop), told)
    }

    /// Gives an attempt the leave it asks for, and names what it told its owner.
    fn allowed(event: SessionEvent) -> &'static str {
        match event {
            SessionEvent::PairingRequired(answer) => {
                answer.send(true).unwrap();
                "code asked"
            }
            SessionEvent::Connecting(answer) => {
                answer.send(true).unwrap();
                "connecting"
            }
            SessionEvent::Saved(_) => "saved",
            _ => panic!("an attempt that is still pairing told its owner something else"),
        }
    }

    /// As `allowed`, for an attempt that goes on to the host: it names a step, and refuses
    /// the leave to connect to the host that was observed.
    fn heard(event: SessionEvent) -> String {
        match event {
            SessionEvent::Step(step) => format!("{step:?}"),
            SessionEvent::Observed { answer, .. } => {
                answer.send(false).unwrap();
                "observed".into()
            }
            event => allowed(event).into(),
        }
    }

    /// A managed attempt at `route` from its saved pairings to the host it observes there:
    /// what it told its owner on the way, in order. It is refused the leave to go on from
    /// there, so it ends before it reads this computer's own name setting.
    async fn told_to_the_observed_host(
        helper: &Arc<ExperimentalLanHelper>,
        route: std::net::SocketAddr,
        has_steps: bool,
    ) -> Vec<String> {
        let (mut job, mut messages, _held) = job(helper, route, b"ABCD2345", true, has_steps).await;
        let mut told = Vec::new();
        let running = job.connect_lan(route, None, None);
        tokio::pin!(running);
        let ended = loop {
            tokio::select! {
                biased;
                Some(message) = messages.recv() => told.push(heard(message.event)),
                result = &mut running => break result,
            }
        };
        assert!(matches!(ended, Err(ErrorCode::Cancelled)));
        told
    }

    /// `rdx tui` shows a step from when it is told of it and counts the time until the next
    /// against it, so each is said before the work it names. No host answers at an address
    /// `connect` takes, so this starts behind its check of the route.
    #[tokio::test]
    async fn a_lan_attempt_says_each_step_before_the_work_it_names_when_its_terminal_asked() {
        let _turn = PAIRING_TESTS.lock().await;
        let host_root = Root::new("observed-host");
        let (_helper_root, helper) = empty_helper("stepping-helper").await;
        let deadline = Instant::now() + Duration::from_secs(15);
        let channel = ExperimentalStoreChannel::Development;
        let host = ExperimentalLanHost::open(host_root.0.clone(), channel, deadline)
            .await
            .unwrap();
        let host = Arc::new(host);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let route = listener.local_addr().unwrap();
        let server = serve(host.clone(), listener);
        host.open_invitation(PairingCode::parse(b"ABCD2345").unwrap())
            .await
            .unwrap();

        let told = told_to_the_observed_host(&helper, route, true).await;
        let unpaired = [
            "CheckingSavedPairings",
            "code asked",
            "saved",
            "connecting",
            "CheckingStatus",
            "observed",
        ];
        assert_eq!(told, unpaired);
        // The check of the saved pairing has asked the host for its status already.
        let told = told_to_the_observed_host(&helper, route, true).await;
        let paired = ["CheckingSavedPairings", "saved", "connecting", "observed"];
        assert_eq!(told, paired);
        // An attempt whose terminal did not ask does the same work and names none of it.
        let told = told_to_the_observed_host(&helper, route, false).await;
        assert_eq!(told, paired[1..]);
        server.abort();
    }

    #[tokio::test]
    async fn an_attempt_reports_connecting_only_after_the_host_approved_its_code() {
        let _turn = PAIRING_TESTS.lock().await;
        let host_root = Root::new("approving-host");
        let helper_root = Root::new("approved-helper");
        let deadline = Instant::now() + Duration::from_secs(15);
        let channel = ExperimentalStoreChannel::Development;
        let host = ExperimentalLanHost::open(host_root.0.clone(), channel, deadline)
            .await
            .unwrap();
        let channel = ExperimentalStoreChannel::Development;
        let helper = ExperimentalLanHelper::open(helper_root.0.clone(), channel, deadline)
            .await
            .unwrap();
        let (host, helper) = (Arc::new(host), Arc::new(helper));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let route = listener.local_addr().unwrap();
        let server = serve(host.clone(), listener);
        host.open_invitation(PairingCode::parse(b"ABCD2345").unwrap())
            .await
            .unwrap();

        // `rdx tui` reads the report of connecting that follows a code as "the host accepted
        // the code", and names the pairing on it: a code that was turned down sends none.
        let (ended, told) = attempt(&helper, route, b"BCDE2345", true).await;
        assert!(matches!(ended, Err(ErrorCode::PairingFailed)));
        assert_eq!(told, ["code asked"]);

        let (ended, told) = attempt(&helper, route, b"ABCD2345", true).await;
        assert!(ended.is_ok());
        assert_eq!(told, ["code asked", "saved", "connecting"]);
        server.abort();
    }

    #[tokio::test]
    async fn a_host_that_turns_the_pairing_down_is_a_failed_pairing_and_an_absent_one_is_not() {
        let _turn = PAIRING_TESTS.lock().await;
        let host_root = Root::new("refusing-host");
        let helper_root = Root::new("refused-helper");
        let deadline = Instant::now() + Duration::from_secs(15);
        let channel = ExperimentalStoreChannel::Development;
        let host = ExperimentalLanHost::open(host_root.0.clone(), channel, deadline)
            .await
            .unwrap();
        let channel = ExperimentalStoreChannel::Development;
        let helper = ExperimentalLanHelper::open(helper_root.0.clone(), channel, deadline)
            .await
            .unwrap();
        let (host, helper) = (Arc::new(host), Arc::new(helper));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let route = listener.local_addr().unwrap();
        let server = serve(host.clone(), listener);
        let no_code_open = refused_pairing(&helper, route, b"ABCD2345").await;
        assert!(matches!(no_code_open, ErrorCode::PairingFailed));

        host.open_invitation(PairingCode::parse(b"ABCD2345").unwrap())
            .await
            .unwrap();
        // The host takes five tries at one code; the right code after them is turned down too.
        for typed in [b"BCDE2345"; 5] {
            let wrong_code = refused_pairing(&helper, route, typed).await;
            assert!(matches!(wrong_code, ErrorCode::PairingFailed));
        }
        let no_tries_left = refused_pairing(&helper, route, b"ABCD2345").await;
        assert!(matches!(no_tries_left, ErrorCode::PairingFailed));

        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let nobody = closed.local_addr().unwrap();
        drop(closed);
        let right_code_no_host = refused_pairing(&helper, nobody, b"ABCD2345").await;
        assert!(matches!(right_code_no_host, ErrorCode::ConnectionFailed));
        // `rdx join` printed the pairing line for this before the two were told apart.
        let handed_off = failed_pairing(&helper, nobody, b"ABCD2345", false).await;
        assert!(matches!(handed_off, ErrorCode::PairingFailed));
        server.abort();
    }

    /// Carries one connection between a helper and the host at `host`, and returns how many
    /// times the speaker changed. With `cut_at`, the connection is dropped instead of passing
    /// on the first bytes of that turn.
    async fn relay(
        listener: tokio::net::TcpListener,
        host: std::net::SocketAddr,
        cut_at: Option<usize>,
    ) -> usize {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut near, _) = listener.accept().await.unwrap();
        let mut far = tokio::net::TcpStream::connect(host).await.unwrap();
        let (mut turns, mut speaker) = (0, None);
        let (mut sent, mut answered) = ([0; 4096], [0; 4096]);
        loop {
            let (is_helper, count) = tokio::select! {
                read = near.read(&mut sent) => (true, read.unwrap_or(0)),
                read = far.read(&mut answered) => (false, read.unwrap_or(0)),
            };
            if speaker != Some(is_helper) && count > 0 {
                (turns, speaker) = (turns + 1, Some(is_helper));
            }
            if count == 0 || cut_at == Some(turns) {
                return turns;
            }
            let passed = if is_helper {
                far.write_all(&sent[..count]).await
            } else {
                near.write_all(&answered[..count]).await
            };
            if passed.is_err() {
                return turns;
            }
        }
    }

    #[tokio::test]
    async fn a_connection_lost_after_the_host_answered_the_code_is_not_a_failed_pairing() {
        let _turn = PAIRING_TESTS.lock().await;
        let host_root = Root::new("answering-host");
        let helper_root = Root::new("cut-off-helper");
        let deadline = Instant::now() + Duration::from_secs(15);
        let channel = ExperimentalStoreChannel::Development;
        let host = ExperimentalLanHost::open(host_root.0.clone(), channel, deadline)
            .await
            .unwrap();
        let channel = ExperimentalStoreChannel::Development;
        let helper = ExperimentalLanHelper::open(helper_root.0.clone(), channel, deadline)
            .await
            .unwrap();
        let (host, helper) = (Arc::new(host), Arc::new(helper));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host_route = listener.local_addr().unwrap();
        let server = serve(host.clone(), listener);
        host.open_invitation(PairingCode::parse(b"ABCD2345").unwrap())
            .await
            .unwrap();

        // A wrong code ends the exchange at the host's answer to it, which is where the
        // right code's exchange is then cut.
        let through = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let route = through.local_addr().unwrap();
        let passing = tokio::spawn(relay(through, host_route, None));
        let wrong_code = refused_pairing(&helper, route, b"BCDE2345").await;
        assert!(matches!(wrong_code, ErrorCode::PairingFailed));
        let answered_at = passing.await.unwrap();

        let through = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let route = through.local_addr().unwrap();
        let cutting = tokio::spawn(relay(through, host_route, Some(answered_at + 1)));
        let right_code_lost_host = refused_pairing(&helper, route, b"ABCD2345").await;
        assert!(matches!(right_code_lost_host, ErrorCode::ConnectionFailed));
        assert_eq!(cutting.await.unwrap(), answered_at + 1);
        server.abort();
    }

    #[tokio::test]
    async fn approved_host_is_reused_after_route_changes() {
        let _turn = PAIRING_TESTS.lock().await;
        let host_root = Root::new("host");
        let helper_root = Root::new("helper");
        let deadline = Instant::now() + Duration::from_secs(15);
        let host = Arc::new(
            ExperimentalLanHost::open(
                host_root.0.clone(),
                ExperimentalStoreChannel::Development,
                deadline,
            )
            .await
            .unwrap(),
        );
        let helper = Arc::new(
            ExperimentalLanHelper::open(
                helper_root.0.clone(),
                ExperimentalStoreChannel::Development,
                deadline,
            )
            .await
            .unwrap(),
        );
        let first_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let first_route = first_listener.local_addr().unwrap();
        let first_server = serve(host.clone(), first_listener);
        let code = PairingCode::parse(b"ABCD2345").unwrap();
        host.open_invitation(PairingCode::parse(b"ABCD2345").unwrap())
            .await
            .unwrap();
        let approved = helper.pair(first_route, code, deadline).await.unwrap();
        let saved = helper.saved_pairings(deadline).await.unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].route_hint(), first_route);

        let other_root = Root::new("other");
        let other_host = Arc::new(
            ExperimentalLanHost::open(
                other_root.0.clone(),
                ExperimentalStoreChannel::Development,
                deadline,
            )
            .await
            .unwrap(),
        );
        let other_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other_route = other_listener.local_addr().unwrap();
        let other_server = serve(other_host.clone(), other_listener);
        let (_sender, mut stop) = watch::channel(false);
        assert!(saved_at_route(&mut stop, &helper, other_route)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            helper.saved_pairings(deadline).await.unwrap()[0].route_hint(),
            first_route
        );

        let key = serde_json::from_value(serde_json::json!({
            "owner": "a".repeat(64), "request": "b".repeat(64), "number": 1
        }))
        .unwrap();
        let (events, mut messages) = mpsc::channel(8);
        let (_input_sender, input) = mpsc::channel(1);
        let (_code_sender, code) = mpsc::channel(1);
        let (_stop_sender, stopped) = watch::channel(false);
        let mut job = Job {
            key,
            is_managed: true,
            has_steps: false,
            target: Target::Lan {
                route: other_route.to_string(),
                saved: None,
                expected_instance: None,
            },
            baseline: None,
            helper: Store::Kept(Arc::new(OnceCell::new())),
            events,
            credits: Arc::new(Semaphore::new(8)),
            input,
            code,
            stop: stopped,
            clipboard: Arc::new(Semaphore::new(1)),
            native: None,
            runner: super::super::tests::runner(),
            request: DesktopRequest::default(),
            display: None,
            app: None,
        };
        let expect_prompt = async {
            let message = tokio::time::timeout(Duration::from_secs(8), messages.recv())
                .await
                .unwrap()
                .unwrap();
            let SessionEvent::PairingRequired(answer) = message.event else {
                panic!("new host did not request its initial pairing code");
            };
            answer.send(false).unwrap();
        };
        let (result, ()) = tokio::join!(job.lan_pairing(&helper, other_route, None), expect_prompt);
        assert!(matches!(result, Err(ErrorCode::Cancelled)));

        let silent_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_route = silent_listener.local_addr().unwrap();
        let silent_server = tokio::spawn(async move {
            let (_socket, _) = silent_listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(3)).await;
        });
        assert!(matches!(
            saved_at_route(&mut stop, &helper, silent_route).await,
            Err(ErrorCode::ConnectionFailed)
        ));
        silent_server.abort();

        other_host
            .open_invitation(PairingCode::parse(b"BCDE2345").unwrap())
            .await
            .unwrap();
        let other_approved = helper
            .pair(
                other_route,
                PairingCode::parse(b"BCDE2345").unwrap(),
                Instant::now() + Duration::from_secs(15),
            )
            .await
            .unwrap();

        let second_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let second_route = second_listener.local_addr().unwrap();
        let second_server = serve(host, second_listener);
        let records = helper
            .saved_pairings(Instant::now() + Duration::from_secs(3))
            .await
            .unwrap();
        let wrong = records
            .iter()
            .find(|record| record.handle().bytes() == other_approved.handle().bytes())
            .unwrap()
            .clone();
        let right = records
            .iter()
            .find(|record| record.handle().bytes() == approved.handle().bytes())
            .unwrap()
            .clone();
        let mut crowded = vec![wrong; 32];
        crowded.push(right);
        let (late_match, _) = probe_saved_records(&mut stop, &helper, second_route, crowded)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(late_match.bytes(), approved.handle().bytes());
        let (matched, observed) = saved_at_route(&mut stop, &helper, second_route)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(matched.bytes(), approved.handle().bytes());
        assert_eq!(observed.target().route(), second_route);
        assert_eq!(
            helper
                .saved_pairings(Instant::now() + Duration::from_secs(3))
                .await
                .unwrap()
                .into_iter()
                .find(|record| record.handle().bytes() == approved.handle().bytes())
                .unwrap()
                .route_hint(),
            second_route
        );
        first_server.abort();
        other_server.abort();
        second_server.abort();
    }
}

#[cfg(test)]
mod step_tests {
    use super::*;

    fn job(has_steps: bool) -> (Job, mpsc::Receiver<SessionMessage>) {
        let key = serde_json::from_value(serde_json::json!({
            "owner": "a".repeat(64), "request": "b".repeat(64), "number": 1
        }))
        .unwrap();
        let (events, messages) = mpsc::channel(8);
        let job = Job {
            key,
            is_managed: true,
            has_steps,
            target: Target::Lan {
                route: "invalid-route".into(),
                saved: None,
                expected_instance: None,
            },
            baseline: None,
            helper: Store::Kept(Arc::new(OnceCell::new())),
            events,
            credits: Arc::new(Semaphore::new(8)),
            input: mpsc::channel(1).1,
            code: mpsc::channel(1).1,
            stop: watch::channel(false).1,
            clipboard: Arc::new(Semaphore::new(1)),
            native: None,
            runner: super::super::tests::runner(),
            request: DesktopRequest::default(),
            display: None,
            app: None,
        };
        (job, messages)
    }

    #[test]
    fn a_step_is_said_only_for_a_terminal_that_asked_and_is_dropped_without_a_credit() {
        // An attempt nobody asked about says nothing and takes no credit from signaling.
        let (silent, mut messages) = job(false);
        silent.step(AttemptStep::CheckingStatus);
        assert!(messages.try_recv().is_err());
        assert_eq!(silent.credits.available_permits(), 8);

        let (asked, mut messages) = job(true);
        asked.step(AttemptStep::CheckingStatus);
        let said = messages.try_recv().unwrap();
        let step = AttemptStep::CheckingStatus;
        assert!(matches!(said.event, SessionEvent::Step(said) if said == step));
        // The credit is the runtime's to give back, once it has read the step.
        assert_eq!(asked.credits.available_permits(), 7);
        drop(said);
        let _signaling = asked.credits.clone().try_acquire_many_owned(8).unwrap();
        asked.step(AttemptStep::RequestingDesktop);
        assert!(messages.try_recv().is_err());
    }
}

#[cfg(test)]
mod signaling_tests {
    use super::*;

    fn fixture(
        capacity: usize,
    ) -> (
        SessionOutput,
        Arc<Semaphore>,
        mpsc::Receiver<SessionMessage>,
    ) {
        let key = serde_json::from_value(serde_json::json!({
            "owner": "a".repeat(64), "request": "b".repeat(64), "number": 1
        }))
        .unwrap();
        let (events, messages) = mpsc::channel(capacity);
        let credits = Arc::new(Semaphore::new(8));
        (
            session_output(key, events, credits.clone()),
            credits,
            messages,
        )
    }

    fn event(index: usize) -> serde_json::Value {
        if index == 0 {
            WindowEvent::Answer {
                sdp: "synthetic-answer".into(),
            }
        } else {
            WindowEvent::Ice {
                mid: "0".into(),
                mline: 0,
                candidate: format!("synthetic-candidate-{index}"),
            }
        }
        .to_renderer_json()
        .unwrap()
    }

    async fn pending(future: &mut crate::SignalingFuture) {
        tokio::select! {
            biased;
            result = future => panic!("signaling should wait for capacity, got {result:?}"),
            _ = std::future::ready(()) => {},
        }
    }

    #[tokio::test]
    async fn signaling_burst_waits_for_eighth_credit_release() {
        let (output, credits, mut messages) = fixture(64);
        for index in 0..8 {
            (output.signaling)(event(index)).await.unwrap();
        }
        assert_eq!(credits.available_permits(), 0);
        let mut ninth = (output.signaling)(event(8));
        pending(&mut ninth).await;
        for index in 0..9 {
            let message = messages.recv().await.unwrap();
            match &message.event {
                SessionEvent::Window(window) => {
                    assert_eq!(window.to_renderer_json().unwrap(), event(index))
                }
                _ => panic!("expected window signaling"),
            }
            drop(message);
            if index == 0 {
                (&mut ninth).await.unwrap();
            }
        }
        assert_eq!(credits.available_permits(), 8);
        assert!(messages.try_recv().is_err());
    }

    #[tokio::test]
    async fn signaling_stop_releases_credit_while_channel_is_full() {
        let (output, credits, mut messages) = fixture(1);
        (output.signaling)(event(0)).await.unwrap();
        let mut next = (output.signaling)(event(1));
        pending(&mut next).await;
        assert_eq!(credits.available_permits(), 6);
        let (stop, stopped) = watch::channel(false);
        let mut stopped = Some(stopped);
        stop.send(true).unwrap();
        tokio::select! {
            biased;
            _ = crate::wait_for_stop(&mut stopped) => {},
            result = &mut next => panic!("stop should cancel blocked signaling, got {result:?}"),
        }
        drop(next);
        assert_eq!(credits.available_permits(), 7);
        drop(messages.recv().await.unwrap());
        assert_eq!(credits.available_permits(), 8);
        assert!(messages.try_recv().is_err());
    }

    #[tokio::test]
    async fn signaling_receiver_close_does_not_wait_for_held_credits() {
        let (output, credits, messages) = fixture(64);
        let held = credits.clone().acquire_many_owned(8).await.unwrap();
        let mut next = (output.signaling)(event(0));
        pending(&mut next).await;
        drop(messages);
        tokio::select! {
            biased;
            result = &mut next => assert_eq!(result, Err(())),
            _ = std::future::ready(()) => panic!("receiver closure must fail immediately"),
        }
        assert_eq!(credits.available_permits(), 0);
        drop(held);
        assert_eq!(credits.available_permits(), 8);
    }

    #[tokio::test(start_paused = true)]
    async fn signaling_deadline_covers_credit_and_channel_waits_together() {
        let (output, credits, mut messages) = fixture(1);
        (output.signaling)(event(0)).await.unwrap();
        let held = credits.clone().acquire_many_owned(7).await.unwrap();
        let mut next = (output.signaling)(event(1));
        pending(&mut next).await;
        tokio::time::advance(Duration::from_secs(3)).await;
        drop(held);
        pending(&mut next).await;
        assert_eq!(credits.available_permits(), 6);
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(next.await, Err(()));
        assert_eq!(credits.available_permits(), 7);
        drop(messages.recv().await.unwrap());
        assert_eq!(credits.available_permits(), 8);
        assert!(messages.try_recv().is_err());
    }

    #[tokio::test]
    async fn malformed_signaling_fails_before_waiting_for_credit() {
        let (output, credits, mut messages) = fixture(64);
        let held = credits.clone().acquire_many_owned(8).await.unwrap();
        for value in [
            serde_json::json!({"schema_version": 1, "kind": "ice", "mid": "0", "mline": 0, "candidate": "invalid\ncandidate"}),
            serde_json::json!({"schema_version": 1, "kind": "ice", "mid": "0", "mline": -1, "candidate": "synthetic"}),
            serde_json::json!({"schema_version": 2, "kind": "answer", "sdp": "synthetic-answer"}),
        ] {
            let mut send = (output.signaling)(value);
            tokio::select! {
                biased;
                result = &mut send => assert_eq!(result, Err(())),
                _ = std::future::ready(()) => panic!("malformed signaling must fail immediately"),
            }
        }
        assert_eq!(credits.available_permits(), 0);
        drop(held);
        assert_eq!(credits.available_permits(), 8);
        assert!(messages.try_recv().is_err());
    }
}

pub(super) async fn devices(
    shared: Store,
    after: Option<[u8; 16]>,
    deadline: Instant,
) -> TerminalEvent {
    let failed = || TerminalEvent::Devices {
        devices: Vec::new(),
        next: None,
        partial: true,
    };
    let Ok(helper) = helper(&shared, deadline).await else {
        return failed();
    };
    let Ok(mut records) = helper.saved_pairings(deadline).await else {
        return failed();
    };
    records.sort_by_key(|record| *record.handle().bytes());
    records.retain(|record| after.is_none_or(|after| *record.handle().bytes() > after));
    let more = records.len() > 4;
    records.truncate(4);
    let mut jobs = tokio::task::JoinSet::new();
    for record in records {
        let helper = helper.clone();
        jobs.spawn(async move {
            let handle = *record.handle().bytes();
            let route = record.route_hint();
            let state = if record.state() != rdx_session::lan::SavedPairingState::Approved {
                SavedDeviceState::Pending {}
            } else {
                match helper
                    .query_status(
                        record.handle(),
                        route,
                        deadline.min(Instant::now() + Duration::from_secs(2)),
                    )
                    .await
                {
                    Ok(observed) => {
                        let status = observed.status();
                        SavedDeviceState::answered(
                            observed.target().instance().clone(),
                            HostSnapshot {
                                endpoints: vec![HostEndpoint {
                                    transport: HostTransport::Lan,
                                    address: route,
                                }],
                                address: Some(route.to_string()),
                                listener: status.listener.clone(),
                                screen_capture: status.screen_capture.clone(),
                                accessibility: status.accessibility.clone(),
                                desktop: status.desktop.clone(),
                                occupancy: status.occupancy.clone(),
                                ..HostSnapshot::default()
                            },
                        )
                    }
                    Err(_) => SavedDeviceState::Unreachable {},
                }
            };
            SavedDevice {
                handle,
                route: route.to_string(),
                state,
            }
        });
    }
    let mut devices = Vec::new();
    let mut partial = false;
    while let Some(result) = jobs.join_next().await {
        match result {
            Ok(device) => devices.push(device),
            Err(_) => partial = true,
        }
    }
    devices.sort_by_key(|device| device.handle);
    let next = if more {
        devices.last().map(|device| device.handle)
    } else {
        None
    };
    TerminalEvent::Devices {
        devices,
        next,
        partial,
    }
}

fn check_instance(
    expected: Option<&rdx_control::HostInstance>,
    observed: &rdx_control::HostInstance,
) -> Result<(), ErrorCode> {
    if expected.is_some_and(|expected| expected != observed) {
        Err(ErrorCode::AuthenticationFailed)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod instance_tests {
    use super::*;

    #[tokio::test]
    async fn the_name_read_of_a_stopped_attempt_ends_as_cancelled() {
        let (stopping, mut stop) = watch::channel(false);
        stopping.send(true).unwrap();
        // The read is of a file and may take any time on a disk that stalls: a stopped
        // attempt that waited for it would keep the owner from ever closing.
        let ended = tokio::time::timeout(Duration::from_secs(10), name_sharing(&mut stop)).await;
        assert_eq!(ended, Ok(Err(ErrorCode::Cancelled)));
    }

    #[tokio::test]
    async fn a_read_still_going_at_its_deadline_gives_nothing_and_holds_the_join_no_longer() {
        let (_stopping, mut stop) = watch::channel(false);
        let started = Instant::now();
        let until = started + Duration::from_millis(50);
        // As the system's answer for this computer's name may take, with no limit of its own.
        let stalled = || {
            std::thread::sleep(Duration::from_secs(1));
            Some("synthetic-viewer".to_owned())
        };
        let read = read_until(&mut stop, until, stalled).await;
        assert_eq!(read, Ok(None));
        assert!(started.elapsed() < Duration::from_millis(500));
        // A read that answers in time is what the join goes on with.
        let until = Instant::now() + Duration::from_secs(10);
        let read = read_until(&mut stop, until, || Setting::Off).await;
        assert_eq!(read, Ok(Some(Setting::Off)));
    }

    #[tokio::test]
    async fn invalid_route_is_fatal_before_storage_or_network_access() {
        let key = serde_json::from_value(serde_json::json!({
            "owner": "a".repeat(64), "request": "b".repeat(64), "number": 1
        }))
        .unwrap();
        let (events, mut messages) = mpsc::channel(8);
        let (_input, input) = mpsc::channel(8);
        let (_code, code) = mpsc::channel(1);
        let (_stop, stop) = watch::channel(false);
        let helper = Store::Kept(Arc::new(OnceCell::new()));
        let job = Job {
            key,
            is_managed: true,
            has_steps: false,
            target: Target::Lan {
                route: "invalid-route".into(),
                saved: Some([7; 16]),
                expected_instance: None,
            },
            baseline: None,
            helper: helper.clone(),
            events,
            credits: Arc::new(Semaphore::new(8)),
            input,
            code,
            stop,
            clipboard: Arc::new(Semaphore::new(1)),
            native: None,
            runner: super::super::tests::runner(),
            request: DesktopRequest::default(),
            display: None,
            app: None,
        };
        assert_eq!(
            job.run().await,
            (ViewerOutcome::Fatal, Some(ErrorCode::InvalidRequest.into()))
        );
        assert!(!helper.is_held());
        assert!(messages.try_recv().is_err());
    }

    #[test]
    fn a_host_that_refuses_this_device_ends_the_attempt_for_good_and_a_silent_one_does_not() {
        use rdx_session::Error as Session;
        let refused = Some(EndReason::NotPermitted);
        // What connecting came back with, the owner's code for it, how the attempt ends and
        // what the viewer's window is told of a refusal. An attempt that ends as fatal is not
        // asked for again, by a terminal or by a window. A host whose identity failed is as
        // final, and has refused nothing: its window keeps the general words.
        for (error, code, outcome, reason) in [
            (
                Session::NotPermitted,
                ErrorCode::AuthenticationFailed,
                ViewerOutcome::Fatal,
                refused,
            ),
            (
                Session::Unauthorized,
                ErrorCode::AuthenticationFailed,
                ViewerOutcome::Fatal,
                None,
            ),
            (
                Session::TargetMismatch,
                ErrorCode::AuthenticationFailed,
                ViewerOutcome::Fatal,
                None,
            ),
            (
                Session::Io,
                ErrorCode::ConnectionFailed,
                ViewerOutcome::ConnectionLost,
                None,
            ),
            (
                Session::HandshakeTimeout,
                ErrorCode::ConnectionFailed,
                ViewerOutcome::ConnectionLost,
                None,
            ),
        ] {
            let said = tailscale_failure(error);
            assert_eq!(said, Failure { code, reason }, "{error:?}");
            assert_eq!(unconnected(said.code), outcome, "{error:?}");
        }
    }

    #[test]
    fn selected_target_keeps_verified_identity_and_endpoint_order() {
        let endpoints = vec![
            format!("{}:49379", std::net::Ipv4Addr::new(100, 64, 0, 1)),
            format!("[{}::1]:49379", ["fd7a", "115c", "a1e0"].join(":")),
        ];
        let target = public_target(rdx_control::viewer::Target::Selected {
            endpoints: endpoints.clone(),
            node: "synthetic_node".into(),
        })
        .unwrap();
        assert_eq!(target.expected_node(), Some("synthetic_node"));
        assert_eq!(
            target
                .endpoints()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            endpoints
        );
    }

    #[test]
    fn direct_observation_can_select_an_instance_but_managed_retry_cannot_replace_it() {
        let selected: rdx_control::HostInstance = "a".repeat(64).parse().unwrap();
        let restarted: rdx_control::HostInstance = "b".repeat(64).parse().unwrap();
        assert!(check_instance(None, &selected).is_ok());
        assert!(check_instance(None, &restarted).is_ok());
        assert!(check_instance(Some(&selected), &selected).is_ok());
        assert_eq!(
            check_instance(Some(&selected), &restarted),
            Err(ErrorCode::AuthenticationFailed)
        );
    }
}
