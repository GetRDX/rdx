//! Whether a device that a host let in over Tailscale may stay.
//!
//! What let a device in can be taken away while its session is open: the capability in the
//! Tailscale admin console, and the device itself can stop being one of the owner's. So a
//! host goes on asking for as long as the session lasts, and the session ends when the
//! answer is no longer yes.
//!
//! A look that gives no answer is not an answer that the device may not stay. The local
//! Tailscale may be restarting. Such a look is made again at its next turn, and only several
//! in a row end the session, with a reason of their own. An answer ends it at once: a
//! capability that is gone, or one that this build can no longer read.
//!
//! The local Tailscale may also say that something changed. That is a reason to look
//! sooner and nothing else: the watch then puts the same question once more, and only an
//! answer to it counts. The looks every ten seconds go on as if nothing had been said.
//!
//! [`Watch`] is the decision and its clock. It is told what each look found and knows
//! nothing of where the answers come from. [`AccessWatch`] does the looking for one
//! connection: it asks the local Tailscale. [`Vouching`] is what the session keeps of the
//! watch, so that a watch which is not run cannot keep a device in by saying nothing.
use crate::{
    access::{self, AccessEnd, Capability, Origin},
    tailscale::{local::Changes, Authority, Unverified, Verified, VerifiedConnection},
};
use std::{
    future::Future,
    net::SocketAddr,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::time::{interval_at, sleep_until, timeout, Instant, MissedTickBehavior};

/// How often a host asks its local Tailscale again about a device it let in, and how long
/// one re-check may take. A capability that is taken away ends the session within about
/// this long, counted from when the local Tailscale has heard of the change.
const RECHECK: Duration = Duration::from_secs(10);

/// How long a look may take that the watch makes because the local Tailscale said that
/// something changed. One that takes longer is given up and says nothing.
const EXTRA_LOOK: Duration = Duration::from_secs(3);

/// How many re-checks in a row may go unanswered. A local Tailscale that restarts or signs
/// in again is silent for a while, which must not end a session. One that stays silent for
/// about half a minute can no longer say that the device may stay.
const UNANSWERED_LIMIT: u32 = 3;

/// Where a watched device connects from. Only another device is ever let in, and a re-check
/// that finds another node at either end of the connection is [`Check::IdentityLost`] before
/// the rule is asked, so a watched peer never becomes the host's own computer.
const WATCHED: Origin = Origin::AnotherDevice;

/// How late a watch may be with its next look before the session stops counting on it. The
/// thread that runs the watch also serves connections, and a Linux host that takes back its
/// LAN announcement, or a Windows host that does so as it stops, can hold that thread for
/// eight seconds. A macOS host, and a Windows host that goes on running, take it back on
/// another thread.
const LATE: Duration = Duration::from_secs(10);

/// For how long one look that lets a device stay vouches for it: until the next answer, or
/// the last of the re-checks that may go without one, and for as late as a watch may be. A
/// watch that is run looks again in the first part of that time, and then lets the device
/// stay again or ends the session. So the time runs out only under a watch that is not run.
const VOUCHED_FOR: Duration = RECHECK
    .saturating_mul(UNANSWERED_LIMIT + 1)
    .saturating_add(LATE);

/// The word of the watch over a device that the device may stay. It holds for a while and
/// no longer. The watch gives it again after every look that lets the device stay, and
/// whoever uses the session reads it by its own clock.
///
/// A watch that ends a session says so itself. One that is not run says nothing: the thread
/// that runs it is held up, or nothing turns its runtime any more. Without this its silence
/// would keep in a device whose access was taken away. With it the word runs out and the
/// session ends by that alone, as a LAN session does whose lease is not renewed.
///
/// The word also keeps why it no longer holds, for the host to report: what the watch said,
/// that the watch stopped, or that the time ran out.
#[derive(Clone)]
pub(crate) struct Vouching(Arc<Mutex<Word>>);

struct Word {
    until: Instant,
    /// Why the word no longer holds. The first reason stays.
    ended: Option<AccessEnd>,
}

impl Word {
    /// Why the word no longer holds, as of now. Time that ran out is the watch's own fault:
    /// one that is run gives its word again, or ends the session, before that.
    fn ended(&mut self) -> Option<AccessEnd> {
        if Instant::now() >= self.until {
            self.ended.get_or_insert(AccessEnd::WatchStalled);
        }
        self.ended
    }
}

impl Vouching {
    /// The word for a device that was let in just now.
    fn admitted() -> Self {
        let until = Instant::now() + VOUCHED_FOR;
        Self(Arc::new(Mutex::new(Word { until, ended: None })))
    }

    /// Gives the word again for a device that a look just let stay. A word that no longer
    /// holds is not given again: whoever uses the session may have ended it on that.
    fn renew(&self) {
        let mut word = self.word();
        if word.ended().is_none() {
            word.until = Instant::now() + VOUCHED_FOR;
        }
    }

    /// Takes the word back, for `why`.
    pub(crate) fn end(&self, why: AccessEnd) {
        let mut word = self.word();
        if word.ended().is_none() {
            word.ended = Some(why);
        }
    }

    /// Until when the word holds, or why it no longer does.
    pub(crate) fn check(&self) -> Result<Instant, AccessEnd> {
        let mut word = self.word();
        match word.ended() {
            Some(why) => Err(why),
            None => Ok(word.until),
        }
    }

    /// Completes once the word no longer holds, and no later than its time runs out. The
    /// watch may give the word again while this waits, so the word is read again when the
    /// time it held for at the last reading is up.
    pub(crate) async fn run_out(&self) {
        while let Ok(until) = self.check() {
            sleep_until(until).await;
        }
    }

    fn word(&self) -> MutexGuard<'_, Word> {
        // Nothing can panic while it holds this lock, so what it guards is whole.
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Why a device that was let in may not stay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Revoked {
    /// The capability lets it in no longer.
    NotGranted,
    /// The local Tailscale no longer shows the device that was let in at the peer's address,
    /// as one of the owner's that may connect.
    IdentityLost,
    /// The local Tailscale gave nothing to judge the device by, [`UNANSWERED_LIMIT`] times in
    /// a row.
    Unverifiable,
}

impl From<Revoked> for AccessEnd {
    fn from(revoked: Revoked) -> Self {
        match revoked {
            Revoked::NotGranted => Self::NotGranted,
            Revoked::IdentityLost => Self::IdentityLost,
            Revoked::Unverifiable => Self::Unverifiable,
        }
    }
}

/// What one re-check found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Check {
    /// The peer is still the device that was let in and one of the owner's, and this is what
    /// it holds now.
    Peer(Capability),
    /// The local Tailscale answered about the peer, and the answer fails an identity check or
    /// names another device than the one that was let in.
    IdentityLost,
    /// There was nothing to judge the peer by: see [`Unverified::Unanswered`]. A re-check
    /// that did not return in time is here too.
    Unanswered,
}

/// The watch over one device that a host let in.
pub(crate) struct Watch {
    /// How many re-checks went unanswered since the last that was answered.
    unanswered: u32,
    /// What the session keeps of this watch.
    vouching: Vouching,
}

impl Watch {
    /// The watch over a device that was let in. `vouching` is given again after every look
    /// that lets the device stay.
    pub(crate) fn admitted(vouching: Vouching) -> Self {
        Self {
            unanswered: 0,
            vouching,
        }
    }

    /// Completes when the device may no longer stay. `check` asks the local Tailscale again,
    /// every [`RECHECK`]. A re-check has until the next is due. One that has not returned by
    /// then is given up and counts as unanswered: a question that never returns says as
    /// little as one that fails, and must not keep the device in for as long as it hangs.
    ///
    /// A tick of `changes` makes one look more, between those. It is the same question, and
    /// what it finds is judged as any look's is, with one difference: an extra look that
    /// finds nothing says nothing. It is not counted among the unanswered and does not
    /// start their count again, so ticks neither end a session that the timed looks would
    /// keep nor keep one that they would end. An extra look gives way to a timed one that
    /// comes due while it is still asking, so no tick makes a timed look late, and
    /// [`Changes`] gives out one tick a second at most.
    pub(crate) async fn revoked<C: Future<Output = Check>>(
        mut self,
        mut check: impl FnMut() -> C,
        mut changes: Changes,
    ) -> Revoked {
        let mut due = interval_at(Instant::now() + RECHECK, RECHECK);
        due.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let extra = async {
                changes.changed().await;
                timeout(EXTRA_LOOK, check()).await.ok()
            };
            let looked = tokio::select! {
                biased;
                _ = due.tick() => Look::Timed,
                answer = extra => Look::Extra(answer),
            };
            let answer = match looked {
                Look::Timed => timeout(RECHECK, check()).await.unwrap_or(Check::Unanswered),
                Look::Extra(Some(answer)) if answer != Check::Unanswered => answer,
                Look::Extra(_) => continue,
            };
            if let Some(revoked) = self.rechecked(answer) {
                return revoked;
            }
        }
    }

    /// Takes what one re-check found. An answered one is judged by admission's own rule, so
    /// a device that holds no capability any more may not stay, whatever else is so: nothing
    /// on the host lets it rest on anything else.
    fn rechecked(&mut self, check: Check) -> Option<Revoked> {
        let capability = match check {
            Check::Peer(capability) => capability,
            Check::IdentityLost => return Some(Revoked::IdentityLost),
            Check::Unanswered => {
                self.unanswered += 1;
                return (self.unanswered >= UNANSWERED_LIMIT).then_some(Revoked::Unverifiable);
            }
        };
        self.unanswered = 0;
        match access::decide(WATCHED, capability) {
            Ok(()) => {
                self.vouching.renew();
                None
            }
            Err(_) => Some(Revoked::NotGranted),
        }
    }
}

