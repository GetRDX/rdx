//! The P1 component measurements (docs/direct.md §16.5): synthetic frames through a `HostController` and a
//! `ViewerEndpoint` over real UDP loopback, through the `sim` proxy with each impairment profile.
//!
//! ```text
//! dm_loopback_bench [--seconds S] [--sizes 5000,60000,400000,1000000] [--fps 60,120] [--key-bytes N]
//!                   [--profiles direct,clean,loss1,loss5,bursty3,reorder1,duplicate1,rate30]
//!                   (also known: rate30deep, awdl, jitter1, rate8, rate3, ratestep, jitter30, relay,
//!                   poor150, poor300)
//!                   [--targets loopback,loopback6,lan4,global6]
//! dm_loopback_bench --components      AEAD and FEC nanoseconds per packet
//! dm_loopback_bench --timers N        wake error of the protocol threads' waiter, N samples
//! dm_loopback_bench --fuzz N          N inputs through every parser fuzz target
//! ```
//!
//! `direct` runs without the proxy; every other profile runs through it in both directions. Every frame has the size
//! of the run, or key frames `--key-bytes` when given. Each run prints one JSON line, with the distribution of
//! dequeue time minus kernel receive time over both endpoints' datagrams (macOS, §11.2) and the host's mean send
//! call on its listener and on its connected socket; a table follows on stderr.
//!
//! Targets (§3.8 sets the datagram size from the class): `loopback` (the default) and `loopback6` run at 1200
//! bytes; `lan4`, this machine's first private IPv4 interface address, at 1400 bytes (PACE_MAX 900 Mbps); `global6`,
//! its first global IPv6 address, at 1200 (PACE_MAX 400 Mbps). Datagrams to the machine's own address still travel
//! over loopback. The address itself is never printed.

// Shared with dm_replay, which also reads manifests; this bench only writes.
#[allow(dead_code)]
#[path = "support/json.rs"]
mod json;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use json::Writer;
use rdx_direct_media::host::{EncodedFrame, FrameSink, HostAction, HostConfig, HostController};
use rdx_direct_media::sim::{bench, fuzz, Impairment, UdpProxy};
use rdx_direct_media::viewer::{ViewerEndpoint, ALLOW_LOOPBACK};
use rdx_direct_media::{now_us, Reason};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

const SECOND: i64 = 1_000_000;
const STATE_PRESENTING: u32 = 4;
const STATE_FAILED: u32 = 5;
const EVENT_CONTROL: u32 = 1;
const EVENT_STATE: u32 = 2;
/// Annex-B start code and a NAL header byte precede the submit stamp in every synthetic frame.
const STAMP_AT: usize = 5;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let value = |name: &str| {
        args.iter()
            .position(|arg| arg == name)
            .and_then(|at| args.get(at + 1))
            .cloned()
    };
    let list = |name: &str, default: &str| -> Vec<String> {
        value(name)
            .unwrap_or_else(|| default.to_string())
            .split(',')
            .map(str::to_string)
            .collect()
    };
    if let Some(count) = value("--fuzz") {
        run_fuzz(count.parse().expect("--fuzz N"));
        return;
    }
    if let Some(count) = value("--timers") {
        run_timers(count.parse().expect("--timers N"));
        return;
    }
    if args.iter().any(|arg| arg == "--components") {
        run_components();
        return;
    }
    let seconds: f64 = value("--seconds").map_or(3.0, |s| s.parse().expect("--seconds S"));
    let key_bytes: Option<usize> = value("--key-bytes").map(|s| s.parse().expect("--key-bytes N"));
    let sizes: Vec<usize> = list("--sizes", "5000,60000,400000,1000000")
        .iter()
        .map(|s| s.parse().expect("size"))
        .collect();
    let rates: Vec<u32> = list("--fps", "60,120")
        .iter()
        .map(|s| s.parse().expect("fps"))
        .collect();
    let profiles = list(
        "--profiles",
        "direct,clean,loss1,loss5,bursty3,reorder1,duplicate1,rate30",
    );
    let targets = list("--targets", "loopback");
    let mut rows = Vec::new();
    for target in &targets {
        let address = target_address(target);
        for profile in &profiles {
            for &size in &sizes {
                for &fps in &rates {
                    let mut row = run(
                        address,
                        profile,
                        size,
                        key_bytes.unwrap_or(size),
                        fps,
                        (seconds * 1e6) as i64,
                    );
                    row.target = target.clone();
                    println!("{}", row.json());
                    rows.push(row);
                }
            }
        }
    }
    print_table(&rows);
}

