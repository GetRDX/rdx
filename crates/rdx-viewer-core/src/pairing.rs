//! The pairing store as the home window uses it: its outbound role and when that is let go
//! of, the checks of the saved pairings, and pairing with a nearby host by its code.
//!
//! One process holds the store's outbound role at a time, and `rdx tui` needs it to forget
//! a pairing. So the directory uses it only for a check or a pairing, and the process lets
//! go five seconds after its last use ([`StoreRole`], applied by the one holder of
//! `crate::store`), as the viewer's owner process does by ending.
//!
//! Nobody is let in anywhere from here. A check asks a host what it answers the pairing
//! this computer already saved, and a pairing is the one code exchange of
//! `docs/lan-pairing.md`, which the host decides. A code is never logged, never formatted
//! and never kept: it lives in the entry's zeroized buffer until it is sent, and in the one
//! exchange after that.
#![cfg_attr(
    not(any(target_os = "macos", target_os = "windows", target_os = "linux")),
    allow(dead_code)
)]

use rdx_devices::code_entry::{CodeEntry, Step, GROUP};
use rdx_devices::discovery::{elsewhere, SavedDeviceState, SavedLan, SavedLanDevice};
use rdx_session::lan::discovery::key_digest;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
use rdx_session::lan::SavedHostEntry;
use rdx_session::lan::{
    ExchangeError, ExperimentalLanHelper, ExperimentalStoreChannel, LanObservation, PairingCode,
    SavedPairing, SavedPairingState, StoreError,
};
use rdx_session::{HostInstance, HostStatus};
// What `rdx join` says of a code the host did not take, of a host that could not be
// reached (the code may well have been right) and where the pairing store could not be used.
use rdx_words::{
    CONNECTION_FAILED, PAIRING_BUSY, PAIRING_CONNECT_TIMED_OUT, PAIRING_FAILED, PAIRING_NOT_SECURE,
    PAIRING_TIMED_OUT, PAIRING_WRONG_HOST, STORE_UNAVAILABLE,
};
use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::Instant;

/// How long after its last use the store's outbound role is let go of.
pub(crate) const LETS_GO_AFTER: Duration = Duration::from_secs(5);
/// A running viewer of another process may hold the store; a check does not wait for it.
pub(crate) const CHECK_OPENS_WITHIN: Duration = Duration::from_millis(1500);
/// A person asked for a pairing, so it waits as long as a join does.
pub(crate) const PAIRING_OPENS_WITHIN: Duration = Duration::from_secs(5);
pub(crate) const STORE_ANSWERS_WITHIN: Duration = Duration::from_secs(3);
/// One saved pairing's check takes this long at most, however many addresses it asks at.
pub(crate) const CHECK_WITHIN: Duration = Duration::from_secs(2);
/// The addresses a host announces that one check asks at, beside where the pairing was last
/// joined. An announcement is anybody's: without a limit a neighbour decides how many
/// connections a pass makes.
pub(crate) const MAX_ANNOUNCED: usize = 3;
const HOST_PAIRS_WITHIN: Duration = Duration::from_secs(15);
/// The saved hosts one pass checks.
pub(crate) const MAX_HOSTS: usize = 32;

/// The pairing store's outbound role, held from the store's opening to five seconds after
/// the last use ended.
///
/// Time is an argument, a span on the core's clock, so the rule is tested without waiting
/// for it. It is the state of the process's one holder (`crate::store`), behind its lock.
#[derive(Default)]
pub(crate) struct StoreRole {
    helper: Option<Arc<ExperimentalLanHelper>>,
    uses: u32,
    /// When the last use ended, while there is none.
    idle_since: Option<Duration>,
}

impl StoreRole {
    /// The store opened at `now` ([`open`]): the role is held, by no use yet.
    pub(crate) fn opened(&mut self, helper: ExperimentalLanHelper, now: Duration) {
        self.helper = Some(Arc::new(helper));
        if self.uses == 0 {
            self.idle_since = Some(now);
        }
    }

    pub(crate) fn is_held(&self) -> bool {
        self.helper.is_some()
    }

    /// Begins a use where the role is held. None where it is not: the store is opened
    /// first.
    pub(crate) fn begin(&mut self) -> Option<Arc<ExperimentalLanHelper>> {
        let helper = self.helper.clone()?;
        self.uses += 1;
        self.idle_since = None;
        Some(helper)
    }

    /// Ends a use that [`Self::begin`] began, at `now`. The caller has let go of the helper
    /// it was given.
    pub(crate) fn end(&mut self, now: Duration) {
        self.uses = self.uses.saturating_sub(1);
        if self.uses == 0 {
            self.idle_since = Some(now);
        }
    }

    /// When the role is let go of, if nothing uses it again before.
    pub(crate) fn lets_go_at(&self) -> Option<Duration> {
        let idle_since = self.idle_since.filter(|_| self.uses == 0)?;
        self.helper.as_ref().map(|_| idle_since + LETS_GO_AFTER)
    }

    /// Lets go of the role where its time has come at `now`. Gives what it let go of,
    /// which the caller drops once it holds no lock, and None where it let go of nothing.
    pub(crate) fn settle(&mut self, now: Duration) -> Option<Arc<ExperimentalLanHelper>> {
        let is_due = self.lets_go_at().is_some_and(|at| now >= at);
        if !is_due {
            return None;
        }
        self.close()
    }

    /// Lets go of the role at once where no use holds it.
    pub(crate) fn close_if_idle(&mut self) -> Option<Arc<ExperimentalLanHelper>> {
        if self.uses > 0 {
            return None;
        }
        self.close()
    }

    fn close(&mut self) -> Option<Arc<ExperimentalLanHelper>> {
        self.idle_since = None;
        self.helper.take()
    }
}

