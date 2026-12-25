//! Round-5 §16.4 cases: link blackouts and jitter read as neither loss nor a bottleneck, a real tail loss is found by
//! the probe PING or the backstop, and a real 100 Mbps bottleneck is still detected.

use super::link::{Impairment, RateStep};
use super::scenarios::{self, profile, Report, Workload, DATAGRAM_SIZES, PROFILES};
use super::world::*;
use crate::consts::*;
use crate::rng::Rng;
use crate::viewer::engine::State;
use crate::wire;

fn seed(label: &str) -> u64 {
    Rng::from_env(label).next_u64()
}

const WORKLOADS: [Workload; 2] = [Workload::Busy, Workload::Text];

fn run(name: &str, workload: Workload, seconds: i64) -> Report {
    let label = format!("{name}-{}", workload.name());
    let seed = seed(&label);
    let report = scenarios::run(&profile(name), workload, seed, seconds);
    eprintln!("{}", scenarios::line(name, workload, seed, &report));
    report
}

/// §7.6, §7.2, §7.3: 80-95 ms uplink holds every 515-535 ms declare no loss, cut no pace and cost no parity.
#[test]
fn awdl_blackouts_declare_no_loss() {
    for workload in WORKLOADS {
        let report = run("awdl", workload, 8);
        let what = workload.name();
        assert!(!report.failed, "{what}");
        assert_eq!(report.loss_events, 0, "{what}");
        assert_eq!(report.recover_requests, 0, "{what}");
        assert_eq!(report.forced_keys, 0, "{what}");
        assert!(
            report.pace_min >= 270_000_000,
            "{what}: {}",
            report.pace_min
        );
        assert_eq!(report.constrained_ms, 0, "{what}");
        assert!(
            report.parity_ratio <= 0.2,
            "{what}: {}",
            report.parity_ratio
        );
        assert!(report.p_level_max < 0.001, "{what}: {}", report.p_level_max);
        assert!(
            report.pings_per_second <= 40,
            "{what}: {}",
            report.pings_per_second
        );
    }
}

/// §7.3: 1 ms of jitter neither cuts the pace nor constrains the path, whatever target the workload reaches.
#[test]
fn jitter_keeps_pace() {
    for workload in WORKLOADS {
        let report = run("jitter1", workload, 8);
        let what = workload.name();
        assert!(!report.failed, "{what}");
        assert!(
            report.pace_min >= 270_000_000,
            "{what}: {}",
            report.pace_min
        );
        assert_eq!(report.constrained_ms, 0, "{what}");
        assert!(report.cuts.is_empty(), "{what}: {:?}", report.cuts);
        eprintln!(
            "jitter1 {what}: bitrate target reached {} bps",
            report.target_max
        );
    }
}

/// §7.3, §7.7: a real 100 Mbps bottleneck still brings the pace down from 300 Mbps and constrains the path.
/// Up-probes of × 1.25 above the bottleneck are expected, so the mean is taken from the first cut on.
#[test]
fn bottleneck_100mbps_still_detected() {
    for workload in WORKLOADS {
        let report = run("bneck100", workload, 12);
        let what = workload.name();
        assert!(!report.failed, "{what}");
        assert!(!report.cuts.is_empty(), "{what}: cut");
        assert!(
            (80e6..=120e6).contains(&report.pace_mean_after_cut),
            "{what}: {}",
            report.pace_mean_after_cut
        );
        assert!(report.constrained_ms > 0, "{what}");
    }
}

fn run_at(name: &str, workload: Workload, seconds: i64, datagram_size: u16) -> Report {
    let label = format!("{name}-{}-{datagram_size}", workload.name());
    let seed = seed(&label);
    let report = scenarios::run_at(&profile(name), workload, seed, seconds, datagram_size);
    eprintln!(
        "{}",
        scenarios::line_at(name, workload, seed, datagram_size, &report)
    );
    report
}

