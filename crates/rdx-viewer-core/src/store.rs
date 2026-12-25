//! The one holder of a pairing store's outbound role in this process.
//!
//! A store's outbound role is held by one opening at a time: a second opening of the same
//! store waits and fails, whether another process made the first or this one did. A viewer
//! has several users of the role at once (a session joined by a pairing, the home window's
//! checks and pairings, and the app's answers to `rdx join`), so they share one opening:
//! each takes a use ([`PairingStore::take`]), and the role is let go of five seconds after
//! the last use ended ([`StoreRole`]), which is when `rdx tui` in another process can
//! forget a pairing.
//!
//! A use lets nobody in anywhere. It is the store's helper, and what a host answers a
//! pairing is the host's to decide. A user whose take fails has no store, and each user
//! fails by itself: nothing is kept of a failed opening, and the next user opens anew.
//!
//! The rule's time is an argument ([`StoreRole`], tested without waiting). A thread of the
//! holder's own applies it on the core's clock while the role is held, so no user has to
//! stay alive for the role to be let go of.
//!
//! A process whose viewer runs elsewhere (the RDX interface, which hands every join to
//! `rdx join`) only borrows the role: it opens it only where no process holds it, without
//! waiting ([`PairingStore::take_unless_held`]), and lets go of it as its use ends
//! ([`PairingStore::let_go_if_idle`]), so that the viewer, which waits for the store a short
//! while only, finds it free.
//!
//! The holder also knows which of its uses are a session's, joined by a pairing
//! ([`PairingStore::take_for_session`]), so that a question that has no business beside a
//! session, the saved hosts' presence, is not begun while one holds the store
//! ([`PairingStore::take_unless_session`]). A session's use is counted, and a presence's
//! refused, under the one lock that begins every use, so no presence is given a use once a
//! session's is counted. A session is never refused for a presence: one that begins after
//! a presence took its use is given its own, the presence asks no further host from then on
//! (`lan_presence`), and the questions it has out run to their end beside the session. One
//! presence runs at a time ([`PairingStore::presence_turn`]).

use crate::clock;
use crate::pairing::{self, Opening, StoreRole};
use rdx_session::lan::{ExperimentalLanHelper, StoreError};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;
use tokio::time::{timeout_at, Instant};

/// The holders of this process, by the root they were asked for. A holder that nobody has
/// any more, and that holds nothing, is forgotten.
static STORES: Mutex<Vec<(PathBuf, Weak<PairingStore>)>> = Mutex::new(Vec::new());

/// The holder of the store under `root`, the same one for every caller in this process.
///
/// The root is compared as it is written: every user of one store names it the same way,
/// as the shell's `pairing_store_root` does. Two spellings of one folder would be two
/// holders, of which the second fails to open.
pub fn pairing_store(root: impl Into<PathBuf>) -> Arc<PairingStore> {
    let root = root.into();
    let mut stores = STORES.lock().unwrap_or_else(PoisonError::into_inner);
    stores.retain(|(_, store)| store.strong_count() > 0);
    let known = stores.iter().find(|(known, _)| *known == root);
    if let Some(store) = known.and_then(|(_, store)| store.upgrade()) {
        return store;
    }
    let store = Arc::new(PairingStore {
        root: root.clone(),
        state: Mutex::default(),
        changed: Condvar::new(),
        opening: tokio::sync::Mutex::new(()),
    });
    stores.push((root, Arc::downgrade(&store)));
    store
}

/// One pairing store's outbound role, shared by its users in this process.
pub struct PairingStore {
    root: PathBuf,
    state: Mutex<State>,
    /// Wakes the keeper: a use ended, or the role was let go of.
    changed: Condvar,
    /// One opening at a time: a second would wait for the first's hold and fail.
    opening: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct State {
    role: StoreRole,
    /// The keeper's thread runs: it lets go of the role when its time has come.
    is_kept: bool,
    /// How many of the role's uses are sessions' ([`PairingStore::take_for_session`]).
    sessions: usize,
    /// A pass of the saved hosts' presence runs ([`PairingStore::presence_turn`]).
    is_presence_running: bool,
}

/// What a use is taken for, decided under the lock that begins it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    /// A check, a pairing, an answer to `rdx join` or a session `rdx join` admits.
    Any,
    /// A session joined by a pairing, counted in `sessions` until its use ends.
    Session,
    /// A question that is not begun beside a session: refused while one is counted.
    UnlessSession,
}