/// What an opening of the store does where another process holds its outbound role.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Opening {
    /// It waits for the role until its time is out.
    Waits,
    /// It fails at once as busy, and leaves the role to its holder: a directory that borrows
    /// the role opens it so (`crate::directory::Holding::Borrowed`).
    UnlessHeld,
}

/// The store's channel, which is this build's.
fn store_channel() -> Result<ExperimentalStoreChannel, StoreError> {
    match rdx_protocol::CHANNEL {
        "development" => Ok(ExperimentalStoreChannel::Development),
        "release" => Ok(ExperimentalStoreChannel::Release),
        _ => Err(StoreError::Unsupported),
    }
}

/// Opens the pairing store under `root` for its outbound role, which no other process
/// then has. A store that another holds does not open within `within`, or at once where the
/// opening is [`Opening::UnlessHeld`].
///
/// On iOS `root` is in the app's own container, as the app names it, and the store's
/// folders there are made where they are missing (`open_in_app_container`); elsewhere the
/// store is opened where it is, and a missing folder is not made. Nothing borrows the role
/// on iOS, which has no home window's list: an opening that would is refused.
pub(crate) async fn open(
    root: PathBuf,
    within: Duration,
    opening: Opening,
) -> Result<ExperimentalLanHelper, StoreError> {
    let channel = store_channel()?;
    // The store opens no root that is not given whole, from the top.
    if !root.is_absolute() {
        return Err(StoreError::UnsafePath);
    }
    let until = Instant::now() + within;
    #[cfg(target_os = "ios")]
    {
        match opening {
            Opening::Waits => {
                ExperimentalLanHelper::open_in_app_container(root, channel, until).await
            }
            Opening::UnlessHeld => Err(StoreError::Unsupported),
        }
    }
    #[cfg(not(target_os = "ios"))]
    {
        match opening {
            Opening::Waits => ExperimentalLanHelper::open(root, channel, until).await,
            Opening::UnlessHeld => {
                ExperimentalLanHelper::open_unless_held(root, channel, until).await
            }
        }
    }
}

/// The hosts saved under `root`, read without the outbound role, without waiting for whoever
/// holds it and without making anything (`rdx_session::lan::read_saved_hosts`). It reads the
/// disk, so it is called where blocking is allowed.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub(crate) fn read_unlocked(root: &std::path::Path) -> Result<Vec<SavedHostEntry>, StoreError> {
    let channel = store_channel()?;
    // As for an opening: no root that is not given whole, from the top.
    if !root.is_absolute() {
        return Err(StoreError::UnsafePath);
    }
    rdx_session::lan::read_saved_hosts(root, channel)
}

/// What a read of the saved pairings that took no lock found ([`read_unlocked`]). Nothing was
/// asked of any host, and nothing is said of one: an approved pairing is not checked
/// ([`SavedDeviceState::Unavailable`]), and is joined by its pairing at the address it was
/// saved at, where the host then decides.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub(crate) struct Unchecked {
    /// The saved hosts that are other computers.
    pub saved: SavedLan,
    /// Every approved pairing, this computer's own host included.
    pub known: Vec<Known>,
    /// Each approved pairing that is listed, by its handle, with where it was saved: what
    /// its row joins.
    pub joins: Vec<([u8; 16], SocketAddr)>,
}

/// The saved pairings' rows from what [`read_unlocked`] read, as [`check`] would give them
/// for pairings it could not ask, and no more of them than one check asks. `own` holds this
/// computer's addresses on its networks.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub(crate) fn unchecked(mut hosts: Vec<SavedHostEntry>, own: &[IpAddr]) -> Unchecked {
    hosts.sort_by_key(|host| host.handle);
    let approved = hosts.iter().filter(|host| host.is_approved);
    let known = approved.map(|host| Known {
        route: host.route,
        key_digest: host.key_digest.clone(),
    });
    let known = known.collect();
    let own_keyed: Vec<[u8; 16]> = hosts
        .iter()
        .filter(|host| host.has_own_key)
        .map(|host| host.handle)
        .collect();
    let partial = hosts.len() > MAX_HOSTS;
    hosts.truncate(MAX_HOSTS);
    let devices = hosts.iter().map(|host| SavedLanDevice {
        handle: host.handle,
        route: Ok(host.route),
        state: if host.is_approved {
            SavedDeviceState::Unavailable {}
        } else {
            SavedDeviceState::Pending {}
        },
    });
    let saved = SavedLan {
        devices: devices.collect(),
        partial,
    };
    let saved = elsewhere(saved, &own_keyed, own);
    let joins = saved.devices.iter().filter_map(|device| {
        let is_unchecked = matches!(device.state, SavedDeviceState::Unavailable {});
        let route = device.route.ok().filter(|_| is_unchecked)?;
        Some((device.handle, route))
    });
    Unchecked {
        joins: joins.collect(),
        saved,
        known,
    }
}

/// A saved pairing, as much of it as tells a host seen on the network from an unpaired one.
pub(crate) struct Known {
    pub route: SocketAddr,
    pub key_digest: String,
}

impl Known {
    /// Whether a host that announces itself at `routes` with `key_hint` is taken for this
    /// pairing's: it stands where the pairing was last joined, or announces its key. Neither
    /// is proof; a match only decides that the host has no Pair button.
    pub(crate) fn is_host_at(&self, routes: &[SocketAddr], key_hint: Option<&str>) -> bool {
        routes.contains(&self.route) || key_hint == Some(self.key_digest.as_str())
    }
}

