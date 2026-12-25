//! Round-5 transport scenarios (§16.4): the link profiles measured on the owner's network and the busy and text
//! workloads of the latency bench, run on the fake-clock world.

use super::link::Impairment;
use super::world::{
    host_address, lan_host_address, viewer_address, FakeInterfaces, SimDisplay, World,
};
use crate::consts::*;
use crate::fec::frame_ratio;
use crate::host::engine::{EngineConfig, HostEngine};
use crate::host::BottleneckCut;
use crate::reason::Reason;
use crate::rng::Rng;
use crate::v2::{PathClass, PathEntry};
use crate::viewer::engine::{State, ViewerEngine};

/// One direction pair of impairments.
#[derive(Clone)]
pub(crate) struct Profile {
    pub v2h: Impairment,
    pub h2v: Impairment,
}

fn wired_link(rate_bps: u64, queue_bytes: usize, jitter_us: i64) -> Impairment {
    Impairment {
        delay_us: 400,
        jitter_us,
        rate_bps: Some(rate_bps),
        queue_bytes,
        ..Impairment::default()
    }
}

fn delay_only(delay_us: i64) -> Impairment {
    Impairment {
        delay_us,
        ..Impairment::default()
    }
}

/// `awdl`, `jitter1`, `wired-real`, `bneck100`, `loss1`, `bursty3`, and the round-6 capacity-limited wired paths
/// `rate600` and `rate300` (§16.4).
pub(crate) fn profile(name: &str) -> Profile {
    let (v2h, h2v) = match name {
        // One radio: both directions hold in the same windows.
        "awdl" => (Impairment::awdl(), Impairment::awdl()),
        "jitter1" => (delay_only(2_000), Impairment::jitter1()),
        "wired-real" => (delay_only(400), wired_link(400_000_000, 4_000_000, 100)),
        "bneck100" => (delay_only(400), wired_link(100_000_000, 1_500_000, 50)),
        "loss1" => (
            delay_only(400),
            Impairment {
                loss: 0.01,
                ..wired_link(950_000_000, 2_000_000, 50)
            },
        ),
        "bursty3" => (
            delay_only(400),
            Impairment {
                burst: Impairment::bursty().burst,
                ..wired_link(950_000_000, 2_000_000, 50)
            },
        ),
        // The owner's wired path delivered 494-650 Mbps from a connected socket at an 893 Mbps send rate.
        "rate600" => (delay_only(400), wired_link(600_000_000, 2_000_000, 50)),
        "rate300" => (delay_only(400), wired_link(300_000_000, 1_000_000, 50)),
        other => panic!("unknown profile {other}"),
    };
    Profile { v2h, h2v }
}

pub(crate) const PROFILES: [&str; 8] = [
    "awdl",
    "jitter1",
    "wired-real",
    "bneck100",
    "loss1",
    "bursty3",
    "rate600",
    "rate300",
];

/// The two datagram sizes of §3.8: the simulated host address's class picks one.
pub(crate) const DATAGRAM_SIZES: [u16; 2] = [DATAGRAM_LAN, DATAGRAM_DEFAULT];

/// The latency bench's workloads (docs/latency.md) at a 120 Hz capture.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Workload {
    /// A moving band: rate-controlled frames at the target, a change every 533 ms of 206 kB p50, 498 kB p90, and
    /// key frames of BUSY_KEY_BYTES.
    Busy,
    /// A still text page: a few captures a second of 3 kB, and a 603 kB change every 533 ms.
    Text,
    /// A screen at rest: one capture of 3 kB every STILL_CAPTURE_EVERY, and one for each key frame asked for.
    Still,
    /// The bench's full-screen text flip alone: a 603 kB change every 533 ms, and one capture for each key frame
    /// asked for, each only while the encoder is idle, so no capture ever waits behind an encode.
    Flip,
}

impl Workload {
    pub fn name(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Text => "text",
            Self::Still => "still",
            Self::Flip => "flip",
        }
    }
}