/// The one pass of the saved hosts' presence that runs for a store, until this is dropped.
pub(crate) struct PresenceTurn {
    store: Arc<PairingStore>,
}

impl Drop for PresenceTurn {
    fn drop(&mut self) {
        self.store.state().is_presence_running = false;
    }
}

/// A use of the store's outbound role, which ends as this is dropped.
pub struct StoreUse {
    store: Arc<PairingStore>,
    helper: Arc<ExperimentalLanHelper>,
    /// A session's use, counted in the holder's `sessions` until it ends.
    is_session: bool,
}

impl StoreUse {
    /// The store's helper, for as long as this use lives.
    pub fn helper(&self) -> &Arc<ExperimentalLanHelper> {
        &self.helper
    }
}

impl Drop for StoreUse {
    fn drop(&mut self) {
        let mut state = self.store.state();
        if self.is_session {
            state.sessions = state.sessions.saturating_sub(1);
        }
        state.role.end(clock::now());
        drop(state);
        self.store.changed.notify_all();
    }
}

impl PairingStore {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A use of the role where it is held, and none where the store must be opened first.
    /// Only the directory's worker asks for one this way, and it runs on macOS, Windows and
    /// Linux.
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux", test))]
    pub(crate) fn begin(self: &Arc<Self>) -> Option<StoreUse> {
        self.use_of(&mut self.state(), Purpose::Any)
    }

    /// A use for `purpose` where the role is held, under the caller's lock: a session's is
    /// counted with it, and a question's that is not begun beside a session has been
    /// refused already where one is counted ([`Self::begin_for`]).
    fn use_of(self: &Arc<Self>, state: &mut State, purpose: Purpose) -> Option<StoreUse> {
        let helper = state.role.begin()?;
        let is_session = purpose == Purpose::Session;
        if is_session {
            state.sessions += 1;
        }
        Some(StoreUse {
            store: self.clone(),
            helper,
            is_session,
        })
    }

    /// [`Self::use_of`] under a lock of its own, refusing a question that is not begun beside
    /// a session as busy while one is counted.
    fn begin_for(self: &Arc<Self>, purpose: Purpose) -> Result<Option<StoreUse>, StoreError> {
        let mut state = self.state();
        if purpose == Purpose::UnlessSession && state.sessions > 0 {
            return Err(StoreError::Busy);
        }
        Ok(self.use_of(&mut state, purpose))
    }

    /// A use of the role, opening the store where nobody in this process holds it. A store
    /// that another process holds does not open within `within`, and the caller then has
    /// no store: nothing is kept of the attempt.
    pub async fn take(self: &Arc<Self>, within: Duration) -> Result<StoreUse, StoreError> {
        self.take_for(within, Purpose::Any, Opening::Waits).await
    }

    /// [`Self::take`] that does not wait for another process: where one holds the role, this
    /// fails at once as busy and leaves the role to it. A user that borrows the role so (a
    /// directory beside a viewer of another process) lets go of it as its use ends
    /// ([`Self::let_go_if_idle`]): the five seconds are for a viewer's own users.
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux", test))]
    pub(crate) async fn take_unless_held(
        self: &Arc<Self>,
        within: Duration,
    ) -> Result<StoreUse, StoreError> {
        self.take_for(within, Purpose::Any, Opening::UnlessHeld)
            .await
    }

    /// [`Self::take`] for a session joined by a pairing, which holds its use for as long as
    /// it lives: while it does, [`Self::has_session`] is true. The use is counted under the
    /// lock that begins it, so no [`Self::take_unless_session`] is given beside it once it
    /// is.
    pub(crate) async fn take_for_session(
        self: &Arc<Self>,
        within: Duration,
    ) -> Result<StoreUse, StoreError> {
        self.take_for(within, Purpose::Session, Opening::Waits)
            .await
    }