/// §7.3 round 6: on a 600 Mbps wired path the up-probe lets the pace reach the path within 10 s, under the busy
/// stream and under sparse full-screen text alike: 0.9 × 600 Mbps at 1400-byte datagrams, the 400 Mbps ceiling at
/// 1200. No loss event and no constrained time on the way.
#[test]
fn the_pace_reaches_a_600_megabit_path_within_ten_seconds() {
    for (datagram_size, wanted) in [
        (DATAGRAM_LAN, 540_000_000),
        (DATAGRAM_DEFAULT, PACE_MAX_DEFAULT),
    ] {
        for workload in WORKLOADS {
            let report = run_at("rate600", workload, 12, datagram_size);
            let what = format!("{} {datagram_size}", workload.name());
            assert!(!report.failed, "{what}");
            let reached = report.seconds_to_reach(wanted);
            assert!(reached.is_some_and(|s| s <= 10.0), "{what}: {reached:?}");
            assert_eq!(report.loss_events, 0, "{what}");
            assert_eq!(report.constrained_ms, 0, "{what}");
        }
    }
}

/// §7.3 round 6: on a 300 Mbps path the pace settles within 1.0-1.3 × the capacity, or the bottleneck rule cuts it
/// to 0.9 ×, without a loss event.
#[test]
fn the_pace_settles_near_a_300_megabit_path() {
    for datagram_size in DATAGRAM_SIZES {
        for workload in WORKLOADS {
            let report = run_at("rate300", workload, 20, datagram_size);
            let what = format!("{} {datagram_size}", workload.name());
            assert!(!report.failed, "{what}");
            let last = report.pace_last();
            assert!(
                (260_000_000..=390_000_000).contains(&last),
                "{what}: {last}"
            );
            assert_eq!(report.loss_events, 0, "{what}");
        }
    }
}

/// §7.3: a wired path that slows for a moment behind a deep queue, losing nothing, cuts the pace; once it is fast again
/// its frames arrive unqueued and the cut is taken back within 4 s of the slow phase's end, one step per clean frame,
/// to 0.9 × the path's 600 Mbps or the pace it cut, whichever is lower (a pace the up-probe raised past the path is
/// not taken back), where the up-probe's windows of 2 s and 5 full-screen text changes take about 10. The same path
/// with 1 % random loss is not quiet, and takes the cut back by the windows alone.
#[test]
fn a_quiet_path_takes_a_cut_back_once_it_is_fast_again() {
    let path_bps = 600_000_000;
    let slow = RateStep {
        from_us: 16 * SECOND,
        until_us: 18_500 * MS,
        rate_bps: 300_000_000,
    };
    for (loss, is_taken_back) in [(0.0, true), (0.01, false)] {
        let profile = scenarios::Profile {
            v2h: Impairment {
                delay_us: 400,
                ..Impairment::default()
            },
            h2v: Impairment {
                loss,
                delay_us: 400,
                jitter_us: 50,
                rate_bps: Some(path_bps),
                rate_step: Some(slow),
                queue_bytes: 4_000_000,
                ..Impairment::default()
            },
        };
        let label = format!("slow-phase-{loss}");
        let seed = seed(&label);
        let report = scenarios::run_at(&profile, Workload::Text, seed, 26, DATAGRAM_LAN);
        let what = scenarios::line_at(&label, Workload::Text, seed, DATAGRAM_LAN, &report);
        assert!(!report.failed, "{what}");
        let (cut, _) = report
            .cuts
            .iter()
            .find(|(cut, _)| (slow.from_us..slow.until_us + SECOND).contains(&cut.at_us))
            .unwrap_or_else(|| panic!("no cut in the slow phase: {what}"));
        let wanted = cut.pace_before_bps.min(path_bps) * 9 / 10;
        let back_at = report.reached_after(wanted, slow.until_us);
        let is_back = back_at.is_some_and(|at| at <= slow.until_us + 4 * SECOND);
        assert_eq!(
            is_back, is_taken_back,
            "{what}: {cut:?}, back at {back_at:?}"
        );
        if is_taken_back {
            assert_eq!(report.loss_events, 0, "{what}");
        }
    }
}

