#[cfg(any(
    test,
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
use super::super::activation::model::Key;
#[cfg(feature = "host")]
use super::super::{activation::InboundCommand, store::WeakBudget};
use super::super::{
    activation::{model::Receipt, OutboundCommand},
    store::WeakOutbound,
    StoreError,
};
use crate::{access::AccessEnd, Error};
#[cfg(any(
    test,
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
use std::sync::Weak;
use std::sync::{Arc, Mutex};
use tokio::{
    sync::watch,
    task::JoinHandle,
    time::{Duration, Instant},
};

const LIFETIME: Duration = Duration::from_secs(2);
const RENEWAL: Duration = Duration::from_secs(1);
#[cfg(any(
    test,
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
const CAPACITY: usize = 16;

/// Why an approval no longer holds. A host reports the two differently: the first is what
/// its owner or the host itself asked for, and the second is a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ended {
    /// It was taken back: the pairing was forgotten or replaced, or whoever held the
    /// approval gave it up.
    Withdrawn,
    /// The store that holds it was closed. The pairing is kept. Only the registry of a
    /// store's approvals ends one so, and a platform that keeps no store has none.
    #[cfg(any(
        test,
        target_os = "macos",
        target_os = "ios",
        target_os = "linux",
        target_os = "windows"
    ))]
    Closed,
    /// The host took it back because it stopped hosting on the local network. The pairing
    /// is kept.
    HostingOff,
    /// It was not kept up: nothing renewed it in time, a renewal failed, or the store could
    /// not be read.
    Lapsed,
}
struct State {
    expires: Instant,
    /// Why the approval no longer holds. The first reason stays.
    ended: Option<Ended>,
}
pub(in crate::lan) struct Grant {
    state: Mutex<State>,
    changed: watch::Sender<bool>,
}
impl Grant {
    fn new(expires: Instant) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                expires,
                ended: None,
            }),
            changed: watch::channel(false).0,
        })
    }
    fn check(&self) -> Result<Instant, StoreError> {
        let mut state = self.state.lock().map_err(|_| StoreError::Rejected)?;
        if Instant::now() >= state.expires {
            state.ended.get_or_insert(Ended::Lapsed);
            self.changed.send_replace(true);
        }
        if state.ended.is_some() {
            Err(StoreError::Rejected)
        } else {
            Ok(state.expires)
        }
    }
    fn end(&self, why: Ended) {
        if let Ok(mut state) = self.state.lock() {
            state.ended.get_or_insert(why);
        }
        self.changed.send_replace(true);
    }
    /// Why the approval no longer holds, as of now. None while it holds.
    fn ended(&self) -> Option<Ended> {
        let _ = self.check();
        // A state that cannot be read holds nothing, and nobody took the approval back.
        let state = self.state.lock().ok();
        state.map_or(Some(Ended::Lapsed), |state| state.ended)
    }
    #[cfg(any(
        test,
        target_os = "macos",
        target_os = "ios",
        target_os = "linux",
        target_os = "windows"
    ))]
    fn renew(&self, expires: Instant) -> Result<(), StoreError> {
        let mut state = self.state.lock().map_err(|_| StoreError::Rejected)?;
        if state.ended.is_some() || Instant::now() >= state.expires || Instant::now() >= expires {
            state.ended.get_or_insert(Ended::Lapsed);
            self.changed.send_replace(true);
            return Err(StoreError::Rejected);
        }
        state.expires = expires;
        Ok(())
    }
    async fn cancelled(&self) {
        let mut changes = self.changed.subscribe();
        loop {
            let Ok(expires) = self.check() else {
                return;
            };
            tokio::select! {
                biased;
                _ = changes.changed() => {},
                _ = tokio::time::sleep_until(expires) => {},
            }
        }
    }
}

