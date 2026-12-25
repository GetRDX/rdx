//! What a surface says when the code its host opened last took no more pairing starts: why,
//! and how to open a new code. Nothing opens one by itself then, because whoever used the
//! starts up needed no code to do so.
use rdx_control::PairingLimit;

/// The command that resets the daily attempts, as a terminal that hosts names it.
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
pub const RESET_COMMAND: &str = "rdx host lan reset-attempts";

/// The line for `limit`. `new_code` is how this surface opens a new code ("Press Enter",
/// "Press c"), and `reset` how it runs the reset of the daily attempts.
pub fn line(limit: PairingLimit, new_code: &str, reset: &str) -> String {
    match limit {
        PairingLimit::Code => format!(
            "The pairing code's 5 attempts were used up, so no new code is shown by itself. {new_code} for a new one."
        ),
        PairingLimit::Daily => format!(
            "This host's 100 pairing attempts for 24 hours of hosting are used up, so pairing is paused and no new code is shown by itself. If the attempts were yours, run {reset}. {new_code} for a new code."
        ),
    }
}

/// When a terminal host that renews its pairing code by itself, the Windows one, asks its host
/// for the next code, and which kind of request that is.
#[cfg(any(test, all(target_os = "windows", feature = "windows-host-catalog")))]
pub mod schedule {
    use std::time::{Duration, Instant};

    /// A code lasts two minutes; the next one is asked for this long after one was shown.
    pub const RENEW_AFTER: Duration = Duration::from_secs(110);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Ask {
        /// The first code, or one the person asked for: asked for without a question first.
        Open,
        /// The replacement of a code that was shown, asked for only once the host says that
        /// its last code was not used up.
        Renew,
    }

    #[derive(Debug)]
    pub struct CodeSchedule {
        /// None while nothing is asked for again by itself.
        next_at: Option<Instant>,
        is_renewal: bool,
    }

    impl CodeSchedule {
        /// The first code is due at once.
        pub fn new(now: Instant) -> Self {
            Self {
                next_at: Some(now),
                is_renewal: false,
            }
        }

        /// The request that is due at `now`, if any.
        pub fn due(&self, now: Instant) -> Option<Ask> {
            let is_due = self.next_at.is_some_and(|at| now >= at);
            let ask = if self.is_renewal {
                Ask::Renew
            } else {
                Ask::Open
            };
            is_due.then_some(ask)
        }

        /// A code is on screen: its replacement is due shortly before it expires.
        pub fn shown(&mut self, now: Instant) {
            self.next_at = Some(now + RENEW_AFTER);
            self.is_renewal = true;
        }

        /// No code came: the same request is due again at `at`.
        pub fn retry_at(&mut self, at: Instant) {
            self.next_at = Some(at);
        }

        /// The host's last code was used up: nothing is asked for by itself until the person
        /// asks, since whoever used its starts needed no code to do so.
        pub fn limited(&mut self) {
            self.next_at = None;
            self.is_renewal = false;
        }

        /// The person asked for a new code.
        pub fn asked(&mut self, now: Instant) {
            self.next_at = Some(now);
            self.is_renewal = false;
        }

        /// The host closed or reopened LAN hosting, which takes back the code it gave, so the
        /// next one is due now. A used-up code still waits for the person.
        pub fn lan_turned(&mut self, now: Instant) {
            if self.next_at.is_some() {
                self.next_at = Some(now);
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A shown code is replaced by a renewal, which a used-up code stops: neither time nor
        /// a turn of LAN hosting asks again, and only the person's request does, as an `Open`.
        #[test]
        fn a_used_up_code_is_renewed_only_once_the_person_asks() {
            let start = Instant::now();
            let mut codes = CodeSchedule::new(start);
            assert_eq!(codes.due(start), Some(Ask::Open));
            codes.shown(start);
            assert_eq!(
                codes.due(start + RENEW_AFTER - Duration::from_secs(1)),
                None
            );
            let renewal = start + RENEW_AFTER;
            assert_eq!(codes.due(renewal), Some(Ask::Renew));
            // A renewal that failed is retried as one.
            codes.retry_at(renewal + Duration::from_secs(3));
            assert_eq!(
                codes.due(renewal + Duration::from_secs(3)),
                Some(Ask::Renew)
            );

            codes.limited();
            let later = renewal + RENEW_AFTER * 10;
            assert_eq!(codes.due(later), None);
            codes.lan_turned(later);
            assert_eq!(codes.due(later), None);
            codes.asked(later);
            assert_eq!(codes.due(later), Some(Ask::Open));
            codes.shown(later);
            assert_eq!(codes.due(later + RENEW_AFTER), Some(Ask::Renew));
            // A turn of LAN hosting owes the next code at once.
            codes.lan_turned(later + Duration::from_secs(5));
            assert_eq!(codes.due(later + Duration::from_secs(5)), Some(Ask::Renew));
        }
    }
}
