//! Pure decision logic for keeping listeners in step with the addresses the
//! host is allowed to serve. Eligibility (which addresses are desired) is
//! decided by the callers; this module only diffs and paces retries.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

const FIRST_RETRY: Duration = Duration::from_secs(3);
const MAX_RETRY: Duration = Duration::from_secs(30);

/// Consecutive failed Tailscale identity polls tolerated before the listener is
/// withdrawn. A single slow or failed `tailscale status` must not flap sockets.
pub(crate) const REFRESH_FAILURES_BEFORE_WITHDRAWAL: u32 = 3;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Plan<T> {
    pub open: Vec<T>,
    pub close: Vec<T>,
}

/// Diffs the desired address set against what is currently bound. Both outputs
/// are sorted and deduplicated so the result does not depend on input order.
pub(crate) fn plan<T: Ord + Clone>(desired: &[T], bound: &[T]) -> Plan<T> {
    let mut desired = desired.to_vec();
    desired.sort();
    desired.dedup();
    let mut bound = bound.to_vec();
    bound.sort();
    bound.dedup();
    Plan {
        open: desired
            .iter()
            .filter(|address| bound.binary_search(address).is_err())
            .cloned()
            .collect(),
        close: bound
            .iter()
            .filter(|address| desired.binary_search(address).is_err())
            .cloned()
            .collect(),
    }
}

/// Per-address exponential backoff for failed binds, so an address that cannot
/// be bound yet (interface still coming up) is retried quietly and boundedly.
#[derive(Debug)]
pub(crate) struct BindBackoff<T> {
    failures: BTreeMap<T, (u32, Instant)>,
}

impl<T> Default for BindBackoff<T> {
    fn default() -> Self {
        Self {
            failures: BTreeMap::new(),
        }
    }
}

impl<T: Ord + Clone> BindBackoff<T> {
    pub(crate) fn is_ready(&self, address: &T, now: Instant) -> bool {
        self.failures
            .get(address)
            .is_none_or(|(_, retry_at)| now >= *retry_at)
    }

    pub(crate) fn failed(&mut self, address: &T, now: Instant) {
        let attempts = self.failures.get(address).map_or(0, |(count, _)| *count);
        let delay = FIRST_RETRY
            .saturating_mul(1 << attempts.min(4))
            .min(MAX_RETRY);
        self.failures
            .insert(address.clone(), (attempts.saturating_add(1), now + delay));
    }

    pub(crate) fn succeeded(&mut self, address: &T) {
        self.failures.remove(address);
    }

    /// Forgets addresses that are no longer desired so a returning address
    /// starts with a fresh, immediate attempt.
    pub(crate) fn retain_desired(&mut self, desired: &[T]) {
        self.failures.retain(|address, _| desired.contains(address));
    }
}

/// Delay before the next attempt to establish a Tailscale listener from
/// scratch after `failures` consecutive failures.
pub(crate) fn tailnet_bind_retry(failures: u32) -> Duration {
    FIRST_RETRY
        .saturating_mul(1 << failures.min(2))
        .min(Duration::from_secs(12))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn address_appearing_after_start_is_opened() {
        let plan = plan(&[ip("192.0.2.1")], &[]);
        assert_eq!(plan.open, [ip("192.0.2.1")]);
        assert!(plan.close.is_empty());
    }

    #[test]
    fn address_disappearing_is_closed_and_nothing_else_changes() {
        let plan = plan(&[], &[ip("192.0.2.1")]);
        assert_eq!(plan.close, [ip("192.0.2.1")]);
        assert!(plan.open.is_empty());
    }

    #[test]
    fn changed_address_closes_old_and_opens_new() {
        let plan = plan(&[ip("198.51.100.9")], &[ip("198.51.100.5")]);
        assert_eq!(plan.open, [ip("198.51.100.9")]);
        assert_eq!(plan.close, [ip("198.51.100.5")]);
    }

    #[test]
    fn unchanged_set_is_a_no_op_regardless_of_order_or_duplicates() {
        let plan = plan(
            &[ip("2001:db8::1"), ip("192.0.2.1"), ip("192.0.2.1")],
            &[ip("192.0.2.1"), ip("2001:db8::1")],
        );
        assert!(plan.open.is_empty() && plan.close.is_empty());
    }

    #[test]
    fn flapping_sets_converge_to_the_latest_observation() {
        let mut bound: Vec<IpAddr> = Vec::new();
        for desired in [
            vec![ip("192.0.2.1"), ip("198.51.100.5")],
            vec![ip("198.51.100.5")],
            vec![],
            vec![ip("192.0.2.1")],
            vec![ip("192.0.2.1"), ip("198.51.100.6")],
        ] {
            let plan = plan(&desired, &bound);
            bound.retain(|address| !plan.close.contains(address));
            bound.extend(plan.open);
            bound.sort();
            let mut expected = desired.clone();
            expected.sort();
            assert_eq!(bound, expected);
        }
    }

    #[test]
    fn backoff_delays_grow_and_are_capped() {
        let start = Instant::now();
        let address = ip("192.0.2.1");
        let mut backoff = BindBackoff::default();
        assert!(backoff.is_ready(&address, start));
        let mut delays = Vec::new();
        for _ in 0..8 {
            backoff.failed(&address, start);
            let delay = backoff.failures[&address].1 - start;
            assert!(!backoff.is_ready(&address, start));
            assert!(backoff.is_ready(&address, start + delay));
            delays.push(delay);
        }
        assert_eq!(delays[0], Duration::from_secs(3));
        assert!(delays.windows(2).all(|pair| pair[0] <= pair[1]));
        assert_eq!(*delays.last().unwrap(), MAX_RETRY);
    }

    #[test]
    fn success_and_disappearance_reset_backoff() {
        let now = Instant::now();
        let (first, second) = (ip("192.0.2.1"), ip("192.0.2.2"));
        let mut backoff = BindBackoff::default();
        backoff.failed(&first, now);
        backoff.failed(&second, now);
        backoff.succeeded(&first);
        assert!(backoff.is_ready(&first, now));
        backoff.retain_desired(&[first]);
        assert!(backoff.is_ready(&second, now));
    }

    #[test]
    fn tailnet_bind_retry_is_bounded() {
        assert_eq!(tailnet_bind_retry(0), Duration::from_secs(3));
        assert_eq!(tailnet_bind_retry(1), Duration::from_secs(6));
        assert_eq!(tailnet_bind_retry(2), Duration::from_secs(12));
        assert_eq!(tailnet_bind_retry(u32::MAX), Duration::from_secs(12));
    }
}
