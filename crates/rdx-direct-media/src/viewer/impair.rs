//! The `impair` fault of the viewer endpoint (quality controls §14): from a chosen time on, the datagrams the
//! endpoint receives and those it sends pass through the simulator's [`Link`] with one of its named profiles.
//!
//! A v2 viewer sends only to the host's offered addresses, so a proxy cannot sit in its path; the link sits in the
//! endpoint instead, between its socket and its engine. It runs on the endpoint's own clock ([`now_us`]) and the
//! receive thread's timer: nothing sleeps, and the precision of a delivery is the precision of that thread's
//! wait, which is below a millisecond on Apple platforms and Linux and about a millisecond on Windows (a
//! high-resolution timer there; about 16 ms on a Windows without one).
//!
//! What it does not impair: the version 2 probe sockets (the attempt's address choice and upgrade probing),
//! which are not the attempt's media path.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::MutexGuard;

use super::{Callbacks, Shared};
use crate::sim::{Impairment, Link};
use crate::time::now_us;

/// What the link is told for a datagram's endpoints. The endpoint's socket is connected to one peer, so the link
/// has no use for the pair, and a real address is not kept in it.
const NO_ADDRESS: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);

/// The two directions draw from their own streams, the same on every run.
const INCOMING_SEED: u64 = 0x1a9e_0001;
const OUTGOING_SEED: u64 = 0x1a9e_0002;

/// One impaired link per direction, in force from `start_us` on the endpoint's clock. The links' own time is
/// the time since `start_us`, so a profile's windows (`ratestep`'s 20 s to 40 s) count from the start.
pub(super) struct Impair {
    start_us: i64,
    incoming: Link,
    outgoing: Link,
}

impl Impair {
    pub(super) fn new(start_us: i64, impairment: Impairment) -> Self {
        Self {
            start_us,
            incoming: Link::new(impairment.clone(), INCOMING_SEED),
            outgoing: Link::new(impairment, OUTGOING_SEED),
        }
    }

    /// Whether the datagrams at `now` go through the links.
    fn is_active(&self, now: i64) -> bool {
        now >= self.start_us
    }

    /// The links' time at `now`.
    fn link_time(&self, now: i64) -> i64 {
        now - self.start_us
    }

    /// Hands a datagram received at `now` to the link. False when the link is not in force yet: it is the
    /// caller's to handle as it would without the fault.
    pub(super) fn receive(&mut self, now: i64, datagram: &[u8]) -> bool {
        if !self.is_active(now) {
            return false;
        }
        let at = self.link_time(now);
        self.incoming
            .send(at, NO_ADDRESS, NO_ADDRESS, datagram.to_vec());
        true
    }

    /// Hands datagrams the endpoint sends at `now` to the link. False when the link is not in force yet.
    pub(super) fn send(&mut self, now: i64, datagrams: &[Vec<u8>]) -> bool {
        if !self.is_active(now) {
            return false;
        }
        let at = self.link_time(now);
        for datagram in datagrams {
            self.outgoing
                .send(at, NO_ADDRESS, NO_ADDRESS, datagram.clone());
        }
        true
    }

    /// The datagrams received that the link releases by `now`, in arrival order, each with the time on the
    /// endpoint's clock at which the link scheduled its release.
    pub(super) fn due_incoming(&mut self, now: i64) -> Vec<(i64, Vec<u8>)> {
        let until = self.link_time(now);
        let mut due = Vec::new();
        // One scheduled time at a time: `deliver` does not say when each datagram was due.
        while let Some(at) = self.incoming.next_delivery().filter(|at| *at <= until) {
            let arrival = self.start_us + at;
            due.extend(
                released(self.incoming.deliver(at))
                    .into_iter()
                    .map(|bytes| (arrival, bytes)),
            );
        }
        due
    }

    /// The datagrams sent that the link releases by `now`, in order.
    pub(super) fn due_outgoing(&mut self, now: i64) -> Vec<Vec<u8>> {
        let at = self.link_time(now);
        released(self.outgoing.deliver(at))
    }

    /// Everything still held on the way out, whatever its time: the endpoint is ending, and a CLOSE held back by
    /// the link must still reach the host.
    pub(super) fn drain_outgoing(&mut self) -> Vec<Vec<u8>> {
        released(self.outgoing.deliver(i64::MAX))
    }

    /// The earliest time on the endpoint's clock at which either link releases a datagram.
    pub(super) fn next_due(&self) -> Option<i64> {
        [self.incoming.next_delivery(), self.outgoing.next_delivery()]
            .into_iter()
            .flatten()
            .min()
            .map(|at| self.start_us + at)
    }
}

fn released(due: Vec<(SocketAddr, SocketAddr, Vec<u8>)>) -> Vec<Vec<u8>> {
    due.into_iter().map(|(_, _, bytes)| bytes).collect()
}

impl Shared {
    /// Whether `set_impair` was ever called. Without it every path here returns before the mutex is taken, so a
    /// development build that sets no fault pays an atomic load per datagram and nothing more.
    fn is_impair_armed(&self) -> bool {
        self.impair_armed.load(Ordering::Acquire)
    }