#[derive(Default)]
#[cfg(any(
    test,
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
pub(in crate::lan) struct Registry(Vec<(Receipt, Weak<Grant>)>);
#[cfg(any(
    test,
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
impl Registry {
    pub fn authorize(
        &mut self,
        receipt: &Receipt,
        grant: &Arc<Grant>,
        expires: std::time::Instant,
    ) -> Result<(), StoreError> {
        self.0
            .retain(|(_, weak)| weak.upgrade().is_some_and(|g| g.check().is_ok()));
        if !self
            .0
            .iter()
            .any(|(r, g)| r == receipt && g.ptr_eq(&Arc::downgrade(grant)))
        {
            if self.0.len() >= CAPACITY {
                return Err(StoreError::Busy);
            }
            grant.check()?;
            self.0.push((receipt.clone(), Arc::downgrade(grant)));
        }
        grant.renew(Instant::from_std(expires))
    }
    pub fn revoke(&mut self, key: &Key, inbound: bool) {
        self.0.retain(|(receipt, weak)| {
            let Some(grant) = weak.upgrade() else {
                return false;
            };
            if (if inbound {
                &receipt.tuple.helper_key
            } else {
                &receipt.tuple.host_key
            }) == key
            {
                grant.end(Ended::Withdrawn);
                false
            } else {
                grant.check().is_ok()
            }
        });
    }
    /// Ends every approval of a store that could not be read: nothing says any more that
    /// one of them holds.
    pub fn cancel_all(&mut self) {
        self.end_all(Ended::Lapsed);
    }
    fn end_all(&mut self, why: Ended) {
        for (_, weak) in self.0.drain(..) {
            if let Some(grant) = weak.upgrade() {
                grant.end(why);
            }
        }
    }
}
#[cfg(any(
    test,
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "windows"
))]
impl Drop for Registry {
    /// Whoever keeps the store closed it, which takes back every approval it gave and
    /// removes no pairing. A store whose thread failed closed nothing: its approvals are no
    /// longer kept up.
    fn drop(&mut self) {
        self.end_all(if std::thread::panicking() {
            Ended::Lapsed
        } else {
            Ended::Closed
        });
    }
}