// ---- one run --------------------------------------------------------------------------------------------------

/// The address of a `--targets` class; see the module comment.
fn target_address(class: &str) -> IpAddr {
    match class {
        "loopback" => IpAddr::V4(Ipv4Addr::LOCALHOST),
        "loopback6" => IpAddr::V6(Ipv6Addr::LOCALHOST),
        "lan4" => local_address(|address| match address {
            IpAddr::V4(v4) => v4.is_private(),
            IpAddr::V6(_) => false,
        }),
        "global6" => local_address(|address| match address {
            // Global unicast (2000::/3), outside the documentation prefix.
            IpAddr::V6(v6) => {
                v6.segments()[0] & 0xe000 == 0x2000 && v6.segments()[0..2] != [0x2001, 0xdb8]
            }
            IpAddr::V4(_) => false,
        }),
        other => panic!("unknown target class {other}"),
    }
}

/// The first address of an up interface that `wanted` accepts.
#[cfg(unix)]
fn local_address(wanted: impl Fn(IpAddr) -> bool) -> IpAddr {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs allocates the list that freeifaddrs releases below.
    assert_eq!(unsafe { libc::getifaddrs(&mut list) }, 0, "getifaddrs");
    let mut found = None;
    let mut entry = list;
    while !entry.is_null() && found.is_none() {
        // SAFETY: walks the list getifaddrs returned; each entry and its address are valid until freeifaddrs.
        let (flags, address) = unsafe { ((*entry).ifa_flags, (*entry).ifa_addr) };
        let is_up = flags & libc::IFF_UP as u32 != 0;
        if is_up && !address.is_null() {
            // SAFETY: the address is a sockaddr of the length its family implies.
            let address = unsafe {
                socket2::SockAddr::try_init(|storage, length| {
                    let size = match i32::from((*address).sa_family) {
                        libc::AF_INET => std::mem::size_of::<libc::sockaddr_in>(),
                        libc::AF_INET6 => std::mem::size_of::<libc::sockaddr_in6>(),
                        _ => 0,
                    };
                    std::ptr::copy_nonoverlapping(address.cast::<u8>(), storage.cast::<u8>(), size);
                    *length = size as libc::socklen_t;
                    Ok(())
                })
            }
            .ok()
            .and_then(|(_, address)| address.as_socket());
            found = address.map(|a| a.ip()).filter(|ip| wanted(*ip));
        }
        // SAFETY: as above.
        entry = unsafe { (*entry).ifa_next };
    }
    // SAFETY: releases the list getifaddrs allocated.
    unsafe { libc::freeifaddrs(list) };
    found.expect("no interface address of that class")
}

#[cfg(not(unix))]
fn local_address(_wanted: impl Fn(IpAddr) -> bool) -> IpAddr {
    panic!("lan4 and global6 targets need getifaddrs");
}

#[derive(Default)]
struct Row {
    target: String,
    datagram_size: u32,
    profile: String,
    size: usize,
    key_size: usize,
    fps: u32,
    submitted: u64,
    skipped: u64,
    delivered: u64,
    latency: Option<(i64, i64, i64)>,
    loss_events: u64,
    recovered: u64,
    key_requests: u64,
    recover_requests: u64,
    pace_mbps: f64,
    pace_min_mbps: f64,
    bitrate_mbps: f64,
    /// Dequeue time minus kernel receive time, p50/p90/p99/max µs, and the datagrams without a kernel time.
    receive_delay: Option<(i64, i64, i64, i64)>,
    receive_delay_missing: u64,
    bottleneck_cuts: u64,
    /// The host's mean send call, µs, and the count: on its listener (sendto) and on its connected socket (send).
    send_calls: [(Option<f64>, u64); 2],
    /// Achieved send rate of multi-burst frames (first to completing shard) as a share of the pace, p50.
    send_rate_share: Option<f64>,
    reason: String,
    cpu: Vec<(String, f64)>,
}