/// §7.3: a wired path that slows for good, behind a shallow queue: 600 Mbps, then 300 Mbps from 16 s on with an 800 kB
/// queue. Full-screen text cuts the pace from the 732 Mbps the up-probe had raised it to, to 272 Mbps, while the
/// 586 Mbps it kept up with before the slowdown is within KEPT_UP_HISTORY, and one take-back step takes it to
/// 340 Mbps. That reads 1.13 on the slower link: above PROBE_RATIO, so no further step, and below BOTTLENECK_RATIO,
/// so no run cuts it. Without the take-back the up-probe reaches the same 340 Mbps one clean window later and stays
/// there, as on any 300 Mbps path (`the_pace_settles_near_a_300_megabit_path`): the up-probe's last step above a
/// link reads less than BOTTLENECK_RATIO, so the pace settles within that band, not at or below the link. The
/// attempt never ends, and nothing is lost.
#[test]
fn a_path_that_slows_for_good_keeps_the_pace_near_it() {
    let slow_bps = 300_000_000;
    let slow = RateStep {
        from_us: 16 * SECOND,
        until_us: i64::MAX,
        rate_bps: slow_bps,
    };
    let profile = scenarios::Profile {
        v2h: Impairment {
            delay_us: 400,
            ..Impairment::default()
        },
        h2v: Impairment {
            delay_us: 400,
            jitter_us: 50,
            rate_bps: Some(600_000_000),
            rate_step: Some(slow),
            queue_bytes: 800_000,
            ..Impairment::default()
        },
    };
    let seconds = 40;
    let seed = seed("slows-for-good");
    let report = scenarios::run_at(&profile, Workload::Text, seed, seconds, DATAGRAM_LAN);
    let what = scenarios::line_at(
        "slows-for-good",
        Workload::Text,
        seed,
        DATAGRAM_LAN,
        &report,
    );
    assert!(!report.failed, "{what}");
    assert_eq!(report.loss_events, 0, "{what}");
    assert!(
        report.cuts.iter().any(|(cut, _)| cut.at_us >= slow.from_us),
        "a cut once the path slowed: {what}"
    );
    let settled = report.paces_from(report.started_at + (seconds - 10) * SECOND);
    assert!(!settled.is_empty(), "{what}");
    assert!(
        settled
            .iter()
            .all(|pace| (260_000_000..=390_000_000).contains(pace)),
        "{what}: {settled:?}"
    );
}

/// §7.2: random loss is repaired by FEC without a loss event.
#[test]
fn one_percent_random_loss_declares_no_loss() {
    for workload in WORKLOADS {
        let report = run("loss1", workload, 6);
        assert!(!report.failed);
        assert_eq!(report.loss_events, 0, "{}", workload.name());
    }
}

/// Runs a presenting world at 120 fps and makes the next frame the last before a quiet spell, with its shards from
/// index 3 on black-holed. Returns the frame id.
fn tail_lost_frame(world: &mut World) -> u32 {
    world.encoder.frame_interval = 8_333;
    world.encoder.p_bytes = 30_000;
    world.present();
    world.run_for(500 * MS);
    let id = world.accepted.len() as u32 + 1;
    world.viewer.drop_tail = Some((id, 3));
    world.run_while(50 * MS, |w| w.accepted.len() as u32 >= id);
    world.encoder.silent = true;
    id
}

/// The first RECOVER the viewer sent after `after`.
fn first_recover_after(world: &World, after: i64) -> Option<i64> {
    world
        .viewer_sent
        .iter()
        .find(|(at, kind)| *at > after && *kind == wire::RECOVER)
        .map(|(at, _)| *at)
}

/// Runs until the host's key frame answered: captures resume only for the requested key frame.
fn recover_with_a_key_frame(world: &mut World, id: u32) {
    let recovered = world.run_while(SECOND, |w| {
        w.delivered
            .iter()
            .any(|(_, delivered, key)| *delivered > id && *key)
    });
    assert!(recovered, "{:?}", world.viewer.reason);
    assert_eq!(world.state(), State::Presenting);
}

/// The longest gap under GAP_COUNTED_BELOW between two consecutive shards of one frame the host sent: on a link that
/// delays every datagram alike, no shard-gap EWMA the viewer keeps (§7.6) can be above it.
fn longest_shard_gap(world: &World) -> i64 {
    let videos: Vec<i64> = world
        .host_sent
        .iter()
        .filter(|(_, _, kind, _)| *kind == wire::VIDEO)
        .map(|(at, ..)| *at)
        .collect();
    let mut rest = &videos[..];
    let mut longest = 0;
    for &(_, _, _, k, m, ..) in &world.admitted {
        let (frame, after) = rest.split_at((k + m).min(rest.len()));
        let gaps = frame.windows(2).map(|pair| pair[1] - pair[0]);
        longest = gaps
            .filter(|gap| *gap < GAP_COUNTED_BELOW)
            .fold(longest, i64::max);
        rest = after;
    }
    assert!(
        rest.is_empty(),
        "every VIDEO sent belongs to an admitted frame"
    );
    longest
}