    pub(super) fn arm_impair(&self, impair: Impair) {
        *self.impair_lock() = Some(impair);
        self.impair_armed.store(true, Ordering::Release);
    }

    fn impair_lock(&self) -> MutexGuard<'_, Option<Impair>> {
        self.impair
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Whether the link took a datagram received at `now`; it comes back from [`Self::release_impaired`].
    pub(super) fn impair_receive(&self, now: i64, datagram: &[u8]) -> bool {
        if !self.is_impair_armed() {
            return false;
        }
        self.impair_lock()
            .as_mut()
            .is_some_and(|impair| impair.receive(now, datagram))
    }

    /// Whether the link took datagrams the endpoint sends at `now`. The ones it releases at once go out here, and
    /// the receive thread is woken for the others.
    pub(super) fn impair_send(&self, now: i64, datagrams: &[Vec<u8>]) -> bool {
        if !self.is_impair_armed() {
            return false;
        }
        let (due, is_held) = {
            let mut guard = self.impair_lock();
            let Some(impair) = guard.as_mut() else {
                return false;
            };
            if !impair.send(now, datagrams) {
                return false;
            }
            (impair.due_outgoing(now), impair.next_due().is_some())
        };
        // The lock is let go before the socket is written to.
        self.send_to_socket(&due);
        if is_held {
            self.waker.wake();
        }
        true
    }

    pub(super) fn impair_next_due(&self) -> Option<i64> {
        if !self.is_impair_armed() {
            return None;
        }
        self.impair_lock().as_ref().and_then(Impair::next_due)
    }

    /// The receive thread's turn: sends what the link releases on the way out, and gives the engine what it
    /// releases on the way in, each as arrived when the link scheduled it.
    pub(super) fn release_impaired(&self, callbacks: &mut Callbacks) {
        if !self.is_impair_armed() {
            return;
        }
        let now = now_us();
        let (incoming, outgoing) = match self.impair_lock().as_mut() {
            Some(impair) => (impair.due_incoming(now), impair.due_outgoing(now)),
            None => return,
        };
        self.send_to_socket(&outgoing);
        for (arrival, mut datagram) in incoming {
            self.run(
                |engine| engine.on_datagram(now, arrival, &mut datagram),
                Some(callbacks),
            );
        }
    }

