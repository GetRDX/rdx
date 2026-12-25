//! What follows the end of a Direct attempt: another offer and when, or the session's
//! failure (the standalone Direct session design, "Failure states and retry"). And what
//! follows a join that failed: another join and when, for a failure of the network alone,
//! and the joins of a session that lost its connection to the host after admission.
//!
//! It is pure. Time is an argument, a span on the core's clock, so the schedule is tested
//! without waiting for it.

use crate::facade::{AttemptReason as Reason, FailReason};
use std::time::Duration;

/// The wait before the offer that follows the first, second, ... consecutive end.
const DELAYS: [Duration; 5] = [
    Duration::from_millis(150),
    Duration::from_millis(300),
    Duration::from_millis(600),
    Duration::from_millis(1200),
    Duration::from_millis(2400),
];
/// The wait after every later one.
const LONGEST_DELAY: Duration = Duration::from_secs(4);
/// An attempt that presented this long was a working one: the schedule starts over.
const HEALTHY_AFTER: Duration = Duration::from_secs(10);
/// A session that has not presented yet fails when this long passes without an attempt
/// presenting. One that presented goes by the saved reconnect limit ([`Reconnect`]).
const NO_PRESENTATION: Duration = Duration::from_secs(30);
/// A host that answered `rate_limited` gives back one offer in 5 s.
const RATE_LIMITED_WAIT: Duration = Duration::from_secs(5);
/// No two offers closer than this, whatever asks for one "at once". A host answers an
/// offer within 100 ms of the last `rate_limited`, and it counts at its end of a connection
/// that can hold an offer back, so the viewer keeps a margin. It also bounds what a host
/// that supersedes every attempt can make the viewer send: a host ends a session that sends
/// it more than 32 `direct` signals in a second.
pub(crate) const OFFER_SPACING: Duration = Duration::from_millis(150);
/// The wait before the first join of a session that lost its connection to the host, and
/// the longest between two: the client owner's spacing
/// (`rdx_control::client_owner::direct_retry_spacing`), so a session an app started from its
/// home window comes back as one its owner window adopted does.
const REJOIN_FIRST_WAIT: Duration = Duration::from_secs(2);
const REJOIN_LONGEST_WAIT: Duration = Duration::from_secs(15);
/// The datagram cap an offer names.
pub(crate) const DATAGRAM_FULL: u16 = 1400;
/// The cap after two attempts in a row that no host address answered, and after `path_mtu`:
/// a path that drops full-size packets looks like a blocked port.
pub(crate) const DATAGRAM_CAPPED: u16 = 1200;
const UNANSWERED_BEFORE_CAP: u32 = 2;

/// Reasons that end the session only when they come several times in a row.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    Decode,
    Encoder,
    Bind,
    Internal,
}

impl Family {
    /// The family of `reason` and how many ends in a row are final.
    fn of(reason: Reason) -> Option<(Self, u32)> {
        match reason {
            // Four codecs can be offered (`Hevc444 -> Av1 -> Hevc -> H264`): allow three
            // consecutive fallbacks so H.264 is always reached before failing the session.
            Reason::DecodeFailure => Some((Self::Decode, 4)),
            Reason::EncoderFailure => Some((Self::Encoder, 3)),
            Reason::BindFailed | Reason::TargetRefused => Some((Self::Bind, 2)),
            // One retry.
            Reason::InternalError => Some((Self::Internal, 2)),
            _ => None,
        }
    }
}

/// How long a session that showed its host keeps trying to come back once it lost the
/// picture: the viewer's saved `reconnect_for_secs`. None keeps trying until the session is
/// closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Reconnect(Option<Duration>);

impl Reconnect {
    /// The limit as the settings keep it, in seconds: 0 is none.
    pub(crate) fn from_secs(secs: u32) -> Self {
        Self((secs != 0).then(|| Duration::from_secs(u64::from(secs))))
    }

    /// The first connect's limit: [`NO_PRESENTATION`], or the reconnect limit where that is
    /// shorter. The setting is about coming back: a host that never showed anything is not
    /// waited for any longer than before.
    fn first(self) -> Duration {
        self.0
            .map_or(NO_PRESENTATION, |limit| limit.min(NO_PRESENTATION))
    }
}

/// What the session does after an attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Next {
    /// Offer again, no sooner than `at`.
    Offer {
        at: Duration,
    },
    /// Offer nothing: the host is ending the session, and its end follows on signaling.
    Wait,
    Fail(FailReason),
}