const CAPTURE_INTERVAL: i64 = 8_333;
/// The busy screen's key frame at the capture's full size: the hardware encoder's on a clean link (975-981 kB at the
/// rerun host's fit of 1920x1080, docs/latency.md, the issue #169 rerun's `rate8` diagnosis). Under the constrained
/// quantiser cap the model's factor of 0.45 makes it 441 kB; the hardware's that completed under that cap were
/// 402-416 kB, and those it lost on `rate8` larger. Until then the model's was 400 kB, 180 kB under the cap, which
/// completed at 7 Mbps in about 210 ms where the hardware's needed most of 500 ms.
pub(super) const BUSY_KEY_BYTES: f64 = 980_000.0;
/// The host's per-datagram send call: send() on a connected socket measured 12-17 µs on the owner's build Mac at
/// pace 900 (round 6). Without it every shard of a burst would leave at one instant, and the completing burst's
/// serialization at the bottleneck would read as excess on every sample.
const SEND_COST: i64 = 15;
const CHANGE_INTERVAL: i64 = 533 * MS;
/// Five captures in every two seconds: few enough that the p90 of their encode times is the slowest of them.
const STILL_CAPTURE_EVERY: i64 = 48 * CAPTURE_INTERVAL;
const SAMPLE_INTERVAL: i64 = 100 * MS;

#[derive(Debug, Default)]
pub(crate) struct Report {
    pub loss_events: u64,
    pub recover_requests: u64,
    pub forced_keys: u64,
    pub probe_pings: u64,
    /// The most PINGs within any second.
    pub pings_per_second: usize,
    pub pace_min: u64,
    pub pace_mean: f64,
    /// When the run began presenting: the time of `paces[0]`.
    pub started_at: i64,
    /// The pace every SAMPLE_INTERVAL from presenting on.
    pub paces: Vec<u64>,
    /// Mean pace from the first bottleneck cut on; the whole run's mean without a cut.
    pub pace_mean_after_cut: f64,
    pub constrained_ms: u64,
    /// Parity bytes over media bytes sent.
    pub parity_ratio: f64,
    pub p_level_max: f64,
    pub target_max: u32,
    pub decode_resyncs: u64,
    /// Change → first delivered frame carrying it, ms.
    pub latency: Vec<f64>,
    pub failed: bool,
    /// Bottleneck cuts during the run.
    pub cut_count: u64,
    /// The cuts with the non-key FEC ratio when they were reported (HostStats keeps 16, so a sample period with
    /// more cuts than that loses the oldest).
    pub cuts: Vec<(BottleneckCut, f64)>,
}

/// What happened to the frames one attempt admitted in a span: each delivered frame's admission → delivery time, the
/// frames never delivered (lost, or dropped while the viewer waited for a key frame), and the longest time without a
/// delivery.
#[derive(Debug, Default)]
pub(crate) struct Delivery {
    pub admitted: usize,
    pub undelivered: usize,
    /// Admission → delivery of every delivered frame, ms.
    pub latency: Vec<f64>,
    pub longest_gap_ms: f64,
}

impl Delivery {
    pub fn percentile(&self, q: f64) -> f64 {
        percentile(&self.latency, q)
    }
}

fn percentile(values: &[f64], q: f64) -> f64 {
    let mut sorted = values.to_vec();
    if sorted.is_empty() {
        return f64::NAN;
    }
    sorted.sort_by(f64::total_cmp);
    sorted[((sorted.len() - 1) as f64 * q).round() as usize]
}

/// The key frames the host admitted from `from` to `until`.
pub(crate) fn key_frames(world: &World, from: i64, until: i64) -> u64 {
    let admitted = world.admitted.iter();
    admitted
        .filter(|(at, _, key, ..)| *key && (from..until).contains(at))
        .count() as u64
}

