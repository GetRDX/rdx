//! The hub's jobs that call `rdx_ops::ops_client::OpsClient` off the main thread, each on a
//! worker thread of its own: an ask, a pairing code's offer, the watch of the host, a guest link,
//! and telling the host that a code was drawn. Each thread runs its operation and tells what came
//! of it on one channel that the runner reads on the main thread ([`Heard`]).
//!
//! A thread ends with its job. Where the runner has gone, what a thread would tell is let go
//! of on that thread: a code's offer is withdrawn there, and a watch's or a guest link's stop
//! closes its input.

use crate::faults::Faults;
use rdx_app_chrome::hub::{Outcome, TailscaleCause, TailscaleHealthInfo};
use rdx_control::app_bridge::{Answer, Fault, GuestEvent, QuickStatus, Request, SignInStartup};
use rdx_ops::local_facts::Cause;
use rdx_ops::ops_client::{
    CodeOffer, GuestLink, GuestStop, OpsClient, StatusWatch, TailscaleHealth, WatchStop,
};
use std::sync::Arc;
use std::time::Duration;

fn tailscale_health_info(health: TailscaleHealth) -> TailscaleHealthInfo {
    let causes = health
        .causes
        .into_iter()
        .map(|cause| match cause {
            Cause::Stopped => TailscaleCause::Stopped,
            Cause::SignedOut => TailscaleCause::SignedOut,
            Cause::WaitingForApproval => TailscaleCause::WaitingForApproval,
            Cause::KeyExpired => TailscaleCause::KeyExpired,
            Cause::Tagged => TailscaleCause::Tagged,
            Cause::Shared => TailscaleCause::Shared,
        })
        .collect();
    TailscaleHealthInfo {
        found: health.found,
        running: health.running,
        causes,
        shields_up: health.shields_up,
        route_all: health.route_all,
        exit_node_active: health.exit_node_active,
        peer_count: health.peer_count,
        granted_peer_count: health.granted_peer_count,
        delegated_opt_in: health.delegated_opt_in,
        lines: health.lines,
    }
}

/// What the jobs ask (`rdx_ops::ops_client::OpsClient`).
pub(super) trait Bridge: Send + 'static {
    type Offer: Offer;
    type Watch: Watch;
    type Guest: Guest;
    /// One request answered once; blocks while the command runs.
    fn ask(&self, request: &Request) -> Result<Answer, Fault>;
    fn ask_status_detailed(&self) -> Result<(Answer, Option<TailscaleHealthInfo>), Fault> {
        self.ask(&Request::Status).map(|answer| (answer, None))
    }
    fn tailscale_health(&self) -> Option<TailscaleHealthInfo> {
        None
    }
    /// One request answered once within `limit`, else [`Fault::Failed`]: for a quick question
    /// whose answer only widens what the app offers.
    fn ask_within(&self, request: &Request, limit: Duration) -> Result<Answer, Fault>;
    fn pairing_code(&self) -> Result<Self::Offer, Fault>;
    fn watch(&self, sign_in_startup: SignInStartup) -> Result<Self::Watch, Fault>;
    /// One guest link (`Request::GuestCreate`), which lives while the returned link does.
    fn guest(
        &self,
        seconds: Option<u64>,
        input: bool,
        audio: bool,
        mic: bool,
    ) -> Result<Self::Guest, Fault>;
}

/// A pairing code the host gave (`CodeOffer`). Dropping it unshown withdraws the code, which
/// ends its process and waits for it.
pub(super) trait Offer: Send + 'static {
    fn answer(&self) -> &Answer;
    /// Tells the host the code was drawn: whether it counted it as delivered. Blocks.
    fn shown(self) -> bool;
}

/// The host followed (`StatusWatch`).
pub(super) trait Watch: Send + 'static {
    type Stop: Stop;
    fn next_read(&mut self) -> Option<QuickStatus>;
    fn stopper(&mut self) -> Option<Self::Stop>;
}