#[derive(Clone)]
pub(in crate::lan) enum Owner {
    #[cfg(feature = "host")]
    Host(WeakBudget),
    Helper(WeakOutbound),
    #[cfg(test)]
    DelayedReplyFixture(Arc<std::sync::atomic::AtomicUsize>),
}
impl Owner {
    async fn authorize(
        &self,
        receipt: Receipt,
        grant: Arc<Grant>,
        rpc_until: Instant,
        expires: Instant,
    ) -> Result<(), StoreError> {
        match self {
            #[cfg(test)]
            Self::DelayedReplyFixture(calls) => {
                if Instant::now() >= rpc_until {
                    return Err(StoreError::Timeout);
                }
                grant.renew(expires)?;
                if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
            #[cfg(feature = "host")]
            Self::Host(owner) => {
                owner
                    .request(
                        InboundCommand::Authorize(receipt, grant, expires.into_std()),
                        rpc_until,
                    )
                    .await?;
            }
            Self::Helper(owner) => {
                owner
                    .request(
                        OutboundCommand::Authorize(receipt, grant, expires.into_std()),
                        rpc_until,
                    )
                    .await?;
            }
        }
        Ok(())
    }
}
/// Where the renewal of an approval stopped, which a host says when the approval lapsed.
/// `late` is how long after its time a renewal was given its turn: a thread that was held up
/// gives it late. `waited` is how long the store took over it.
enum Stop {
    /// The approval ended before a renewal was asked for.
    Unasked { late: Duration },
    /// The approval ended while the store had not answered its renewal.
    Unanswered { late: Duration, waited: Duration },
    /// The store refused the renewal, or answered it once the approval had ended.
    Refused {
        error: Option<StoreError>,
        late: Duration,
        waited: Duration,
    },
}
impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ms = Duration::as_millis;
        match self {
            Self::Unasked { late } => write!(
                f,
                "LAN approval lapsed before its renewal was asked for; the renewal had its \
                 turn {} ms after it was due",
                ms(late)
            ),
            Self::Unanswered { late, waited } => write!(
                f,
                "LAN approval lapsed while the store had not answered its renewal; asked {} ms \
                 after it was due, unanswered after {} ms",
                ms(late),
                ms(waited)
            ),
            Self::Refused {
                error,
                late,
                waited,
            } => write!(
                f,
                "LAN approval lapsed: the store answered its renewal with {}; asked {} ms \
                 after it was due, answered after {} ms",
                error.map_or("an approval that had ended".into(), |e| format!("{e:?}")),
                ms(late),
                ms(waited)
            ),
        }
    }
}
/// Renews the approval `renewed` from `next` on, every [`RENEWAL`], until it ends or a
/// renewal fails. A renewal that the store has not answered when the approval ends ends it;
/// one answered later does not bring it back.
async fn renew(owner: &Owner, receipt: &Receipt, renewed: &Arc<Grant>, mut next: Instant) -> Stop {
    loop {
        tokio::select! {
            biased;
            _ = renewed.cancelled() => {
                return Stop::Unasked { late: Instant::now().saturating_duration_since(next) };
            }
            _ = tokio::time::sleep_until(next) => {},
        }
        let asked = Instant::now();
        let late = asked.saturating_duration_since(next);
        let Ok(previous_expiry) = renewed.check() else {
            return Stop::Unasked { late };
        };
        let unanswered = || Stop::Unanswered {
            late,
            waited: asked.elapsed(),
        };
        let result = tokio::select! {
            biased;
            _ = renewed.cancelled() => return unanswered(),
            _ = tokio::time::sleep_until(previous_expiry) => return unanswered(),
            result = owner.authorize(receipt.clone(), renewed.clone(), previous_expiry, asked + LIFETIME) => result,
        };
        let waited = asked.elapsed();
        if result.is_err() || renewed.check().is_err() {
            let error = result.err();
            return Stop::Refused {
                error,
                late,
                waited,
            };
        }
        next = asked + RENEWAL;
    }
}
struct Supervisor(JoinHandle<()>);
impl Drop for Supervisor {
    fn drop(&mut self) {
        self.0.abort();
    }
}
#[derive(Clone)]
pub(crate) struct Lease {
    grant: Arc<Grant>,
    _supervisor: Arc<Supervisor>,
}
impl Lease {
    pub(in crate::lan) async fn authorize(
        owner: Owner,
        receipt: Receipt,
        until: Instant,
    ) -> Result<Self, StoreError> {
        let started = Instant::now();
        let expires = started + LIFETIME;
        let grant = Grant::new(expires);
        owner
            .authorize(receipt.clone(), grant.clone(), until.min(expires), expires)
            .await?;
        grant.check()?;
        let renewed = grant.clone();
        let task = tokio::spawn(async move {
            let stop = renew(&owner, &receipt, &renewed, started + RENEWAL).await;
            // Nothing renews the approval from here on. One that was taken back keeps that
            // reason.
            renewed.end(Ended::Lapsed);
            if renewed.ended() == Some(Ended::Lapsed) {
                crate::lan::slow::note_lapse(stop.to_string());
            }
        });
        Ok(Self {
            grant,
            _supervisor: Arc::new(Supervisor(task)),
        })
    }
    /// Gives the approval up, as whoever holds the lease does when it has no more use for it.
    pub(crate) fn cancel(&self) {
        self.grant.end(Ended::Withdrawn);
    }
    /// Why a session that rests on this lease was ended for it. None while the lease holds.
    pub(crate) fn access_end(&self) -> Option<AccessEnd> {
        self.grant.ended().map(|ended| match ended {
            Ended::Withdrawn => AccessEnd::LeaseWithdrawn,
            #[cfg(any(
                test,
                target_os = "macos",
                target_os = "ios",
                target_os = "linux",
                target_os = "windows"
            ))]
            Ended::Closed => AccessEnd::LanStoreClosed,
            Ended::HostingOff => AccessEnd::LanHostingOff,
            Ended::Lapsed => AccessEnd::LeaseLapsed,
        })
    }
    pub(crate) fn check(&self) -> Result<(), Error> {
        self.grant
            .check()
            .map(|_| ())
            .map_err(|_| Error::Unauthorized)
    }
    pub(crate) async fn cancelled(&self) {
        self.grant.cancelled().await;
    }
}