/// The frames the host admitted from `from` to `until`, and what the viewer did with them by the time the world
/// stands at now. Each attempt's frame ids start at 1, so a frame is matched only with a delivery made after its
/// attempt's first admission and before the next attempt's.
pub(crate) fn delivery(world: &World, from: i64, until: i64) -> Delivery {
    let starts: Vec<i64> = world
        .admitted
        .iter()
        .filter(|(_, id, ..)| *id == 1)
        .map(|(at, ..)| *at)
        .collect();
    let mut report = Delivery::default();
    for (admitted_at, id, ..) in &world.admitted {
        if !(from..until).contains(admitted_at) {
            continue;
        }
        let begun = starts.partition_point(|at| at <= admitted_at);
        let ends = starts.get(begun).copied().unwrap_or(i64::MAX);
        report.admitted += 1;
        let delivered = world
            .delivered
            .iter()
            .find(|(at, delivered, _)| (*admitted_at..ends).contains(at) && delivered == id);
        match delivered {
            Some((at, ..)) => report.latency.push((at - admitted_at) as f64 / 1000.0),
            None => report.undelivered += 1,
        }
    }
    let times: Vec<i64> = world
        .delivered
        .iter()
        .map(|(at, ..)| *at)
        .filter(|at| (from..until).contains(at))
        .collect();
    report.longest_gap_ms = times
        .windows(2)
        .map(|pair| (pair[1] - pair[0]) as f64 / 1000.0)
        .fold(0.0, f64::max);
    report
}

impl Report {
    pub fn percentile(&self, q: f64) -> f64 {
        percentile(&self.latency, q)
    }

    /// Seconds from presenting until the pace first reached `pace_bps`, None when it never did.
    pub fn seconds_to_reach(&self, pace_bps: u64) -> Option<f64> {
        self.paces
            .iter()
            .position(|pace| *pace >= pace_bps)
            .map(|index| (index as i64 * SAMPLE_INTERVAL) as f64 / SECOND as f64)
    }

    /// The first time at or after `after` the pace, sampled every SAMPLE_INTERVAL, stood at or above `pace_bps`; None
    /// when it never did.
    pub fn reached_after(&self, pace_bps: u64, after: i64) -> Option<i64> {
        let times = (0..).map(|index: i64| self.started_at + index * SAMPLE_INTERVAL);
        times
            .zip(&self.paces)
            .find(|(at, pace)| *at >= after && **pace >= pace_bps)
            .map(|(at, _)| at)
    }

    /// The paces sampled at or after `from`.
    pub fn paces_from(&self, from: i64) -> &[u64] {
        let skipped =
            ((from - self.started_at).max(0) as u64).div_ceil(SAMPLE_INTERVAL as u64) as usize;
        &self.paces[skipped.min(self.paces.len())..]
    }

    /// The pace at the last sample.
    pub fn pace_last(&self) -> u64 {
        self.paces.last().copied().unwrap_or(0)
    }
}

/// The next frame's size and whether a capture happens, for `workload`.
fn shape_frame(world: &mut World, rng: &mut Rng, workload: Workload, is_change: bool) {
    shape_frame_at(world, rng, workload, is_change, 1.0, MAX_QP_CONSTRAINED);
}

/// `shape_frame` for a capture of `area` times the bench's pixels, under a constrained cap of `constrained_qp`.
fn shape_frame_at(
    world: &mut World,
    rng: &mut Rng,
    workload: Workload,
    is_change: bool,
    area: f64,
    constrained_qp: u8,
) {
    // Under the constrained QP cap the encoder's change frames come out smaller.
    let scale = if world.max_qp() == constrained_qp {
        0.45 * area
    } else {
        area
    };
    match workload {
        Workload::Busy => {
            let sigma = (498.0f64 / 206.0).ln() / 1.2816;
            let normal = (-2.0 * rng.unit().max(1e-9).ln()).sqrt()
                * (2.0 * std::f64::consts::PI * rng.unit()).cos();
            let target = world.encoder_bps() as f64;
            let per_frame = target * world.encoder.encode_interval() as f64 / 8e6;
            world.encoder.p_bytes = if is_change {
                ((206_000.0 * (sigma * normal).exp() * scale) as usize)
                    .min(world.encoder.max_change_bytes)
            } else {
                per_frame.max(500.0) as usize
            };
            world.encoder.key_bytes = (4.0 * per_frame).max(BUSY_KEY_BYTES * scale) as usize;
            world.encoder.silent = false;
        }
        Workload::Text => {
            let capture = is_change || world.encoder.force_key || rng.chance(10.0 / 120.0);
            world.encoder.silent = !capture;
            world.encoder.p_bytes = if is_change {
                (603_000.0 * scale) as usize
            } else {
                3_000
            };
            world.encoder.key_bytes = (650_000.0 * scale) as usize;
        }
        Workload::Still => {
            // Open for one of the encoder's capture intervals, whatever frame-rate cap it is under, and once for a
            // key frame: nothing on the screen changes while it is encoded and sent.
            let is_due = world.now % STILL_CAPTURE_EVERY < world.encoder.frame_interval;
            let capture = is_due || (world.encoder.force_key && !world.encoder.is_busy());
            world.encoder.silent = !capture;
            world.encoder.p_bytes = 3_000;
            world.encoder.key_bytes = (650_000.0 * scale) as usize;
        }
        Workload::Flip => {
            // A change that comes while an encode runs or a capture waits stays on the screen until the encoder is
            // idle (`drive`).
            let capture = (is_change || world.encoder.force_key) && !world.encoder.is_busy();
            world.encoder.silent = !capture;
            world.encoder.p_bytes = (603_000.0 * scale) as usize;
            world.encoder.key_bytes = (650_000.0 * scale) as usize;
        }
    }
}