impl Row {
    fn json(&self) -> String {
        let mut writer = Writer::default();
        writer
            .text("target", &self.target)
            .integer("datagram_size", self.datagram_size)
            .text("profile", &self.profile)
            .integer("frame_bytes", self.size as i64)
            .integer("key_frame_bytes", self.key_size as i64)
            .integer("fps", self.fps)
            .integer("submitted", self.submitted)
            .integer("skipped_at_gate", self.skipped)
            .integer("delivered", self.delivered)
            .optional(
                "submit_to_complete_p50_us",
                self.latency.map(|l| l.0 as f64),
            )
            .optional(
                "submit_to_complete_p90_us",
                self.latency.map(|l| l.1 as f64),
            )
            .optional(
                "submit_to_complete_p99_us",
                self.latency.map(|l| l.2 as f64),
            )
            .integer("loss_events", self.loss_events)
            .integer("recovered_frames", self.recovered)
            .integer("key_requests", self.key_requests)
            .integer("recover_requests", self.recover_requests)
            .number("pace_mbps", self.pace_mbps)
            .number("pace_min_mbps", self.pace_min_mbps)
            .number("bitrate_mbps", self.bitrate_mbps)
            .optional(
                "receive_delay_p50_us",
                self.receive_delay.map(|d| d.0 as f64),
            )
            .optional(
                "receive_delay_p90_us",
                self.receive_delay.map(|d| d.1 as f64),
            )
            .optional(
                "receive_delay_p99_us",
                self.receive_delay.map(|d| d.2 as f64),
            )
            .optional(
                "receive_delay_max_us",
                self.receive_delay.map(|d| d.3 as f64),
            )
            .integer("receive_delay_missing", self.receive_delay_missing)
            .integer("bottleneck_cuts", self.bottleneck_cuts)
            .optional("send_call_listener_mean_us", self.send_calls[0].0)
            .integer("send_calls_listener", self.send_calls[0].1)
            .optional("send_call_connected_mean_us", self.send_calls[1].0)
            .integer("send_calls_connected", self.send_calls[1].1)
            .optional("send_rate_share_of_pace_p50", self.send_rate_share)
            .text("end_reason", &self.reason);
        for (name, percent) in &self.cpu {
            writer.number(&format!("cpu_percent_{name}"), *percent);
        }
        writer.finish()
    }
}

enum Note {
    Frame {
        frame_id: u32,
        latency_us: Option<i64>,
        send_spread_us: Option<i64>,
        bytes: usize,
    },
    Event(u32, u32),
}