/// Which look the watch made.
enum Look {
    /// The one that is due every [`RECHECK`].
    Timed,
    /// One more, on a tick, with what it found unless it was given up.
    Extra(Option<Check>),
}

/// What it takes to put admission's question to the local Tailscale again. Every Tailscale
/// connection carries it from the moment its two ends are verified.
#[derive(Clone)]
pub(crate) struct Recheck {
    authority: Authority,
    /// The two ends of the connection.
    local: SocketAddr,
    peer: SocketAddr,
    /// The nodes that the local Tailscale named at the two ends when the device was let in.
    admitted: VerifiedConnection,
}

impl Recheck {
    pub(crate) fn new(
        authority: Authority,
        local: SocketAddr,
        peer: SocketAddr,
        admitted: VerifiedConnection,
    ) -> Self {
        Self {
            authority,
            local,
            peer,
            admitted,
        }
    }

    /// The local Tailscale this connection was verified by, for questions that decide
    /// nothing: how it reaches the peer.
    pub(crate) fn authority(&self) -> Authority {
        self.authority.clone()
    }

    /// One re-check. It is admission's own question with admission's own checks, so that a
    /// device never stays past an answer that would refuse it at the door. That costs the
    /// three short runs of the Tailscale command that admission costs, each given three
    /// seconds: who this computer is now, which every check on the peer is relative to;
    /// whether its node is still the approved one at this end, which only that answer says;
    /// and who is at the peer's address and what it holds. The first that fails ends the
    /// re-check, so a local Tailscale that is not running costs one.
    async fn ask(&self) -> Check {
        let now = self
            .authority
            .verify_addresses(self.local.ip(), self.peer)
            .await;
        found(now, &self.admitted)
    }
}

