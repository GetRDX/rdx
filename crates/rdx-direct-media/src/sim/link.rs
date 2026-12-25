//! An impaired one-way link (§16.4): random and Gilbert-Elliott burst loss, reordering, duplication, delay and
//! jitter, a rate limit with a drop-tail queue, a datagram-size ceiling and a black hole by predicate.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use crate::rng::Rng;

/// Gilbert-Elliott burst loss: transition probabilities per packet and the loss probability in the bad state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GilbertElliott {
    pub good_to_bad: f64,
    pub bad_to_good: f64,
    pub loss_in_bad: f64,
}

/// Periodic link blackouts (a Wi-Fi radio off channel or deferring): windows in which the link holds every packet
/// and releases them in order when the window ends. Window n starts at n × period plus an offset within
/// ±offset_us and lasts hold_min_us to hold_max_us, drawn from `seed` and n alone, so both directions built from
/// one profile (one radio) share their windows, in the simulator and through the UDP proxy alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Blackouts {
    pub period_us: i64,
    pub offset_us: i64,
    pub hold_min_us: i64,
    pub hold_max_us: i64,
    pub seed: u64,
}

impl Blackouts {
    /// The build Mac's Wi-Fi uplink as measured: 80-95 ms holds every 515-535 ms.
    pub fn awdl(seed: u64) -> Self {
        Self {
            period_us: 525_000,
            offset_us: 5_000,
            hold_min_us: 80_000,
            hold_max_us: 95_000,
            seed,
        }
    }