/// A host's own hold on the approval that one of its LAN sessions rests on. The code that
/// let the session in keeps it, because the session itself is by then in the hands of the
/// code that shares the desktop. It is how a host that stops LAN hosting while it runs ends
/// the session that joined over LAN, and that one alone.
pub struct SessionApproval(Lease);
impl SessionApproval {
    pub(crate) fn of(lease: Lease) -> Self {
        Self(lease)
    }
    /// Takes the approval back because the host stops hosting on the local network. That
    /// ends the session as forgetting its pairing does: a receive that waits is ended and
    /// every later send or receive fails as unauthorized. The session says why with a word of
    /// its own, [`AccessEnd::LanHostingOff`], because the pairing is kept. Taking back the
    /// approval of a session that has ended changes nothing.
    pub fn withdraw(&self) {
        self.0.grant.end(Ended::HostingOff);
    }
}

#[cfg(test)]
impl Lease {
    pub(crate) fn fixture(lifetime: Duration) -> (Self, impl Fn()) {
        let grant = Grant::new(Instant::now() + lifetime);
        let cancellation = grant.clone();
        let supervisor = Supervisor(tokio::spawn(std::future::pending()));
        (
            Self {
                grant,
                _supervisor: Arc::new(supervisor),
            },
            move || cancellation.end(Ended::Withdrawn),
        )
    }
}
#[cfg(test)]
impl Lease {
    /// A lease that a store's registry holds, and what closes that store.
    pub(crate) fn fixture_of_a_store(lifetime: Duration) -> (Self, impl FnOnce()) {
        let (lease, _) = Self::fixture(lifetime);
        let mut registry = Registry::default();
        let until = (Instant::now() + lifetime).into_std();
        registry
            .authorize(&tests::receipt(), &lease.grant, until)
            .unwrap();
        (lease, move || drop(registry))
    }
}
#[cfg(test)]
impl Grant {
    pub(in crate::lan) fn fixture() -> Arc<Self> {
        Self::new(Instant::now() + LIFETIME)
    }
    pub(in crate::lan) fn current(&self) -> bool {
        self.check().is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    pub(super) fn receipt() -> Receipt {
        use crate::lan::{
            activation::model::{Key, Tuple},
            DeviceIdentity,
        };
        Receipt {
            tuple: Tuple {
                version: 2,
                suite: 1,
                scope: 2,
                host_key: Key::new(DeviceIdentity::generate_ephemeral().unwrap().public_key()),
                helper_key: Key::new(DeviceIdentity::generate_ephemeral().unwrap().public_key()),
                instance: [1; 16],
                pairing: [2; 16],
                transaction: [3; 16],
                context: [4; 32],
                remaining_ms: 120000,
                host_generation: 0,
                helper_generation: 0,
            },
            id: [5; 16],
        }
    }
    #[tokio::test(start_paused = true)]
    async fn expired_grant_cannot_be_renewed_or_registered_again() {
        let grant = Grant::fixture();
        let mut registry = Registry::default();
        let receipt = receipt();
        registry
            .authorize(&receipt, &grant, (Instant::now() + LIFETIME).into_std())
            .unwrap();
        tokio::time::advance(LIFETIME).await;
        assert!(!grant.current());
        assert_eq!(
            registry.authorize(&receipt, &grant, (Instant::now() + LIFETIME).into_std()),
            Err(StoreError::Rejected)
        );
        assert!(!grant.current());
    }
    #[tokio::test(start_paused = true)]
    async fn renewal_wait_cannot_outlive_previous_grant_or_revive_after_late_response() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let started = Instant::now();
        let lease = Lease::authorize(
            Owner::DelayedReplyFixture(calls.clone()),
            receipt(),
            started + Duration::from_secs(10),
        )
        .await
        .unwrap();
        lease.cancelled().await;
        assert_eq!(Instant::now() - started, LIFETIME);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(lease.check(), Err(Error::Unauthorized));
        assert_eq!(lease.access_end(), Some(AccessEnd::LeaseLapsed));
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_eq!(lease.check(), Err(Error::Unauthorized));
        assert_eq!(
            lease.grant.renew(Instant::now() + LIFETIME),
            Err(StoreError::Rejected)
        );
        // The host's own output says that the store did not answer in time, which a renewal
        // asked for late, by a thread that was held up, would not say.
        let said = crate::lan::slow::take_on_lapse();
        let unanswered = "LAN approval lapsed while the store had not answered its renewal; \
                          asked 0 ms after it was due, unanswered after 1000 ms";
        assert!(said.iter().any(|line| line == unanswered), "{said:?}");
    }
    #[tokio::test(start_paused = true)]
    async fn short_handshake_deadline_does_not_shorten_initial_grant_before_first_renewal() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let started = Instant::now();
        // A slow handshake leaving less than RENEWAL until its RPC deadline must still receive a
        // full LIFETIME grant so the session does not lapse before the first renewal wakes.
        let lease = Lease::authorize(
            Owner::DelayedReplyFixture(calls.clone()),
            receipt(),
            started + Duration::from_millis(200),
        )
        .await
        .unwrap();
        tokio::time::advance(Duration::from_millis(500)).await;
        assert_eq!(lease.check(), Ok(()));
        assert_eq!(lease.access_end(), None);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_millis(500)).await;
        tokio::task::yield_now().await;
        assert_eq!(lease.check(), Ok(()));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        lease.cancel();
    }
    /// A host reports an approval that was taken back as a close and one that was not kept
    /// up as a failure, so every way an approval ends has to say which of the two it was.
    #[tokio::test(start_paused = true)]
    async fn an_approval_that_ends_says_whether_it_was_taken_back_or_not_kept_up() {
        let receipt = receipt();
        let registered = |registry: &mut Registry| {
            let grant = Grant::fixture();
            let until = (Instant::now() + LIFETIME).into_std();
            registry.authorize(&receipt, &grant, until).unwrap();
            grant
        };
        let mut registry = Registry::default();
        let forgotten = registered(&mut registry);
        assert_eq!(forgotten.ended(), None);
        registry.revoke(&receipt.tuple.helper_key, true);
        assert_eq!(forgotten.ended(), Some(Ended::Withdrawn));
        let unread = registered(&mut registry);
        registry.cancel_all();
        assert_eq!(unread.ended(), Some(Ended::Lapsed));
        let closed = registered(&mut registry);
        drop(registry);
        assert_eq!(closed.ended(), Some(Ended::Closed));
        let mut failed = Registry::default();
        let orphaned = registered(&mut failed);
        let store = std::thread::spawn(move || {
            let _owned = failed;
            panic!("the store's thread failed");
        });
        assert!(store.join().is_err());
        assert_eq!(orphaned.ended(), Some(Ended::Lapsed));
        let expired = Grant::fixture();
        tokio::time::advance(LIFETIME).await;
        assert_eq!(expired.ended(), Some(Ended::Lapsed));
        // The first reason stays: the clock runs out for an approval that was taken back too.
        assert_eq!(forgotten.ended(), Some(Ended::Withdrawn));
    }
    #[tokio::test]
    async fn registry_bounds_live_receipts_and_prunes_closed_registrations() {
        let mut registry = Registry::default();
        let receipt = receipt();
        let mut grants = Vec::new();
        for _ in 0..CAPACITY {
            let grant = Grant::fixture();
            registry
                .authorize(&receipt, &grant, (Instant::now() + LIFETIME).into_std())
                .unwrap();
            grants.push(grant);
        }
        assert_eq!(
            registry.authorize(
                &receipt,
                &Grant::fixture(),
                (Instant::now() + LIFETIME).into_std()
            ),
            Err(StoreError::Busy)
        );
        grants.pop();
        let replacement = Grant::fixture();
        registry
            .authorize(
                &receipt,
                &replacement,
                (Instant::now() + LIFETIME).into_std(),
            )
            .unwrap();
        registry.revoke(&receipt.tuple.helper_key, true);
        assert!(!replacement.current());
        assert!(grants.iter().all(|g| !g.current()));
    }
    #[tokio::test]
    async fn dropping_registry_cancels_every_registered_grant() {
        let grant = Grant::fixture();
        let mut registry = Registry::default();
        registry
            .authorize(&receipt(), &grant, (Instant::now() + LIFETIME).into_std())
            .unwrap();
        drop(registry);
        assert!(!grant.current());
    }
}