/// A guest link (`GuestLink`). Dropping it ends its process and waits up to a few seconds for
/// it.
pub(super) trait Guest: Send + 'static {
    type Stop: Stop;
    /// The link's next step, waiting for it; None once it ended and said so.
    fn next_event(&mut self) -> Option<GuestEvent>;
    /// What turns the link off from another thread (`GuestStop`). Dropping it unused turns it
    /// off too.
    fn stopper(&mut self) -> Option<Self::Stop>;
}

/// What ends a watch or a guest link from another thread (`WatchStop`, `GuestStop`). It never
/// blocks.
pub(super) trait Stop: Send + 'static {
    fn stop(self);
}

impl Bridge for OpsClient {
    type Offer = CodeOffer;
    type Watch = StatusWatch;
    type Guest = GuestLink;
    fn ask(&self, request: &Request) -> Result<Answer, Fault> {
        Ok(OpsClient::call(self, request))
    }
    fn ask_status_detailed(&self) -> Result<(Answer, Option<TailscaleHealthInfo>), Fault> {
        let detailed = OpsClient::status_detailed(self);
        Ok((
            Answer::Status(Box::new(detailed.status)),
            Some(tailscale_health_info(detailed.tailscale_health)),
        ))
    }
    fn tailscale_health(&self) -> Option<TailscaleHealthInfo> {
        Some(tailscale_health_info(OpsClient::tailscale_health(self)))
    }
    fn ask_within(&self, request: &Request, limit: Duration) -> Result<Answer, Fault> {
        OpsClient::call_within(self, request, limit).ok_or(Fault::Failed)
    }
    fn pairing_code(&self) -> Result<CodeOffer, Fault> {
        Ok(OpsClient::pairing_code(self))
    }
    fn watch(&self, sign_in_startup: SignInStartup) -> Result<StatusWatch, Fault> {
        Ok(OpsClient::watch_status(self, sign_in_startup))
    }
    fn guest(
        &self,
        seconds: Option<u64>,
        input: bool,
        audio: bool,
        mic: bool,
    ) -> Result<GuestLink, Fault> {
        Ok(OpsClient::guest_create(self, seconds, input, audio, mic))
    }
}

impl Offer for CodeOffer {
    fn answer(&self) -> &Answer {
        &self.answer
    }
    fn shown(self) -> bool {
        CodeOffer::shown(self)
    }
}

impl Watch for StatusWatch {
    type Stop = WatchStop;
    fn next_read(&mut self) -> Option<QuickStatus> {
        StatusWatch::next_read(self)
    }
    fn stopper(&mut self) -> Option<WatchStop> {
        StatusWatch::stopper(self)
    }
}

impl Stop for WatchStop {
    fn stop(self) {
        WatchStop::stop(self);
    }
}

impl Guest for GuestLink {
    type Stop = GuestStop;
    fn next_event(&mut self) -> Option<GuestEvent> {
        GuestLink::next_event(self)
    }
    fn stopper(&mut self) -> Option<GuestStop> {
        GuestLink::stopper(self)
    }
}

impl Stop for GuestStop {
    fn stop(self) {
        GuestStop::stop(self);
    }
}

/// A watch's stop for the bridge `B`.
pub(super) type StopOf<B> = <<B as Bridge>::Watch as Watch>::Stop;

/// A guest link's stop for the bridge `B`.
pub(super) type GuestStopOf<B> = <<B as Bridge>::Guest as Guest>::Stop;

/// What a job's thread tells the runner.
pub(super) enum Heard<B: Bridge> {
    Outcome(Outcome),
    TailscaleHealth(TailscaleHealthInfo),
    /// A pairing code's offer, held until the code is drawn.
    Offer(B::Offer),
    /// What ends the watch that has just started.
    WatchStop(StopOf<B>),
    /// What turns off the guest link that has just started.
    GuestStop(GuestStopOf<B>),
}

/// Lets go of what a thread told that nobody will take: an offer is withdrawn off this thread,
/// a watch and a guest link are stopped.
pub(super) fn let_go<B: Bridge>(heard: Heard<B>) {
    match heard {
        Heard::Outcome(_) | Heard::TailscaleHealth(_) => {}
        Heard::Offer(offer) => drop_off_thread(offer),
        Heard::WatchStop(stop) => stop.stop(),
        Heard::GuestStop(stop) => stop.stop(),
    }
}