    /// Window `n`: [start, end).
    fn window(&self, n: i64) -> (i64, i64) {
        let mut rng = Rng::new(self.seed ^ (n as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let offset = rng.below((2 * self.offset_us + 1) as usize) as i64 - self.offset_us;
        let hold =
            self.hold_min_us + rng.below((self.hold_max_us - self.hold_min_us + 1) as usize) as i64;
        let start = n * self.period_us + offset;
        (start, start + hold)
    }

    /// The first time at or after `at` outside every window. Windows never overlap: offsets and holds stay well
    /// inside a period.
    pub fn release(&self, at: i64) -> i64 {
        let n = at.div_euclid(self.period_us);
        for candidate in [n, n + 1] {
            let (start, end) = self.window(candidate);
            if (start..end).contains(&at) {
                return end;
            }
        }
        at
    }
}

/// A window in which the link runs at another rate than `Impairment::rate_bps`: [from_us, until_us) of simulator
/// time runs at `rate_bps`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateStep {
    pub from_us: i64,
    pub until_us: i64,
    pub rate_bps: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Impairment {
    pub loss: f64,
    pub burst: Option<GilbertElliott>,
    pub reorder: f64,
    pub reorder_delay_us: i64,
    pub duplicate: f64,
    pub delay_us: i64,
    pub jitter_us: i64,
    pub rate_bps: Option<u64>,
    pub rate_step: Option<RateStep>,
    pub queue_bytes: usize,
    pub ceiling: Option<usize>,
    pub blackouts: Option<Blackouts>,
}

impl Impairment {
    pub fn clean() -> Self {
        Self::default()
    }

    pub fn random(loss: f64) -> Self {
        Self {
            loss,
            ..Self::default()
        }
    }

    /// 3 % average loss in bursts (mean burst about 4 packets).
    pub fn bursty() -> Self {
        Self {
            burst: Some(GilbertElliott {
                good_to_bad: 0.0103,
                bad_to_good: 0.25,
                loss_in_bad: 0.75,
            }),
            ..Self::default()
        }
    }

    pub fn reordering(probability: f64) -> Self {
        Self {
            reorder: probability,
            reorder_delay_us: 1_000,
            ..Self::default()
        }
    }

    pub fn duplicating(probability: f64) -> Self {
        Self {
            duplicate: probability,
            ..Self::default()
        }
    }

    pub fn rate_limited(rate_bps: u64) -> Self {
        Self {
            rate_bps: Some(rate_bps),
            queue_bytes: (rate_bps / 8 / 20) as usize,
            ..Self::default()
        }
    }

    /// A bottleneck of `rate_bps` with `queue_ms` of queue at that rate (§14 `rate8`, `rate3`).
    pub fn bottleneck(rate_bps: u64, queue_ms: u64) -> Self {
        Self {
            rate_bps: Some(rate_bps),
            queue_bytes: (rate_bps / 8 * queue_ms / 1_000) as usize,
            ..Self::default()
        }
    }

    /// 50 Mbps that drops to 8 Mbps from 20 s to 40 s of simulator time (§14 `ratestep`); the queue is 100 ms
    /// of the slow rate, so the committed backlog never outlasts the cut by more than 100 ms.
    pub fn ratestep() -> Self {
        Self {
            rate_step: Some(RateStep {
                from_us: 20_000_000,
                until_us: 40_000_000,
                rate_bps: 8_000_000,
            }),
            queue_bytes: Self::bottleneck(8_000_000, 100).queue_bytes,
            ..Self::bottleneck(50_000_000, 100)
        }
    }

    /// 30 ms of jitter at 400 Mbps (§14 `jitter30`): `jitter1` with a wider spread.
    pub fn jitter30() -> Self {
        Self {
            jitter_us: 30_000,
            ..Self::jitter1()
        }
    }

    /// A Tailscale relay path (§14 `relay`): 60 ms delay, 10 ms jitter, 8 Mbps with a 100 ms queue, 0.5 % loss.
    pub fn relay() -> Self {
        Self {
            loss: 0.005,
            delay_us: 60_000,
            jitter_us: 10_000,
            ..Self::bottleneck(8_000_000, 100)
        }
    }

    /// The nightly bench's first poor link: 150 ms RTT (75 ms each way, as the profile impairs both directions),
    /// 2 % random loss and a 2 Mbps bottleneck with a 100 ms queue.
    pub fn poor150() -> Self {
        Self {
            loss: 0.02,
            delay_us: 75_000,
            ..Self::bottleneck(2_000_000, 100)
        }
    }

    /// The nightly bench's second poor link: 300 ms RTT (150 ms each way) and 5 % random loss, no rate cap.
    pub fn poor300() -> Self {
        Self {
            loss: 0.05,
            delay_us: 150_000,
            ..Self::default()
        }
    }

    /// The link rate in force at simulator time `at`, if the link is rate limited.
    fn rate_at(&self, at: i64) -> Option<u64> {
        let base = self.rate_bps?;
        Some(match self.rate_step {
            Some(step) if (step.from_us..step.until_us).contains(&at) => step.rate_bps,
            _ => base,
        })
    }

    /// The measured Wi-Fi uplink (§16.4): 2 ms delay, 0.3 ms jitter, 350 Mbps with an 8 MB queue, no loss, and
    /// blackouts of 80-95 ms every 515-535 ms.
    pub fn awdl() -> Self {
        Self {
            delay_us: 2_000,
            jitter_us: 300,
            rate_bps: Some(350_000_000),
            queue_bytes: 8_000_000,
            blackouts: Some(Blackouts::awdl(0xa11d)),
            ..Self::default()
        }
    }

    /// 1 ms of jitter at 400 Mbps (§16.4).
    pub fn jitter1() -> Self {
        Self {
            delay_us: 2_000,
            jitter_us: 1_000,
            rate_bps: Some(400_000_000),
            queue_bytes: 4_000_000,
            ..Self::default()
        }
    }

    /// `name` of the bench profiles: clean, loss1, loss5, bursty3, reorder1, duplicate1, rate30 (a 50 ms
    /// queue), rate30deep (a 2 MB queue, as §16.4's large key frame case), awdl, jitter1 and the quality profiles of
    /// §14: rate8, rate3, ratestep, jitter30 and relay, and the nightly bench's poor150 and poor300.
    pub fn named(name: &str) -> Option<Self> {
        Some(match name {
            "clean" => Self::clean(),
            "loss1" => Self::random(0.01),
            "loss5" => Self::random(0.05),
            "bursty3" => Self::bursty(),
            "reorder1" => Self::reordering(0.01),
            "duplicate1" => Self::duplicating(0.01),
            "rate30" => Self::rate_limited(30_000_000),
            "rate30deep" => Self {
                queue_bytes: 2_000_000,
                ..Self::rate_limited(30_000_000)
            },
            "awdl" => Self::awdl(),
            "jitter1" => Self::jitter1(),
            "rate8" => Self::bottleneck(8_000_000, 100),
            "rate3" => Self::bottleneck(3_000_000, 100),
            "ratestep" => Self::ratestep(),
            "jitter30" => Self::jitter30(),
            "relay" => Self::relay(),
            "poor150" => Self::poor150(),
            "poor300" => Self::poor300(),
            _ => return None,
        })
    }
}

/// Decides whether a packet is black-holed; sees the packet's clear header and its length.
pub type BlackHole = Box<dyn FnMut(&[u8]) -> bool + Send>;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LinkStats {
    pub sent: u64,
    pub delivered: u64,
    pub dropped: u64,
    pub queue_drops: u64,
}

pub struct Link {
    pub impairment: Impairment,
    rng: Rng,
    in_bad_state: bool,
    busy_until: i64,
    last_delivery: i64,
    in_flight: BTreeMap<(i64, u64), (SocketAddr, SocketAddr, Vec<u8>)>,
    sequence: u64,
    pub black_hole: Option<BlackHole>,
    pub stats: LinkStats,
}

impl Link {
    pub fn new(impairment: Impairment, seed: u64) -> Self {
        Self {
            impairment,
            rng: Rng::new(seed),
            in_bad_state: false,
            busy_until: i64::MIN / 2,
            last_delivery: i64::MIN / 2,
            in_flight: BTreeMap::new(),
            sequence: 0,
            black_hole: None,
            stats: LinkStats::default(),
        }
    }

    fn lost(&mut self) -> bool {
        if let Some(burst) = self.impairment.burst {
            let flip = if self.in_bad_state {
                burst.bad_to_good
            } else {
                burst.good_to_bad
            };
            if self.rng.chance(flip) {
                self.in_bad_state = !self.in_bad_state;
            }
            if self.in_bad_state && self.rng.chance(burst.loss_in_bad) {
                return true;
            }
        }
        self.impairment.loss > 0.0 && self.rng.chance(self.impairment.loss)
    }

    /// Sends one datagram from `source` to `destination` at `now`.
    pub fn send(&mut self, now: i64, source: SocketAddr, destination: SocketAddr, bytes: Vec<u8>) {
        self.stats.sent += 1;
        let blocked = self.black_hole.as_mut().is_some_and(|hole| hole(&bytes));
        let too_big = self
            .impairment
            .ceiling
            .is_some_and(|ceiling| bytes.len() > ceiling);
        if blocked || too_big || self.lost() {
            self.stats.dropped += 1;
            return;
        }
        let blackouts = self.impairment.blackouts;
        let released = |at: i64| blackouts.map_or(at, |blackouts| blackouts.release(at));
        let mut departure = released(now);
        if let Some(queued_rate) = self.impairment.rate_at(now) {
            let start = released(self.busy_until.max(now));
            // A packet is serialized at the rate in force when its turn starts; the backlog ahead of it is
            // sized at the rate in force now.
            let rate = self.impairment.rate_at(start).unwrap_or(queued_rate);
            let backlog_bytes = ((start - now) as u128 * queued_rate as u128 / 8_000_000) as usize;
            if backlog_bytes + bytes.len() > self.impairment.queue_bytes.max(bytes.len()) {
                self.stats.queue_drops += 1;
                self.stats.dropped += 1;
                return;
            }
            departure = start + (bytes.len() as i64 * 8 * 1_000_000) / rate as i64;
            self.busy_until = departure;
        }
        let jitter = if self.impairment.jitter_us > 0 {
            self.rng.below(self.impairment.jitter_us as usize) as i64
        } else {
            0
        };
        let mut arrival = (departure + self.impairment.delay_us + jitter).max(self.last_delivery);
        if self.impairment.reorder > 0.0 && self.rng.chance(self.impairment.reorder) {
            arrival += self.impairment.reorder_delay_us;
        } else {
            self.last_delivery = arrival;
        }
        let copies =
            if self.impairment.duplicate > 0.0 && self.rng.chance(self.impairment.duplicate) {
                2
            } else {
                1
            };
        for copy in 0..copies {
            self.sequence += 1;
            self.in_flight.insert(
                (arrival + copy, self.sequence),
                (source, destination, bytes.clone()),
            );
        }
    }

    pub fn next_delivery(&self) -> Option<i64> {
        self.in_flight.keys().next().map(|(at, _)| *at)
    }

    /// Every datagram due by `now`, in arrival order: (source, destination, bytes).
    pub fn deliver(&mut self, now: i64) -> Vec<(SocketAddr, SocketAddr, Vec<u8>)> {
        let mut due = Vec::new();
        while let Some(entry) = self.in_flight.first_entry() {
            if entry.key().0 > now {
                break;
            }
            due.push(entry.remove());
        }
        self.stats.delivered += due.len() as u64;
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(port: u16) -> SocketAddr {
        SocketAddr::from(([192, 0, 2, 1], port))
    }

    #[test]
    fn rate_limit_serializes_and_drops_beyond_the_queue() {
        let mut link = Link::new(
            Impairment {
                rate_bps: Some(8_000_000),
                queue_bytes: 4000,
                ..Impairment::default()
            },
            1,
        );
        for _ in 0..5 {
            link.send(0, address(1), address(2), vec![0; 1000]);
        }
        assert_eq!(
            link.stats.queue_drops, 1,
            "the fifth 1000-byte packet overflows a 4000-byte queue"
        );
        assert_eq!(link.next_delivery(), Some(1000));
        assert_eq!(link.deliver(3999).len(), 3);
        assert_eq!(link.deliver(4000).len(), 1);
    }

    /// Blackouts hold packets and release them in order at the window's end; every window lies in its period.
    #[test]
    fn blackouts_hold_and_release_in_order() {
        let blackouts = Blackouts::awdl(5);
        let mut previous_start = None;
        for n in 1..200 {
            let (start, end) = blackouts.window(n);
            assert!((80_000..=95_000).contains(&(end - start)));
            if let Some(previous) = previous_start {
                assert!((515_000..=535_000).contains(&(start - previous)), "{n}");
            }
            previous_start = Some(start);
            assert_eq!(blackouts.release(start), end);
            assert_eq!(blackouts.release(end - 1), end);
            assert_eq!(blackouts.release(end), end);
            assert_eq!(blackouts.release(start - 1), start - 1);
        }
        let (start, end) = blackouts.window(3);
        let mut link = Link::new(
            Impairment {
                blackouts: Some(blackouts),
                ..Impairment::default()
            },
            1,
        );
        for (step, fill) in (0..5u8).enumerate() {
            link.send(
                start + step as i64 * 1_000,
                address(1),
                address(2),
                vec![fill; 10],
            );
        }
        assert!(link.deliver(end - 1).is_empty(), "held through the window");
        let released: Vec<u8> = link
            .deliver(end + 10)
            .iter()
            .map(|(_, _, bytes)| bytes[0])
            .collect();
        assert_eq!(released, [0, 1, 2, 3, 4]);
        let mut other = Link::new(Impairment::awdl(), 99);
        let mut same = Link::new(Impairment::awdl(), 7);
        let (start, _) = Impairment::awdl().blackouts.unwrap().window(1_000);
        other.send(start + 1, address(1), address(2), vec![0; 10]);
        same.send(start + 1, address(2), address(1), vec![0; 10]);
        assert_eq!(
            other.next_delivery().map(|at| at > start + 80_000),
            same.next_delivery().map(|at| at > start + 80_000),
            "both directions share the windows"
        );
    }

    #[test]
    fn loss_rates_are_close_to_the_profile() {
        for (impairment, expected) in [
            (Impairment::random(0.05), 0.05),
            (Impairment::bursty(), 0.03),
        ] {
            let mut link = Link::new(impairment, 7);
            for _ in 0..200_000 {
                link.send(0, address(1), address(2), vec![0; 10]);
            }
            let rate = link.stats.dropped as f64 / link.stats.sent as f64;
            assert!(
                (rate - expected).abs() < expected * 0.25,
                "{rate} vs {expected}"
            );
        }
    }

    #[test]
    fn ceiling_black_hole_and_duplicates() {
        let mut link = Link::new(
            Impairment {
                ceiling: Some(100),
                duplicate: 1.0,
                ..Impairment::default()
            },
            3,
        );
        link.black_hole = Some(Box::new(|bytes| bytes[0] == 9));
        link.send(0, address(1), address(2), vec![0; 101]);
        link.send(0, address(1), address(2), vec![9; 10]);
        link.send(0, address(1), address(2), vec![1; 10]);
        assert_eq!(link.deliver(10).len(), 2, "one packet, duplicated");
        assert_eq!(link.stats.dropped, 2);
    }

    /// Sends `count` 1500-byte packets at once; returns how many the queue took and when the last one leaves.
    fn burst_into(profile: &str, count: usize) -> (usize, i64) {
        burst_through(Impairment::named(profile).unwrap(), count)
    }

    fn burst_through(impairment: Impairment, count: usize) -> (usize, i64) {
        let mut link = Link::new(impairment, 1);
        for _ in 0..count {
            link.send(0, address(1), address(2), vec![0; 1500]);
        }
        let accepted = count - link.stats.queue_drops as usize;
        assert_eq!(link.deliver(i64::MAX).len(), accepted);
        (accepted, link.busy_until)
    }

    #[test]
    fn rate8_and_rate3_hold_a_hundred_milliseconds_of_queue() {
        assert_eq!(burst_into("rate8", 100), (66, 99_000), "100 KB at 8 Mbps");
        assert_eq!(burst_into("rate3", 100), (25, 100_000), "37.5 KB at 3 Mbps");
    }

    /// Arrival offsets of packets sent 50 ms apart (beyond any jitter, so none is held back to keep order), and
    /// the link's drop count.
    fn spaced_arrivals(profile: &str, count: i64) -> (Vec<i64>, u64) {
        let mut link = Link::new(Impairment::named(profile).unwrap(), 7);
        let mut offsets = Vec::new();
        for n in 0..count {
            let now = n * 50_000;
            link.send(now, address(1), address(2), vec![0; 10]);
            if let Some(at) = link.next_delivery() {
                offsets.push(at - now);
                link.deliver(at);
            }
        }
        (offsets, link.stats.dropped)
    }

    #[test]
    fn relay_delays_jitters_and_loses_half_a_percent() {
        let (offsets, dropped) = spaced_arrivals("relay", 200_000);
        let rate = dropped as f64 / 200_000.0;
        assert!((rate - 0.005).abs() < 0.001_25, "{rate}");
        assert!(offsets
            .iter()
            .all(|offset| (60_000..70_100).contains(offset)));
        let spread = offsets.iter().max().unwrap() - offsets.iter().min().unwrap();
        assert!(spread > 8_000, "jitter spans most of 10 ms: {spread}");
        assert_eq!(
            burst_into("relay", 100),
            (66, 99_000),
            "8 Mbps, 100 ms queue"
        );
    }

    #[test]
    fn poor150_delays_75_ms_loses_2_percent_and_holds_100_ms_of_queue_at_2_mbps() {
        let (offsets, dropped) = spaced_arrivals("poor150", 200_000);
        let rate = dropped as f64 / 200_000.0;
        assert!((rate - 0.02).abs() < 0.005, "{rate}");
        assert!(
            offsets
                .iter()
                .all(|offset| (75_000..75_100).contains(offset)),
            "75 ms each way plus the 40 us a 10-byte packet takes at 2 Mbps"
        );
        let lossless = Impairment {
            loss: 0.0,
            ..Impairment::named("poor150").unwrap()
        };
        assert_eq!(
            burst_through(lossless, 100),
            (16, 96_000),
            "25 KB of queue holds 16 packets of 1500 bytes, 6 ms each at 2 Mbps"
        );
    }

    #[test]
    fn poor300_delays_150_ms_loses_5_percent_and_has_no_rate_cap() {
        let (offsets, dropped) = spaced_arrivals("poor300", 200_000);
        let rate = dropped as f64 / 200_000.0;
        assert!((rate - 0.05).abs() < 0.012_5, "{rate}");
        assert!(
            offsets.iter().all(|offset| *offset == 150_000),
            "150 ms each way and no serialization time"
        );
        let lossless = Impairment {
            loss: 0.0,
            ..Impairment::named("poor300").unwrap()
        };
        assert_eq!(
            burst_through(lossless, 100).0,
            100,
            "a burst is all accepted"
        );
    }

    #[test]
    fn jitter30_spreads_arrivals_over_thirty_milliseconds_without_loss() {
        let (offsets, dropped) = spaced_arrivals("jitter30", 20_000);
        assert_eq!(dropped, 0);
        assert!(offsets
            .iter()
            .all(|offset| (2_000..32_100).contains(offset)));
        let spread = offsets.iter().max().unwrap() - offsets.iter().min().unwrap();
        assert!(spread > 25_000, "{spread}");
    }

    /// How long a 1500-byte packet sent at `at` takes to leave a fresh `ratestep` link.
    fn ratestep_serialization(at: i64) -> i64 {
        let mut link = Link::new(Impairment::named("ratestep").unwrap(), 1);
        link.send(at, address(1), address(2), vec![0; 1500]);
        link.next_delivery().unwrap() - at
    }

    #[test]
    fn ratestep_drops_to_8_mbps_from_20_s_to_40_s() {
        assert_eq!(ratestep_serialization(0), 240, "50 Mbps");
        assert_eq!(ratestep_serialization(19_999_999), 240);
        assert_eq!(
            ratestep_serialization(20_000_000),
            1_500,
            "8 Mbps from 20 s"
        );
        assert_eq!(ratestep_serialization(39_999_999), 1_500);
        assert_eq!(
            ratestep_serialization(40_000_000),
            240,
            "50 Mbps again at 40 s"
        );
    }

    /// 20 Mbps offered fits the 50 Mbps phases and overflows the queue only while the link is at 8 Mbps.
    #[test]
    fn ratestep_overflows_only_inside_the_slow_window() {
        let mut link = Link::new(Impairment::named("ratestep").unwrap(), 1);
        let drops_until = |link: &mut Link, from: i64, until: i64| {
            let mut now = from;
            while now < until {
                link.send(now, address(1), address(2), vec![0; 1500]);
                link.deliver(now);
                now += 600;
            }
            link.stats.queue_drops
        };
        assert_eq!(drops_until(&mut link, 0, 20_000_000), 0);
        let slow = drops_until(&mut link, 20_000_000, 40_000_000);
        assert!(slow > 0, "overflow in the slow window");
        // Packets queued at 8 Mbps keep their slow departures, so the last drops come just after the return.
        let drained = drops_until(&mut link, 40_000_000, 40_300_000);
        assert_eq!(
            drops_until(&mut link, 40_300_000, 41_000_000),
            drained,
            "no drops once the slow backlog has drained"
        );
    }
}