/// §7.6 rule 3: a black-holed tail is found by the probe PING's PONG one round trip after the silence. The frame
/// is then asked for by NACK; the tail's copies are black-holed too, so it is lost after the two NACK rounds, each
/// waiting what its answer takes on this link.
#[test]
fn tail_loss_found_by_probe_ping() {
    let link = Impairment {
        delay_us: 2_000,
        ..Impairment::default()
    };
    let mut world = World::new(seed("tail_probe"), link.clone(), link);
    let id = tail_lost_frame(&mut world);
    let (pings, nacks) = (
        world.viewer.counters.probe_pings,
        world.viewer.counters.nacks_sent,
    );
    world.run_while(SECOND, |w| w.first_recover_after_tail());
    let kept = world.viewer.tail_kept_at.expect("kept shards arrived");
    let found = world
        .viewer_sent
        .iter()
        .find(|(at, kind)| *at > kept && *kind == wire::NACK)
        .map(|(at, _)| *at)
        .expect("a NACK");
    let lost = first_recover_after(&world, kept).expect("a RECOVER");
    let rtt = world.viewer.srtt_us().expect("rtt");
    let bound = SILENCE_MIN + rtt + REORDER_GRACE + 2 * MS;
    assert!(
        found - kept <= bound,
        "found {} after the tail, bound {bound}",
        found - kept
    );
    assert!(
        found - kept >= SILENCE_MIN,
        "not found by the silence alone"
    );
    assert_eq!(
        world.viewer.counters.nacks_sent - nacks,
        u64::from(NACK_ROUNDS)
    );
    let &(_, _, _, k, m, ..) = world
        .admitted
        .iter()
        .find(|admitted| admitted.1 == id)
        .expect("the frame was admitted");
    let lacking = k - 3;
    let asked = (lacking + (lacking * m).div_ceil(k)) as i64;
    let wait = (2 * rtt + asked * longest_shard_gap(&world) + NACK_MARGIN)
        .clamp(NACK_WAIT_MIN, NACK_WAIT_MAX);
    assert!(
        lost - found <= i64::from(NACK_ROUNDS) * wait,
        "lost {} after the first NACK, two waits of {wait}",
        lost - found
    );
    assert!(world.viewer.counters.probe_pings > pings, "a probe PING");
    world.encoder.silent = false;
    recover_with_a_key_frame(&mut world, id);
    let stats = world.host.stats(world.now);
    assert!(stats.recover_keys[0] >= 1, "{:?}", stats.recover_keys);
}

/// §7.6: without PONGs the backstop declares the tail lost TAIL_PROBE_BACKSTOP after its last shard, before
/// KEY_WAIT_TIMEOUT could end the attempt.
#[test]
fn tail_loss_without_pongs_hits_backstop() {
    let mut world = World::clean(seed("tail_backstop"));
    let id = tail_lost_frame(&mut world);
    world.h2v.black_hole = Some(Box::new(|bytes| {
        matches!(bytes[1], wire::PONG | wire::HOST_ACK)
    }));
    world.run_while(SECOND, |w| w.first_recover_after_tail());
    world.h2v.black_hole = None;
    let kept = world.viewer.tail_kept_at.expect("kept shards arrived");
    let lost = first_recover_after(&world, kept).expect("a RECOVER");
    assert!(
        (TAIL_PROBE_BACKSTOP..=TAIL_PROBE_BACKSTOP + MS).contains(&(lost - kept)),
        "{}",
        lost - kept
    );
    assert!(lost - kept < KEY_WAIT_TIMEOUT);
    world.encoder.silent = false;
    recover_with_a_key_frame(&mut world, id);
}

/// §7.6: probe PINGs stay within the host's PONG budget on the blackout and bottleneck profiles.
#[test]
fn probe_pings_within_pong_budget() {
    for name in ["awdl", "bneck100"] {
        let report = run(name, Workload::Busy, 5);
        assert!(
            report.pings_per_second <= 40,
            "{name}: {} PINGs in a second",
            report.pings_per_second
        );
    }
}

/// §9.2: a decoder slower than the stream resyncs, bounded by the oldest job's wait, and requests a key frame
/// with reason decode_backlog.
#[test]
fn a_slow_decoder_resyncs_on_the_backlog_wait() {
    let mut world = World::clean(seed("slow_decoder"));
    world.present();
    world.decoder.decode_us = 25 * MS;
    world.run_for(2 * SECOND);
    assert!(world.decoder.backlog_resyncs >= 1);
    let stats = world.host.stats(world.now);
    assert!(stats.recover_keys[3] >= 1, "{:?}", stats.recover_keys);
    assert_eq!(
        world.state(),
        State::Presenting,
        "{:?}",
        world.viewer.reason
    );
}

