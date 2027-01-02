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
    access::{self, AccessEnd, Capability, GrantedPolicy, Origin, PeerStanding},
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Check {
    Peer {
        standing: PeerStanding,
        capability: Capability,
        host_delegated_opt_in: bool,
    },
    IdentityLost,
    Unanswered {
        host_delegated_opt_in: bool,
    },
}

pub(crate) struct Watch {
    unanswered: u32,
    vouching: Vouching,
    admitted_standing: PeerStanding,
    admitted_policy: GrantedPolicy,
}

impl Watch {
    pub(crate) fn admitted(
        vouching: Vouching,
        admitted_standing: PeerStanding,
        admitted_policy: GrantedPolicy,
    ) -> Self {
        Self {
            unanswered: 0,
            vouching,
            admitted_standing,
            admitted_policy,
        }
    }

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
                Look::Timed => timeout(RECHECK, check())
                    .await
                    .unwrap_or(Check::Unanswered {
                        host_delegated_opt_in: true,
                    }),
                Look::Extra(Some(answer)) => match answer {
                    Check::Unanswered {
                        host_delegated_opt_in: false,
                    } if self.admitted_standing == PeerStanding::Delegated => answer,
                    Check::Unanswered { .. } => continue,
                    other => other,
                },
                Look::Extra(None) => continue,
            };
            if let Some(revoked) = self.rechecked(answer) {
                return revoked;
            }
        }
    }

    fn rechecked(&mut self, check: Check) -> Option<Revoked> {
        match check {
            Check::IdentityLost => Some(Revoked::IdentityLost),
            Check::Unanswered {
                host_delegated_opt_in,
            } => {
                if self.admitted_standing == PeerStanding::Delegated && !host_delegated_opt_in {
                    self.unanswered = 0;
                    return Some(Revoked::NotGranted);
                }
                self.unanswered += 1;
                (self.unanswered >= UNANSWERED_LIMIT).then_some(Revoked::Unverifiable)
            }
            Check::Peer {
                standing,
                capability,
                host_delegated_opt_in,
            } => {
                if standing != self.admitted_standing {
                    return Some(Revoked::IdentityLost);
                }
                self.unanswered = 0;
                match access::decide_policy(WATCHED, standing, capability, host_delegated_opt_in) {
                    Ok(live_policy) if live_policy.covers(self.admitted_policy) => {
                        self.vouching.renew();
                        None
                    }
                    Ok(_) | Err(_) => Some(Revoked::NotGranted),
                }
            }
        }
    }
}

enum Look {
    Timed,
    Extra(Option<Check>),
}

#[derive(Clone)]
pub(crate) struct Recheck {
    authority: Authority,
    local: SocketAddr,
    peer: SocketAddr,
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

    pub(crate) fn authority(&self) -> Authority {
        self.authority.clone()
    }

    async fn ask(&self, admitted_standing: PeerStanding) -> Check {
        let host_delegated_opt_in = if admitted_standing == PeerStanding::Delegated {
            tokio::task::spawn_blocking(access::host_delegated_opt_in_enabled)
                .await
                .unwrap_or(false)
        } else {
            false
        };
        let now = self
            .authority
            .verify_addresses(self.local.ip(), self.peer)
            .await;
        found(
            now,
            &self.admitted,
            admitted_standing,
            host_delegated_opt_in,
        )
    }
}

fn found(
    now: Result<Verified, Unverified>,
    admitted: &VerifiedConnection,
    admitted_standing: PeerStanding,
    host_delegated_opt_in: bool,
) -> Check {
    match now {
        Ok(verified)
            if verified.connection == *admitted && verified.peer.standing == admitted_standing =>
        {
            Check::Peer {
                standing: verified.peer.standing,
                capability: verified.peer.capability,
                host_delegated_opt_in,
            }
        }
        Ok(_) | Err(Unverified::Peer) => Check::IdentityLost,
        Err(Unverified::Unanswered(_)) => Check::Unanswered {
            host_delegated_opt_in,
        },
    }
}

pub(crate) struct AccessWatch {
    recheck: Recheck,
    vouching: Vouching,
    admitted_standing: PeerStanding,
    admitted_policy: GrantedPolicy,
}

impl AccessWatch {
    #[cfg(test)]
    pub(crate) fn new(recheck: Recheck) -> Self {
        Self::for_policy(
            recheck,
            PeerStanding::SameOwnerUntagged,
            GrantedPolicy::legacy_owner_full(),
        )
    }