/// Whether a join that failed with `reason` is tried again: only when the network failed
/// it, and never when anything answered. A host that refused this device said no, and asking
/// again would hammer it; a host that does not offer the transport, a pairing it does not
/// hold, a device Tailscale does not know and an error of this computer's own stay as they
/// are however often they are asked. Every reason is named, so a new one must be put on one
/// side here before the core builds.
pub(crate) fn is_network(reason: FailReason) -> bool {
    match reason {
        // The connection was refused or timed out, the handshake's stream failed or ended
        // before an answer; the local Tailscale gave no answer.
        FailReason::Unreachable | FailReason::TailscaleUnavailable => true,
        // The host's own answer.
        FailReason::NotPermitted
        | FailReason::Unauthorized
        | FailReason::HostKeyMismatch
        | FailReason::DirectUnavailable
        | FailReason::Busy
        | FailReason::Protocol
        | FailReason::PairingNotAccepted => false,
        // What this computer's Tailscale or its pairing store says, which another try
        // would hear again.
        FailReason::UnknownDevice
        | FailReason::ThisComputer
        | FailReason::DeviceNotOwned
        | FailReason::DeviceUnclear
        | FailReason::TailscaleNotFound
        | FailReason::TailscaleRefused
        | FailReason::TailscaleNotRunning
        | FailReason::NotPaired
        | FailReason::PairingStore
        | FailReason::HostKeysUnreadable
        | FailReason::HostKeysUnprotected => false,
        // The host's answer left out the feature the session was started for.
        FailReason::AppWindowUnavailable => false,
        // Never a join's: an admitted session's, and the core's own.
        FailReason::Attempt(_)
        | FailReason::NoPresentation
        | FailReason::NoBinding
        | FailReason::Internal => false,
    }
}

/// What the session does after a join failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rejoin {
    /// Join again, at `at`.
    Again {
        at: Duration,
    },
    Fail,
}

/// The joins of a session that is not admitted yet. The waits are the attempts' ([`DELAYS`],
/// then [`LONGEST_DELAY`]) and the limit is a first connect's ([`Reconnect::first`]),
/// counted from the session's start, so a host that answers nothing costs the person 30 s
/// and not a join's own time limit more: no join starts at or after it, and one that is under
/// way then is given up ([`Self::gives_up_at`]), the first included. So a session that is
/// never admitted makes at most 12 joins, the first and eleven more over 28.65 s, which is
/// when each fails at once.
pub(crate) struct JoinRetry {
    gives_up_at: Duration,
    failures: usize,
}

impl JoinRetry {
    pub(crate) fn new(started_at: Duration, reconnect: Reconnect) -> Self {
        Self {
            gives_up_at: started_at + reconnect.first(),
            failures: 0,
        }
    }

    /// A join failed at `now` with `reason`.
    pub(crate) fn failed(&mut self, now: Duration, reason: FailReason) -> Rejoin {
        if !is_network(reason) {
            return Rejoin::Fail;
        }
        let delay = DELAYS.get(self.failures).copied().unwrap_or(LONGEST_DELAY);
        self.failures += 1;
        let at = now + delay;
        if at >= self.gives_up_at {
            return Rejoin::Fail;
        }
        Rejoin::Again { at }
    }

    /// When a join that is under way is given up. The session then fails for the reason of
    /// the join before it, or as unreachable when it was the first.
    pub(crate) fn gives_up_at(&self) -> Duration {
        self.gives_up_at
    }
}

/// Whether a join after a lost connection that failed with `reason` is followed by another.
/// As before admission, what the network failed is ([`is_network`]), and no answer of a host
/// that turned this device away is asked for twice. A host that answers busy is asked again
/// too: it holds the session that was lost until it sees the loss itself, and the client
/// owner asks again over the same answer. So is what this computer's Tailscale and pairing
/// store say for a few seconds after it woke from sleep, still within the limit.
pub(crate) fn rejoin_retries(reason: FailReason) -> bool {
    is_network(reason)
        || matches!(
            reason,
            FailReason::Busy
                | FailReason::TailscaleNotRunning
                | FailReason::UnknownDevice
                | FailReason::DeviceUnclear
                | FailReason::PairingStore
        )
}