/// What a check of the saved pairings found.
pub(crate) struct Checked {
    /// The saved hosts that are other computers, each with what its check found.
    pub saved: SavedLan,
    /// Every approved pairing, this computer's own host included.
    pub known: Vec<Known>,
    /// What each pairing's host last answered a check that asked it, by the pairing's
    /// handle: what the next check goes by for a pairing it cannot ask.
    pub found: Remembered,
    /// How many pairings were not asked, because the store on this computer gave no lease
    /// for the question. Nothing is said of their hosts by that.
    pub unasked: usize,
}

/// What each pairing's host last answered a check that asked it, by the pairing's handle.
pub(crate) type Remembered = BTreeMap<[u8; 16], Found>;

/// The checks of one pass that hold a lease of the pairing store at one time. The store
/// grants sixteen at once to everything that asks as a pairing (`rdx-session`,
/// `lan/session/lease.rs`, `CAPACITY`, which it does not export) and refuses the
/// seventeenth as busy. A pass takes half of them at most, so that it never fills them by
/// itself, however many pairings are saved and whatever is announced for them.
pub(crate) const MAX_DIALS: usize = 8;

/// What a host answered a check as a pairing.
#[derive(Clone)]
pub(crate) struct Observed {
    pub instance: HostInstance,
    pub snapshot: HostStatus,
}

/// What asking at one address came to: what the host answered (its status, unless a question
/// asks for something else), or none.
pub(crate) enum Answer<T = Box<Observed>> {
    Answered(T),
    /// Nothing answered there as the pairing.
    Silent,
    /// The store on this computer gave no lease for the question: nothing was asked.
    Refused,
}

/// What a check that asked a pairing's host found.
#[derive(Clone)]
pub(crate) enum Found<T = Box<Observed>> {
    /// The host answered as the pairing at this address.
    Answered(SocketAddr, T),
    /// Nothing answered as the pairing where it was asked.
    Silent,
}

/// Where one pairing is asked.
pub(crate) struct Asking {
    /// Where the pairing was last joined.
    pub saved: SocketAddr,
    /// Where else its host is announced, as many as are asked ([`tried`]).
    pub announced: Vec<SocketAddr>,
}

/// What one pairing's check came to. None where the store gave no lease: nothing was
/// asked, and nothing is said of the host.
pub(crate) type Outcome<T = Box<Observed>> = Option<Found<T>>;

/// Asks every host this computer has an approved pairing with for its status, as that
/// pairing. `own` holds this computer's addresses on its networks. `announced` holds where
/// the hosts seen on this network say they are, by the digest of the key each announces: a
/// host that moved is asked there too. An announcement proves nothing, and nothing is taken
/// from it but an address to try: the host that answers is held to the pairing's own key.
/// `before` holds what the last check found, for the pairings this one cannot ask.
pub(crate) async fn check(
    helper: &Arc<ExperimentalLanHelper>,
    own: &[IpAddr],
    announced: &[(String, Vec<SocketAddr>)],
    before: &Remembered,
) -> io::Result<Checked> {
    let mut records = helper
        .saved_pairings(Instant::now() + STORE_ANSWERS_WITHIN)
        .await
        .map_err(|error| io::Error::other(error.to_string()))?;
    records.sort_by_key(|record| *record.handle().bytes());
    let is_approved = |record: &&SavedPairing| record.state() == SavedPairingState::Approved;
    let known = records.iter().filter(is_approved).map(|record| Known {
        route: record.route_hint(),
        key_digest: key_digest(record.peer_key()),
    });
    let known = known.collect();
    let own_keyed: Vec<[u8; 16]> = records
        .iter()
        .filter(|record| record.peer_key() == helper.public_key().as_slice())
        .map(|record| *record.handle().bytes())
        .collect();
    let partial = records.len() > MAX_HOSTS;
    records.truncate(MAX_HOSTS);
    let (approved, pending): (Vec<SavedPairing>, Vec<SavedPairing>) =
        records.into_iter().partition(|record| is_approved(&record));
    let asking = approved.iter().map(|record| {
        let digest = key_digest(record.peer_key());
        let moved = announced.iter().filter(|(hint, _)| *hint == digest);
        let moved = moved.flat_map(|(_, routes)| routes.iter().copied());
        let mut routes = tried(record.route_hint(), moved);
        Asking {
            saved: routes.remove(0),
            announced: routes,
        }
    });
    let handles: Vec<_> = approved.iter().map(SavedPairing::handle).collect();
    let asker = helper.clone();
    let ask = move |pairing: usize, route: SocketAddr, until: Instant| {
        let (helper, handle) = (asker.clone(), handles[pairing]);
        async move { answer(helper.query_status(handle, route, until).await) }
    };
    let outcomes = ask_all(asking.collect(), ask).await;
    let mut found = Remembered::new();
    let mut unasked = 0;
    let mut devices = Vec::new();
    for (record, outcome) in approved.iter().zip(outcomes) {
        let handle = *record.handle().bytes();
        unasked += usize::from(outcome.is_none());
        let known = outcome.or_else(|| before.get(&handle).cloned());
        devices.push(device(handle, record.route_hint(), known.as_ref()));
        found.extend(known.map(|known| (handle, known)));
    }
    devices.extend(pending.iter().map(|record| SavedLanDevice {
        handle: *record.handle().bytes(),
        route: Ok(record.route_hint()),
        state: SavedDeviceState::Pending {},
    }));
    devices.sort_by_key(|device| device.handle);
    let saved = elsewhere(SavedLan { devices, partial }, &own_keyed, own);
    Ok(Checked {
        saved,
        known,
        found,
        unasked,
    })
}