    pub(crate) fn for_policy(
        recheck: Recheck,
        admitted_standing: PeerStanding,
        admitted_policy: GrantedPolicy,
    ) -> Self {
        Self {
            recheck,
            vouching: Vouching::admitted(),
            admitted_standing,
            admitted_policy,
        }
    }

    pub(crate) fn vouching(&self) -> Vouching {
        self.vouching.clone()
    }

    pub(crate) async fn revoked(self) -> Revoked {
        let standing = self.admitted_standing;
        let check = || self.recheck.ask(standing);
        let changes = self.recheck.authority.changes();
        Watch::admitted(self.vouching, self.admitted_standing, self.admitted_policy)
            .revoked(check, changes)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{access::PeerView, Error, NodeId};
    use {Capability::*, Check::*, PeerStanding::*};

    const fn owner_peer(capability: Capability) -> Check {
        Check::Peer {
            standing: SameOwnerUntagged,
            capability,
            host_delegated_opt_in: false,
        }
    }

    const fn unanswered() -> Check {
        Check::Unanswered {
            host_delegated_opt_in: false,
        }
    }

    struct Case {
        name: &'static str,
        checks: &'static [Check],
        ends: (Revoked, u64),
        word: &'static str,
    }

    const CASES: &[Case] = &[
        Case {
            name: "a peer that is no longer the device that was let in",
            checks: &[owner_peer(LegacyFull), IdentityLost],
            ends: (Revoked::IdentityLost, 20),
            word: "identity_lost",
        },
        Case {
            name: "a capability that was taken away",
            checks: &[owner_peer(Absent)],
            ends: (Revoked::NotGranted, 10),
            word: "not_granted",
        },
        Case {
            name: "a capability that was taken away after looks that let the device stay",
            checks: &[
                owner_peer(LegacyFull),
                owner_peer(LegacyFull),
                owner_peer(Absent),
            ],
            ends: (Revoked::NotGranted, 30),
            word: "not_granted",
        },
        Case {
            name: "a capability that this build can no longer read",
            checks: &[owner_peer(NotUnderstood)],
            ends: (Revoked::NotGranted, 10),
            word: "not_granted",
        },
        Case {
            name: "three re-checks in a row without an answer",
            checks: &[unanswered(), unanswered(), unanswered()],
            ends: (Revoked::Unverifiable, 30),
            word: "unverifiable",
        },
        Case {
            name: "an answer in between starts the count again",
            checks: &[
                unanswered(),
                unanswered(),
                owner_peer(LegacyFull),
                unanswered(),
                unanswered(),
                unanswered(),
            ],
            ends: (Revoked::Unverifiable, 60),
            word: "unverifiable",
        },
        Case {
            name: "a capability that is gone when the local Tailscale answers again",
            checks: &[unanswered(), unanswered(), owner_peer(Absent)],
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
            let watch = Watch::admitted(
                vouching.clone(),
                SameOwnerUntagged,
                GrantedPolicy::legacy_owner_full(),
            )
            .revoked(check, Changes::none());
            let revoked = tokio::time::timeout(Duration::from_secs(600), watch).await;
            let ends = (case.ends.0, Duration::from_secs(case.ends.1));
            let revoked = revoked.map(|why| (why, admitted.elapsed()));
            assert_eq!(revoked, Ok(ends), "{}", case.name);
            assert!(vouching.check().is_ok(), "{}", case.name);
            vouching.end(case.ends.0.into());
            let logged = vouching.check().map_err(AccessEnd::word);
            assert_eq!(logged, Err(case.word), "{}", case.name);
        }
    }

    enum Ticks {
        At(&'static [u64]),
        Flood,
    }

    struct Ticked {
        name: &'static str,
        ticks: Ticks,
        finds: fn(u64) -> Option<Check>,
        ends: (Revoked, u64),
        most_looks: usize,
    }

    const TICKED: &[Ticked] = &[
        Ticked {
            name: "a tick with the capability gone ends the session at that answer",
            ticks: Ticks::At(&[2]),
            finds: |_| Some(owner_peer(Absent)),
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
            finds: |_| Some(unanswered()),
            ends: (Revoked::Unverifiable, 30),
            most_looks: 11,
        },
        Ticked {
            name: "an extra look that is answered starts the count again, as a timed one does",
            ticks: Ticks::At(&[25]),
            finds: |at| {
                Some(if at == 25 {
                    owner_peer(LegacyFull)
                } else {
                    unanswered()
                })
            },
            ends: (Revoked::Unverifiable, 50),
            most_looks: 6,
        },
        Ticked {
            name: "a flood of ticks while the local Tailscale gives no answer",
            ticks: Ticks::Flood,
            finds: |_| Some(unanswered()),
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
            finds: |at| {
                Some(if at < 60 {
                    owner_peer(LegacyFull)
                } else {
                    owner_peer(Absent)
                })
            },
            ends: (Revoked::NotGranted, 60),
            most_looks: 67,
        },
    ];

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
            let watch = Watch::admitted(
                Vouching::admitted(),
                SameOwnerUntagged,
                GrantedPolicy::legacy_owner_full(),
            )
            .revoked(check, ticking(&case.ticks));
            let revoked = tokio::time::timeout(Duration::from_secs(600), watch).await;
            let revoked = revoked.map(|why| (why, admitted.elapsed().as_secs()));
            assert_eq!(revoked, Ok(case.ends), "{}", case.name);
            assert!(looks.get() <= case.most_looks, "{}: {looks:?}", case.name);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_tick_gives_the_word_again_only_with_an_answer_that_lets_the_device_stay() {
        const TICK: &Ticks = &Ticks::At(&[5]);
        for (found, renewed_after) in [(unanswered(), 0), (owner_peer(LegacyFull), 5)] {
            let admitted = Instant::now();
            let vouching = Vouching::admitted();
            let check = || async move { found };
            let watch = Watch::admitted(
                vouching.clone(),
                SameOwnerUntagged,
                GrantedPolicy::legacy_owner_full(),
            )
            .revoked(check, ticking(TICK));
            let watched = tokio::time::timeout(Duration::from_secs(6), watch).await;
            assert!(watched.is_err(), "{found:?} ended the session");
            let holds_until = admitted + Duration::from_secs(renewed_after) + VOUCHED_FOR;
            assert_eq!(vouching.check(), Ok(holds_until), "{found:?}");
        }
    }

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

    #[tokio::test(start_paused = true)]
    async fn grant_narrowing_and_delegated_opt_out_revoke_immediately() {
        let owner_control = GrantedPolicy {
            allow_view: true,
            allow_control: true,
            allow_clipboard: true,
            ..GrantedPolicy::empty()
        };
        let owner_view_only = GrantedPolicy {
            allow_view: true,
            ..GrantedPolicy::empty()
        };
        let owner_no_clipboard = GrantedPolicy {
            allow_view: true,
            allow_control: true,
            ..GrantedPolicy::empty()
        };
        let delegated_control = GrantedPolicy {
            allow_view: true,
            allow_control: true,
            delegated: true,
            ..GrantedPolicy::empty()
        };
        let delegated_view = GrantedPolicy {
            allow_view: true,
            delegated: true,
            ..GrantedPolicy::empty()
        };

        struct NarrowCase<'a> {
            name: &'static str,
            standing: PeerStanding,
            policy: GrantedPolicy,
            checks: &'a [Check],
            expected: Revoked,
            at_secs: u64,
        }

        let cases = [
            NarrowCase {
                name: "control narrowed to view",
                standing: SameOwnerUntagged,
                policy: owner_control,
                checks: &[
                    owner_peer(Structured(owner_control)),
                    owner_peer(Structured(owner_view_only)),
                ],
                expected: Revoked::NotGranted,
                at_secs: 20,
            },
            NarrowCase {
                name: "clipboard removed from structured grant",
                standing: SameOwnerUntagged,
                policy: owner_control,
                checks: &[owner_peer(Structured(owner_no_clipboard))],
                expected: Revoked::NotGranted,
                at_secs: 10,
            },
            NarrowCase {
                name: "view widened to control stays open until absent",
                standing: SameOwnerUntagged,
                policy: owner_view_only,
                checks: &[
                    owner_peer(Structured(owner_control)),
                    owner_peer(LegacyFull),
                    owner_peer(Absent),
                ],
                expected: Revoked::NotGranted,
                at_secs: 30,
            },
            NarrowCase {
                name: "delegated opt-in turned off revokes on answered check",
                standing: Delegated,
                policy: delegated_control,
                checks: &[
                    Check::Peer {
                        standing: Delegated,
                        capability: Structured(delegated_control),
                        host_delegated_opt_in: true,
                    },
                    Check::Peer {
                        standing: Delegated,
                        capability: Structured(delegated_control),
                        host_delegated_opt_in: false,
                    },
                ],
                expected: Revoked::NotGranted,
                at_secs: 20,
            },
            NarrowCase {
                name: "delegated opt-in turned off revokes even when unanswered",
                standing: Delegated,
                policy: delegated_view,
                checks: &[Check::Unanswered {
                    host_delegated_opt_in: false,
                }],
                expected: Revoked::NotGranted,
                at_secs: 10,
            },
            NarrowCase {
                name: "delegated grant downgraded to legacy empty revokes",
                standing: Delegated,
                policy: delegated_view,
                checks: &[Check::Peer {
                    standing: Delegated,
                    capability: LegacyFull,
                    host_delegated_opt_in: true,
                }],
                expected: Revoked::NotGranted,
                at_secs: 10,
            },
            NarrowCase {
                name: "delegated control narrowed to view revokes",
                standing: Delegated,
                policy: delegated_control,
                checks: &[Check::Peer {
                    standing: Delegated,
                    capability: Structured(delegated_view),
                    host_delegated_opt_in: true,
                }],
                expected: Revoked::NotGranted,
                at_secs: 10,
            },
            NarrowCase {
                name: "delegated flag dropped revokes",
                standing: Delegated,
                policy: delegated_view,
                checks: &[Check::Peer {
                    standing: Delegated,
                    capability: Structured(owner_view_only),
                    host_delegated_opt_in: true,
                }],
                expected: Revoked::NotGranted,
                at_secs: 10,
            },
            NarrowCase {
                name: "standing change revokes as identity lost",
                standing: SameOwnerUntagged,
                policy: owner_view_only,
                checks: &[Check::Peer {
                    standing: Delegated,
                    capability: Structured(delegated_view),
                    host_delegated_opt_in: true,
                }],
                expected: Revoked::IdentityLost,
                at_secs: 10,
            },
        ];

        for case in cases {
            let started = Instant::now();
            let mut iter = case.checks.iter().copied();
            let check = || {
                let next = iter.next();
                async move {
                    match next {
                        Some(item) => item,
                        None => std::future::pending().await,
                    }
                }
            };
            let watch = Watch::admitted(Vouching::admitted(), case.standing, case.policy)
                .revoked(check, Changes::none());
            let revoked = tokio::time::timeout(Duration::from_secs(120), watch).await;
            assert_eq!(
                revoked.map(|why| (why, started.elapsed())),
                Ok((case.expected, Duration::from_secs(case.at_secs))),
                "{}",
                case.name
            );
        }
    }

    fn nodes(local: &str, remote: &str) -> VerifiedConnection {
        VerifiedConnection {
            local_node: local.to_owned(),
            remote_node: remote.to_owned(),
        }
    }

    fn vouched(local: &str, remote: &str, standing: PeerStanding) -> Result<Verified, Unverified> {
        Ok(Verified {
            connection: nodes(local, remote),
            platform: None,
            peer: PeerView {
                node: NodeId::try_from(remote.to_owned()).unwrap(),
                name: None,
                addresses: Vec::new(),
                capability: LegacyFull,
                standing,
                os: None,
            },
        })
    }

    #[test]
    fn a_recheck_tells_a_peer_that_changed_from_a_local_tailscale_that_gave_no_answer() {
        let admitted = nodes("host-fixture", "client-fixture");
        let unanswered_err = |error| Err(Unverified::Unanswered(error));
        for (now, expected) in [
            (
                vouched("host-fixture", "client-fixture", SameOwnerUntagged),
                owner_peer(LegacyFull),
            ),
            (
                vouched("host-fixture", "client-fixture", Delegated),
                IdentityLost,
            ),
            (
                vouched("host-fixture", "other-fixture", SameOwnerUntagged),
                IdentityLost,
            ),
            (
                vouched("other-fixture", "client-fixture", SameOwnerUntagged),
                IdentityLost,
            ),
            (Err(Unverified::Peer), IdentityLost),
            (unanswered_err(Error::Unauthorized), unanswered()),
            (unanswered_err(Error::DaemonUnavailable), unanswered()),
            (unanswered_err(Error::IdentityTimeout), unanswered()),
            (unanswered_err(Error::LimitExceeded), unanswered()),
        ] {
            assert_eq!(found(now, &admitted, SameOwnerUntagged, false), expected);
        }
    }
}