/// A synthetic encoder: at `fps`, when running and the admission gate is open, submits a frame of `size` bytes
/// stamped with its submit time; a key frame when one was requested. A closed gate skips the capture.
struct Encoder {
    running: Arc<AtomicBool>,
    force_key: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    submitted: Arc<AtomicU64>,
    skipped: Arc<AtomicU64>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Encoder {
    fn start(sink: FrameSink, size: usize, key_size: usize, fps: u32) -> Self {
        let running = Arc::new(AtomicBool::new(false));
        let force_key = Arc::new(AtomicBool::new(true));
        let stop = Arc::new(AtomicBool::new(false));
        let submitted = Arc::new(AtomicU64::new(0));
        let skipped = Arc::new(AtomicU64::new(0));
        let payload: Vec<u8> = (0..size.max(key_size))
            .map(|index| (index as u8) | 1)
            .collect();
        let thread = {
            let (running, force_key, stop) = (running.clone(), force_key.clone(), stop.clone());
            let (submitted, skipped) = (submitted.clone(), skipped.clone());
            std::thread::spawn(move || {
                let interval = SECOND / i64::from(fps);
                let mut next = now_us();
                while !stop.load(Ordering::Acquire) {
                    next += interval;
                    let wait = next - now_us();
                    if wait > 0 {
                        std::thread::sleep(Duration::from_micros(wait as u64));
                    }
                    if !running.load(Ordering::Acquire) {
                        continue;
                    }
                    if !sink.ready() {
                        skipped.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    let key = force_key.swap(false, Ordering::AcqRel);
                    let mut data = payload[..if key { key_size } else { size }].to_vec();
                    data[..4].copy_from_slice(&[0, 0, 0, 1]);
                    data[4] = if key { 0x65 } else { 0x41 };
                    let now = now_us();
                    data[STAMP_AT..STAMP_AT + 8].copy_from_slice(&now.to_be_bytes());
                    let frame = EncodedFrame {
                        codec: rdx_direct_media::VideoCodec::H264,
                        data,
                        key,
                        recovery: false,
                        capture_us: now,
                        encoded_us: now,
                        width: 1280,
                        height: 800,
                    };
                    if sink.submit(frame) {
                        submitted.fetch_add(1, Ordering::Relaxed);
                    } else if key {
                        force_key.store(true, Ordering::Release);
                    }
                }
            })
        };
        Self {
            running,
            force_key,
            stop,
            submitted,
            skipped,
            thread: Some(thread),
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Default)]
struct Signal {
    flag: Mutex<bool>,
    changed: Condvar,
}

impl Signal {
    fn notify(&self) {
        *self.flag.lock().unwrap_or_else(|p| p.into_inner()) = true;
        self.changed.notify_all();
    }
}

fn viewer(tx: std::sync::mpsc::Sender<Note>) -> ViewerEndpoint {
    let frame_tx = Mutex::new(tx.clone());
    let event_tx = Mutex::new(tx);
    ViewerEndpoint::new(
        ALLOW_LOOPBACK,
        Box::new(move |frame| {
            let stamp = frame
                .data
                .get(STAMP_AT..STAMP_AT + 8)
                .map(|bytes| i64::from_be_bytes(bytes.try_into().expect("eight bytes")));
            let note = Note::Frame {
                frame_id: frame.frame_id,
                latency_us: stamp.map(|stamp| frame.complete_us - stamp),
                send_spread_us: frame
                    .host_times
                    .map(|times| times.sent_last_us - times.sent_first_us),
                bytes: frame.data.len(),
            };
            let _ = frame_tx
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .send(note);
        }),
        Box::new(move |kind, detail| {
            let _ = event_tx
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .send(Note::Event(kind, detail));
        }),
    )
    .expect("viewer endpoint")
}

fn run(
    loopback: IpAddr,
    profile: &str,
    size: usize,
    key_size: usize,
    fps: u32,
    duration: i64,
) -> Row {
    let _ = bench::take_thread_cpu();
    let _ = bench::take_receive_delays();
    let _ = bench::take_send_calls();
    let signal = Arc::new(Signal::default());
    let (wake, admission) = (signal.clone(), signal.clone());
    let mut host = HostController::new(HostConfig {
        enabled: true,
        preferred_port: 0,
        ephemeral_fallback: true,
        wake: Arc::new(move || wake.notify()),
        admission: Arc::new(move || admission.notify()),
        input: None,
        encoders: rdx_direct_media::CodecSet::H264_ONLY,
    });
    host.set_allow_loopback(true);
    host.allow_target(loopback);
    // The round trip ICE would have measured on the same impaired path (both directions carry the profile's
    // delay), so a long-delay profile (poor150, poor300) is gated as a real version 1 session on that link would
    // be, instead of failing `rtt_too_high` against a 0 (unknown) ICE estimate.
    let mut ice_rtt_us = 0u32;
    let proxy = (profile != "direct").then(|| {
        let impairment = Impairment::named(profile).expect("known profile");
        ice_rtt_us = u32::try_from(impairment.delay_us.saturating_mul(2)).unwrap_or(u32::MAX);
        UdpProxy::start(loopback, impairment.clone(), impairment, 0x5eed).expect("proxy")
    });
    if let Some(proxy) = &proxy {
        host.set_advertised_port(Some(proxy.address().port()));
    }
    let (tx, notes) = channel::<Note>();
    let viewer = viewer(tx);
    let encoder = Encoder::start(host.frame_sink(), size, key_size, fps);
    let offer = viewer.offer(loopback, ice_rtt_us).expect("offer");
    host.control(&offer);
    if let (Some(proxy), Some(bound)) = (&proxy, host.bound_port()) {
        proxy.set_upstream(SocketAddr::new(loopback, bound));
    }
    let mut row = Row {
        profile: profile.to_string(),
        size,
        key_size,
        fps,
        pace_min_mbps: f64::INFINITY,
        ..Row::default()
    };
    let measured = pump(&mut host, &viewer, &encoder, &notes, duration, &mut row);
    let stats = viewer.stats();
    let host_stats = host.stats();
    row.submitted = encoder.submitted.load(Ordering::Relaxed);
    row.skipped = encoder.skipped.load(Ordering::Relaxed);
    row.loss_events = stats.loss_events;
    row.recovered = stats.frames_recovered;
    row.recover_requests = stats.recover_requests;
    row.pace_mbps = host_stats.pace_bps as f64 / 1e6;
    row.bitrate_mbps = f64::from(host_stats.bitrate_bps) / 1e6;
    row.bottleneck_cuts = host_stats.bottleneck_cuts;
    row.datagram_size = stats.datagram_size;
    for cut in &host_stats.bottlenecks {
        eprintln!(
            "bottleneck {profile} {size} B {fps} fps: shards {} recv {} us send {} us pace {:.0} -> {:.0} Mbps target {:.1} Mbps",
            cut.shards,
            cut.recv_spread_us,
            cut.send_spread_us,
            cut.pace_before_bps as f64 / 1e6,
            cut.pace_after_bps as f64 / 1e6,
            cut.target_bps as f64 / 1e6
        );
    }
    row.reason = reason_name(stats.reason);
    finish(&mut row, measured);
    drop(encoder);
    viewer.stop(Reason::UserStopped);
    drop(viewer);
    drop(host);
    drop(proxy);
    row.cpu = cpu_by_thread();
    let (listener, connected) = bench::take_send_calls();
    row.send_calls = [
        (listener.mean_us(), listener.count),
        (connected.mean_us(), connected.count),
    ];
    let (mut delays, missing) = bench::take_receive_delays();
    row.receive_delay = percentiles(&mut delays)
        .map(|(p50, p90, p99)| (p50, p90, p99, delays.last().copied().unwrap_or(0)));
    row.receive_delay_missing = missing;
    row
}

struct Measured {
    latencies: Vec<i64>,
    send_shares: Vec<f64>,
}

/// Relays DM messages, runs host actions and plays the addon until `duration` after presenting.
fn pump(
    host: &mut HostController,
    viewer: &ViewerEndpoint,
    encoder: &Encoder,
    notes: &Receiver<Note>,
    duration: i64,
    row: &mut Row,
) -> Measured {
    let started = now_us();
    let mut presenting_at: Option<i64> = None;
    let mut measured = Measured {
        latencies: Vec::new(),
        send_shares: Vec::new(),
    };
    loop {
        let now = now_us();
        if presenting_at.is_some_and(|at| now - at > duration)
            || now - started > duration + 5 * SECOND
        {
            return measured;
        }
        while let Some(action) = host.poll() {
            match action {
                HostAction::SendControl(bytes) => {
                    let _ = viewer.control(&bytes);
                }
                HostAction::StartCapture { .. } => encoder.running.store(true, Ordering::Release),
                HostAction::StopCapture => encoder.running.store(false, Ordering::Release),
                HostAction::RequestKeyframe => {
                    row.key_requests += 1;
                    encoder.force_key.store(true, Ordering::Release);
                }
                _ => {}
            }
        }
        let pace = host.stats().pace_bps as f64;
        if presenting_at.is_some() {
            row.pace_min_mbps = row.pace_min_mbps.min(pace / 1e6);
        }
        while let Ok(note) = notes.recv_timeout(Duration::from_millis(1)) {
            match note {
                Note::Frame {
                    frame_id,
                    latency_us,
                    send_spread_us,
                    bytes,
                } => {
                    let now = now_us();
                    let _ = viewer.decoded(frame_id, now, false);
                    let _ = viewer.presented(frame_id, now, 0);
                    if presenting_at.is_some() {
                        row.delivered += 1;
                        measured.latencies.extend(latency_us);
                        // Frames longer than one 16-shard burst show the pacing; their bytes over the spread,
                        // as a share of the pace.
                        if let Some(spread) = send_spread_us.filter(|s| *s > 0 && bytes > 16 * 1400)
                        {
                            let rate = bytes as f64 * 8.0 / (spread as f64 / 1e6);
                            measured.send_shares.push(rate / pace);
                        }
                    }
                }
                Note::Event(EVENT_CONTROL, _) => {
                    while let Some(message) = viewer.take_control() {
                        host.control(&message);
                    }
                }
                Note::Event(EVENT_STATE, detail) => {
                    let state = detail & 0xff;
                    if state == STATE_PRESENTING && presenting_at.is_none() {
                        presenting_at = Some(now_us());
                    }
                    if state >= STATE_FAILED {
                        return measured;
                    }
                }
                Note::Event(..) => {}
            }
        }
    }
}

fn percentiles(values: &mut [i64]) -> Option<(i64, i64, i64)> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let at = |q: f64| values[((values.len() - 1) as f64 * q).round() as usize];
    Some((at(0.5), at(0.9), at(0.99)))
}

fn finish(row: &mut Row, mut measured: Measured) {
    row.latency = percentiles(&mut measured.latencies);
    measured.send_shares.sort_by(f64::total_cmp);
    row.send_rate_share = measured
        .send_shares
        .get(measured.send_shares.len() / 2)
        .copied();
}

fn reason_name(code: u32) -> String {
    u8::try_from(code)
        .ok()
        .and_then(Reason::from_code)
        .map_or("unknown", Reason::name)
        .to_string()
}

/// CPU of each protocol thread over its lifetime, percent of one core.
fn cpu_by_thread() -> Vec<(String, f64)> {
    bench::take_thread_cpu()
        .into_iter()
        .map(|thread| {
            let name = thread.name.trim_start_matches("rdx-dm-").replace('-', "_");
            (
                name,
                100.0 * thread.cpu_us as f64 / thread.wall_us.max(1) as f64,
            )
        })
        .collect()
}

fn print_table(rows: &[Row]) {
    eprintln!(
        "| target | datagram | profile | bytes | fps | delivered | skipped | p50 ms | p90 ms | p99 ms | loss ev | recov | key req | pace Mbps (min) | bitrate Mbps | send/pace | send call us listener/connected | rx delay p50/p99 us | cpu host recv/send, viewer % | end |"
    );
    eprintln!("| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | --- | --- | --- |");
    for row in rows {
        let ms = |us: i64| format!("{:.2}", us as f64 / 1000.0);
        let (p50, p90, p99) = row
            .latency
            .map_or(("-".into(), "-".into(), "-".into()), |(a, b, c)| {
                (ms(a), ms(b), ms(c))
            });
        let cpu = |name: &str| {
            row.cpu
                .iter()
                .find(|(thread, _)| thread == name)
                .map_or("-".into(), |(_, percent)| format!("{percent:.1}"))
        };
        let call = |(mean, _): (Option<f64>, u64)| mean.map_or("-".into(), |us| format!("{us:.1}"));
        eprintln!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {:.0} ({:.0}) | {:.1} | {} | {}/{} | {} | {}/{}, {} | {} |",
            row.target,
            row.datagram_size,
            row.profile,
            row.size,
            row.fps,
            row.delivered,
            row.skipped,
            p50,
            p90,
            p99,
            row.loss_events,
            row.recovered,
            row.key_requests,
            row.pace_mbps,
            row.pace_min_mbps,
            row.bitrate_mbps,
            row.send_rate_share.map_or("-".into(), |share| format!("{share:.2}")),
            call(row.send_calls[0]),
            call(row.send_calls[1]),
            row.receive_delay
                .map_or("-".into(), |(p50, _, p99, _)| format!("{p50}/{p99}")),
            cpu("host_recv"),
            cpu("host_send"),
            cpu("viewer"),
            row.reason
        );
    }
}

// ---- component, timer and fuzz modes -------------------------------------------------------------------------

fn run_components() {
    for datagram in [1200u32, 1400] {
        let (seal, open) = bench::aead_ns_per_packet(200_000, datagram as usize);
        println!(
            "{}",
            Writer::default()
                .text("component", "aead")
                .integer("datagram_size", datagram)
                .number("seal_ns_per_packet", seal)
                .number("open_ns_per_packet", open)
                .finish()
        );
    }
    for (k, m) in [(4, 2), (16, 4), (45, 14), (296, 60), (740, 148)] {
        let rounds = (20_000 / (k + m)).max(20);
        let (encode, reconstruct) = bench::fec_ns_per_shard(k, m, 1352, rounds);
        println!(
            "{}",
            Writer::default()
                .text("component", "fec")
                .integer("k", k as i64)
                .integer("m", m as i64)
                .number("encode_ns_per_shard", encode)
                .number("reconstruct_ns_per_shard", reconstruct)
                .finish()
        );
    }
}

fn run_timers(samples: usize) {
    let report = bench::timer_jitter(samples, now_us() as u64).expect("waiter");
    println!(
        "{}",
        Writer::default()
            .text("component", "timer")
            .text("os", std::env::consts::OS)
            .integer("samples", report.samples as i64)
            .number("wake_error_p50_us", report.p50_us)
            .number("wake_error_p90_us", report.p90_us)
            .number("wake_error_p99_us", report.p99_us)
            .number("wake_error_max_us", report.max_us)
            .boolean("high_resolution_timer", report.high_resolution)
            .boolean("p90_under_1ms", report.p90_us < 1000.0)
            .finish()
    );
}

fn run_fuzz(inputs: u64) {
    for target in fuzz::Target::ALL {
        let report = fuzz::run(target, inputs, now_us() as u64);
        println!(
            "{}",
            Writer::default()
                .text("fuzz", target.name())
                .integer("inputs", report.inputs)
                .integer("accepted", report.accepted)
                .number("seconds", report.seconds)
                .boolean("panicked", false)
                .finish()
        );
    }
}