pub(crate) struct Retry {
    /// Admission, the end of the last attempt that presented, or the loss of the host's
    /// connection while one presented.
    quiet_since: Duration,
    reconnect: Reconnect,
    is_presenting: bool,
    /// An attempt of the session presented: what follows an end is coming back, which the
    /// saved limit bounds, and no longer a first connect.
    has_presented: bool,
    last_offer_at: Option<Duration>,
    /// Whether the last offer named the lower cap.
    was_offered_capped: bool,
    is_capped: bool,
    /// Ends since the last working attempt, which pick the delay.
    consecutive_ends: usize,
    unanswered: u32,
    in_a_row: Option<(Family, u32)>,
    /// The last end's reason since an attempt presented: what a session that runs out of
    /// time is said to have failed for.
    last_reason: Option<Reason>,
    /// An attempt on a routed address ended without a picture: none is tried again.
    has_left_routed: bool,
    /// Joins after lost connections since the last picture, which space the next
    /// ([`Self::rejoin_at`]): a host that admits the session and drops it again before it
    /// presents is not asked faster for it.
    rejoins: u32,
}

impl Retry {
    pub(crate) fn new(admitted_at: Duration, reconnect: Reconnect) -> Self {
        Self {
            quiet_since: admitted_at,
            reconnect,
            is_presenting: false,
            has_presented: false,
            last_offer_at: None,
            was_offered_capped: false,
            is_capped: false,
            consecutive_ends: 0,
            unanswered: 0,
            in_a_row: None,
            last_reason: None,
            has_left_routed: false,
            rejoins: 0,
        }
    }

    /// Whether the session's attempts may try the host's private addresses behind a router
    /// (`onlink`). True until an attempt on one ended without a picture.
    pub(crate) fn tries_routed(&self) -> bool {
        !self.has_left_routed
    }

    /// An attempt that validated on a routed address ended with `reason`, after presenting
    /// for `presented_for` (None when it never did). When it never presented, the path
    /// carried the handshake and not the media, as behind a firewall of the site that lets
    /// little through; when it presented and then the picture stopped or the host fell
    /// silent (`no_video`, `liveness_timeout`), the path worked briefly and died. Either
    /// way the session's later attempts try no routed address, and the tailnet address,
    /// which worked before routed ones were tried, is theirs again: a session must not go
    /// round on a path that keeps failing while another would hold. An end this side or
    /// the host chose (`superseded`, `user_stopped`, `session_ending`) says nothing of the
    /// path, and neither does another end of an attempt that presented. Returns whether
    /// this end made the session leave routed addresses.
    pub(crate) fn ended_on_routed(
        &mut self,
        reason: Reason,
        presented_for: Option<Duration>,
    ) -> bool {
        let is_chosen = matches!(
            reason,
            Reason::Superseded | Reason::UserStopped | Reason::SessionEnding
        );
        let is_lost = matches!(reason, Reason::NoVideo | Reason::LivenessTimeout);
        let did_not_hold = presented_for.is_none() || is_lost;
        let leaves = !is_chosen && did_not_hold && !self.has_left_routed;
        self.has_left_routed |= leaves;
        leaves
    }

    /// The cap the next offer names. Once lowered it stays so for the session: the path
    /// that needed it is the one the session is on.
    pub(crate) fn datagram_cap(&self) -> u16 {
        if self.is_capped {
            DATAGRAM_CAPPED
        } else {
            DATAGRAM_FULL
        }
    }

    /// An offer goes out now, with [`Self::datagram_cap`].
    pub(crate) fn offered(&mut self, now: Duration) {
        self.last_offer_at = Some(now);
        self.was_offered_capped = self.is_capped;
    }

    pub(crate) fn presenting(&mut self) {
        self.is_presenting = true;
        self.has_presented = true;
        self.last_reason = None;
        self.rejoins = 0;
    }

    /// When the session fails for want of a presenting attempt: a first connect's limit
    /// from admission, then the saved reconnect limit from the last picture. None while an
    /// attempt presents, and for a session that presented and keeps trying until it is
    /// closed.
    pub(crate) fn expires_at(&self) -> Option<Duration> {
        if self.is_presenting {
            return None;
        }
        if !self.has_presented {
            return Some(self.quiet_since + self.reconnect.first());
        }
        self.reconnect.0.map(|limit| self.quiet_since + limit)
    }

    /// What a session that passed [`Self::expires_at`] failed for: its last attempt's
    /// reason, which is what the person can act on, or that nothing presented when no
    /// attempt ended with one.
    pub(crate) fn expired(&self) -> FailReason {
        self.last_reason
            .map_or(FailReason::NoPresentation, FailReason::Attempt)
    }

    /// The earliest the next offer may go out, when nothing else delays it.
    fn spaced(&self, at: Duration) -> Duration {
        self.last_offer_at
            .map_or(at, |last| at.max(last + OFFER_SPACING))
    }