/// Runs `workload` over `profile` for `seconds` after presenting, at DATAGRAM_DEFAULT.
pub(crate) fn run(profile: &Profile, workload: Workload, seed: u64, seconds: i64) -> Report {
    run_at(profile, workload, seed, seconds, DATAGRAM_DEFAULT)
}

/// Runs `workload` over `profile` for `seconds` after presenting, towards a host address whose class gives
/// `datagram_size` (§3.8), and so its pace ceiling (§7.3).
pub(crate) fn run_at(
    profile: &Profile,
    workload: Workload,
    seed: u64,
    seconds: i64,
    datagram_size: u16,
) -> Report {
    let mut rng = Rng::new(seed ^ 0xabcdef);
    let host = if datagram_size == DATAGRAM_LAN {
        lan_host_address()
    } else {
        host_address()
    };
    let mut world = World::with_host(seed, profile.v2h.clone(), profile.h2v.clone(), host);
    world.encoder.frame_interval = CAPTURE_INTERVAL;
    world.encoder.p_bytes = 3_000;
    world.host_send_cost_us = SEND_COST;
    world.present();
    let start = world.now;
    let until = start + seconds * SECOND;
    let host0 = world.host.stats(start);
    let viewer0 = world.viewer.counters.clone();
    let resyncs0 = world.decoder.backlog_resyncs;
    let mut changes: Vec<i64> = Vec::new();
    let (mut next_change, mut next_sample) = (start + SAMPLE_INTERVAL, start);
    let (mut paces, mut report) = (Vec::new(), Report::default());
    report.started_at = start;
    let mut first_cut_sample = None;
    while world.now < until {
        let is_change = world.now >= next_change;
        shape_frame(&mut world, &mut rng, workload, is_change);
        if is_change {
            changes.push(world.now);
            next_change += CHANGE_INTERVAL;
        }
        if world.now >= next_sample {
            let stats = world.host.stats(world.now);
            paces.push(stats.pace_bps);
            report.target_max = report.target_max.max(stats.bitrate_bps);
            let p_level = world.host.attempt().map_or(0.0, |a| a.p_level(world.now));
            report.p_level_max = report.p_level_max.max(p_level);
            let new = (stats.bottleneck_cuts - host0.bottleneck_cuts - report.cut_count) as usize;
            let fresh = stats.bottlenecks.len().saturating_sub(new);
            for cut in &stats.bottlenecks[fresh..] {
                report.cuts.push((*cut, frame_ratio(p_level, false, 1)));
            }
            report.cut_count = stats.bottleneck_cuts - host0.bottleneck_cuts;
            if stats.bottleneck_cuts > 0 && first_cut_sample.is_none() {
                first_cut_sample = Some(paces.len() - 1);
            }
            next_sample += SAMPLE_INTERVAL;
        }
        world.run_for(CAPTURE_INTERVAL);
        if world.state() != State::Presenting {
            report.failed = true;
            break;
        }
    }
    world.run_for(SECOND / 2);
    let host = world.host.stats(world.now);
    let viewer = &world.viewer.counters;
    report.loss_events = viewer.loss_events - viewer0.loss_events;
    report.recover_requests = viewer.recover_requests - viewer0.recover_requests;
    report.probe_pings = viewer.probe_pings - viewer0.probe_pings;
    report.forced_keys = host.forced_key_frames - host0.forced_key_frames;
    report.constrained_ms = host.constrained_ms - host0.constrained_ms;
    report.decode_resyncs = world.decoder.backlog_resyncs - resyncs0;
    let parity = host.parity_bytes - host0.parity_bytes;
    let media = (host.bytes - host0.bytes).saturating_sub(parity);
    report.parity_ratio = parity as f64 / media.max(1) as f64;
    report.pace_min = paces.iter().copied().min().unwrap_or(0);
    let mean = |paces: &[u64]| paces.iter().sum::<u64>() as f64 / paces.len().max(1) as f64;
    report.pace_mean = mean(&paces);
    report.pace_mean_after_cut = mean(&paces[first_cut_sample.unwrap_or(0)..]);
    report.paces = paces;
    let pings: Vec<i64> = world
        .ping_times()
        .into_iter()
        .filter(|at| *at >= start)
        .collect();
    report.pings_per_second = most_within(&pings, SECOND);
    for change in changes {
        // The change shows in the first delivered frame accepted at or after it (a recovery key frame included).
        let first_id = world.accepted.partition_point(|at| *at < change) as u32 + 1;
        if let Some((at, _, _)) = world.delivered.iter().find(|(_, id, _)| *id >= first_id) {
            report.latency.push((*at - change) as f64 / 1000.0);
        }
    }
    report
}

