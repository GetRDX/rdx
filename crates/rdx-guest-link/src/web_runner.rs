//! What keeps a host's Web Connect going while it runs (`docs/web-connect.md`): every few seconds
//! it reads "RDX Hosted" and the account this computer is signed in to, registers with the
//! account service about every five minutes (which keeps the computer listed as online and gives the
//! standby a fresh seat ticket), and keeps one standby running on the guest-link host while all
//! of that allows, or none. What it did is said in the host's report: `off` only once the standby
//! has stopped, so a command that turned the setting off may say it took effect.
//!
//! It runs on a thread of its own and blocks only there: the account service's requests and the
//! report's saves wait for the network and the disk. It admits nobody: the standby checks every
//! grant, whatever this did.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
        Arc, Mutex, PoisonError,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use ed25519_dalek::VerifyingKey;
use zeroize::Zeroizing;

use crate::{control::OnWeb, WebConfig, WebEvent};

/// How often the setting and the sign-in are read.
const TICK: Duration = Duration::from_secs(5);
/// How often the computer registers: the service lists it as offline after fifteen minutes.
const REGISTER_EVERY: Duration = Duration::from_secs(300);
/// The first wait after a registration failed, and the longest.
const RETRY_FIRST: Duration = Duration::from_secs(5);
const RETRY_MOST: Duration = Duration::from_secs(120);
/// How long a standby that stopped by itself (its screen failed) waits before another starts.
const RESTART_AFTER: Duration = Duration::from_secs(30);
/// How long a stop waits for the standby to say it stopped.
const STOP_WAIT: Duration = Duration::from_secs(5);

/// The key grants and seat tickets are checked with.
pub type GrantKey = VerifyingKey;

/// Whether "RDX Hosted" is on and the given account is the one signed in here, read as a grant
/// arrives and before each dial. Anything that cannot be read is no.
pub type Live = Arc<dyn Fn(&[u8; 16]) -> bool + Send + Sync>;

/// Where Web Connect stands in this host, as its report says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebStanding {
    /// The standby runs and the relay took it.
    On,
    /// No standby: the setting is off or could not be read.
    Off,
    /// The setting is on and the computer is not signed in to an account.
    SignedOut,
    /// The setting is on and this build or computer cannot stand by: no grant key or relay, no
    /// account service, an identity that cannot be read, an account with as many computers as
    /// it may hold, or a standby the relay has not taken (yet, or since it was last reached).
    Unavailable,
}

/// Why the account gave no holder or seat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountFault {
    /// No account is signed in here, or the sign-in ended.
    SignedOut,
    /// The build names no account service.
    NoService,
    /// The account holds as many computers as it may.
    TooMany,
    /// The service was not reached, failed, or answered in a way this build cannot read.
    Failed,
}

/// This computer's Web Connect identity.
pub struct WebIdentity {
    pub host_id: [u8; 16],
    pub key: Zeroizing<[u8; 32]>,
}

/// What the runner registers.
pub struct Registration<'a> {
    pub host_id: &'a [u8; 16],
    pub key: &'a [u8; 32],
    pub enabled: bool,
}

/// What a running host gives the runner. Every call may block, on the runner's thread.
pub trait WebEnv: Send + 'static {
    /// Whether "RDX Hosted" is on. A setting that cannot be read is not.
    fn setting(&self) -> bool;
    /// The setting and the sign-in as they are at the moment it is called, for the standby's
    /// gate: it must not wait for the runner's next look.
    fn live(&self) -> Live;
    /// The grant key and the relay this build was compiled with, if it has both.
    fn build(&self) -> Option<(VerifyingKey, String)>;
    /// The account this computer is signed in to.
    fn holder(&self) -> Result<[u8; 16], AccountFault>;
    /// This computer's identity, made the first time.
    fn identity(&self) -> Option<WebIdentity>;
    /// Registers with the account service, and gives the seat ticket it signed.
    fn register(&self, registration: &Registration<'_>) -> Result<String, AccountFault>;
    /// Says in the host's report where Web Connect stands. Whether it was saved.
    fn report(&self, standing: WebStanding) -> bool;
    /// Whether the session may be offered this computer's sound.
    fn sound(&self) -> bool;
    /// Live sound-sharing gate evaluated whenever a new Web Connect session starts, so turning
    /// host audio sharing off immediately prevents future sessions from capturing host audio.
    /// Returning `None` falls back to the runner's per-tick [`Self::sound`] value.
    fn live_sound(&self) -> Option<crate::WebGate> {
        None
    }
    /// The connection password and its count of wrong tries.
    fn passwords(&self) -> Arc<dyn crate::WebPasswords>;
    /// Whether a connection password is currently set on this computer. Returning `Some(_)` lets
    /// the runner re-register promptly whenever the password is set or cleared instead of waiting
    /// up to [`REGISTER_EVERY`].
    fn has_password(&self) -> Option<bool> {
        None
    }
    /// Starts the standby on the guest-link host, or with None stops it
    /// (`control::GuestHost::serve_web`).
    fn serve(&self, web: Option<(WebConfig, OnWeb)>);
    /// Told what the standby does, for the host's status.
    fn heard(&self, event: WebEvent);
}