/// Drops `value` on a thread of its own: dropping it waits for a process. Where no thread can
/// be made, it is dropped here, which waits.
pub(super) fn drop_off_thread<T: Send + 'static>(value: T) {
    let _dropped_here_if_unmade = std::thread::Builder::new()
        .name("rdx-interface-hub-let-go".into())
        .spawn(move || drop(value));
}

/// How a job's thread gets the `rdx` it asks: `Client::find`, or what a development fault says.
pub(super) type Find<B> = Box<dyn Fn() -> Result<B, Fault> + Send + Sync>;

/// How the jobs' threads get the `rdx` they ask: the ask for a pairing code one way, every
/// other job the other, so a development fault can reach the code's ask alone.
pub(super) struct Finders<B> {
    pub(super) every: Find<B>,
    code: Find<B>,
}

/// What every job's thread shares.
pub(super) struct Workers<B: Bridge> {
    find: Find<B>,
    find_code: Find<B>,
    told: async_channel::Sender<Heard<B>>,
}

impl<B: Bridge> Workers<B> {
    pub(super) fn new(finders: Finders<B>) -> (Arc<Self>, async_channel::Receiver<Heard<B>>) {
        let (told, heard) = async_channel::unbounded();
        let workers = Self {
            find: finders.every,
            find_code: finders.code,
            told,
        };
        (Arc::new(workers), heard)
    }

    /// Tells the runner; where it has gone, what was told is dropped here, off the main thread.
    fn tell(&self, heard: Heard<B>) -> bool {
        self.told.try_send(heard).is_ok()
    }

    /// Asks `request` and tells its outcome, tagged with the status `round` it was asked under.
    /// False where no thread could be made: nothing was asked.
    pub(super) fn ask(self: &Arc<Self>, request: Request, round: Option<u64>) -> bool {
        let workers = Arc::clone(self);
        spawn("rdx-interface-hub-ask", move || {
            if matches!(request, Request::Status) {
                match (workers.find)().and_then(|bridge| bridge.ask_status_detailed()) {
                    Ok((answer, health)) => {
                        if let Some(health) = health {
                            workers.tell(Heard::TailscaleHealth(health));
                        }
                        workers.tell(Heard::Outcome(Outcome::from_ask(
                            round,
                            request,
                            Ok(answer),
                        )));
                    }
                    Err(fault) => {
                        workers.tell(Heard::Outcome(Outcome::from_ask(
                            round,
                            request,
                            Err(fault),
                        )));
                    }
                }
            } else {
                let answer = (workers.find)().and_then(|bridge| bridge.ask(&request));
                workers.tell(Heard::Outcome(Outcome::from_ask(round, request, answer)));
            }
        })
    }

    pub(super) fn refresh_tailscale_health(self: &Arc<Self>) -> bool {
        let workers = Arc::clone(self);
        spawn("rdx-interface-tailscale-health", move || {
            if let Ok(bridge) = (workers.find)()
                && let Some(health) = bridge.tailscale_health()
            {
                workers.tell(Heard::TailscaleHealth(health));
            }
        })
    }

    /// Asks for a pairing code and tells its offer, or why there is none.
    pub(super) fn code(self: &Arc<Self>) -> bool {
        let workers = Arc::clone(self);
        spawn("rdx-interface-hub-code", move || {
            let told = match (workers.find_code)().and_then(|bridge| bridge.pairing_code()) {
                Ok(offer) => Heard::Offer(offer),
                Err(fault) => Heard::Outcome(Outcome::Code(Err(fault))),
            };
            workers.tell(told);
        })
    }

    /// Follows the host until the watch ends: its stop first, then each read, then the end.
    /// Where the runner has gone the watch is let go of at once, which ends its process.
    pub(super) fn watch(self: &Arc<Self>, sign_in_startup: SignInStartup) -> bool {
        let workers = Arc::clone(self);
        spawn("rdx-interface-hub-watch", move || {
            workers.follow(sign_in_startup);
            workers.tell(Heard::Outcome(Outcome::WatchEnded { sign_in_startup }));
        })
    }