/// What a host's answer to a pairing's status question is to a check.
pub(crate) fn answer(asked: Result<LanObservation, rdx_session::Error>) -> Answer {
    match asked {
        Ok(observed) => Answer::Answered(Box::new(Observed {
            instance: observed.target().instance().clone(),
            snapshot: observed.status().clone(),
        })),
        // The store's word for no lease (`lan/session.rs`, `store`): the host was not asked.
        Err(rdx_session::Error::Busy) => Answer::Refused,
        Err(_) => Answer::Silent,
    }
}

/// A pairing's row for the library, from what is known of its host: what this pass's
/// check found, or, for a pairing this pass could not ask, what the last check that asked
/// found. A pairing that no check has asked yet is not called unreachable: its check is
/// unavailable, and its row stays with this network's.
pub(crate) fn device(handle: [u8; 16], saved: SocketAddr, known: Option<&Found>) -> SavedLanDevice {
    let (route, state) = match known {
        Some(Found::Answered(route, observed)) => {
            let state = SavedDeviceState::Authenticated {
                instance: observed.instance.clone(),
                snapshot: observed.snapshot.clone(),
            };
            (*route, state)
        }
        Some(Found::Silent) => (saved, SavedDeviceState::Unreachable {}),
        None => (saved, SavedDeviceState::Unavailable {}),
    };
    SavedLanDevice {
        handle,
        route: Ok(route),
        state,
    }
}

/// Where one saved pairing is asked: where it was last joined, and the first
/// [`MAX_ANNOUNCED`] other addresses its host is announced at.
pub(crate) fn tried(
    hint: SocketAddr,
    announced: impl IntoIterator<Item = SocketAddr>,
) -> Vec<SocketAddr> {
    let mut routes = vec![hint];
    for route in announced {
        if routes.len() > MAX_ANNOUNCED {
            break;
        }
        if !routes.contains(&route) {
            routes.push(route);
        }
    }
    routes
}

/// Asks at one address until `until`.
async fn dial<T, A: Future<Output = Answer<T>>>(asking: A, until: Instant) -> Answer<T> {
    let answer = tokio::time::timeout_at(until, asking).await;
    answer.unwrap_or(Answer::Silent)
}

/// Asks every pairing's host, and gives what each check came to in the order of
/// `pairings`. `ask` is handed the pairing's place in that order, the address and the time
/// its answer is waited for.
///
/// No more than [`MAX_DIALS`] questions are out at one time. Every pairing is asked where
/// it was last joined before any pairing is asked at an announced address, so nothing that
/// is announced, by anybody, keeps a saved address from being asked. A host that answers
/// where it was last joined is asked nowhere else: an answer writes the address it came
/// from to the store, and an announced address never replaces a saved one that works. The
/// announced addresses of a pairing whose saved one was silent are asked one after the
/// other, so at most one of them is written. One pairing's questions take
/// [`CHECK_WITHIN`] together at most: the saved address has half of it where anything is
/// announced, and the announced ones share what is left. A question the store refused
/// ends the pairing's check as not asked.
pub(crate) async fn ask_all<F, A>(pairings: Vec<Asking>, ask: F) -> Vec<Outcome>
where
    F: Fn(usize, SocketAddr, Instant) -> A + Send + Sync + 'static,
    A: Future<Output = Answer> + Send + 'static,
{
    ask_all_within(pairings, CHECK_WITHIN, ask).await
}

/// [`ask_all`] for a question whose answer is `T`, each pairing's questions taking `within`
/// together at most in place of [`CHECK_WITHIN`].
pub(crate) async fn ask_all_within<T, F, A>(
    pairings: Vec<Asking>,
    within: Duration,
    ask: F,
) -> Vec<Outcome<T>>
where
    T: Send + 'static,
    F: Fn(usize, SocketAddr, Instant) -> A + Send + Sync + 'static,
    A: Future<Output = Answer<T>> + Send + 'static,
{
    let ask = Arc::new(ask);
    let dials = Arc::new(Semaphore::new(MAX_DIALS));
    let mut outcomes: Vec<Outcome<T>> = pairings.iter().map(|_| None).collect();
    let mut saved = JoinSet::new();
    for (index, pairing) in pairings.into_iter().enumerate() {
        let (ask, dials) = (ask.clone(), dials.clone());
        saved.spawn(async move {
            let _dial = dials.acquire().await;
            let saved_within = if pairing.announced.is_empty() {
                within
            } else {
                within / 2
            };
            let began = Instant::now();
            let until = began + saved_within;
            let answer = dial((ask.as_ref())(index, pairing.saved, until), until).await;
            (index, pairing, answer, began.elapsed())
        });
    }
    let mut announced = JoinSet::new();
    while let Some(asked) = saved.join_next().await {
        // A question that failed by itself leaves its pairing as not asked.
        let Ok((index, pairing, answer, took)) = asked else {
            continue;
        };
        match answer {
            Answer::Answered(observed) => {
                outcomes[index] = Some(Found::Answered(pairing.saved, observed));
            }
            Answer::Refused => {}
            Answer::Silent if pairing.announced.is_empty() => {
                outcomes[index] = Some(Found::Silent);
            }
            Answer::Silent => {
                let (ask, dials) = (ask.clone(), dials.clone());
                let left = within.saturating_sub(took);
                announced.spawn(async move {
                    let _dial = dials.acquire().await;
                    let ask =
                        |route: SocketAddr, until: Instant| (ask.as_ref())(index, route, until);
                    (index, ask_announced(pairing.announced, left, ask).await)
                });
            }
        }
    }
    while let Some(asked) = announced.join_next().await {
        if let Ok((index, outcome)) = asked {
            outcomes[index] = outcome;
        }
    }
    outcomes
}