/// The bench's capture on the HiDPI viewer, which the busy and text workloads' sizes were measured at.
pub(crate) const BENCH_DISPLAY: SimDisplay = SimDisplay {
    native: (2560, 1600),
    fit: (2560, 1600),
    rate_hz: 120,
    interval: CAPTURE_INTERVAL,
};

/// A presenting `quality` session on `display` towards a host address whose class gives `datagram_size`, with
/// `request` applied.
pub(crate) fn quality_world(
    profile: &Profile,
    seed: u64,
    datagram_size: u16,
    display: SimDisplay,
    request: rdx_input::quality::Request,
) -> World {
    let host = if datagram_size == DATAGRAM_LAN {
        lan_host_address()
    } else {
        host_address()
    };
    let mut world = World::with_host(seed, profile.v2h.clone(), profile.h2v.clone(), host);
    world.host_send_cost_us = SEND_COST;
    world.encoder.p_bytes = 3_000;
    world.enable_quality(display);
    let now = world.now;
    world.host.set_quality(now, request);
    world.present();
    world
}

/// The binding of a simulated version 2 session's admitted connection.
pub(crate) const SESSION_BINDING: [u8; 32] = [0xb1; 32];

/// A version 2 `quality` session on `display` over `profile`, as the RDX app makes one: the host lists one wired
/// address, the viewer offers the full datagram cap, `request` is applied and the first offer made, which nothing
/// has answered yet. The session runs its workload from the first frame on, as a real one does, and its attempts
/// follow the viewer's retry ladder ([`drive_with_retries`]).
pub(crate) fn quality_session(
    profile: &Profile,
    seed: u64,
    display: SimDisplay,
    request: rdx_input::quality::Request,
) -> World {
    let mut world = World::new(seed, profile.v2h.clone(), profile.h2v.clone());
    world.standalone = true;
    let input: std::sync::Arc<dyn crate::host::HostInputSink> = world.sink.clone();
    world.host = HostEngine::standalone(
        EngineConfig {
            enabled: true,
            allow_loopback: false,
            encoders: crate::CodecSet::H264_ONLY,
        },
        Some(input),
    );
    world.host.set_binding(SESSION_BINDING).expect("binding");
    let address = lan_host_address().ip();
    world.interfaces = FakeInterfaces(vec![address]);
    world.eligible = vec![(address, viewer_address(0).ip())];
    world.viewer = ViewerEngine::standalone(true, false);
    let wired = PathEntry {
        class: PathClass::Wired,
        address,
    };
    world.host.set_paths(world.now, &[wired]).expect("the list");
    world.run_for(0);
    world.host_send_cost_us = SEND_COST;
    world.enable_quality(display);
    let now = world.now;
    world.host.set_quality(now, request);
    world.offer_standalone(SESSION_BINDING, DATAGRAM_LAN);
    world
}