enum Wake {
    /// What the standby of this generation did.
    Event(u64, WebEvent),
    Stop,
}

/// The runner's thread. Dropping it stops the standby without waiting: the thread may be in a
/// request to the account service, which takes up to 15 seconds, and a host that is ending does
/// not wait for that. [`WebRunner::join`] waits.
pub struct WebRunner {
    own: Sender<Wake>,
    thread: Option<JoinHandle<()>>,
}

impl WebRunner {
    pub fn start(env: impl WebEnv) -> std::io::Result<Self> {
        let (own, inbox) = mpsc::channel();
        let sender = own.clone();
        let thread = std::thread::Builder::new()
            .name("rdx-web-connect".into())
            .spawn(move || Runner::new(env, sender).run(&inbox))?;
        Ok(Self {
            own,
            thread: Some(thread),
        })
    }

    /// Stops the standby and the runner, without waiting.
    pub fn stop(&self) {
        let _ = self.own.send(Wake::Stop);
    }
}

impl WebRunner {
    /// Stops the runner and waits for it, its standby stopped and said so.
    pub fn join(mut self) {
        self.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for WebRunner {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A standby the runner asked for, for this account.
struct Standing {
    holder: [u8; 16],
    generation: u64,
    /// Whether the relay took it and holds it now, as the standby last said.
    reached: bool,
}

struct Runner<E> {
    env: E,
    own: Sender<Wake>,
    identity: Option<WebIdentity>,
    seat: Arc<Mutex<Option<String>>>,
    enabled: Arc<AtomicBool>,
    sound: Arc<AtomicBool>,
    standby: Option<Standing>,
    generation: u64,
    next_register: Option<Instant>,
    retry: Duration,
    registered_for: Option<[u8; 16]>,
    /// Last `has_password()` state observed by `decide()`, to re-register immediately on change.
    last_seen_password: Option<bool>,
    restart_after: Option<Instant>,
    /// Why the last look found no standby allowed.
    refused: Option<WebStanding>,
    said: Option<(WebStanding, bool)>,
    /// The account the service was last told this computer is off for.
    told_off: Option<[u8; 16]>,
    /// When telling it that failed is tried again.
    tell_off_after: Option<Instant>,
    /// A stop of the whole runner came while a standby was being stopped.
    stopping: bool,
}

impl<E: WebEnv> Runner<E> {
    fn new(env: E, own: Sender<Wake>) -> Self {
        Self {
            env,
            own,
            identity: None,
            seat: Arc::default(),
            enabled: Arc::default(),
            sound: Arc::default(),
            standby: None,
            generation: 0,
            next_register: None,
            retry: RETRY_FIRST,
            registered_for: None,
            last_seen_password: None,
            restart_after: None,
            refused: None,
            said: None,
            told_off: None,
            tell_off_after: None,
            stopping: false,
        }
    }

    fn run(mut self, inbox: &Receiver<Wake>) {
        let mut next_tick = Instant::now();
        loop {
            let now = Instant::now();
            if now >= next_tick {
                self.tick(inbox, now);
                next_tick = now + TICK;
            }
            if self.stopping {
                break;
            }
            match inbox.recv_timeout(next_tick.saturating_duration_since(Instant::now())) {
                Ok(Wake::Event(generation, event)) => self.event(generation, event),
                Ok(Wake::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        if self.stop_standby(inbox) {
            self.say(WebStanding::Off);
        }
    }

    /// One look at the setting and the account, and what follows from it.
    fn tick(&mut self, inbox: &Receiver<Wake>, now: Instant) {
        // When "RDX Hosted" is turned off, disable admission and tear down any live standby or
        // browser session immediately before running the potentially blocking `tell_off` HTTP call.
        if !self.env.setting() {
            self.enabled.store(false, Ordering::Release);
            let stopped = self.stop_standby(inbox);
            if !self.stopping {
                self.tell_off(now);
            }
            self.refused = Some(WebStanding::Off);
            if stopped {
                self.say(WebStanding::Off);
            }
            return;
        }
        let standing = self.decide(now);
        self.enabled.store(standing.is_some(), Ordering::Release);
        let said = match standing {
            Some((config, holder)) => {
                let wanted = self.standby.as_ref().is_none_or(|on| on.holder != holder);
                if wanted && self.standby.is_some() && !self.stop_standby(inbox) {
                    return;
                }
                let resting = self.restart_after.is_some_and(|after| now < after);
                if self.standby.is_none() && !resting {
                    self.restart_after = None;
                    self.start_standby(config, holder);
                }
                self.standing()
            }
            None => {
                let refused = self.refusal();
                if !self.stop_standby(inbox) {
                    return;
                }
                refused
            }
        };
        self.say(said);
    }

    /// The standby's config and account where everything allows one now. Otherwise None, with
    /// the reason left in `refused`.
    fn decide(&mut self, now: Instant) -> Option<(WebConfig, [u8; 16])> {
        self.refused = None;
        if !self.env.setting() {
            self.tell_off(now);
            return self.refuse(WebStanding::Off);
        }
        let Some((grant_key, relay)) = self.env.build() else {
            return self.refuse(WebStanding::Unavailable);
        };
        let holder = match self.env.holder() {
            Ok(holder) => holder,
            Err(AccountFault::NoService | AccountFault::TooMany) => {
                return self.refuse(WebStanding::Unavailable)
            }
            Err(AccountFault::SignedOut | AccountFault::Failed) => {
                return self.signed_out();
            }
        };
        if self.identity.is_none() {
            self.identity = self.env.identity();
        }
        if self.identity.is_none() {
            return self.refuse(WebStanding::Unavailable);
        }
        if self.standby.as_ref().is_some_and(|on| on.holder != holder) {
            // The standby runs for another account: it admits nobody from here on.
            self.enabled.store(false, Ordering::Release);
        }
        if self.registered_for != Some(holder) {
            // Another account: its seat is not this one's.
            self.clear_seat();
        }
        let current_password = self.env.has_password();
        if current_password != self.last_seen_password {
            self.last_seen_password = current_password;
            if self.registered_for == Some(holder) {
                self.next_register = None;
                self.retry = RETRY_FIRST;
            }
        }
        let identity = self.identity.as_ref().expect("identity checked above");
        if self.next_register.is_none_or(|next| now >= next) {
            let key = crate::web_public_key(&identity.key);
            let registration = Registration {
                host_id: &identity.host_id,
                key: &key,
                enabled: true,
            };
            match self.env.register(&registration) {
                Ok(seat) => {
                    *self.seat.lock().unwrap_or_else(PoisonError::into_inner) = Some(seat);
                    self.registered_for = Some(holder);
                    self.told_off = None;
                    self.next_register = Some(now + REGISTER_EVERY);
                    self.retry = RETRY_FIRST;
                }
                Err(AccountFault::SignedOut) => return self.signed_out(),
                Err(AccountFault::TooMany | AccountFault::NoService) => {
                    self.next_register = Some(now + RETRY_MOST);
                    return self.refuse(WebStanding::Unavailable);
                }
                // The seat in hand stands until it ends; the relay turns away one that did.
                Err(AccountFault::Failed) => {
                    self.registered_for = Some(holder);
                    self.next_register = Some(now + self.retry);
                    self.retry = (self.retry * 2).min(RETRY_MOST);
                }
            }
        }
        let seat = Arc::clone(&self.seat);
        let enabled = Arc::clone(&self.enabled);
        let sound_flag = Arc::clone(&self.sound);
        sound_flag.store(self.env.sound(), Ordering::Release);
        let sound = self
            .env
            .live_sound()
            .unwrap_or_else(|| Arc::new(move || sound_flag.load(Ordering::Acquire)));
        let live = self.env.live();
        let config = WebConfig {
            relay,
            holder,
            host_id: identity.host_id,
            host_private: identity.key.clone(),
            grant_key,
            seat: Arc::new(move || seat.lock().unwrap_or_else(PoisonError::into_inner).clone()),
            enabled: Arc::new(move || enabled.load(Ordering::Acquire) && live(&holder)),
            sound,
            password: self.env.passwords(),
        };
        Some((config, holder))
    }

    fn refuse(&mut self, why: WebStanding) -> Option<(WebConfig, [u8; 16])> {
        self.enabled.store(false, Ordering::Release);
        self.refused = Some(why);
        None
    }

    /// The setting is off: the account service is told once, for the account this run
    /// registered with, so the account page says so instead of listing the computer as one
    /// that can be opened. Its seat is dropped, and turning the setting on registers at once.
    fn tell_off(&mut self, now: Instant) {
        let Some(holder) = self.registered_for else {
            return;
        };
        if self.told_off == Some(holder) || self.tell_off_after.is_some_and(|after| now < after) {
            return;
        }
        let Some(identity) = &self.identity else {
            return;
        };
        let key = crate::web_public_key(&identity.key);
        let registration = Registration {
            host_id: &identity.host_id,
            key: &key,
            enabled: false,
        };
        match self.env.register(&registration) {
            Ok(_)
            | Err(AccountFault::SignedOut | AccountFault::TooMany | AccountFault::NoService) => {
                self.clear_seat();
                self.told_off = Some(holder);
                self.tell_off_after = None;
                self.retry = RETRY_FIRST;
            }
            Err(AccountFault::Failed) => {
                self.tell_off_after = Some(now + self.retry);
                self.retry = (self.retry * 2).min(RETRY_MOST);
            }
        }
    }

    /// What the report says while a standby is allowed: on only once the relay holds it.
    fn standing(&self) -> WebStanding {
        match &self.standby {
            Some(standby) if standby.reached => WebStanding::On,
            // Not yet reached, or resting after a standby that stopped by itself.
            _ => WebStanding::Unavailable,
        }
    }

    /// Drops the cached seat ticket and registration cadence so the next look registers fresh.
    fn clear_seat(&mut self) {
        *self.seat.lock().unwrap_or_else(PoisonError::into_inner) = None;
        self.registered_for = None;
        self.last_seen_password = None;
        self.next_register = None;
    }

    /// Signed out: no seat is kept, and the next sign-in registers at once.
    fn signed_out(&mut self) -> Option<(WebConfig, [u8; 16])> {
        self.clear_seat();
        self.refuse(WebStanding::SignedOut)
    }

    fn refusal(&self) -> WebStanding {
        self.refused.unwrap_or(WebStanding::Off)
    }

    fn start_standby(&mut self, config: WebConfig, holder: [u8; 16]) {
        self.generation += 1;
        let generation = self.generation;
        let own = self.own.clone();
        let on_web: OnWeb = Box::new(move |event| {
            let _ = own.send(Wake::Event(generation, event));
        });
        self.env.serve(Some((config, on_web)));
        self.standby = Some(Standing {
            holder,
            generation,
            reached: false,
        });
    }

    /// Stops the standby, and waits for it to say so. Whether none runs now.
    fn stop_standby(&mut self, inbox: &Receiver<Wake>) -> bool {
        let Some(stopping) = self.standby.take() else {
            return true;
        };
        self.env.serve(None);
        let until = Instant::now() + STOP_WAIT;
        loop {
            match inbox.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(Wake::Event(of, event)) if of == stopping.generation => {
                    self.env.heard(event);
                    if event == WebEvent::Stopped {
                        return true;
                    }
                }
                // A stop of the runner: kept, for the loop to end at once after this.
                Ok(Wake::Stop) => self.stopping = true,
                // Another standby's word.
                Ok(Wake::Event(..)) => {}
                Err(_) => {
                    // It has not said it stopped: it is taken for one that runs, and the next
                    // look stops it again.
                    self.standby = Some(stopping);
                    return false;
                }
            }
        }
    }

    fn event(&mut self, generation: u64, event: WebEvent) {
        let is_current = self
            .standby
            .as_ref()
            .is_some_and(|standby| standby.generation == generation);
        if !is_current {
            return;
        }
        self.env.heard(event);
        let reached = match event {
            WebEvent::Waiting | WebEvent::Admitted => true,
            // A relay that closed the standby holds it no more until it takes it again.
            WebEvent::Unreachable { .. } | WebEvent::NoSeat | WebEvent::RelayClosed => false,
            WebEvent::Stopped => {
                // It stopped by itself: its screen failed, or the service could not start.
                self.standby = None;
                self.restart_after = Some(Instant::now() + RESTART_AFTER);
                self.say(WebStanding::Unavailable);
                return;
            }
            // A refusal or an ended session leaves the standby where it was.
            _ => return,
        };
        if let Some(standby) = &mut self.standby {
            standby.reached = reached;
        }
        // Only a standby the last look allowed runs, so what it did is what the report says.
        self.say(self.standing());
    }

    /// Says `standing` in the report where it changed, or where the last save of it failed.
    fn say(&mut self, standing: WebStanding) {
        if self.said == Some((standing, true)) {
            return;
        }
        let saved = self.env.report(standing);
        self.said = Some((standing, saved));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use ed25519_dalek::SigningKey;

    use super::*;

    const HOLDER: [u8; 16] = [0x11; 16];
    const OTHER: [u8; 16] = [0x33; 16];

    /// What the fake host was asked, and what it answers.
    struct Fake {
        setting: bool,
        build: bool,
        holder: Result<[u8; 16], AccountFault>,
        identity: bool,
        registers: VecDeque<Result<String, AccountFault>>,
        registered: usize,
        saves: bool,
        reports: Vec<WebStanding>,
        /// Every start (`true`) and stop (`false`) asked for.
        served: Vec<bool>,
        /// The standby that runs, which a stop tells it stopped unless `stuck`.
        running: Option<OnWeb>,
        stuck: bool,
        /// Whether the relay takes a standby that starts (it says Waiting).
        reaches: bool,
        seats: Vec<Option<String>>,
        /// Every registration's `enabled`.
        enables: Vec<bool>,
        /// The gate of the standby that started last.
        gate: Option<crate::web_host::WebGate>,
        /// Whether host audio sharing is enabled.
        sound: bool,
        /// The sound gate of the standby that started last.
        sound_gate: Option<crate::web_host::WebGate>,
        /// Optional live password state exposed via `WebEnv::has_password`.
        has_password: Option<bool>,
        /// Ordered trace of standby stops and off-registrations.
        order: Vec<&'static str>,
    }

    impl Default for Fake {
        fn default() -> Self {
            Self {
                setting: true,
                build: true,
                holder: Ok(HOLDER),
                identity: true,
                registers: VecDeque::new(),
                registered: 0,
                saves: true,
                reports: Vec::new(),
                served: Vec::new(),
                running: None,
                stuck: false,
                reaches: true,
                seats: Vec::new(),
                enables: Vec::new(),
                gate: None,
                sound: false,
                sound_gate: None,
                has_password: None,
                order: Vec::new(),
            }
        }
    }

    #[derive(Clone, Default)]
    struct Env(Arc<Mutex<Fake>>);

    impl Env {
        fn fake(&self) -> std::sync::MutexGuard<'_, Fake> {
            self.0.lock().unwrap()
        }
    }

    impl WebEnv for Env {
        fn setting(&self) -> bool {
            self.fake().setting
        }
        fn live(&self) -> Live {
            let env = self.clone();
            Arc::new(move |holder| {
                let fake = env.fake();
                fake.setting && fake.holder == Ok(*holder)
            })
        }
        fn build(&self) -> Option<(VerifyingKey, String)> {
            let key = SigningKey::from_bytes(&[7; 32]).verifying_key();
            self.fake()
                .build
                .then(|| (key, "wss://relay.example.test".into()))
        }
        fn holder(&self) -> Result<[u8; 16], AccountFault> {
            self.fake().holder
        }
        fn identity(&self) -> Option<WebIdentity> {
            self.fake().identity.then(|| WebIdentity {
                host_id: [0x22; 16],
                key: Zeroizing::new([5; 32]),
            })
        }
        fn register(&self, registration: &Registration<'_>) -> Result<String, AccountFault> {
            assert_eq!(registration.host_id, &[0x22; 16]);
            assert_eq!(registration.key, &crate::web_public_key(&[5; 32]));
            let mut fake = self.fake();
            fake.registered += 1;
            fake.enables.push(registration.enabled);
            if !registration.enabled {
                fake.order.push("tell_off");
            }
            let count = fake.registered;
            fake.registers
                .pop_front()
                .unwrap_or_else(|| Ok(format!("seat-{count}")))
        }
        fn report(&self, standing: WebStanding) -> bool {
            let mut fake = self.fake();
            fake.reports.push(standing);
            fake.saves
        }
        fn sound(&self) -> bool {
            self.fake().sound
        }
        fn passwords(&self) -> Arc<dyn crate::WebPasswords> {
            crate::no_password()
        }
        fn has_password(&self) -> Option<bool> {
            self.fake().has_password
        }
        fn serve(&self, web: Option<(WebConfig, OnWeb)>) {
            let mut fake = self.fake();
            match web {
                Some((config, on_web)) => {
                    fake.served.push(true);
                    fake.seats.push((config.seat)());
                    fake.gate = Some(Arc::clone(&config.enabled));
                    fake.sound_gate = Some(Arc::clone(&config.sound));
                    if fake.reaches {
                        // Queued, as the standby's own thread would say it.
                        on_web(WebEvent::Waiting);
                    }
                    fake.running = Some(on_web);
                }
                None => {
                    fake.served.push(false);
                    fake.order.push("stop_standby");
                    if !fake.stuck {
                        if let Some(on_web) = fake.running.take() {
                            on_web(WebEvent::Stopped);
                        }
                    }
                }
            }
        }
        fn heard(&self, _: WebEvent) {}
    }

    struct Test {
        env: Env,
        runner: Runner<Env>,
        inbox: Receiver<Wake>,
        start: Instant,
    }

    impl Test {
        fn new() -> Self {
            let env = Env::default();
            let (own, inbox) = mpsc::channel();
            Self {
                runner: Runner::new(env.clone(), own),
                env,
                inbox,
                start: Instant::now(),
            }
        }

        /// One look, `secs` after the test began.
        fn tick(&mut self, secs: u64) {
            let now = self.start + Duration::from_secs(secs);
            self.runner.tick(&self.inbox, now);
            // What the standby said meanwhile, as the loop hands it on.
            while let Ok(wake) = self.inbox.try_recv() {
                if let Wake::Event(generation, event) = wake {
                    self.runner.event(generation, event);
                }
            }
        }
    }

    /// Signed in with the setting on, the host registers, stands by with the seat it was given,
    /// and says so; it registers again only once five minutes have passed.
    #[test]
    fn a_signed_in_host_registers_stands_by_and_registers_each_five_minutes() {
        let mut test = Test::new();
        test.tick(0);
        {
            let fake = test.env.fake();
            assert_eq!(fake.registered, 1);
            assert_eq!(fake.served, [true]);
            assert_eq!(fake.seats, [Some("seat-1".to_owned())]);
            // Unavailable until the relay took the standby, which the fake's does at once.
            assert_eq!(fake.reports, [WebStanding::Unavailable, WebStanding::On]);
        }
        test.tick(61);
        assert_eq!(test.env.fake().registered, 1);
        test.tick(299);
        assert_eq!(test.env.fake().registered, 1);
        test.tick(301);
        let fake = test.env.fake();
        assert_eq!(fake.registered, 2);
        // The standby goes on, and its next dial takes the newer seat.
        assert_eq!(fake.served, [true]);
        assert_eq!(fake.reports, [WebStanding::Unavailable, WebStanding::On]);
        drop(fake);
        assert_eq!(test.runner.seat.lock().unwrap().as_deref(), Some("seat-2"));
    }

    /// Off is said only once the standby has said it stopped: one that has not is stopped again
    /// at the next look, and the report goes on saying on.
    #[test]
    fn off_is_said_only_once_the_standby_stopped() {
        let mut test = Test::new();
        test.tick(0);
        test.env.fake().setting = false;
        test.env.fake().stuck = true;
        test.tick(5);
        {
            let fake = test.env.fake();
            assert_eq!(fake.served, [true, false]);
            assert_eq!(fake.reports, [WebStanding::Unavailable, WebStanding::On]);
        }
        assert!(!test.runner.enabled.load(Ordering::Acquire));
        test.env.fake().stuck = false;
        test.tick(10);
        let fake = test.env.fake();
        assert_eq!(fake.served, [true, false, false]);
        assert_eq!(
            fake.reports,
            [WebStanding::Unavailable, WebStanding::On, WebStanding::Off]
        );
    }

    /// A computer signed out stands by nowhere and keeps no seat; signed in to another account,
    /// it registers for that one and stands by again under it.
    #[test]
    fn signing_out_or_into_another_account_stops_the_standby() {
        let mut test = Test::new();
        test.tick(0);
        test.env.fake().holder = Err(AccountFault::SignedOut);
        test.tick(5);
        assert_eq!(test.runner.seat.lock().unwrap().as_deref(), None);
        test.env.fake().holder = Ok(OTHER);
        test.tick(10);
        let fake = test.env.fake();
        assert_eq!(fake.served, [true, false, true]);
        assert_eq!(fake.registered, 2);
        assert_eq!(
            fake.reports,
            [
                WebStanding::Unavailable,
                WebStanding::On,
                WebStanding::SignedOut,
                WebStanding::Unavailable,
                WebStanding::On
            ]
        );
        drop(fake);
        test.env.fake().holder = Ok(HOLDER);
        test.tick(15);
        let fake = test.env.fake();
        assert_eq!(fake.served, [true, false, true, false, true]);
        assert_eq!(fake.registered, 3);
    }

    /// The service turning the registration down as signed out, or as one computer too many,
    /// stops the standby too.
    #[test]
    fn a_registration_turned_down_stops_the_standby() {
        for (fault, said) in [
            (AccountFault::SignedOut, WebStanding::SignedOut),
            (AccountFault::TooMany, WebStanding::Unavailable),
        ] {
            let mut test = Test::new();
            test.tick(0);
            test.env.fake().registers.push_back(Err(fault));
            test.tick(301);
            let fake = test.env.fake();
            assert_eq!(fake.served, [true, false]);
            assert_eq!(
                fake.reports,
                [WebStanding::Unavailable, WebStanding::On, said]
            );
        }
    }

    /// A registration that failed is tried again sooner each time up to two minutes apart, and
    /// the standby goes on with the seat in hand.
    #[test]
    fn a_failed_registration_is_retried_and_the_standby_goes_on() {
        let mut test = Test::new();
        test.env
            .fake()
            .registers
            .extend([Err(AccountFault::Failed), Err(AccountFault::Failed)]);
        test.tick(0);
        assert_eq!(test.env.fake().served, [true]);
        assert_eq!(test.env.fake().seats, [None]);
        test.tick(4);
        assert_eq!(test.env.fake().registered, 1);
        test.tick(5);
        assert_eq!(test.env.fake().registered, 2);
        test.tick(14);
        assert_eq!(test.env.fake().registered, 2);
        test.tick(15);
        assert_eq!(test.env.fake().registered, 3);
        assert_eq!(test.runner.seat.lock().unwrap().as_deref(), Some("seat-3"));
        assert_eq!(test.env.fake().served, [true]);
    }

    /// Without the grant key and relay, or an identity, nothing is registered or served.
    #[test]
    fn a_host_that_cannot_stand_by_registers_nothing() {
        for change in [
            (|fake: &mut Fake| fake.build = false) as fn(&mut Fake),
            |fake: &mut Fake| fake.identity = false,
            |fake: &mut Fake| fake.holder = Err(AccountFault::NoService),
        ] {
            let mut test = Test::new();
            change(&mut test.env.fake());
            test.tick(0);
            let fake = test.env.fake();
            assert_eq!(fake.registered, 0);
            assert!(fake.served.is_empty());
            assert_eq!(fake.reports, [WebStanding::Unavailable]);
        }
        let mut test = Test::new();
        test.env.fake().setting = false;
        test.tick(0);
        assert_eq!(test.env.fake().registered, 0);
        assert_eq!(test.env.fake().reports, [WebStanding::Off]);
    }

    /// A standby that stopped by itself is started again half a minute later.
    #[test]
    fn a_standby_that_stopped_by_itself_starts_again_later() {
        let mut test = Test::new();
        test.tick(0);
        let on_web = test.env.fake().running.take().unwrap();
        on_web(WebEvent::Stopped);
        test.tick(1);
        assert_eq!(
            test.env.fake().reports,
            [
                WebStanding::Unavailable,
                WebStanding::On,
                WebStanding::Unavailable
            ]
        );
        // The moment `event` took it in is the runner's own clock, a little after the test's.
        test.tick(29);
        assert_eq!(test.env.fake().served, [true]);
        std::thread::sleep(Duration::from_millis(10));
        let late = Instant::now() + RESTART_AFTER;
        test.runner.tick(&test.inbox, late);
        assert_eq!(test.env.fake().served, [true, true]);
    }

    /// A report that could not be saved is saved again at the next look.
    #[test]
    fn a_report_that_was_not_saved_is_said_again() {
        let mut test = Test::new();
        test.env.fake().saves = false;
        test.tick(0);
        test.tick(5);
        test.env.fake().saves = true;
        test.tick(10);
        test.tick(15);
        assert_eq!(
            test.env.fake().reports,
            [
                WebStanding::Unavailable,
                WebStanding::On,
                WebStanding::On,
                WebStanding::On
            ]
        );
    }

    /// The standby's word of an earlier generation is not taken for the one that runs.
    #[test]
    fn a_stopped_standby_s_late_word_is_not_heard() {
        let mut test = Test::new();
        test.tick(0);
        test.runner.event(0, WebEvent::Stopped);
        assert!(test.runner.standby.is_some());
    }

    /// The report says on only once the relay took the standby, and says so no longer while
    /// the relay cannot be reached.
    #[test]
    fn on_is_said_only_once_the_relay_took_the_standby() {
        let mut test = Test::new();
        test.env.fake().reaches = false;
        test.tick(0);
        assert_eq!(test.env.fake().served, [true]);
        assert_eq!(test.env.fake().reports, [WebStanding::Unavailable]);
        let on_web = test.env.fake().running.take().unwrap();
        on_web(WebEvent::Waiting);
        test.tick(1);
        assert_eq!(
            test.env.fake().reports,
            [WebStanding::Unavailable, WebStanding::On]
        );
        on_web(WebEvent::Unreachable {
            cause: crate::DialFault::Timeout,
            retry: Duration::from_secs(1),
        });
        test.tick(2);
        assert_eq!(
            test.env.fake().reports,
            [
                WebStanding::Unavailable,
                WebStanding::On,
                WebStanding::Unavailable
            ]
        );
        on_web(WebEvent::Waiting);
        on_web(WebEvent::RelayClosed);
        test.tick(3);
        assert_eq!(
            test.env.fake().reports.last(),
            Some(&WebStanding::Unavailable),
            "a relay that closed the standby holds it no more"
        );
    }

    /// The standby's gate reads the setting and the sign-in when it is asked, not at the
    /// runner's next look: a grant that comes just after the setting was turned off, or after
    /// the computer was signed in to another account, finds it shut.
    #[test]
    fn the_gate_shuts_as_soon_as_the_setting_or_the_account_changes() {
        for change in [
            (|fake: &mut Fake| fake.setting = false) as fn(&mut Fake),
            |fake: &mut Fake| fake.holder = Ok(OTHER),
            |fake: &mut Fake| fake.holder = Err(AccountFault::SignedOut),
        ] {
            let mut test = Test::new();
            test.tick(0);
            let gate = test.env.fake().gate.clone().unwrap();
            assert!(gate());
            change(&mut test.env.fake());
            assert!(!gate());
        }
    }

    /// Turning the setting off tells the account service once, so the account page says the
    /// computer is off; turning it on again registers at once.
    #[test]
    fn the_service_is_told_once_that_the_setting_is_off() {
        let mut test = Test::new();
        test.tick(0);
        test.env.fake().setting = false;
        test.tick(5);
        test.tick(10);
        assert_eq!(test.env.fake().enables, [true, false]);
        assert_eq!(test.env.fake().order, ["stop_standby", "tell_off"]);
        assert_eq!(test.runner.seat.lock().unwrap().as_deref(), None);
        test.env.fake().setting = true;
        test.tick(15);
        assert_eq!(test.env.fake().enables, [true, false, true]);
    }

    /// A stop of the runner that comes while a standby is being stopped ends the runner.
    #[test]
    fn a_stop_while_a_standby_stops_ends_the_runner() {
        let env = Env::default();
        let (own, inbox) = mpsc::channel();
        let mut runner = Runner::new(env.clone(), own.clone());
        runner.tick(&inbox, Instant::now());
        while let Ok(Wake::Event(generation, event)) = inbox.try_recv() {
            runner.event(generation, event);
        }
        env.fake().setting = false;
        env.fake().stuck = true;
        own.send(Wake::Stop).unwrap();
        let on_web = env.fake().running.take().unwrap();
        let late = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            on_web(WebEvent::Stopped);
        });
        let (ended, done) = mpsc::channel();
        std::thread::spawn(move || {
            runner.run(&inbox);
            let _ = ended.send(());
        });
        late.join().unwrap();
        // The runner's own look comes every five seconds; one that went on would never end.
        assert!(done.recv_timeout(Duration::from_secs(12)).is_ok());
    }

    /// Toggling host audio sharing updates the running standby's live sound gate on the next
    /// tick without restarting the standby or snapping sound once at standby start.
    #[test]
    fn toggling_sound_updates_running_standby_sound_gate_live() {
        let mut test = Test::new();
        test.env.fake().sound = true;
        test.tick(0);
        let sound_gate = test.env.fake().sound_gate.clone().unwrap();
        assert!(sound_gate(), "initial sound sharing on");
        test.env.fake().sound = false;
        test.tick(5);
        assert!(
            !sound_gate(),
            "turning sound sharing off immediately updates the running standby's gate"
        );
        assert_eq!(test.env.fake().served, [true], "standby stayed up");
        test.env.fake().sound = true;
        test.tick(10);
        assert!(sound_gate(), "turning sound sharing back on takes effect");
    }

    /// Setting or clearing the Web Connect password triggers an immediate re-registration on the
    /// next tick rather than waiting up to `REGISTER_EVERY` (5 minutes).
    #[test]
    fn toggling_password_triggers_immediate_reregistration() {
        let mut test = Test::new();
        test.env.fake().has_password = Some(true);
        test.tick(0);
        assert_eq!(test.env.fake().registered, 1);

        // Unchanged password within REGISTER_EVERY does not re-register.
        test.tick(5);
        assert_eq!(test.env.fake().registered, 1);

        // Clearing password immediately re-registers on the next tick.
        test.env.fake().has_password = Some(false);
        test.tick(10);
        assert_eq!(test.env.fake().registered, 2);

        // Setting password again also immediately re-registers on the next tick.
        test.env.fake().has_password = Some(true);
        test.tick(15);
        assert_eq!(test.env.fake().registered, 3);
    }
}