/// Asks at the announced addresses of one pairing, one after the other, within `left`.
async fn ask_announced<T, A: Future<Output = Answer<T>>>(
    routes: Vec<SocketAddr>,
    left: Duration,
    ask: impl Fn(SocketAddr, Instant) -> A,
) -> Outcome<T> {
    let deadline = Instant::now() + left;
    let mut unasked = u32::try_from(routes.len()).unwrap_or(u32::MAX);
    for route in routes {
        let now = Instant::now();
        let until = now + deadline.saturating_duration_since(now) / unasked;
        unasked -= 1;
        match dial(ask(route, until), until).await {
            Answer::Answered(observed) => return Some(Found::Answered(route, observed)),
            Answer::Refused => return None,
            Answer::Silent => {}
        }
    }
    Some(Found::Silent)
}

/// Pairs with the host at `route`, by one code exchange. The code goes to one address and
/// is never sent again by itself: the session layer reports a failed connection as
/// `Transport` whether it failed before the host saw anything, while the exchange was
/// under way, or after the host took the code and this side saved its intent, and nothing
/// tells those apart from here. A second try with the same code could so spend one of the
/// host's tries and leave a record that waits. The next code a person sends goes to the
/// host's next address ([`Entry::turn`]).
pub(crate) async fn pair(
    helper: Arc<ExperimentalLanHelper>,
    route: Option<SocketAddr>,
    code: PairingCode,
) -> Result<[u8; 16], ExchangeError> {
    let route = route.ok_or(ExchangeError::Transport)?;
    let until = Instant::now() + HOST_PAIRS_WITHIN;
    let approved = helper.pair(route, code, until).await?;
    Ok(*approved.handle().bytes())
}

/// [`pair`] with the host a scanned invitation names: the connection pins `host_key` and the
/// host must answer for `pairing_instance`, the run of the host (its LAN instance), before the
/// code is sent; a superseded window of the same run is still sent it, and that run's current
/// window is charged a start (`docs/lan-pairing.md`,
/// "What a mobile client needs to use the QR"). It is one exchange, as [`pair`] is.
pub(crate) async fn pair_expecting(
    helper: Arc<ExperimentalLanHelper>,
    route: SocketAddr,
    code: PairingCode,
    host_key: [u8; 44],
    pairing_instance: [u8; 16],
) -> Result<[u8; 16], ExchangeError> {
    let until = Instant::now() + HOST_PAIRS_WITHIN;
    let approved = helper
        .pair_expecting(route, code, host_key, pairing_instance, until)
        .await?;
    Ok(*approved.handle().bytes())
}

/// What is said of a pairing that failed, in `rdx join`'s words: a host that turned the code
/// down, or took the request and then ended the exchange (no code open, an expired one, no
/// tries left), has the person check the code; a host that could not be reached is a failed
/// connection. Four ends of a failed connection say more, each with its own next step: the
/// host ran out of time, the exchange was busy (a cause it does not name), the host that
/// answered is not the one a scanned invitation names, and this device could not set up its
/// secure exchange.
/// [`is_connection_end`] says which sentences these are.
pub(crate) fn failed(error: ExchangeError) -> &'static str {
    match error {
        ExchangeError::Authentication
        | ExchangeError::Declined
        | ExchangeError::Expired
        | ExchangeError::Exhausted
        | ExchangeError::Consumed
        | ExchangeError::InvalidCode => PAIRING_FAILED,
        ExchangeError::Storage(_) => STORE_UNAVAILABLE,
        ExchangeError::Protocol
        | ExchangeError::Transport
        | ExchangeError::ConnectRefused
        | ExchangeError::Tls => CONNECTION_FAILED,
        ExchangeError::ConnectTimeout => PAIRING_CONNECT_TIMED_OUT,
        ExchangeError::Timeout => PAIRING_TIMED_OUT,
        ExchangeError::Busy => PAIRING_BUSY,
        ExchangeError::PeerMismatch => PAIRING_WRONG_HOST,
        ExchangeError::Crypto => PAIRING_NOT_SECURE,
    }
}

/// Whether `sentence` is what [`failed`] gives to an end that is a failed connection: no host
/// proving the key it pinned and answering for the run it named took part, or the exchange
/// was cut off, ran out of time or could not start. The sentences are compared whole, so that
/// a word changed in `rdx-words` changes this with it. A phone's fallback to a scanned
/// invitation's Tailscale route rests on it (`crate::facade::is_connection_failure`).
pub(crate) fn is_connection_end(sentence: &str) -> bool {
    [
        CONNECTION_FAILED,
        PAIRING_CONNECT_TIMED_OUT,
        PAIRING_TIMED_OUT,
        PAIRING_BUSY,
        PAIRING_WRONG_HOST,
        PAIRING_NOT_SECURE,
    ]
    .contains(&sentence)
}

/// The kind of a failed pairing, for a log line: a name and nothing of the host or the code.
pub(crate) fn kind(error: ExchangeError) -> &'static str {
    match error {
        ExchangeError::InvalidCode => "invalid_code",
        ExchangeError::Authentication => "authentication",
        ExchangeError::PeerMismatch => "peer_mismatch",
        ExchangeError::Protocol => "protocol",
        ExchangeError::Transport => "transport",
        ExchangeError::Declined => "declined",
        ExchangeError::ConnectTimeout => "connect_timeout",
        ExchangeError::ConnectRefused => "connect_refused",
        ExchangeError::Tls => "tls",
        ExchangeError::Timeout => "timeout",
        ExchangeError::Expired => "expired",
        ExchangeError::Exhausted => "exhausted",
        ExchangeError::Consumed => "consumed",
        ExchangeError::Busy => "busy",
        ExchangeError::Crypto => "crypto",
        ExchangeError::Storage(_) => "storage",
    }
}