/// What a re-check found, from what the local Tailscale says of the two ends now and the
/// nodes it named when the device was let in.
fn found(now: Result<Verified, Unverified>, admitted: &VerifiedConnection) -> Check {
    match now {
        Ok(verified) if verified.connection == *admitted => Check::Peer(verified.peer.capability),
        // Another node than was let in has the peer's address, or this computer became
        // another node. Either way the session is no longer between the two that were verified.
        Ok(_) | Err(Unverified::Peer) => Check::IdentityLost,
        Err(Unverified::Unanswered(_)) => Check::Unanswered,
    }
}

/// The watch a host keeps over one Tailscale connection that it let in.
pub(crate) struct AccessWatch {
    recheck: Recheck,
    vouching: Vouching,
}

impl AccessWatch {
    /// The watch over a peer that was let in just now. Its word that the peer may stay holds
    /// from here on, before the watch is run for the first time.
    pub(crate) fn new(recheck: Recheck) -> Self {
        Self {
            recheck,
            vouching: Vouching::admitted(),
        }
    }

    /// What the session keeps of the watch.
    pub(crate) fn vouching(&self) -> Vouching {
        self.vouching.clone()
    }

    /// Completes when the device may no longer stay. Nothing here waits for the Tailscale
    /// command on the thread that runs it: each run of the command is another process,
    /// started from another thread. A run has its own limit, and the watch does not count
    /// on it: a re-check that is still going after [`RECHECK`] is given up, and its process
    /// is killed and not waited for.
    pub(crate) async fn revoked(self) -> Revoked {
        let check = || self.recheck.ask();
        let changes = self.recheck.authority.changes();
        Watch::admitted(self.vouching).revoked(check, changes).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{access::PeerView, Error, NodeId};
    use {Capability::*, Check::*};

    struct Case {
        name: &'static str,
        /// What the re-checks find, one each ten seconds. After the last, none returns.
        checks: &'static [Check],
        /// Why the device may not stay, and after how many seconds.
        ends: (Revoked, u64),
        /// The word a host logs for a session that the watch ended so.
        word: &'static str,
    }

    const CASES: &[Case] = &[
        Case {
            name: "a peer that is no longer the device that was let in",
            checks: &[Peer(Full), IdentityLost],
            ends: (Revoked::IdentityLost, 20),
            word: "identity_lost",
        },
        Case {
            name: "a capability that was taken away",
            checks: &[Peer(Absent)],
            ends: (Revoked::NotGranted, 10),
            word: "not_granted",
        },
        Case {
            name: "a capability that was taken away after looks that let the device stay",
            checks: &[Peer(Full), Peer(Full), Peer(Absent)],
            ends: (Revoked::NotGranted, 30),
            word: "not_granted",
        },
        Case {
            name: "a capability that this build can no longer read",
            checks: &[Peer(NotUnderstood)],
            ends: (Revoked::NotGranted, 10),
            word: "not_granted",
        },
        Case {
            name: "three re-checks in a row without an answer",
            checks: &[Unanswered, Unanswered, Unanswered],
            ends: (Revoked::Unverifiable, 30),
            word: "unverifiable",
        },
        Case {
            name: "an answer in between starts the count again",
            checks: &[
                Unanswered,
                Unanswered,
                Peer(Full),
                Unanswered,
                Unanswered,
                Unanswered,
            ],
            ends: (Revoked::Unverifiable, 60),
            word: "unverifiable",
        },
        Case {
            name: "a capability that is gone when the local Tailscale answers again",
            checks: &[Unanswered, Unanswered, Peer(Absent)],
            ends: (Revoked::NotGranted, 30),
            word: "not_granted",
        },
        Case {
            name: "three re-checks in a row that never return",
            checks: &[],
            ends: (Revoked::Unverifiable, 40),
            word: "unverifiable",
        },
    ];

    /// The session ends by itself once the watch's word runs out, which is meant for a watch
    /// that is not run. One that is run must always be first: it gives its word again with
    /// every look that lets the device stay, however long the session lasts, and says why
    /// the device may not stay while its last word still holds. So the reason a host logs
    /// is the watch's own, and never that the watch stalled.
    #[tokio::test(start_paused = true)]
    async fn a_device_stays_until_a_look_says_otherwise_or_too_many_say_nothing() {
        for case in CASES {
            let admitted = Instant::now();
            let vouching = Vouching::admitted();
            let mut checks = case.checks.iter().copied();
            let check = || {
                let next = checks.next();
                async move {
                    match next {
                        Some(answer) => answer,
                        None => std::future::pending().await,
                    }
                }
            };
            let watch = Watch::admitted(vouching.clone()).revoked(check, Changes::none());
            let revoked = tokio::time::timeout(Duration::from_secs(600), watch).await;
            let ends = (case.ends.0, Duration::from_secs(case.ends.1));
            let revoked = revoked.map(|why| (why, admitted.elapsed()));
            assert_eq!(revoked, Ok(ends), "{}", case.name);
            assert!(vouching.check().is_ok(), "{}", case.name);
            // As the session takes the watch's word back.
            vouching.end(case.ends.0.into());
            let logged = vouching.check().map_err(AccessEnd::word);
            assert_eq!(logged, Err(case.word), "{}", case.name);
        }
    }

    /// When the local Tailscale says that something changed, in seconds after the device
    /// was let in.
    enum Ticks {
        At(&'static [u64]),
        /// Ten times a second, for as long as the watch lasts.
        Flood,
    }

    struct Ticked {
        name: &'static str,
        ticks: Ticks,
        /// What a look finds that starts this many whole seconds after the device was let
        /// in. None for a look that never returns.
        finds: fn(u64) -> Option<Check>,
        ends: (Revoked, u64),
        /// The most looks the watch may have made by then.
        most_looks: usize,
    }

    const TICKED: &[Ticked] = &[
        Ticked {
            name: "a tick with the capability gone ends the session at that answer",
            ticks: Ticks::At(&[2]),
            finds: |_| Some(Peer(Absent)),
            ends: (Revoked::NotGranted, 2),
            most_looks: 1,
        },
        Ticked {
            name: "a tick with another device at the peer's address",
            ticks: Ticks::At(&[2]),
            finds: |_| Some(IdentityLost),
            ends: (Revoked::IdentityLost, 2),
            most_looks: 1,
        },
        Ticked {
            name: "extra looks without an answer neither count nor start the count again",
            ticks: Ticks::At(&[2, 4, 6, 8, 12, 14, 22, 24]),
            finds: |_| Some(Unanswered),
            ends: (Revoked::Unverifiable, 30),
            most_looks: 11,
        },
        Ticked {
            name: "an extra look that is answered starts the count again, as a timed one does",
            ticks: Ticks::At(&[25]),
            finds: |at| Some(if at == 25 { Peer(Full) } else { Unanswered }),
            ends: (Revoked::Unverifiable, 50),
            most_looks: 6,
        },
        Ticked {
            name: "a flood of ticks while the local Tailscale gives no answer",
            ticks: Ticks::Flood,
            finds: |_| Some(Unanswered),
            ends: (Revoked::Unverifiable, 30),
            most_looks: 33,
        },
        Ticked {
            name: "a flood of ticks while no look returns",
            ticks: Ticks::Flood,
            finds: |_| None,
            ends: (Revoked::Unverifiable, 40),
            most_looks: 16,
        },
        Ticked {
            name: "a flood of ticks while the device holds the capability, and then not",
            ticks: Ticks::Flood,
            finds: |at| Some(if at < 60 { Peer(Full) } else { Peer(Absent) }),
            ends: (Revoked::NotGranted, 60),
            most_looks: 67,
        },
    ];

    /// The local Tailscale's ticks as `ticks` says they come.
    fn ticking(ticks: &'static Ticks) -> Changes {
        let (tick, ticked) = tokio::sync::mpsc::channel(1);
        tokio::spawn(async move {
            let admitted = Instant::now();
            match ticks {
                Ticks::At(seconds) => {
                    for at in *seconds {
                        tokio::time::sleep_until(admitted + Duration::from_secs(*at)).await;
                        let _ = tick.try_send(());
                    }
                    // The source stays, silent, as a bus does that has nothing to say.
                    std::future::pending::<()>().await;
                }
                Ticks::Flood => loop {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    let _ = tick.try_send(());
                },
            }
        });
        Changes::new(ticked)
    }

    /// A tick makes the watch look sooner and does nothing else. What ends a session is
    /// still an answer, or three timed looks without one: a tick whose look finds nothing
    /// changes neither, however many come, and no flood makes a timed look late or makes
    /// the watch look more than once a second.
    #[tokio::test(start_paused = true)]
    async fn a_tick_makes_one_look_more_and_only_its_answer_counts() {
        for case in TICKED {
            let admitted = Instant::now();
            let looks = std::cell::Cell::new(0);
            let check = || {
                looks.set(looks.get() + 1);
                let found = (case.finds)(admitted.elapsed().as_secs());
                async move {
                    match found {
                        Some(answer) => answer,
                        None => std::future::pending().await,
                    }
                }
            };
            let watch = Watch::admitted(Vouching::admitted()).revoked(check, ticking(&case.ticks));
            let revoked = tokio::time::timeout(Duration::from_secs(600), watch).await;
            let revoked = revoked.map(|why| (why, admitted.elapsed().as_secs()));
            assert_eq!(revoked, Ok(case.ends), "{}", case.name);
            assert!(looks.get() <= case.most_looks, "{}: {looks:?}", case.name);
        }
    }

    /// The word that a device may stay is given again by an answer that lets it stay, and
    /// by nothing else: a tick is no such answer, and neither is a look that it caused and
    /// that found nothing.
    #[tokio::test(start_paused = true)]
    async fn a_tick_gives_the_word_again_only_with_an_answer_that_lets_the_device_stay() {
        const TICK: &Ticks = &Ticks::At(&[5]);
        for (found, renewed_after) in [(Unanswered, 0), (Peer(Full), 5)] {
            let admitted = Instant::now();
            let vouching = Vouching::admitted();
            let check = || async move { found };
            let watch = Watch::admitted(vouching.clone()).revoked(check, ticking(TICK));
            let watched = tokio::time::timeout(Duration::from_secs(6), watch).await;
            assert!(watched.is_err(), "{found:?} ended the session");
            let holds_until = admitted + Duration::from_secs(renewed_after) + VOUCHED_FOR;
            assert_eq!(vouching.check(), Ok(holds_until), "{found:?}");
        }
    }

    /// Whoever uses the session waits for the word to run out by its own clock, in a wait
    /// that can begin long before the watch gives its word again. Such a wait goes on by the
    /// word as it stands when its time is up: ended there, a session would be lost under a
    /// watch that had just let its device stay.
    #[tokio::test(start_paused = true)]
    async fn a_wait_for_the_word_to_run_out_goes_on_by_a_word_that_was_given_again_meanwhile() {
        let vouching = Vouching::admitted();
        let began = Instant::now();
        let waiting = tokio::spawn({
            let vouching = vouching.clone();
            async move { vouching.run_out().await }
        });
        tokio::time::sleep(RECHECK).await;
        vouching.renew();
        waiting.await.unwrap();
        assert_eq!(began.elapsed(), RECHECK + VOUCHED_FOR);
        assert_eq!(vouching.check(), Err(AccessEnd::WatchStalled));
    }

    fn nodes(local: &str, remote: &str) -> VerifiedConnection {
        VerifiedConnection {
            local_node: local.to_owned(),
            remote_node: remote.to_owned(),
        }
    }

    /// What the local Tailscale says when it vouches for `local` and `remote` at the two ends.
    fn vouched(local: &str, remote: &str) -> Result<Verified, Unverified> {
        Ok(Verified {
            connection: nodes(local, remote),
            platform: None,
            peer: PeerView {
                node: NodeId::try_from(remote.to_owned()).unwrap(),
                name: None,
                addresses: Vec::new(),
                capability: Full,
                os: None,
            },
        })
    }

    /// Only an answer about the peer ends a session at once. Trouble with the local
    /// Tailscale is no answer, whatever error a new connection would be refused with.
    #[test]
    fn a_recheck_tells_a_peer_that_changed_from_a_local_tailscale_that_gave_no_answer() {
        let admitted = nodes("host-fixture", "client-fixture");
        let unanswered = |error| Err(Unverified::Unanswered(error));
        for (now, expected) in [
            (vouched("host-fixture", "client-fixture"), Peer(Full)),
            (vouched("host-fixture", "other-fixture"), IdentityLost),
            (vouched("other-fixture", "client-fixture"), IdentityLost),
            (Err(Unverified::Peer), IdentityLost),
            (unanswered(Error::Unauthorized), Unanswered),
            (unanswered(Error::DaemonUnavailable), Unanswered),
            (unanswered(Error::IdentityTimeout), Unanswered),
            (unanswered(Error::LimitExceeded), Unanswered),
        ] {
            assert_eq!(found(now, &admitted), expected);
        }
    }
}