    fn ended_presenting(&mut self, now: Duration, presented_for: Option<Duration>) {
        self.is_presenting = false;
        if presented_for.is_some() {
            self.quiet_since = now;
        }
        if presented_for.is_some_and(|span| span >= HEALTHY_AFTER) {
            self.consecutive_ends = 0;
            self.unanswered = 0;
            self.in_a_row = None;
        }
    }

    /// The connection to the host was lost at `now`, and the attempt with it. A picture that
    /// was shown until then was lost now; one lost earlier still counts from its own loss.
    /// What the attempts learned of the dropped network's path goes with it: the next
    /// connection may be on another network.
    pub(crate) fn lost(&mut self, now: Duration) {
        if self.is_presenting {
            self.quiet_since = now;
        }
        self.is_presenting = false;
        self.has_left_routed = false;
        self.is_capped = false;
        self.unanswered = 0;
        self.in_a_row = None;
    }

    /// When the next join after a lost connection starts, after `now`: [`REJOIN_FIRST_WAIT`]
    /// for the first since the last picture, each wait twice the one before up to
    /// [`REJOIN_LONGEST_WAIT`]. None when it would start at or after [`Self::expires_at`]:
    /// the session then gives up. A session kept until it is closed has no such limit.
    pub(crate) fn rejoin_at(&mut self, now: Duration) -> Option<Duration> {
        let doublings = self.rejoins.min(3);
        let wait = REJOIN_FIRST_WAIT.saturating_mul(1 << doublings);
        self.rejoins = self.rejoins.saturating_add(1);
        let at = now + wait.min(REJOIN_LONGEST_WAIT);
        self.expires_at()
            .is_none_or(|limit| at < limit)
            .then_some(at)
    }

    /// The attempt was moved, not lost: it stopped `superseded`, by this viewer for a
    /// cheaper address or by the host for another list. No failure is counted and the next
    /// offer goes out at once, which is the time this returns.
    pub(crate) fn moved(&mut self, now: Duration, presented_for: Option<Duration>) -> Duration {
        self.ended_presenting(now, presented_for);
        self.spaced(now)
    }

    /// The attempt ended with `reason`, the host's own where the host closed it.
    /// `presented_for` is how long it presented, None when it never did.
    pub(crate) fn ended(
        &mut self,
        now: Duration,
        reason: Reason,
        presented_for: Option<Duration>,
    ) -> Next {
        self.ended_presenting(now, presented_for);
        match reason {
            // The host held this offer back and counted nothing against the session.
            Reason::RateLimited => {
                return Next::Offer {
                    at: now + RATE_LIMITED_WAIT,
                }
            }
            Reason::SessionEnding | Reason::UserStopped => return Next::Wait,
            Reason::Superseded => {
                return Next::Offer {
                    at: self.spaced(now),
                }
            }
            _ => {}
        }
        self.last_reason = Some(reason);
        if matches!(reason, Reason::NoHello | Reason::HandshakeTimeout) {
            self.unanswered += 1;
            self.is_capped |= self.unanswered >= UNANSWERED_BEFORE_CAP;
        } else {
            self.unanswered = 0;
        }
        if self.ends_session(reason) {
            return Next::Fail(FailReason::Attempt(reason));
        }
        let delay = DELAYS
            .get(self.consecutive_ends)
            .copied()
            .unwrap_or(LONGEST_DELAY);
        self.consecutive_ends += 1;
        Next::Offer {
            at: self.spaced(now + delay),
        }
    }

