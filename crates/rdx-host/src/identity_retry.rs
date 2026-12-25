//! Opening the host's identity again after it did not open as the host started.
//!
//! A host of any channel but development serves `direct` sessions only while it holds the
//! identity it signs them with (`direct_media::answers_direct_now`, docs/direct.md §22.1). An
//! identity that did not open as the host started, its store busy or not yet readable, would
//! otherwise keep such a host from serving them until it was started again. So the host opens
//! it again away from its loop, the first time [`FIRST_RETRY`] after the failure and each
//! time twice as long after the last, up to [`LONGEST_RETRY`], until it opens. Each retry
//! opens the store's identity through the same narrow open as the start, which takes no role
//! of the store, and says nothing when it fails: the start said it once.
//!
//! An identity the host let go of because the pairing store holds another key is not opened
//! again: that is a fault of the host's, which it says once.

use rdx_session::lan::HostIdentity;
use std::time::{Duration, Instant};
use tokio::sync::oneshot::{self, error::TryRecvError};

/// How long after the open that failed as the host started the first retry comes.
const FIRST_RETRY: Duration = Duration::from_secs(5);
/// The longest wait between two retries.
const LONGEST_RETRY: Duration = Duration::from_secs(300);
/// How long one open may wait for the store, as the open at the start does.
const OPEN_WAIT: Duration = Duration::from_secs(5);

/// What a host says once, in its own output, when a retry opened its identity. It names
/// nothing of this computer.
pub(crate) const OPENED: &str =
    "RDX opened this host's identity key after all: it signs its answers over Tailscale from here on.";

/// The retries of a host whose identity did not open as it started.
pub(crate) struct IdentityRetry {
    /// The wait before the next retry, from the end of the last.
    wait: Duration,
    /// When the next retry may start.
    due: Instant,
    /// The retry under way, when one is.
    opening: Option<oneshot::Receiver<Option<HostIdentity>>>,
}

impl IdentityRetry {
    /// The retries of a host whose identity did not open as it started, at `now`.
    pub(crate) fn after_failure(now: Instant) -> Self {
        Self {
            wait: FIRST_RETRY,
            due: now + FIRST_RETRY,
            opening: None,
        }
    }

    /// Takes the host loop's turn: the identity once a retry opened it, and nothing until
    /// then. Starts a retry when one is due, on a task of its own, so the loop never waits
    /// for the store. A retry that fails, or whose task ended without an answer, schedules
    /// the next.
    pub(crate) fn poll(&mut self) -> Option<HostIdentity> {
        let now = Instant::now();
        if let Some(opening) = &mut self.opening {
            match opening.try_recv() {
                Err(TryRecvError::Empty) => return None,
                Ok(Some(identity)) => {
                    self.opening = None;
                    return Some(identity);
                }
                Ok(None) | Err(TryRecvError::Closed) => self.failed(now),
            }
        }
        if self.is_due(now) {
            let (opened, opening) = oneshot::channel();
            tokio::spawn(async move {
                let until = tokio::time::Instant::now() + OPEN_WAIT;
                let _ = opened.send(HostIdentity::open_installed(until).await.ok());
            });
            self.opening = Some(opening);
        }
        None
    }

    /// Whether a retry may start at `now`: none is under way and its wait has passed.
    fn is_due(&self, now: Instant) -> bool {
        self.opening.is_none() && now >= self.due
    }

    /// The retry under way ended at `now` without the identity: the next waits twice as long
    /// as this one did, up to [`LONGEST_RETRY`].
    fn failed(&mut self, now: Instant) {
        self.opening = None;
        self.wait = (self.wait * 2).min(LONGEST_RETRY);
        self.due = now + self.wait;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first retry comes five seconds after the failed open of the start; each failed
    /// retry doubles the wait from its own end, up to five minutes, and none starts while
    /// one is under way.
    #[test]
    fn retries_wait_longer_after_each_failure_up_to_five_minutes() {
        let start = Instant::now();
        let mut retry = IdentityRetry::after_failure(start);
        assert!(!retry.is_due(start));
        assert!(!retry.is_due(start + Duration::from_millis(4_999)));
        assert!(retry.is_due(start + FIRST_RETRY));
        let mut ended = start + FIRST_RETRY;
        let mut waits = Vec::new();
        for _ in 0..8 {
            retry.failed(ended);
            let next = (1..=LONGEST_RETRY.as_secs())
                .map(Duration::from_secs)
                .find(|wait| retry.is_due(ended + *wait))
                .unwrap();
            assert!(!retry.is_due(ended + next - Duration::from_millis(1)));
            waits.push(next.as_secs());
            ended += next;
        }
        assert_eq!(waits, [10, 20, 40, 80, 160, 300, 300, 300]);
        let (_opened, opening) = oneshot::channel();
        retry.opening = Some(opening);
        assert!(!retry.is_due(ended + LONGEST_RETRY), "one under way");
    }
}