    fn follow(&self, sign_in_startup: SignInStartup) {
        let Ok(mut watch) = (self.find)().and_then(|bridge| bridge.watch(sign_in_startup)) else {
            return;
        };
        if let Some(stop) = watch.stopper()
            && !self.tell(Heard::WatchStop(stop))
        {
            return;
        }
        while let Some(quick) = watch.next_read() {
            let read = Outcome::Watched {
                sign_in_startup,
                quick: Box::new(quick),
            };
            if !self.tell(Heard::Outcome(read)) {
                return;
            }
        }
    }

    /// Runs one guest link until it ends: its stop first, then each of its events, the bridge's
    /// own last `Ended` among them. Where the runner has gone the link is stopped at once, and
    /// it is let go of on this thread, which waits for its process.
    pub(super) fn guest(
        self: &Arc<Self>,
        seconds: Option<u64>,
        input: bool,
        audio: bool,
        mic: bool,
    ) -> bool {
        let workers = Arc::clone(self);
        spawn("rdx-interface-hub-guest", move || {
            workers.serve_link(seconds, input, audio, mic);
        })
    }

    fn serve_link(&self, seconds: Option<u64>, input: bool, audio: bool, mic: bool) {
        let mut link =
            match (self.find)().and_then(|bridge| bridge.guest(seconds, input, audio, mic)) {
                Ok(link) => link,
                Err(fault) => {
                    self.tell(Heard::Outcome(Outcome::GuestFault(fault)));
                    return;
                }
            };
        if let Some(stop) = link.stopper()
            && let Err(refused) = self.told.try_send(Heard::GuestStop(stop))
        {
            let_go(refused.into_inner());
            return;
        }
        while let Some(event) = link.next_event() {
            if !self.tell(Heard::Outcome(Outcome::Guest(event))) {
                return;
            }
        }
    }

    /// Tells the host the code of `offer` was drawn, and the runner if the host had closed it.
    pub(super) fn shown(self: &Arc<Self>, offer: B::Offer) {
        let workers = Arc::clone(self);
        // Where no thread can be made the offer goes with it, unshown: the host withdraws it.
        spawn("rdx-interface-hub-code-shown", move || {
            if !offer.shown() {
                workers.tell(Heard::Outcome(Outcome::CodeNotShown));
            }
        });
    }
}

/// Starts `work` on a thread of its own: false where no thread could be made.
fn spawn(name: &str, work: impl FnOnce() + Send + 'static) -> bool {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(work)
        .is_ok()
}

/// The client the jobs ask (`OpsClient::new`) unless a development fault says otherwise
/// (`apps/interface/README.md`). `hub-slow:<ms>` waits that long first, so the Loading and Still
/// Loading faces are seen; `hub-failed` answers every job as a bridge that failed.
/// `hub-code-slow:<ms>` and `hub-code-failed` do the same to the ask for a pairing code alone,
/// after the others.
pub(super) fn finders<B, F>(faults: Faults, find: F) -> Finders<B>
where
    B: 'static,
    F: Fn() -> Result<B, Fault> + Clone + Send + Sync + 'static,
{
    let slow = faults.hub_slow_ms().map(Duration::from_millis);
    let fault = faults.is_hub_failed().then_some(Fault::Failed);
    let code_slow = faults.hub_code_slow_ms().map(Duration::from_millis);
    let code_wait = match (slow, code_slow) {
        (Some(slow), Some(code_slow)) => Some(slow + code_slow),
        (slow, code_slow) => slow.or(code_slow),
    };
    let code_fault = fault.or_else(|| faults.is_hub_code_failed().then_some(Fault::Failed));
    Finders {
        every: faulted(find.clone(), slow, fault),
        code: faulted(find, code_wait, code_fault),
    }
}

/// `find`, after waiting `slow`, unless `fault` answers instead.
fn faulted<B, F>(find: F, slow: Option<Duration>, fault: Option<Fault>) -> Find<B>
where
    F: Fn() -> Result<B, Fault> + Send + Sync + 'static,
{
    Box::new(move || {
        if let Some(wait) = slow {
            std::thread::sleep(wait);
        }
        match &fault {
            Some(fault) => Err(*fault),
            None => find(),
        }
    })
}