/// Where a code entry stands.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Entering,
    /// The code was sent; the host has not answered.
    Pairing,
    /// Paired or cancelled: nothing more is taken.
    Over,
}

/// What a key did to an entry.
pub(crate) enum Typed {
    /// The field changed.
    Changed,
    /// A complete code, to be sent.
    Submitted(PairingCode),
    /// The entry ended, and what was typed is gone.
    Cancelled,
    /// Nothing: the entry is over, or a code is with the host.
    Ignored,
}

/// The code field of one pairing: the machine `rdx join` types its code into, and where the
/// pairing stands. Its lock is held for a key and for nothing that waits.
pub(crate) struct Entry {
    /// Names the entry to its directory.
    pub id: u64,
    /// Where the host announces itself.
    pub routes: Vec<SocketAddr>,
    /// How many codes went to an address that could not be exchanged with.
    turned: AtomicUsize,
    field: Mutex<(CodeEntry, Phase)>,
}

/// The keys of the machine that are not characters of a code.
const SUBMIT: u16 = 0x0d;
const BACKSPACE: u16 = 0x7f;
const CANCEL: u16 = 0x03;

impl Entry {
    pub(crate) fn new(id: u64, routes: Vec<SocketAddr>) -> Self {
        let field = Mutex::new((CodeEntry::default(), Phase::Entering));
        Self {
            id,
            routes,
            turned: AtomicUsize::new(0),
            field,
        }
    }

    /// Where the next code is sent: the first address the host announces, and the next one
    /// after each code whose exchange failed as a connection. None for a host that
    /// announces no address.
    pub(crate) fn route(&self) -> Option<SocketAddr> {
        let turned = self.turned.load(Ordering::Relaxed);
        let at = turned.checked_rem(self.routes.len())?;
        self.routes.get(at).copied()
    }

    /// The exchange with the address a code was sent to failed as a connection: the next
    /// code a person sends goes to the host's next address.
    pub(crate) fn turn(&self) {
        self.turned.fetch_add(1, Ordering::Relaxed);
    }

    fn with<T>(&self, change: impl FnOnce(&mut CodeEntry, &mut Phase) -> T) -> T {
        let mut field = self.field.lock().unwrap_or_else(PoisonError::into_inner);
        let (code, phase) = &mut *field;
        change(code, phase)
    }

    /// Typed or pasted text. Only printable ASCII reaches the machine, which keeps the
    /// host's alphabet and drops the rest: a control character in pasted text submits and
    /// cancels nothing.
    pub(crate) fn text(&self, text: &str) -> Typed {
        self.with(|code, phase| {
            if *phase != Phase::Entering {
                return Typed::Ignored;
            }
            let printable = text.chars().filter(|c| (' '..='~').contains(c));
            for character in printable {
                // The machine gives a step only for the keys this filter leaves out.
                let _ = code.press(character as u16);
            }
            Typed::Changed
        })
    }

    pub(crate) fn backspace(&self) -> Typed {
        self.with(|code, phase| {
            if *phase != Phase::Entering {
                return Typed::Ignored;
            }
            let _ = code.press(BACKSPACE);
            Typed::Changed
        })
    }

    /// A complete code leaves the field for the host; an incomplete one stays.
    pub(crate) fn submit(&self) -> Typed {
        self.with(|code, phase| {
            if *phase != Phase::Entering {
                return Typed::Ignored;
            }
            match code.press(SUBMIT) {
                Step::Submitted(code) => {
                    *phase = Phase::Pairing;
                    Typed::Submitted(code)
                }
                Step::Editing | Step::Cancelled => Typed::Ignored,
            }
        })
    }

    /// Ends the entry and zeroizes what was typed. Idempotent.
    pub(crate) fn cancel(&self) -> Typed {
        self.with(|code, phase| {
            if *phase == Phase::Over {
                return Typed::Ignored;
            }
            let _ = code.press(CANCEL);
            *phase = Phase::Over;
            Typed::Cancelled
        })
    }

    /// The host answered the code that was sent. A failed pairing leaves the field open for
    /// another code; false where the entry was cancelled meanwhile, and nothing is said.
    pub(crate) fn answered(&self, is_paired: bool) -> bool {
        self.with(|_, phase| {
            let is_waiting = *phase == Phase::Pairing;
            if is_waiting {
                *phase = if is_paired {
                    Phase::Over
                } else {
                    Phase::Entering
                };
            }
            is_waiting
        })
    }