/// The next attempt of a [`quality_session`]: the offer of a new viewer endpoint, as a retry makes it.
pub(crate) fn offer_again(world: &mut World) {
    world.new_standalone_viewer();
    world.offer_standalone(SESSION_BINDING, DATAGRAM_LAN);
}

/// The native viewer's retry ladder (`rdx-viewer-core`, `retry.rs`): the wait before the offer that follows the
/// first, second, ... consecutive end of an attempt, and RETRY_LONGEST_DELAY after every later one. An attempt that
/// presented for RETRY_HEALTHY_AFTER starts the ladder over, and the session fails once RETRY_NO_PRESENTATION
/// passes without an attempt presenting, counted from its start or from the end of the last attempt that presented.
const RETRY_DELAYS: [i64; 5] = [150 * MS, 300 * MS, 600 * MS, 1200 * MS, 2400 * MS];
const RETRY_LONGEST_DELAY: i64 = 4 * SECOND;
const RETRY_HEALTHY_AFTER: i64 = 10 * SECOND;
pub(crate) const RETRY_NO_PRESENTATION: i64 = 30 * SECOND;
/// A host that answered `rate_limited` gives back one offer in this long; no two offers go out closer than
/// RETRY_OFFER_SPACING.
const RETRY_RATE_LIMITED_WAIT: i64 = 5 * SECOND;
const RETRY_OFFER_SPACING: i64 = 150 * MS;

/// What a session's attempts did under the retry ladder.
#[derive(Debug, Default)]
pub(crate) struct Attempts {
    /// When the session's first attempt to present began presenting.
    pub first_presented_at: Option<i64>,
    /// When each attempt that ended did, and its reason.
    pub ended: Vec<(i64, crate::reason::Reason)>,
    /// When the attempt in force at the end began presenting; None when it was not presenting then.
    pub presenting_since: Option<i64>,
    /// RETRY_NO_PRESENTATION passed without an attempt presenting: the session failed.
    pub failed: bool,
}

/// Drives `workload` on a `quality` world until `until`, its attempts following the viewer's retry ladder: an
/// attempt that ends is followed, after the ladder's wait, by the offer of a new viewer endpoint. Frames scale
/// with the capture's pixels, and `each` runs after every capture interval.
pub(crate) fn drive_with_retries(
    world: &mut World,
    rng: &mut Rng,
    workload: Workload,
    priority: u8,
    until: i64,
    mut each: impl FnMut(&mut World),
) -> Attempts {
    let mut attempts = Attempts::default();
    let (mut quiet_since, mut ends_in_a_row) = (world.now, 0usize);
    let mut next_offer: Option<i64> = None;
    drive(world, rng, workload, priority, until, |world| {
        each(world);
        let now = world.now;
        match (world.state(), next_offer) {
            (State::Presenting, _) => {
                let since = *attempts.presenting_since.get_or_insert(now);
                attempts.first_presented_at.get_or_insert(since);
            }
            (state, None) if state.is_terminal() => {
                attempts.ended.push((now, world.viewer.reason));
                if let Some(since) = attempts.presenting_since.take() {
                    quiet_since = now;
                    if now - since >= RETRY_HEALTHY_AFTER {
                        ends_in_a_row = 0;
                    }
                }
                let delay = match world.viewer.reason {
                    // The host held the offer back and counted nothing against the session.
                    Reason::RateLimited => RETRY_RATE_LIMITED_WAIT,
                    Reason::Superseded => 0,
                    _ => {
                        let delay = RETRY_DELAYS
                            .get(ends_in_a_row)
                            .copied()
                            .unwrap_or(RETRY_LONGEST_DELAY);
                        ends_in_a_row += 1;
                        delay
                    }
                };
                next_offer = Some(now + delay.max(RETRY_OFFER_SPACING));
            }
            (_, Some(at)) if now >= at => {
                next_offer = None;
                offer_again(world);
            }
            _ => {}
        }
        let is_quiet = attempts.presenting_since.is_none();
        if is_quiet && now - quiet_since >= RETRY_NO_PRESENTATION {
            attempts.failed = true;
            return false;
        }
        true
    });
    attempts
}