/// §11.1, §11.2: PONG t2 and t4 are arrival times, so a receive thread that dequeues late on either side does not
/// inflate the round trip.
#[test]
fn round_trips_use_arrival_times_not_dequeue_times() {
    for (host_lag, viewer_lag) in [(0, 0), (2 * MS, 0), (0, 3 * MS), (2 * MS, 3 * MS)] {
        let link = Impairment {
            delay_us: 5 * MS,
            ..Impairment::default()
        };
        let mut world = World::new(seed("arrival"), link.clone(), link);
        world.host_receive_lag = host_lag;
        world.viewer_receive_lag = viewer_lag;
        world.present();
        world.run_for(SECOND);
        let rtt = world.viewer.srtt_us().expect("rtt");
        let expected = 10 * MS - host_lag - viewer_lag;
        assert!(
            (rtt - expected).abs() <= 200,
            "lags {host_lag}/{viewer_lag}: rtt {rtt}, expected {expected}"
        );
    }
}

impl World {
    fn first_recover_after_tail(&self) -> bool {
        self.viewer
            .tail_kept_at
            .is_some_and(|kept| first_recover_after(self, kept).is_some())
    }
}

/// The measurement sweep of the round-5 and round-6 reports (5 seeds × 30 s per profile, datagram size and
/// workload); run with
/// `RDX_BUILD_CHANNEL=development cargo test --release --features sim --lib transport_sweep -- --ignored --nocapture`.
/// `SWEEP_SECONDS` shortens the runs and `SWEEP_PROFILES` (comma-separated) picks profiles.
#[test]
#[ignore]
fn transport_sweep() {
    let seconds = std::env::var("SWEEP_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(30);
    let wanted = std::env::var("SWEEP_PROFILES").ok();
    let profiles = PROFILES.iter().filter(|name| {
        wanted
            .as_deref()
            .is_none_or(|wanted| wanted.split(',').any(|want| want == **name))
    });
    for name in profiles {
        for datagram_size in DATAGRAM_SIZES {
            for workload in WORKLOADS {
                for seed in 1000..1005 {
                    let report =
                        scenarios::run_at(&profile(name), workload, seed, seconds, datagram_size);
                    println!(
                        "{}",
                        scenarios::line_at(name, workload, seed, datagram_size, &report)
                    );
                    for (cut, ratio) in &report.cuts {
                        println!(
                            "CUT {name} {} size={datagram_size} seed={seed} at_ms={} shards={} recv_us={} send_us={} \
                             pace_before={:.1} pace_after={:.1} target={:.1} fec_r={ratio:.2}",
                            workload.name(),
                            cut.at_us / 1000,
                            cut.shards,
                            cut.recv_spread_us,
                            cut.send_spread_us,
                            cut.pace_before_bps as f64 / 1e6,
                            cut.pace_after_bps as f64 / 1e6,
                            cut.target_bps as f64 / 1e6,
                        );
                    }
                }
            }
        }
    }
}

/// The cases the NACK sweep measures: one impairment towards the viewer, a clean uplink.
const NACK_CASES: [&str; 7] = [
    "clean", "loss1", "loss5", "bursty3", "jitter30", "rate8", "relay",
];

/// What one quality session did from two seconds after it first presented to its end.
struct Window {
    attempts_ended: usize,
    recovers: usize,
    forced_keys: u64,
    bytes: u64,
    parity_bytes: u64,
    key_frames: u64,
    /// NACKs the host took, and the shards it sent again for them.
    nacks: u64,
    retx_shards: u64,
    delivery: scenarios::Delivery,
}

/// A `quality` session over `name` towards the viewer with the busy workload for `seconds`, its attempts following
/// the retry ladder, measured from two seconds after it first presented; None when it never presented.
fn nack_window(name: &str, seed: u64, seconds: i64) -> Option<Window> {
    use super::scenarios::{drive_with_retries, quality_session, BENCH_DISPLAY};
    let profile = scenarios::Profile {
        v2h: Impairment::clean(),
        h2v: Impairment::named(name).expect("profile"),
    };
    let request = rdx_input::quality::Request {
        manual: false,
        network_expensive: false,
        network_constrained: false,
        sound_may_reduce: false,
        serial: 1,
        scale_permille: 1000,
        priority: 2,
        max_fps: 0,
        max_bitrate_kbps: 0,
        report: None,
    };
    let mut world = quality_session(&profile, seed, BENCH_DISPLAY, request);
    let mut rng = Rng::new(seed ^ 0x5eed);
    let until = world.now + seconds * SECOND;
    let (mut from, mut opened) = (None, None);
    let attempts = drive_with_retries(&mut world, &mut rng, Workload::Busy, 2, until, |world| {
        if from.is_none() && world.state() == State::Presenting {
            from = Some(world.now + 2 * SECOND);
        }
        if opened.is_none() && from.is_some_and(|from| world.now >= from) {
            opened = Some(world.host.stats(world.now));
        }
    });
    let (from, host0) = (from?, opened?);
    world.run_for(SECOND / 2);
    let host = world.host.stats(world.now);
    let recovers = world.viewer_sent.iter();
    Some(Window {
        attempts_ended: attempts.ended.iter().filter(|(at, _)| *at >= from).count(),
        recovers: recovers
            .filter(|(at, kind)| *at >= from && *kind == wire::RECOVER)
            .count(),
        forced_keys: host.forced_key_frames - host0.forced_key_frames,
        bytes: host.bytes - host0.bytes,
        parity_bytes: host.parity_bytes - host0.parity_bytes,
        key_frames: scenarios::key_frames(&world, from, until),
        nacks: host.nacks - host0.nacks,
        retx_shards: host.retx_shards - host0.retx_shards,
        delivery: scenarios::delivery(&world, from, until),
    })
}

/// The before/after measurement of NACK recovery (§16.4): per case and seed, the attempts that ended, the RECOVER
/// datagrams, the key frames, the bytes sent and the frames admitted but never delivered, and the admission →
/// delivery latency of the delivered ones, pooled over the seeds in the NACKSUM line. `SWEEP_SECONDS` sets the
/// session length (default 30) and `SWEEP_PROFILES` (comma-separated) picks cases.
#[test]
#[ignore]
fn nack_sweep() {
    let seconds = std::env::var("SWEEP_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(30);
    let wanted = std::env::var("SWEEP_PROFILES").ok();
    let cases = NACK_CASES.iter().filter(|name| {
        wanted
            .as_deref()
            .is_none_or(|wanted| wanted.split(',').any(|want| want == **name))
    });
    for name in cases {
        let mut pooled = scenarios::Delivery::default();
        let (mut keys, mut bytes, mut ended, mut recovers) = (0, 0, 0, 0);
        for seed in 1000..1005 {
            let Some(window) = nack_window(name, seed, seconds) else {
                println!("NACK {name:<8} seed={seed} never presented");
                continue;
            };
            let d = &window.delivery;
            println!(
                "NACK {name:<8} seed={seed} ended={} recover={} fkeys={} keys={} nacks={} retx={} MB={:.1} \
                 parity_MB={:.1} frames={} undelivered={} gap_ms={:.0} p50={:.1} p90={:.1} p99={:.1}",
                window.attempts_ended,
                window.recovers,
                window.forced_keys,
                window.key_frames,
                window.nacks,
                window.retx_shards,
                window.bytes as f64 / 1e6,
                window.parity_bytes as f64 / 1e6,
                d.admitted,
                d.undelivered,
                d.longest_gap_ms,
                d.percentile(0.5),
                d.percentile(0.9),
                d.percentile(0.99),
            );
            keys += window.key_frames;
            bytes += window.bytes;
            ended += window.attempts_ended;
            recovers += window.recovers;
            pooled.admitted += d.admitted;
            pooled.undelivered += d.undelivered;
            pooled.longest_gap_ms = pooled.longest_gap_ms.max(d.longest_gap_ms);
            pooled.latency.extend_from_slice(&d.latency);
        }
        println!(
            "NACKSUM {name:<8} ended={ended} recover={recovers} keys={keys} MB={:.1} frames={} undelivered={} \
             gap_ms={:.0} p50={:.1} p90={:.1} p99={:.1}",
            bytes as f64 / 1e6,
            pooled.admitted,
            pooled.undelivered,
            pooled.longest_gap_ms,
            pooled.percentile(0.5),
            pooled.percentile(0.9),
            pooled.percentile(0.99),
        );
    }
}