    /// The receive thread's last act: what the link still holds on the way out is sent.
    pub(super) fn drain_impaired(&self) {
        if !self.is_impair_armed() {
            return;
        }
        let held = match self.impair_lock().as_mut() {
            Some(impair) => impair.drain_outgoing(),
            None => return,
        };
        self.send_to_socket(&held);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consts::MS;

    const SECOND: i64 = 1_000_000;
    const PACKET: usize = 1200;

    fn burst(link: &mut Impair, now: i64, count: usize) {
        for _ in 0..count {
            assert!(link.receive(now, &[0u8; PACKET]));
        }
    }

    /// Bytes released by the way in, every millisecond from `from` to `until`, as (time, bytes so far).
    fn drained(link: &mut Impair, from: i64, until: i64) -> Vec<(i64, usize)> {
        let mut total = 0;
        (from..=until)
            .step_by(MS as usize)
            .map(|now| {
                total += link
                    .due_incoming(now)
                    .iter()
                    .map(|d| d.1.len())
                    .sum::<usize>();
                (now, total)
            })
            .collect()
    }

    /// Before its start the link takes nothing: the datagram is the endpoint's to handle as before. From the
    /// start on it takes every one.
    #[test]
    fn a_link_takes_datagrams_only_from_its_start() {
        let mut link = Impair::new(5 * SECOND, Impairment::clean());
        assert!(!link.receive(5 * SECOND - 1, &[1; 10]));
        assert!(!link.send(5 * SECOND - 1, &[vec![1; 10]]));
        assert_eq!(link.next_due(), None);
        assert!(link.receive(5 * SECOND, &[1; 10]));
        assert!(link.send(5 * SECOND, &[vec![1; 10]]));
    }

    /// The §14 `rate8` profile: 8 Mbps, a 100 ms queue. Offered 480 kB at once, the link releases no more than
    /// 8 Mbps allows by any millisecond (one packet over for the one in service), keeps releasing at about that
    /// rate, and drops what its queue cannot hold.
    #[test]
    fn a_rate8_link_releases_no_faster_than_8_mbps() {
        let mut link = Impair::new(0, Impairment::named("rate8").unwrap());
        burst(&mut link, 0, 400);
        let released = drained(&mut link, 0, 300 * MS);
        for (now, bytes) in &released {
            assert!(*bytes <= (*now as usize) + PACKET, "{bytes} bytes by {now}");
        }
        let (_, by_50_ms) = released[50];
        assert!(by_50_ms >= 45_000, "{by_50_ms} bytes by 50 ms");
        let (_, in_all) = *released.last().unwrap();
        assert!(
            (90_000..=105_000).contains(&in_all),
            "{in_all} of 480000 bytes in all"
        );
    }

    /// A profile's windows count from the fault's start: `ratestep` is at 50 Mbps for its first 20 s, whenever
    /// that is on the endpoint's clock.
    #[test]
    fn a_profiles_time_counts_from_the_start() {
        let start = 30 * SECOND;
        let mut link = Impair::new(start, Impairment::named("ratestep").unwrap());
        burst(&mut link, start + 5 * SECOND, 80);
        let released = drained(&mut link, start + 5 * SECOND, start + 5 * SECOND + 30 * MS);
        let (_, bytes) = *released.last().unwrap();
        assert_eq!(
            bytes,
            80 * PACKET,
            "96 kB leave in 16 ms at 50 Mbps, and would take 96 ms at 8 Mbps"
        );
    }

    /// A datagram the link releases is given to the engine with the time the link scheduled, not the time of the
    /// turn that found it due: the receive thread may be late, and the engine's delay and jitter estimates read
    /// the arrival.
    #[test]
    fn a_released_datagram_carries_the_time_the_link_scheduled() {
        let start = SECOND;
        let delayed = Impairment {
            delay_us: 20 * MS,
            ..Impairment::clean()
        };
        let mut link = Impair::new(start, delayed);
        assert!(link.receive(start, &[1]));
        assert!(link.receive(start + 5 * MS, &[2]));
        assert_eq!(
            link.due_incoming(start + 90 * MS),
            vec![(start + 20 * MS, vec![1]), (start + 25 * MS, vec![2])]
        );
    }

    /// The way out has a link of its own: a delay holds a sent datagram until it is due, on the endpoint's clock,
    /// and does not touch the way in. What the link still holds when the endpoint ends is sent then.
    #[test]
    fn sent_datagrams_wait_out_the_delay_and_the_rest_leave_at_the_end() {
        let start = 2 * SECOND;
        let delayed = Impairment {
            delay_us: 20 * MS,
            ..Impairment::clean()
        };
        let mut link = Impair::new(start, delayed);
        assert!(link.send(start, &[vec![1], vec![2]]));
        assert!(link.due_outgoing(start + 19 * MS).is_empty());
        assert_eq!(link.next_due(), Some(start + 20 * MS));
        assert!(link.due_incoming(start + 100 * MS).is_empty());
        assert_eq!(link.due_outgoing(start + 20 * MS), vec![vec![1], vec![2]]);

        assert!(link.send(start + SECOND, &[vec![3]]));
        assert_eq!(link.drain_outgoing(), vec![vec![3]]);
        assert_eq!(link.next_due(), None);
    }

    /// An unknown profile is an error and changes nothing: a typo never leaves a run unimpaired without saying so.
    #[test]
    fn an_unknown_profile_is_refused_and_leaves_the_endpoint_alone() {
        let endpoint =
            crate::viewer::ViewerEndpoint::new(0, Box::new(|_| {}), Box::new(|_, _| {})).unwrap();
        assert_eq!(
            endpoint.set_impair(0, "rate9"),
            Err(crate::viewer::DmError::InvalidArgument)
        );
        assert!(endpoint.shared.impair_lock().is_none());
        assert_eq!(endpoint.set_impair(0, "rate8"), Ok(()));
        assert!(endpoint.shared.impair_lock().is_some());
    }

    /// A start in the past puts the link that far into its profile, as a later attempt of a session-clocked
    /// impairment needs: `ratestep` set 25 s in is already in its 8 Mbps window.
    #[test]
    fn a_link_can_start_in_the_past() {
        let endpoint =
            crate::viewer::ViewerEndpoint::new(0, Box::new(|_| {}), Box::new(|_, _| {})).unwrap();
        let (before, started_ms) = (now_us(), -25_000);
        endpoint.set_impair_from(started_ms, "ratestep").unwrap();
        let after = now_us();
        let start = endpoint.shared.impair_lock().as_ref().unwrap().start_us;
        assert!(
            (before + started_ms * MS..=after + started_ms * MS).contains(&start),
            "{start} outside {before}..{after} - 25 s"
        );
        assert_eq!(
            endpoint.set_impair_from(started_ms, "rate9"),
            Err(crate::viewer::DmError::InvalidArgument)
        );
    }

    /// `after_ms` counts from the call, on the endpoint's clock.
    #[test]
    fn the_link_starts_after_the_given_milliseconds() {
        let endpoint =
            crate::viewer::ViewerEndpoint::new(0, Box::new(|_| {}), Box::new(|_, _| {})).unwrap();
        let (before, after_ms) = (now_us(), 7_500);
        endpoint.set_impair(after_ms, "bursty3").unwrap();
        let after = now_us();
        let start = endpoint.shared.impair_lock().as_ref().unwrap().start_us;
        assert!(
            (before + after_ms as i64 * MS..=after + after_ms as i64 * MS).contains(&start),
            "{start} outside {before}..{after} + {after_ms} ms"
        );
    }
}