    /// [`Self::take`] for a question that has no business beside a session joined by a
    /// pairing: busy where a session's use is counted when this one would begin, whether
    /// the role was held or this caller waited for an opening (a session's join that is
    /// opening the store is waited for, `within` at most, and then refused). A session that
    /// begins after this use is not refused for it.
    pub(crate) async fn take_unless_session(
        self: &Arc<Self>,
        within: Duration,
    ) -> Result<StoreUse, StoreError> {
        self.take_for(within, Purpose::UnlessSession, Opening::Waits)
            .await
    }

    async fn take_for(
        self: &Arc<Self>,
        within: Duration,
        purpose: Purpose,
        opening: Opening,
    ) -> Result<StoreUse, StoreError> {
        if let Some(held) = self.begin_for(purpose)? {
            return Ok(held);
        }
        let until = Instant::now() + within;
        let Ok(_opening) = timeout_at(until, self.opening.lock()).await else {
            return Err(StoreError::Timeout);
        };
        // Whoever opened meanwhile opened it for this user too.
        if let Some(held) = self.begin_for(purpose)? {
            return Ok(held);
        }
        let within = until.saturating_duration_since(Instant::now());
        let helper = pairing::open(self.root.clone(), within, opening).await?;
        self.opened(helper, purpose)
    }

    /// Whether a session joined by a pairing holds a use of the store in this process now.
    pub(crate) fn has_session(&self) -> bool {
        self.state().sessions > 0
    }

    /// The turn of the one pass of the saved hosts' presence for this store, and none while
    /// another pass has it: the flag is tested and set under one lock.
    pub(crate) fn presence_turn(self: &Arc<Self>) -> Option<PresenceTurn> {
        let mut state = self.state();
        if state.is_presence_running {
            return None;
        }
        state.is_presence_running = true;
        drop(state);
        Some(PresenceTurn {
            store: self.clone(),
        })
    }

    /// Holds the store that was just opened, and gives its first use for `purpose`.
    fn opened(
        self: &Arc<Self>,
        helper: ExperimentalLanHelper,
        purpose: Purpose,
    ) -> Result<StoreUse, StoreError> {
        let mut state = self.state();
        if !state.is_kept {
            let keeper = self.clone();
            let keeping = std::thread::Builder::new()
                .name("rdx-viewer-store".into())
                .spawn(move || keeper.keep());
            // Nobody would let go of the role: it is not held at all.
            if keeping.is_err() {
                drop(state);
                return Err(StoreError::Io);
            }
            state.is_kept = true;
        }
        state.role.opened(helper, clock::now());
        // No use began while the role was not held, so no session's is counted here; were
        // one, the role stays held for it and this use is refused.
        if purpose == Purpose::UnlessSession && state.sessions > 0 {
            return Err(StoreError::Busy);
        }
        let held = self.use_of(&mut state, purpose);
        drop(state);
        held.ok_or(StoreError::Io)
    }

    /// Whether the role is held by this process now.
    pub fn is_held(&self) -> bool {
        self.state().role.is_held()
    }

    /// Lets go of the role at once where nothing uses it, as a user does that closes for
    /// good. Under a use the role stays, and is let go of five seconds after that use.
    pub fn let_go_if_idle(&self) {
        let let_go = self.state().role.close_if_idle();
        self.changed.notify_all();
        drop(let_go);
    }

    /// The keeper's thread: it sleeps until the role's time has come and lets go of it,
    /// and ends once the role is not held.
    fn keep(&self) {
        let mut state = self.state();
        while state.role.is_held() {
            let now = clock::now();
            if let Some(let_go) = state.role.settle(now) {
                state.is_kept = false;
                drop(state);
                drop(let_go);
                return;
            }
            state = match state.role.lets_go_at() {
                Some(at) => {
                    let (state, _) = self
                        .changed
                        .wait_timeout(state, at.saturating_sub(now))
                        .unwrap_or_else(PoisonError::into_inner);
                    state
                }
                None => self
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
            };
        }
        state.is_kept = false;
    }
}