/// Drives `workload` on a `quality` world until `until` or until the attempt stops presenting; frames scale with
/// the capture's pixels. Returns whether it presented throughout.
pub(crate) fn drive_quality(
    world: &mut World,
    rng: &mut Rng,
    workload: Workload,
    priority: u8,
    until: i64,
    mut each: impl FnMut(&mut World),
) -> bool {
    drive(world, rng, workload, priority, until, |world| {
        each(world);
        world.state() == State::Presenting
    })
}

/// Shapes the workload's frames every capture interval until `until`, or until `each` returns false; returns
/// whether it never did.
fn drive(
    world: &mut World,
    rng: &mut Rng,
    workload: Workload,
    priority: u8,
    until: i64,
    mut each: impl FnMut(&mut World) -> bool,
) -> bool {
    let reference = {
        let display = world.display.expect("a quality world");
        f64::from(display.native.0) * f64::from(display.native.1)
    };
    let constrained_qp = QUALITY_MAX_QP[usize::from(priority.min(4))].1;
    let mut next_change = world.now + SAMPLE_INTERVAL;
    // A display slower than the workload's 120 Hz captures at fewer intervals than the workload shapes: a change, or
    // a capture, that came between two of its captures stays on the screen until the next one.
    let (mut change_waits, mut capture_waits) = (false, false);
    while world.now < until {
        let is_due = world.now >= next_change;
        let is_change = is_due || change_waits;
        let area = f64::from(world.encoder.width) * f64::from(world.encoder.height) / reference;
        shape_frame_at(world, rng, workload, is_change, area, constrained_qp);
        if capture_waits {
            world.encoder.silent = false;
        }
        if is_due {
            next_change += CHANGE_INTERVAL;
        }
        let captures = world.encoder.captures;
        world.run_for(CAPTURE_INTERVAL);
        let is_taken = world.encoder.captures > captures;
        change_waits = is_change && !is_taken;
        capture_waits = !world.encoder.silent && !is_taken;
        if !each(world) {
            return false;
        }
    }
    true
}

/// The most items of sorted `times` within any window of `span`.
pub(crate) fn most_within(times: &[i64], span: i64) -> usize {
    (0..times.len())
        .map(|first| times[first..].partition_point(|at| *at < times[first] + span))
        .max()
        .unwrap_or(0)
}

/// One line per run, for the sweep's raw output.
pub(crate) fn line(profile: &str, workload: Workload, seed: u64, report: &Report) -> String {
    line_at(profile, workload, seed, DATAGRAM_DEFAULT, report)
}

/// One line per run at `datagram_size`, for the sweep's raw output.
pub(crate) fn line_at(
    profile: &str,
    workload: Workload,
    seed: u64,
    datagram_size: u16,
    report: &Report,
) -> String {
    format!(
        "SWEEP {profile:<10} {:<4} size={datagram_size} seed={seed} loss_ev={} recover={} fkeys={} probes={} \
         pings_1s={} pace_mean={:.0} pace_min={} pace_last={} pace_after_cut={:.0} constr_s={:.1} parity={:.3} \
         p_level_max={:.4} target_max={:.1} resyncs={} cuts={} failed={} lat_n={} p50={:.1} p90={:.1} p99={:.1}",
        workload.name(),
        report.loss_events,
        report.recover_requests,
        report.forced_keys,
        report.probe_pings,
        report.pings_per_second,
        report.pace_mean / 1e6,
        report.pace_min / 1_000_000,
        report.pace_last() / 1_000_000,
        report.pace_mean_after_cut / 1e6,
        report.constrained_ms as f64 / 1000.0,
        report.parity_ratio,
        report.p_level_max,
        report.target_max as f64 / 1e6,
        report.decode_resyncs,
        report.cut_count,
        report.failed,
        report.latency.len(),
        report.percentile(0.5),
        report.percentile(0.9),
        report.percentile(0.99),
    )
}
