//! The map lock is held only around `judge`, `mint`, `watch` and `turn_off`, never across
//! a socket read or write, and nothing is dropped or awaited under it but the map's own
//! entries.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, SystemTime},
};

use rdx_guest::{
    judge, Control, Deadline, GuestLink, GuestRefusal, Judgment, LinkId, LiveLink, Now, Psk,
};
use tokio::sync::watch;

use crate::{plan::Plan, Clock};

pub const MAX_LINKS: usize = 16;

/// How often a wait reads the clock for the link's deadline. Turn-off wakes it at once. The direct
/// route's waits read the link's clock at the same tick.
pub(crate) const TICK: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MintError {
    Ended,
    Empty,
    TooLong,
    Full,
    /// The id is already held. Ids are random, so only a failed random source repeats one.
    Held,
}

/// Why a link stops opening anything. None is a fault, but only the first two are what its
/// owner asked for or was told of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    LinkOff,
    LinkExpired,
    /// The service stopped, and every link with it.
    HostStopped,
    /// Its owner revoked it where billing lists it.
    #[cfg(feature = "billing")]
    Revoked,
    /// Billing would not register it, so it was never shown.
    #[cfg(feature = "billing")]
    Unbilled(crate::BillingRefusal),
}

struct Held {
    link: LiveLink,
    deadline: Deadline,
    /// Why the link was turned off, once it is.
    off: watch::Sender<Option<EndReason>>,
    /// A Web Connect session held as a link (`hold_web`), which is no guest link.
    is_web: bool,
}

pub(crate) struct GuestLinks {
    inner: Mutex<HashMap<LinkId, Held>>,
}

/// What a dial and a session of one link watch: its deadline on the host's clock and its
/// off flag. A flag whose map entry is gone reads as off.
#[derive(Clone)]
pub(crate) struct LinkWatch {
    deadline: Deadline,
    off: watch::Receiver<Option<EndReason>>,
    clock: Clock,
}

impl LinkWatch {
    pub(crate) fn reason(&self) -> Option<EndReason> {
        if let Some(reason) = *self.off.borrow() {
            return Some(reason);
        }
        if self.off.has_changed().is_err() {
            return Some(EndReason::LinkOff);
        }
        if self.deadline.passed((self.clock)()) {
            return Some(EndReason::LinkExpired);
        }
        None
    }

    /// The time on the clock the link is judged by.
    pub(crate) fn now(&self) -> Now {
        (self.clock)()
    }

    /// Resolves once the link is turned off or its deadline passes.
    pub(crate) async fn ended(&mut self) -> EndReason {
        loop {
            if let Some(reason) = self.reason() {
                return reason;
            }
            tokio::select! {
                _ = self.off.changed() => {}
                () = tokio::time::sleep(TICK) => {}
            }
        }
    }
}

impl GuestLinks {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    /// The link lasts `for_secs` or until the plan ends, whichever is first, on both clocks.
    /// Returns its end on the wall clock.
    pub(crate) fn mint(
        &self,
        plan: &Plan,
        link: &GuestLink,
        now: Now,
        for_secs: u64,
        control: Control,
    ) -> Result<SystemTime, MintError> {
        if for_secs == 0 {
            return Err(MintError::Empty);
        }
        let left = plan
            .end()
            .duration_since(now.wall)
            .map_err(|_| MintError::Ended)?;
        if left.is_zero() {
            return Err(MintError::Ended);
        }
        let life = Duration::from_secs(for_secs).min(left);
        let wall = now.wall.checked_add(life).ok_or(MintError::TooLong)?;
        let deadline = Deadline::new(now.mono.checked_add(life).ok_or(MintError::TooLong)?, wall);
        let live = LiveLink::new(Psk::of(link), control, deadline);
        let mut guard = self.inner.lock().expect("link map");
        // A dial that already waits on a held id watches the deadline it was given, so a
        // second mint could not reach it.
        if guard.contains_key(&link.id()) {
            return Err(MintError::Held);
        }
        if guard.len() >= MAX_LINKS {
            return Err(MintError::Full);
        }
        let (off, _) = watch::channel(None);
        guard.insert(
            link.id(),
            Held {
                link: live,
                deadline,
                off,
                is_web: false,
            },
        );
        Ok(wall)
    }

    /// Holds a web session (`crate::web_host`) as a link of its own for `life`, so that its
    /// session ends at the grant's allowance, or as soon as it is turned off, as a link's does.
    /// Nobody dials its id: its key is random and never shown.
    pub(crate) fn hold_web(&self, id: LinkId, now: Now, life: Duration) -> Result<(), MintError> {
        let link = GuestLink::mint().map_err(|_| MintError::Held)?;
        let wall = now.wall.checked_add(life).ok_or(MintError::TooLong)?;
        let deadline = Deadline::new(now.mono.checked_add(life).ok_or(MintError::TooLong)?, wall);
        let live = LiveLink::new(Psk::of(&link), Control::Input, deadline);
        let mut guard = self.inner.lock().expect("link map");
        if guard.contains_key(&id) {
            return Err(MintError::Held);
        }
        if guard.len() >= MAX_LINKS {
            return Err(MintError::Full);
        }
        let (off, _) = watch::channel(None);
        guard.insert(
            id,
            Held {
                link: live,
                deadline,
                off,
                is_web: true,
            },
        );
        Ok(())
    }