    /// The field as it is shown, while a code is being entered: uppercase, in the host's
    /// `XXXX-XXXX` form, and whether it is complete.
    pub(crate) fn shown(&self) -> Option<(String, bool)> {
        self.with(|code, phase| {
            if *phase != Phase::Entering {
                return None;
            }
            let (typed, has_separator) = code.visible();
            let mut shown = String::with_capacity(typed.len() + 1);
            for (index, byte) in typed.iter().enumerate() {
                if index == GROUP {
                    shown.push('-');
                }
                shown.push(char::from(*byte));
            }
            if has_separator && typed.len() == GROUP {
                shown.push('-');
            }
            Some((shown, typed.len() == 2 * GROUP))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    /// A scanned pairing that ended as a failed connection is one a phone goes on to the
    /// invitation's Tailscale route from, which sends no code: no host proving the key and
    /// the run took part, or the exchange was cut off, ran out of time or could not start.
    /// One the host answered about the code, and this device's own store, are said as they
    /// are. Every error is named, with the sentence it is told as.
    #[test]
    fn only_a_pairing_that_failed_as_a_connection_is_one_another_route_may_mend() {
        use rdx_session::lan::StoreError;
        for (error, sentence, is_connection) in [
            (ExchangeError::PeerMismatch, PAIRING_WRONG_HOST, true),
            (ExchangeError::Protocol, CONNECTION_FAILED, true),
            (ExchangeError::Transport, CONNECTION_FAILED, true),
            (
                ExchangeError::ConnectTimeout,
                PAIRING_CONNECT_TIMED_OUT,
                true,
            ),
            (ExchangeError::ConnectRefused, CONNECTION_FAILED, true),
            (ExchangeError::Tls, CONNECTION_FAILED, true),
            (ExchangeError::Timeout, PAIRING_TIMED_OUT, true),
            (ExchangeError::Busy, PAIRING_BUSY, true),
            (ExchangeError::Crypto, PAIRING_NOT_SECURE, true),
            (ExchangeError::InvalidCode, PAIRING_FAILED, false),
            (ExchangeError::Authentication, PAIRING_FAILED, false),
            (ExchangeError::Declined, PAIRING_FAILED, false),
            (ExchangeError::Expired, PAIRING_FAILED, false),
            (ExchangeError::Exhausted, PAIRING_FAILED, false),
            (ExchangeError::Consumed, PAIRING_FAILED, false),
            (
                ExchangeError::Storage(StoreError::Timeout),
                STORE_UNAVAILABLE,
                false,
            ),
        ] {
            assert_eq!(failed(error), sentence, "{error:?}");
            let state = crate::facade::LanPairingState::Failed {
                sentence: sentence.to_owned(),
            };
            let found = crate::facade::is_connection_failure(&state);
            assert_eq!(found, is_connection, "{error:?}");
        }
        assert_eq!(kind(ExchangeError::ConnectTimeout), "connect_timeout");
        assert_eq!(kind(ExchangeError::ConnectRefused), "connect_refused");
        assert_eq!(kind(ExchangeError::Tls), "tls");
        assert_eq!(kind(ExchangeError::Timeout), "timeout");
        assert_eq!(kind(ExchangeError::Transport), "transport");
        let cancelled = crate::facade::LanPairingState::Cancelled;
        assert!(!crate::facade::is_connection_failure(&cancelled));
    }

    fn address(last: u8) -> SocketAddr {
        SocketAddr::from((Ipv4Addr::new(192, 0, 2, last), 47890))
    }

    /// The digest of a pairing's key is public, and anybody on the network can announce
    /// addresses with it: sixty-four announcements of four addresses each are allowed. One
    /// check asks where the pairing was last joined and at no more than `MAX_ANNOUNCED` of
    /// what is announced, and never twice at one address.
    #[test]
    fn a_check_asks_at_no_more_than_a_few_of_the_addresses_announced_for_it() {
        let routes = tried(address(9), (0..=255).map(address));
        assert_eq!(routes.len(), 1 + MAX_ANNOUNCED);
        assert_eq!(routes[0], address(9), "where the pairing was last joined");
        assert!(!routes[1..].contains(&address(9)));
    }

    fn paused() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap()
    }

    fn observed() -> Box<Observed> {
        Box::new(Observed {
            instance: "a".repeat(64).parse().unwrap(),
            snapshot: HostStatus {
                availability: Default::default(),
                listener: "listening".into(),
                screen_capture: "verified".into(),
                accessibility: "verified".into(),
                desktop: "preflight_verified".into(),
                occupancy: "vacant".into(),
            },
        })
    }

    /// The store as a pass meets it: it grants sixteen leases at a time and refuses a
    /// question beyond them, and a question holds its lease until it ends.
    #[derive(Default)]
    struct Store {
        leases: AtomicUsize,
        /// The most leases that were out at one time.
        peak: AtomicUsize,
        /// Every address that was asked, refused ones included.
        asked: Mutex<Vec<SocketAddr>>,
    }

    struct Lease(Arc<Store>);

    impl Drop for Lease {
        fn drop(&mut self) {
            self.0.leases.fetch_sub(1, Ordering::AcqRel);
        }
    }

    impl Store {
        fn lease(self: &Arc<Self>, route: SocketAddr) -> Option<Lease> {
            self.asked.lock().unwrap().push(route);
            let lease = Lease(self.clone());
            let out = self.leases.fetch_add(1, Ordering::AcqRel);
            if out < 16 {
                self.peak.fetch_max(out + 1, Ordering::AcqRel);
            }
            (out < 16).then_some(lease)
        }

        fn asked(&self) -> Vec<SocketAddr> {
            self.asked.lock().unwrap().clone()
        }
    }

    /// Asks through `store`: an address in `answering` answers after its time, and every
    /// other address takes the question and says nothing.
    fn asking(
        store: &Arc<Store>,
        answering: Vec<(SocketAddr, Duration)>,
    ) -> impl Fn(usize, SocketAddr, Instant) -> std::pin::Pin<Box<dyn Future<Output = Answer> + Send>>
           + Send
           + Sync
           + 'static {
        let store = store.clone();
        move |_, route, _| {
            let lease = store.lease(route);
            let after = answering.iter().find(|(at, _)| *at == route).map(|at| at.1);
            Box::pin(async move {
                let Some(_lease) = lease else {
                    return Answer::Refused;
                };
                match after {
                    Some(after) => tokio::time::sleep(after).await,
                    None => std::future::pending().await,
                }
                Answer::Answered(observed())
            })
        }
    }

    fn answered_at(outcome: &Outcome) -> Option<SocketAddr> {
        match outcome {
            Some(Found::Answered(route, _)) => Some(*route),
            Some(Found::Silent) | None => None,
        }
    }

    /// Six saved pairings, and a neighbour that announces three addresses for each of them
    /// which take a question and say nothing. The store grants sixteen leases. Every
    /// pairing is still asked where it was last joined and found there: nothing announced
    /// crowds a saved address out, and the pass never asks the store for more than it
    /// grants, so no pairing goes unasked.
    #[test]
    fn every_saved_address_is_asked_whatever_a_neighbour_announces_for_the_pairings() {
        let saved: Vec<SocketAddr> = (1..=6).map(address).collect();
        let silent = |pairing: u8| (0..3).map(move |n| address(100 + pairing * 3 + n));
        let pairings = (0..6).map(|pairing| Asking {
            saved: saved[usize::from(pairing)],
            announced: silent(pairing).collect(),
        });
        let answering = saved.iter().map(|at| (*at, Duration::from_millis(20)));
        let store = Arc::new(Store::default());
        let ask = asking(&store, answering.collect());
        let outcomes = paused().block_on(ask_all(pairings.collect(), ask));
        let found: Vec<_> = outcomes.iter().map(answered_at).collect();
        let everywhere: Vec<_> = saved.iter().copied().map(Some).collect();
        assert_eq!(found, everywhere);
        let asked = store.asked();
        assert!(saved.iter().all(|at| asked.contains(at)), "{asked:?}");
    }

    /// As many pairings as a pass checks, thirty-two, none of whose hosts answers
    /// anywhere, and a neighbour that announces three silent addresses for each. The pass
    /// never has more questions out than `MAX_DIALS`, so the store, which grants sixteen
    /// leases, refuses none and every pairing is asked. Every pairing is asked where it
    /// was last joined before any is asked at an announced address. And the pass is over
    /// in the time that bound gives: four rounds of eight pairings for the saved addresses
    /// and four for the announced ones, a second each.
    #[test]
    fn a_full_pass_of_silent_pairings_stays_within_the_leases_and_asks_saved_addresses_first() {
        let saved: Vec<SocketAddr> = (1..=32).map(address).collect();
        let silent = |pairing: u8| (0..3).map(move |n| address(100 + pairing * 3 + n));
        let pairings = (0..32).map(|pairing| Asking {
            saved: saved[usize::from(pairing)],
            announced: silent(pairing).collect(),
        });
        let store = Arc::new(Store::default());
        let ask = asking(&store, Vec::new());
        let (outcomes, took) = paused().block_on(async {
            let began = Instant::now();
            (ask_all(pairings.collect(), ask).await, began.elapsed())
        });
        let is_asked = |outcome: &Outcome| matches!(outcome, Some(Found::Silent));
        let unasked = outcomes.iter().filter(|outcome| !is_asked(outcome)).count();
        assert_eq!(unasked, 0, "pairings went unasked");
        let peak = store.peak.load(Ordering::Acquire);
        assert!(peak <= MAX_DIALS, "{peak} questions were out at one time");

        let asked = store.asked();
        assert_eq!(asked.len(), 32 * 4);
        let mut first = asked[..32].to_vec();
        first.sort_unstable();
        assert_eq!(
            first, saved,
            "an announced address was asked before a saved one"
        );
        let expected = Duration::from_secs(8);
        let slack = Duration::from_millis(100);
        assert!(took >= expected && took < expected + slack, "{took:?}");
    }

    /// A question the store on this computer refused is no answer of the host: the
    /// pairing's check ends as not asked, at once, and asks at no other address.
    #[test]
    fn a_question_the_store_refused_ends_the_check_as_not_asked() {
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let refuses = move |_: usize, _: SocketAddr, _: Instant| {
            count.fetch_add(1, Ordering::AcqRel);
            async { Answer::Refused }
        };
        let pairing = Asking {
            saved: address(1),
            announced: vec![address(2)],
        };
        let outcomes = paused().block_on(ask_all(vec![pairing], refuses));
        assert!(outcomes[0].is_none(), "a refusal was taken for an answer");
        assert_eq!(asked.load(Ordering::Acquire), 1);
    }

    /// A host that answers where its pairing was last joined is asked nowhere else, though
    /// an announced address would answer sooner: an answer writes its address to the
    /// store, and what is announced never replaces a saved address that works. Where the
    /// saved address is silent, the announced ones are asked one after the other, the one
    /// that answers is the pairing's, and none after it is asked. A pairing that is silent
    /// everywhere is over within `CHECK_WITHIN`.
    #[test]
    fn a_saved_address_that_answers_is_kept_and_announced_ones_are_asked_one_at_a_time() {
        let (saved, sooner, later) = (address(1), address(2), address(3));
        let one = || Asking {
            saved,
            announced: vec![sooner, later],
        };
        let soon = Duration::from_millis(1);
        let runtime = paused();

        let store = Arc::new(Store::default());
        let answering = vec![(saved, CHECK_WITHIN / 4), (sooner, soon)];
        let outcomes = runtime.block_on(ask_all(vec![one()], asking(&store, answering)));
        assert_eq!(answered_at(&outcomes[0]), Some(saved));
        assert_eq!(store.asked(), [saved], "an announced address was asked");

        let store = Arc::new(Store::default());
        let answering = vec![(sooner, soon), (later, soon)];
        let outcomes = runtime.block_on(ask_all(vec![one()], asking(&store, answering)));
        assert_eq!(answered_at(&outcomes[0]), Some(sooner));
        assert_eq!(store.asked(), [saved, sooner]);

        let store = Arc::new(Store::default());
        let took = runtime.block_on(async {
            let began = Instant::now();
            let outcomes = ask_all(vec![one()], asking(&store, Vec::new())).await;
            assert!(matches!(outcomes[0], Some(Found::Silent)));
            began.elapsed()
        });
        assert_eq!(store.asked(), [saved, sooner, later]);
        let slack = Duration::from_millis(10);
        assert!(
            took >= CHECK_WITHIN && took < CHECK_WITHIN + slack,
            "{took:?}"
        );
    }
}