    /// Counts `reason` among those that come in a row, and says whether it is final now.
    fn ends_session(&mut self, reason: Reason) -> bool {
        let family = Family::of(reason);
        let count = match (family, self.in_a_row) {
            (Some((family, _)), Some((last, count))) if family == last => count + 1,
            _ => 1,
        };
        self.in_a_row = family.map(|(family, _)| (family, count));
        match reason {
            Reason::Unsupported
            | Reason::Disabled
            | Reason::InvalidOffer
            | Reason::InvalidAnswer => true,
            // Retried once with the cap; a path that fails with it carries nothing smaller.
            Reason::PathMtu => {
                let was_capped = self.was_offered_capped;
                self.is_capped = true;
                was_capped
            }
            _ => family.is_some_and(|(_, limit)| count >= limit),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    /// The shortest reconnect limit the settings offer, under which a session gives up as it
    /// did before the setting.
    const THIRTY: Reconnect = Reconnect(Some(Duration::from_secs(30)));

    /// One attempt that is offered at `now` and ends at once with `reason`: what follows.
    fn end(retry: &mut Retry, now: Duration, reason: Reason) -> Next {
        retry.offered(now);
        retry.ended(now, reason, None)
    }

    fn offer_at(next: Next) -> Duration {
        match next {
            Next::Offer { at } => at,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_waits_follow_the_schedule_until_an_attempt_presented_for_ten_seconds() {
        let mut retry = Retry::new(Duration::ZERO, THIRTY);
        let mut now = ms(1000);
        for expected in [150, 300, 600, 1200, 2400, 4000, 4000] {
            let at = offer_at(end(&mut retry, now, Reason::LivenessTimeout));
            assert_eq!(at - now, ms(expected));
            now = at;
        }
        // Presenting for less than 10 s does not start the schedule over.
        retry.offered(now);
        retry.presenting();
        let after_short = retry.ended(now + ms(9_999), Reason::LossStorm, Some(ms(9_999)));
        assert_eq!(offer_at(after_short), now + ms(9_999) + ms(4000));
        now += ms(20_000);
        retry.offered(now);
        retry.presenting();
        let after_healthy = retry.ended(now + ms(10_000), Reason::LossStorm, Some(ms(10_000)));
        assert_eq!(offer_at(after_healthy), now + ms(10_000) + ms(150));
    }

    /// Before anything presented the session waits 30 s from admission, whatever the saved
    /// limit: the setting is about coming back. Once an attempt presented, the saved limit
    /// counts from the end of the last presenting attempt, or from the loss of the host's
    /// connection while one presented, and 0 is no limit at all.
    #[test]
    fn the_session_fails_30_s_after_admission_or_the_reconnect_limit_after_its_last_picture() {
        for (secs, limit) in [(30, Some(ms(30_000))), (600, Some(ms(600_000))), (0, None)] {
            let after = |at: Duration| limit.map(|limit| at + limit);
            let mut retry = Retry::new(ms(5000), Reconnect::from_secs(secs));
            assert_eq!(retry.expires_at(), Some(ms(35_000)), "{secs}");
            assert_eq!(retry.expired(), FailReason::NoPresentation);
            // An attempt that never presented moves nothing, and names what the session
            // failed for.
            end(&mut retry, ms(6000), Reason::NoHello);
            assert_eq!(retry.expires_at(), Some(ms(35_000)), "{secs}");
            assert_eq!(retry.expired(), FailReason::Attempt(Reason::NoHello));

            retry.offered(ms(7000));
            retry.presenting();
            assert_eq!(
                retry.expires_at(),
                None,
                "nothing runs out while presenting"
            );
            retry.ended(ms(60_000), Reason::LivenessTimeout, Some(ms(53_000)));
            assert_eq!(retry.expires_at(), after(ms(60_000)), "{secs}");
            end(&mut retry, ms(61_000), Reason::NoHello);
            assert_eq!(retry.expires_at(), after(ms(60_000)), "{secs}");
            // A move for a cheaper address ends a presenting attempt too.
            retry.offered(ms(62_000));
            retry.presenting();
            retry.moved(ms(70_000), Some(ms(8000)));
            assert_eq!(retry.expires_at(), after(ms(70_000)), "{secs}");
            // The host's connection lost while an attempt presents counts from the loss; lost
            // again before the next presented, from the picture that was lost first.
            retry.offered(ms(71_000));
            retry.presenting();
            retry.lost(ms(80_000));
            assert_eq!(retry.expires_at(), after(ms(80_000)), "{secs}");
            retry.lost(ms(90_000));
            assert_eq!(retry.expires_at(), after(ms(80_000)), "{secs}");
        }
    }

    /// Each row: the reasons of consecutive attempts, and whether the last of them is final.
    #[test]
    fn a_reason_is_final_at_once_or_after_its_count_in_a_row() {
        use Reason::*;
        let rows: &[(&[Reason], bool)] = &[
            (&[Unsupported], true),
            (&[Disabled], true),
            (&[InvalidOffer], true),
            (&[InvalidAnswer], true),
            (&[InternalError], false),
            (&[InternalError, InternalError], true),
            (&[InternalError, NoHello, InternalError], false),
            (&[DecodeFailure, DecodeFailure, DecodeFailure], false),
            (
                &[DecodeFailure, DecodeFailure, DecodeFailure, DecodeFailure],
                true,
            ),
            (
                &[
                    DecodeFailure,
                    DecodeFailure,
                    DecodeFailure,
                    LossStorm,
                    DecodeFailure,
                ],
                false,
            ),
            (&[EncoderFailure, EncoderFailure, EncoderFailure], true),
            (&[EncoderFailure, DecodeFailure, EncoderFailure], false),
            (&[BindFailed], false),
            (&[BindFailed, TargetRefused], true),
            (&[PathMtu], false),
            (&[PathMtu, PathMtu], true),
            (&[NoHello, HandshakeTimeout, NoHello, NoHello], false),
            (
                &[LivenessTimeout, AnswerTimeout, NoVideo, SocketError],
                false,
            ),
            (&[InputStalled, InputLimit, InputStalled], false),
        ];
        for (reasons, is_final) in rows {
            let mut retry = Retry::new(Duration::ZERO, THIRTY);
            let mut now = ms(100);
            let mut last = Next::Wait;
            for reason in *reasons {
                last = end(&mut retry, now, *reason);
                now += ms(5000);
            }
            let failed = FailReason::Attempt(*reasons.last().unwrap());
            assert_eq!(
                last == Next::Fail(failed),
                *is_final,
                "{reasons:?}: {last:?}"
            );
        }
    }

    /// The retreat from routed addresses: the tailnet address must not be lost to a routed
    /// path whose media a firewall drops. It is for the session, and it is said once.
    #[test]
    fn an_attempt_on_a_routed_address_that_gave_no_picture_ends_the_trying_of_them() {
        let long = Some(Duration::from_secs(60));
        let rows = [
            ("never presented", Reason::LivenessTimeout, None, true),
            (
                "never presented, the host closed it",
                Reason::ClosedByPeer,
                None,
                true,
            ),
            (
                "presented, and the picture stopped",
                Reason::NoVideo,
                long,
                true,
            ),
            (
                "presented, and the path died",
                Reason::LivenessTimeout,
                long,
                true,
            ),
            (
                "presented, and the host closed it",
                Reason::ClosedByPeer,
                long,
                false,
            ),
            (
                "presented, and the decoder failed",
                Reason::DecodeFailure,
                long,
                false,
            ),
            ("moved before it presented", Reason::Superseded, None, false),
            ("closed by the person", Reason::UserStopped, None, false),
            ("the session is ending", Reason::SessionEnding, None, false),
        ];
        for (what, reason, presented_for, leaves) in rows {
            let mut policy = Retry::new(Duration::ZERO, THIRTY);
            assert!(policy.tries_routed());
            assert_eq!(
                policy.ended_on_routed(reason, presented_for),
                leaves,
                "{what}"
            );
            assert_eq!(policy.tries_routed(), !leaves, "{what}");
            // For the rest of the session, whatever follows, and said only once.
            if leaves {
                assert!(!policy.ended_on_routed(Reason::LivenessTimeout, None));
            }
            policy.presenting();
            let _ = policy.ended(Duration::from_secs(90), Reason::LivenessTimeout, long);
            assert_eq!(policy.tries_routed(), !leaves, "{what}");
        }
    }

    /// Which failed joins are tried again is a rule about other people's hosts: a host that
    /// answered, a refusal above all, is never asked a second time. Only the two reasons
    /// that say the network gave no answer are. The rule itself names every reason, so one
    /// that is added to the facade does not build until it is put on a side.
    #[test]
    fn a_failed_join_is_tried_again_only_when_the_network_gave_no_answer() {
        use FailReason::*;
        let tried_again = [Unreachable, TailscaleUnavailable];
        let terminal = [
            NotPermitted,
            Unauthorized,
            DirectUnavailable,
            Busy,
            Protocol,
            PairingNotAccepted,
            UnknownDevice,
            ThisComputer,
            DeviceNotOwned,
            DeviceUnclear,
            TailscaleNotFound,
            TailscaleRefused,
            TailscaleNotRunning,
            NotPaired,
            PairingStore,
            AppWindowUnavailable,
            Attempt(Reason::NoHello),
            NoPresentation,
            NoBinding,
            Internal,
        ];
        for reason in tried_again {
            let next = JoinRetry::new(ms(1000), THIRTY).failed(ms(1000), reason);
            assert_eq!(next, Rejoin::Again { at: ms(1150) }, "{reason:?}");
        }
        for reason in terminal {
            assert_eq!(
                JoinRetry::new(ms(1000), THIRTY).failed(ms(1000), reason),
                Rejoin::Fail,
                "{reason:?}"
            );
            // Also as the answer to a join that was tried again.
            let mut retry = JoinRetry::new(ms(1000), THIRTY);
            let _ = retry.failed(ms(1000), Unreachable);
            assert_eq!(retry.failed(ms(1200), reason), Rejoin::Fail, "{reason:?}");
        }
    }

    /// What a host that never answers gets: the attempts' waits, no join at or after 30 s
    /// from the session's start, and so at most twelve joins of one session, which is when
    /// each fails at once.
    #[test]
    fn joins_follow_the_attempts_waits_and_none_starts_30_s_after_the_session_started() {
        let mut retry = JoinRetry::new(ms(5000), THIRTY);
        assert_eq!(
            retry.gives_up_at(),
            ms(35_000),
            "the first join's limit too"
        );
        let mut now = ms(5000);
        let mut joins = 1;
        let mut waits = Vec::new();
        while let Rejoin::Again { at } = retry.failed(now, FailReason::Unreachable) {
            assert!(at < ms(35_000));
            waits.push((at - now).as_millis());
            now = at;
            joins += 1;
        }
        assert_eq!(
            waits,
            [150, 300, 600, 1200, 2400, 4000, 4000, 4000, 4000, 4000, 4000]
        );
        assert_eq!(joins, 12);
        assert_eq!(now, ms(5000 + 28_650));

        // Joins that each take three seconds to fail are fewer, the first of them counted.
        let mut retry = JoinRetry::new(ms(5000), THIRTY);
        let (mut now, mut joins) = (ms(8000), 1);
        while let Rejoin::Again { at } = retry.failed(now, FailReason::TailscaleUnavailable) {
            now = at + ms(3000);
            joins += 1;
        }
        assert_eq!(joins, 7);

        // A host that drops everything holds a join for 15 s. The time the first join took
        // is the session's: one more join starts, and none after the limit.
        let mut retry = JoinRetry::new(ms(5000), THIRTY);
        let second = retry.failed(ms(20_000), FailReason::Unreachable);
        assert_eq!(second, Rejoin::Again { at: ms(20_150) });
        assert_eq!(retry.gives_up_at(), ms(35_000));
        assert_eq!(
            retry.failed(ms(34_800), FailReason::Unreachable),
            Rejoin::Fail
        );

        // The saved reconnect limit is about coming back: a longer one, and none, leave the
        // first connect its 30 s, and only a shorter one would shorten it.
        for (secs, limit) in [(600, 35_000), (0, 35_000), (10, 15_000)] {
            let retry = JoinRetry::new(ms(5000), Reconnect::from_secs(secs));
            assert_eq!(retry.gives_up_at(), ms(limit), "{secs}");
        }
    }

    /// Coming back after the connection to the host was lost: the client owner's spacing, 2 s
    /// before the first join and doubling to 15 s, and no join at or after the limit, which
    /// a session kept until it is closed does not have. Only what no host answered, a host
    /// still busy with the session it lost, and what this computer says for a while after
    /// it woke is followed by another join.
    #[test]
    fn a_lost_session_joins_again_on_the_owners_spacing_until_its_limit() {
        let lost_at = ms(10_000);
        let rows = [
            (30, vec![2, 4, 8, 15]),
            (600, [2, 4, 8].into_iter().chain([15; 39]).collect()),
        ];
        for (secs, expected) in rows {
            let limit = lost_at + Duration::from_secs(u64::from(secs));
            let mut retry = lost(Reconnect::from_secs(secs), lost_at);
            let (mut now, mut waits) = (lost_at, Vec::new());
            while let Some(at) = retry.rejoin_at(now) {
                assert!(at < limit, "{secs}");
                waits.push((at - now).as_secs());
                now = at;
            }
            assert_eq!(waits, expected, "{secs}");
        }
        let mut retry = lost(Reconnect::from_secs(0), lost_at);
        let mut now = lost_at;
        for _ in 0..1000 {
            let at = retry.rejoin_at(now).expect("no limit");
            assert!(at - now <= Duration::from_secs(15));
            now = at;
        }

        use FailReason::*;
        // Also what this computer's Tailscale and pairing store say for a few seconds after
        // it woke from sleep.
        let woke = [
            TailscaleNotRunning,
            UnknownDevice,
            DeviceUnclear,
            PairingStore,
        ];
        for reason in [Unreachable, TailscaleUnavailable, Busy]
            .into_iter()
            .chain(woke)
        {
            assert!(rejoin_retries(reason), "{reason:?}");
        }
        for reason in [
            NotPermitted,
            Unauthorized,
            Protocol,
            PairingNotAccepted,
            NotPaired,
        ] {
            assert!(!rejoin_retries(reason), "{reason:?}");
        }
    }

    /// A session that presented until `lost_at`, when the connection to its host was lost.
    fn lost(reconnect: Reconnect, lost_at: Duration) -> Retry {
        let mut retry = Retry::new(Duration::ZERO, reconnect);
        retry.offered(ms(100));
        retry.presenting();
        retry.lost(lost_at);
        retry
    }

    /// A host that admits the joined session and drops it again before it presents is asked
    /// on the spacing that went before, kept until the session is closed too: only a picture
    /// starts the spacing over.
    #[test]
    fn joins_after_losses_with_no_picture_between_them_keep_backing_off() {
        let mut retry = lost(Reconnect::from_secs(0), ms(10_000));
        let first = retry.rejoin_at(ms(10_000)).unwrap();
        assert_eq!(first, ms(12_000));
        // Admitted at 12.5 s and lost at 13 s, before anything presented.
        retry.lost(ms(13_000));
        assert_eq!(retry.rejoin_at(ms(13_000)), Some(ms(17_000)));
        retry.lost(ms(18_000));
        assert_eq!(retry.rejoin_at(ms(18_000)), Some(ms(26_000)));
        retry.offered(ms(27_000));
        retry.presenting();
        retry.lost(ms(60_000));
        assert_eq!(retry.rejoin_at(ms(60_000)), Some(ms(62_000)));
    }

    /// The connection to the host lost: what the attempts learned of the dropped network's
    /// path goes with it. The next connection may be on another network: its offers name the
    /// full cap, try routed addresses again, and count unanswered offers and ends in a row
    /// from nothing.
    #[test]
    fn a_lost_connection_forgets_what_the_dropped_network_taught() {
        let mut retry = Retry::new(Duration::ZERO, THIRTY);
        end(&mut retry, ms(100), Reason::NoHello);
        end(&mut retry, ms(1000), Reason::NoHello);
        assert_eq!(retry.datagram_cap(), DATAGRAM_CAPPED);
        assert!(retry.ended_on_routed(Reason::NoVideo, None));
        retry.lost(ms(2000));
        assert_eq!(retry.datagram_cap(), DATAGRAM_FULL);
        assert!(retry.tries_routed());

        // One unanswered offer before the loss and one after are not two in a row.
        let mut retry = Retry::new(Duration::ZERO, THIRTY);
        end(&mut retry, ms(100), Reason::NoHello);
        retry.lost(ms(1000));
        end(&mut retry, ms(2000), Reason::NoHello);
        assert_eq!(retry.datagram_cap(), DATAGRAM_FULL);

        // Nor are two binds that failed, final at the second in a row.
        let mut retry = Retry::new(Duration::ZERO, THIRTY);
        end(&mut retry, ms(100), Reason::BindFailed);
        retry.lost(ms(1000));
        let bind = end(&mut retry, ms(2000), Reason::BindFailed);
        assert!(matches!(bind, Next::Offer { .. }), "{bind:?}");
    }

    #[test]
    fn two_unanswered_attempts_in_a_row_and_path_mtu_lower_the_datagram_cap() {
        let mut retry = Retry::new(Duration::ZERO, THIRTY);
        end(&mut retry, ms(100), Reason::NoHello);
        end(&mut retry, ms(1000), Reason::LivenessTimeout);
        end(&mut retry, ms(2000), Reason::HandshakeTimeout);
        assert_eq!(retry.datagram_cap(), DATAGRAM_FULL, "not two in a row");
        end(&mut retry, ms(3000), Reason::NoHello);
        assert_eq!(retry.datagram_cap(), DATAGRAM_CAPPED);

        let mut retry = Retry::new(Duration::ZERO, THIRTY);
        let first = end(&mut retry, ms(100), Reason::PathMtu);
        assert!(matches!(first, Next::Offer { .. }));
        assert_eq!(retry.datagram_cap(), DATAGRAM_CAPPED);
    }

    #[test]
    fn a_refused_or_moved_attempt_counts_no_failure_and_no_offer_follows_another_closely() {
        let mut retry = Retry::new(Duration::ZERO, THIRTY);
        let limited = end(&mut retry, ms(1000), Reason::RateLimited);
        assert_eq!(offer_at(limited), ms(6000));
        assert_eq!(retry.expired(), FailReason::NoPresentation);
        // The wait after it is the schedule's first: the refusal was no end.
        let first = end(&mut retry, ms(6000), Reason::LivenessTimeout);
        assert_eq!(offer_at(first), ms(6150));

        retry.offered(ms(7000));
        assert_eq!(retry.moved(ms(7010), None), ms(7000) + OFFER_SPACING);
        retry.offered(ms(8000));
        assert_eq!(retry.moved(ms(9000), None), ms(9000), "at once");
        let second = end(&mut retry, ms(9000), Reason::LivenessTimeout);
        assert_eq!(offer_at(second), ms(9300), "the move was not counted");

        retry.offered(ms(10_000));
        let ending = retry.ended(ms(10_001), Reason::SessionEnding, None);
        assert_eq!(ending, Next::Wait);
    }
}