    /// A dial or session that watches the link ends as `link_off`. Returns whether the link
    /// was held.
    pub(crate) fn turn_off(&self, id: LinkId) -> bool {
        self.turn_off_for(id, EndReason::LinkOff)
    }

    /// Turns the link off for `reason`, which its dial or session ends with.
    pub(crate) fn turn_off_for(&self, id: LinkId, reason: EndReason) -> bool {
        let held = self.inner.lock().expect("link map").remove(&id);
        match held {
            Some(held) => {
                held.off.send_replace(Some(reason));
                true
            }
            None => false,
        }
    }

    /// The service stops: every dial and session ends as `HostStopped`.
    pub(crate) fn turn_off_all(&self) {
        let held: Vec<Held> = self
            .inner
            .lock()
            .expect("link map")
            .drain()
            .map(|(_, held)| held)
            .collect();
        for held in held {
            held.off.send_replace(Some(EndReason::HostStopped));
        }
    }

    /// How many guest links are held now, leaving out a Web Connect session.
    pub(crate) fn guest_len(&self) -> usize {
        let guard = self.inner.lock().expect("link map");
        guard.values().filter(|held| !held.is_web).count()
    }

    pub(crate) fn judge(&self, id: LinkId, now: Now) -> Result<Judgment, GuestRefusal> {
        let guard = self.inner.lock().expect("link map");
        judge(guard.get(&id).map(|held| &held.link), now)
    }

    pub(crate) fn watch(&self, id: LinkId, clock: Clock) -> Option<LinkWatch> {
        let guard = self.inner.lock().expect("link map");
        let held = guard.get(&id)?;
        Some(LinkWatch {
            deadline: held.deadline,
            off: held.off.subscribe(),
            clock,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Instant};

    use ed25519_dalek::SigningKey;

    use super::*;
    use crate::sign;

    fn now() -> Now {
        Now {
            mono: Instant::now(),
            wall: SystemTime::now(),
        }
    }

    fn plan_for(secs: u64) -> Plan {
        let key = SigningKey::from_bytes(&[0x11; 32]);
        let bytes = sign(
            SystemTime::now() + Duration::from_secs(secs),
            &[7; 16],
            &key,
        )
        .expect("sign");
        Plan::verify(&bytes, &key.verifying_key()).expect("verify")
    }

    fn clock() -> Clock {
        Arc::new(now)
    }

    #[test]
    fn the_most_seconds_a_person_can_type_last_until_the_plan_ends() {
        let links = GuestLinks::new();
        let link = GuestLink::mint().expect("random source");
        let plan = plan_for(60);
        let ends = links
            .mint(&plan, &link, now(), u64::MAX, Control::ViewOnly)
            .expect("a link as long as the plan");
        assert_eq!(ends, plan.end());
    }

    /// A Web Connect session is held as a link, and counted as no guest link.
    #[test]
    fn a_web_session_is_held_as_a_link_and_is_no_guest_link() {
        let links = GuestLinks::new();
        let web = GuestLink::mint().expect("random source").id();
        links
            .hold_web(web, now(), Duration::from_secs(60))
            .expect("held");
        assert_eq!(links.guest_len(), 0);
        assert!(links.watch(web, clock()).is_some());
        let link = GuestLink::mint().expect("random source");
        links
            .mint(&plan_for(60), &link, now(), 30, Control::ViewOnly)
            .expect("a link");
        assert_eq!(links.guest_len(), 1);
        assert!(links.turn_off(web));
        assert_eq!(links.guest_len(), 1);
    }

    /// A clock `mono` and `wall` seconds after `from`.
    fn after(from: Now, mono: u64, wall: u64) -> Clock {
        Arc::new(move || Now {
            mono: from.mono + Duration::from_secs(mono),
            wall: from.wall + Duration::from_secs(wall),
        })
    }

    /// A dial that already waits watches the deadline and flag it was given, so a second mint
    /// of the same id could not reach it: it is refused, and the first link stays as it was.
    #[test]
    fn a_held_id_is_not_minted_again() {
        let links = GuestLinks::new();
        let link = GuestLink::mint().expect("random source");
        let plan = plan_for(3600);
        let first = now();
        links
            .mint(&plan, &link, first, 60, Control::ViewOnly)
            .unwrap();
        let watching = links.watch(link.id(), clock()).expect("held");
        assert_eq!(
            links.mint(&plan, &link, now(), 120, Control::Input),
            Err(MintError::Held)
        );
        let past_first = links.watch(link.id(), after(first, 61, 61)).expect("held");
        assert_eq!(past_first.reason(), Some(EndReason::LinkExpired));
        assert_eq!(watching.reason(), None);
        assert!(links.turn_off(link.id()));
        assert_eq!(watching.reason(), Some(EndReason::LinkOff));
    }

    /// The plan's end caps the link on the monotonic clock too, not only on the wall clock.
    #[test]
    fn a_shorter_plan_ends_the_link_on_the_monotonic_clock_too() {
        let links = GuestLinks::new();
        let link = GuestLink::mint().expect("random source");
        let start = now();
        links
            .mint(&plan_for(30), &link, start, 3600, Control::ViewOnly)
            .expect("mint");
        let watch = links.watch(link.id(), after(start, 31, 1)).expect("held");
        assert_eq!(watch.reason(), Some(EndReason::LinkExpired));
    }
}
