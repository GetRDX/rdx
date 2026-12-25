//! The component chain before host integration (docs/direct.md §13.8): replays a frame directory through a
//! `HostController` on loopback, or receives one through a `ViewerEndpoint`.
//!
//! ```text
//! dm_replay send --frames DIR [--fps N] [--loop N] [--impair PROFILE] [--port N] [--seconds N]
//! dm_replay receive --out DIR [--target ADDRESS] [--seconds N]
//! dm_replay synth --out DIR [--count N] [--key-every N] [--bytes N] [--key-bytes N] [--fps N]
//! dm_replay roundtrip --frames DIR --out DIR [--fps N] [--loop N] [--impair PROFILE]
//! ```
//!
//! DM control messages travel as hex lines: `send` reads DM_OFFER (and later DM_STATE lines) on stdin and prints
//! DM_ANSWER (and later DM_HOST_STATE lines) on stdout; `receive` does the opposite. Each prints one JSON summary
//! line, starting with `{`, at exit. `send` exits after the last loop, when the attempt ends, or at stdin EOF.
//! `--impair` needs the `sim` feature; its profiles are `sim::Impairment::named`'s (clean, loss1, loss5, bursty3,
//! reorder1, duplicate1, rate30, rate30deep, awdl, jitter1, rate8, rate3, ratestep, jitter30, relay, poor150,
//! poor300). `roundtrip` runs both sides as child processes and
//! relays their lines.

#[path = "support/json.rs"]
mod json;

use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use json::{Json, Writer};
use rdx_direct_media::host::{EncodedFrame, HostAction, HostConfig, HostController, HostStats};
use rdx_direct_media::viewer::{ViewerEndpoint, ViewerStats, ALLOW_LOOPBACK};
use rdx_direct_media::{is_dm_control, now_us, Reason};

const MS: i64 = 1000;
const SECOND: i64 = 1_000_000;
/// How long `send` waits for DM_OFFER, and for validation after answering.
const START_WAIT: i64 = 30 * SECOND;
/// After the last frame, time for its shards and the viewer's feedback before the controller stops.
const DRAIN: i64 = 300 * MS;
const STATE_FAILED: u32 = 5;
const STATE_STOPPED: u32 = 6;
const EVENT_CONTROL: u32 = 1;
const EVENT_STATE: u32 = 2;
const KIND_HOST_STATE: u8 = 0x86;
const HOST_STATE_STOPPED: u8 = 2;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((command, rest)) = args.split_first() else {
        return usage();
    };
    let options = match Options::parse(rest) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("dm_replay: {error}");
            return usage();
        }
    };
    let result = match command.as_str() {
        "send" => send(&options),
        "receive" => receive(&options),
        "synth" => synth(&options),
        "roundtrip" => roundtrip(&options),
        _ => return usage(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("dm_replay: {error}");
            ExitCode::FAILURE
        }
    }
}

fn usage() -> ExitCode {
    eprintln!(
        "usage: dm_replay send --frames DIR [--fps N] [--loop N] [--impair PROFILE] [--port N] [--seconds N]\n\
         \x20      dm_replay receive --out DIR [--target ADDRESS] [--seconds N]\n\
         \x20      dm_replay synth --out DIR [--count N] [--key-every N] [--bytes N] [--key-bytes N] [--fps N]\n\
         \x20      dm_replay roundtrip --frames DIR --out DIR [--fps N] [--loop N] [--impair PROFILE]"
    );
    ExitCode::from(2)
}

#[derive(Default)]
struct Options {
    values: Vec<(String, String)>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut values = Vec::new();
        let mut iter = args.iter();
        while let Some(flag) = iter.next() {
            let name = flag
                .strip_prefix("--")
                .ok_or_else(|| format!("unexpected argument {flag}"))?;
            let value = iter.next().ok_or_else(|| format!("{flag} needs a value"))?;
            values.push((name.to_string(), value.clone()));
        }
        Ok(Self { values })
    }

    fn text(&self, name: &str) -> Option<&str> {
        self.values
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn number(&self, name: &str) -> Result<Option<f64>, String> {
        self.text(name)
            .map(|text| {
                text.parse::<f64>()
                    .ok()
                    .filter(|value| value.is_finite() && *value >= 0.0)
                    .ok_or_else(|| format!("--{name} needs a number"))
            })
            .transpose()
    }

    fn path(&self, name: &str) -> Result<PathBuf, String> {
        self.text(name)
            .map(PathBuf::from)
            .ok_or_else(|| format!("--{name} is required"))
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    if !text.len().is_multiple_of(2) || text.len() > 512 {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect()
}

fn print_line(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

enum Input {
    Line(String),
    End,
}

/// Reads stdin lines on their own thread.
fn stdin_lines() -> Receiver<Input> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            match line {
                Ok(line) if !line.trim().is_empty() => {
                    if tx.send(Input::Line(line)).is_err() {
                        return;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        let _ = tx.send(Input::End);
    });
    rx
}

// ---- frame directory -----------------------------------------------------------------------------------------------

struct SourceFrame {
    data: Vec<u8>,
    key: bool,
    offset_us: i64,
    width: u32,
    height: u32,
}

fn load_frames(dir: &Path) -> Result<Vec<SourceFrame>, String> {
    let manifest_path = dir.join("manifest.json");
    let text = std::fs::read_to_string(&manifest_path)
        .map_err(|error| format!("{}: {error}", manifest_path.display()))?;
    let manifest = json::parse(&text)?;
    if manifest.get("schema_version").and_then(Json::as_f64) != Some(1.0) {
        return Err("manifest schema_version must be 1".into());
    }
    if manifest.get("codec").and_then(Json::as_str) != Some("h264") {
        return Err("manifest codec must be h264".into());
    }
    let entries = manifest
        .get("frames")
        .and_then(Json::as_array)
        .ok_or("manifest has no frames")?;
    let mut frames = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let field = |name: &str| entry.get(name).ok_or(format!("frame {index}: no {name}"));
        let file = field("file")?.as_str().ok_or("file must be text")?;
        if file.contains(['/', '\\']) || file.starts_with('.') {
            return Err(format!("frame {index}: file must be a plain name"));
        }
        let data = std::fs::read(dir.join(file)).map_err(|error| format!("{file}: {error}"))?;
        let number = |name: &str| -> Result<f64, String> {
            field(name)?
                .as_f64()
                .ok_or(format!("frame {index}: {name} must be a number"))
        };
        frames.push(SourceFrame {
            data,
            key: field("key")?.as_bool().ok_or("key must be a boolean")?,
            offset_us: number("capture_offset_us")? as i64,
            width: number("width")? as u32,
            height: number("height")? as u32,
        });
    }
    if !frames.iter().any(|frame| frame.key) {
        return Err("the directory holds no key frame".into());
    }
    Ok(frames)
}

fn write_manifest(dir: &Path, entries: &[String]) -> Result<(), String> {
    let text = format!(
        "{{\"schema_version\": 1, \"codec\": \"h264\", \"frames\": [\n{}\n]}}\n",
        entries.join(",\n")
    );
    std::fs::write(dir.join("manifest.json"), text).map_err(|error| error.to_string())
}

/// A synthetic directory: Annex-B units with SPS, PPS and an IDR slice for key frames, a P slice otherwise, and
/// incompressible payloads of the requested sizes.
fn synth(options: &Options) -> Result<(), String> {
    let out = options.path("out")?;
    let count = options.number("count")?.unwrap_or(120.0) as usize;
    let key_every = options.number("key-every")?.unwrap_or(0.0) as usize;
    let bytes = options.number("bytes")?.unwrap_or(5_000.0) as usize;
    let key_bytes = options.number("key-bytes")?.unwrap_or(60_000.0) as usize;
    let fps = options.number("fps")?.unwrap_or(60.0).max(1.0);
    std::fs::create_dir_all(&out).map_err(|error| error.to_string())?;
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut entries = Vec::with_capacity(count);
    for index in 0..count {
        let key = index == 0 || (key_every > 0 && index % key_every == 0);
        let size = if key { key_bytes } else { bytes }.max(16);
        let mut unit = Vec::with_capacity(size);
        if key {
            unit.extend_from_slice(&[
                0, 0, 0, 1, 0x67, 0x64, 0x00, 0x1f, 0, 0, 0, 1, 0x68, 0xee, 0x3c, 0x80,
            ]);
        }
        unit.extend_from_slice(&[0, 0, 0, 1, if key { 0x65 } else { 0x41 }]);
        while unit.len() < size {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            // Never three zero bytes in a row, so no false start code.
            unit.push((seed as u8) | 1);
        }
        let file = format!("{:06}.h264", index + 1);
        std::fs::write(out.join(&file), &unit).map_err(|error| error.to_string())?;
        let offset = (index as f64 * 1e6 / fps).round() as i64;
        entries.push(format!(
            "{{\"file\": \"{file}\", \"key\": {key}, \"capture_offset_us\": {offset}, \"width\": 1280, \"height\": 800}}"
        ));
    }
    write_manifest(&out, &entries)?;
    println!(
        "{}",
        Writer::default()
            .text("mode", "synth")
            .integer("frames", count as i64)
            .finish()
    );
    Ok(())
}

// ---- send ----------------------------------------------------------------------------------------------------------

/// A wake flag the controller's callbacks set.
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

    fn wait(&self, timeout_us: i64) {
        let guard = self.flag.lock().unwrap_or_else(|p| p.into_inner());
        let wait = Duration::from_micros(timeout_us.clamp(0, 50 * MS) as u64);
        let (mut guard, _) = self
            .changed
            .wait_timeout_while(guard, wait, |set| !*set)
            .unwrap_or_else(|p| p.into_inner());
        *guard = false;
    }
}

/// Which directory frame to submit at each tick, following §13.8: a key frame request or a closed admission
/// gate skips ahead to the next key frame.
struct Cursor {
    next: usize,
    loops_done: u64,
    loops: u64,
    needs_key: bool,
}

impl Cursor {
    fn advance(&mut self, count: usize) {
        self.next += 1;
        if self.next == count {
            self.next = 0;
            self.loops_done += 1;
        }
    }

    fn is_finished(&self) -> bool {
        self.loops > 0 && self.loops_done >= self.loops
    }

    /// Moves to the next key frame at or after the cursor, wrapping (and counting the loop) at the end.
    fn skip_to_key(&mut self, frames: &[SourceFrame]) -> usize {
        let mut skipped = 0;
        while !frames[self.next].key && !self.is_finished() {
            self.advance(frames.len());
            skipped += 1;
        }
        skipped
    }
}

#[derive(Default)]
struct SendCounts {
    submitted: u64,
    refused: u64,
    skipped: u64,
    key_submitted: u64,
    key_requests: u64,
    gate_closed: u64,
    set_bitrate: u64,
    last_bitrate: Option<(u32, u8)>,
    paused: u64,
    resumed: u64,
}

fn send(options: &Options) -> Result<(), String> {
    let frames = load_frames(&options.path("frames")?)?;
    let fps = options.number("fps")?;
    let loops = options.number("loop")?.unwrap_or(1.0) as u64;
    let port = options.number("port")?.unwrap_or(0.0) as u16;
    let seconds = options.number("seconds")?;
    let signal = Arc::new(Signal::default());
    let (wake, admission) = (signal.clone(), signal.clone());
    let mut host = HostController::new(HostConfig {
        enabled: true,
        preferred_port: port,
        ephemeral_fallback: !cfg!(windows),
        wake: Arc::new(move || wake.notify()),
        admission: Arc::new(move || admission.notify()),
        input: None,
        encoders: rdx_direct_media::CodecSet::H264_ONLY,
    });
    host.set_allow_loopback(true);
    host.allow_target(IpAddr::V4(Ipv4Addr::LOCALHOST));
    host.allow_target(IpAddr::V6(Ipv6Addr::LOCALHOST));
    let sink = host.frame_sink();
    let input = stdin_lines();
    let started = now_us();

    let offer = match input.recv_timeout(Duration::from_micros(START_WAIT as u64)) {
        Ok(Input::Line(line)) => unhex(&line).filter(|bytes| is_dm_control(bytes)),
        _ => None,
    }
    .ok_or("no DM_OFFER hex line on stdin")?;
    let proxy = impair(options, &mut host)?;
    host.control(&offer);
    #[cfg(feature = "sim")]
    if let (Some(proxy), Some(bound)) = (&proxy, host.bound_port()) {
        proxy.set_upstream(std::net::SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            bound,
        ));
    }

    let mut counts = SendCounts::default();
    let mut cursor = Cursor {
        next: 0,
        loops_done: 0,
        loops,
        needs_key: true,
    };
    let mut running = false;
    let mut ever_ran = false;
    let mut ended = false;
    let mut next_tick: Option<i64> = None;
    let mut finished_at: Option<i64> = None;
    let mut stdin_open = true;
    let interval = |from: usize, to: usize| -> i64 {
        match fps {
            Some(fps) if fps > 0.0 => (1e6 / fps) as i64,
            _ if to > from => (frames[to].offset_us - frames[from].offset_us).clamp(0, SECOND),
            _ => (frames.last().map_or(0, |last| last.offset_us) / frames.len().max(1) as i64)
                .clamp(1, SECOND),
        }
    };

    loop {
        let now = now_us();
        while let Some(action) = host.poll() {
            match action {
                HostAction::SendControl(bytes) => {
                    ended |= bytes[5] == KIND_HOST_STATE && bytes[7] == HOST_STATE_STOPPED;
                    print_line(&hex(&bytes));
                }
                HostAction::StartCapture { .. } => {
                    running = true;
                    ever_ran = true;
                    cursor.needs_key = true;
                    next_tick = Some(now);
                }
                HostAction::StopCapture => {
                    running = false;
                    ended |= ever_ran;
                }
                HostAction::RequestKeyframe => {
                    cursor.needs_key = true;
                    counts.key_requests += 1;
                }
                HostAction::SetBitrate { bps, max_qp } => {
                    counts.set_bitrate += 1;
                    counts.last_bitrate = Some((bps, max_qp));
                }
                HostAction::PauseWebrtcVideo => counts.paused += 1,
                HostAction::ResumeWebrtcVideo => counts.resumed += 1,
                // A version 1 controller beside a WebRTC peer settles no `quality`.
                HostAction::InvalidateAfter { .. }
                | HostAction::SetQuality { .. }
                | HostAction::QualityState(_)
                | HostAction::SetAudioPoint(_) => {}
            }
        }
        loop {
            match input.try_recv() {
                Ok(Input::Line(line)) => {
                    if let Some(bytes) = unhex(&line).filter(|bytes| is_dm_control(bytes)) {
                        host.control(&bytes);
                    }
                }
                Ok(Input::End) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    stdin_open = false;
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
            }
        }
        let timed_out = seconds.is_some_and(|limit| now - started > (limit * 1e6) as i64)
            || (!ever_ran && now - started > START_WAIT);
        let drained = finished_at.is_some_and(|at| now - at > DRAIN);
        if ended || !stdin_open || timed_out || drained {
            break;
        }
        if running && finished_at.is_none() && next_tick.is_some_and(|tick| now >= tick) {
            let from = cursor.next;
            tick(&frames, &mut cursor, &sink, &mut counts);
            if cursor.is_finished() {
                finished_at = Some(now);
            }
            let step = interval(from, cursor.next).max(1);
            // Falling behind by more than a second resynchronizes instead of bursting.
            next_tick = next_tick.map(|tick| {
                if now - tick > SECOND {
                    now + step
                } else {
                    tick + step
                }
            });
        }
        let deadline = [
            next_tick.filter(|_| running && finished_at.is_none()),
            host.next_deadline().map(|at| {
                now + at
                    .saturating_duration_since(std::time::Instant::now())
                    .as_micros() as i64
            }),
            finished_at.map(|at| at + DRAIN),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(now + 50 * MS);
        signal.wait(deadline - now_us());
    }
    host.stop();
    while let Some(action) = host.poll() {
        if let HostAction::SendControl(bytes) = action {
            print_line(&hex(&bytes));
        }
    }
    let stats = host.stats();
    print_line(&send_summary(
        &counts,
        &cursor,
        &stats,
        now_us() - started,
        proxy_json(&proxy),
    ));
    drop(host);
    Ok(())
}

fn tick(
    frames: &[SourceFrame],
    cursor: &mut Cursor,
    sink: &rdx_direct_media::host::FrameSink,
    counts: &mut SendCounts,
) {
    if !sink.ready() {
        // A closed gate at a frame's time: that frame is lost to the encoder, so resume at the next key frame.
        counts.gate_closed += 1;
        counts.skipped += 1;
        cursor.needs_key = true;
        cursor.advance(frames.len());
        return;
    }
    if cursor.needs_key {
        counts.skipped += cursor.skip_to_key(frames) as u64;
        if cursor.is_finished() {
            return;
        }
    }
    let frame = &frames[cursor.next];
    let now = now_us();
    let accepted = sink.submit(EncodedFrame {
        codec: rdx_direct_media::VideoCodec::H264,
        data: frame.data.clone(),
        key: frame.key,
        recovery: false,
        capture_us: now,
        encoded_us: now,
        width: frame.width,
        height: frame.height,
    });
    if accepted {
        counts.submitted += 1;
        counts.key_submitted += u64::from(frame.key);
        cursor.needs_key &= !frame.key;
    } else {
        counts.refused += 1;
        cursor.needs_key = true;
    }
    cursor.advance(frames.len());
}

#[cfg(feature = "sim")]
type Proxy = Option<rdx_direct_media::sim::UdpProxy>;
#[cfg(not(feature = "sim"))]
type Proxy = Option<()>;

/// `--impair PROFILE`: a `sim::UdpProxy` in front of the host socket with the profile on both directions.
fn impair(options: &Options, host: &mut HostController) -> Result<Proxy, String> {
    let Some(profile) = options.text("impair") else {
        return Ok(None);
    };
    #[cfg(feature = "sim")]
    {
        use rdx_direct_media::sim::{Impairment, UdpProxy};
        let impairment = Impairment::named(profile)
            .ok_or_else(|| format!("unknown impairment profile {profile}"))?;
        let proxy = UdpProxy::start(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            impairment.clone(),
            impairment,
            now_us() as u64,
        )
        .map_err(|error| format!("proxy: {error}"))?;
        host.set_advertised_port(Some(proxy.address().port()));
        Ok(Some(proxy))
    }
    #[cfg(not(feature = "sim"))]
    {
        let _ = host;
        Err(format!(
            "--impair {profile} needs the sim feature: rebuild with --features sim (development channel)"
        ))
    }
}

fn proxy_json(proxy: &Proxy) -> Option<String> {
    #[cfg(feature = "sim")]
    {
        proxy.as_ref().map(|proxy| {
            let (up, down) = proxy.stats();
            let link = |stats: rdx_direct_media::sim::LinkStats| {
                Writer::default()
                    .integer("sent", stats.sent)
                    .integer("delivered", stats.delivered)
                    .integer("dropped", stats.dropped)
                    .integer("queue_drops", stats.queue_drops)
                    .finish()
            };
            Writer::default()
                .raw("to_host", &link(up))
                .raw("to_viewer", &link(down))
                .finish()
        })
    }
    #[cfg(not(feature = "sim"))]
    {
        let _ = proxy;
        None
    }
}

fn reason_name(code: u32) -> &'static str {
    u8::try_from(code)
        .ok()
        .and_then(Reason::from_code)
        .map_or("unknown", Reason::name)
}

fn send_summary(
    counts: &SendCounts,
    cursor: &Cursor,
    stats: &HostStats,
    elapsed_us: i64,
    proxy: Option<String>,
) -> String {
    let summary = |summary: rdx_direct_media::host::Summary| {
        Writer::default()
            .integer("count", summary.count)
            .integer("p50_us", summary.p50_us)
            .integer("p90_us", summary.p90_us)
            .integer("max_us", summary.max_us)
            .finish()
    };
    let host = Writer::default()
        .integer("attempts", stats.attempts)
        .integer("validated", stats.validated)
        .integer("presenting_ms", stats.presenting_ms)
        .integer("frames", stats.frames)
        .integer("key_frames", stats.key_frames)
        .integer("forced_key_frames", stats.forced_key_frames)
        .integer("recover_requests", stats.recover_requests)
        .integer("host_drops", stats.host_drops)
        .integer("loss_events", stats.loss_events)
        .integer("recovered_frames", stats.recovered_frames)
        .integer("bytes", stats.bytes)
        .integer("parity_bytes", stats.parity_bytes)
        .integer("send_errors", stats.send_errors)
        .integer("failures", stats.failures)
        .text("last_reason", reason_name(stats.last_reason.into()))
        .integer("bitrate_bps", stats.bitrate_bps)
        .integer("max_qp", stats.max_qp)
        .integer("pace_bps", stats.pace_bps)
        .raw("queue", &summary(stats.queue))
        .raw("send", &summary(stats.send))
        .raw("rtt", &summary(stats.rtt))
        .finish();
    let mut writer = Writer::default();
    writer
        .text("mode", "send")
        .integer("submitted", counts.submitted)
        .integer("refused", counts.refused)
        .integer("skipped", counts.skipped)
        .integer("key_submitted", counts.key_submitted)
        .integer("key_requests", counts.key_requests)
        .integer("gate_closed", counts.gate_closed)
        .integer("set_bitrate", counts.set_bitrate)
        .optional(
            "last_bitrate_bps",
            counts.last_bitrate.map(|(bps, _)| bps.into()),
        )
        .optional("last_max_qp", counts.last_bitrate.map(|(_, qp)| qp.into()))
        .integer("webrtc_paused", counts.paused)
        .integer("webrtc_resumed", counts.resumed)
        .integer("loops_done", cursor.loops_done)
        .integer("elapsed_ms", elapsed_us / MS)
        .raw("host", &host);
    if let Some(proxy) = proxy {
        writer.raw("proxy", &proxy);
    }
    writer.finish()
}

// ---- receive -------------------------------------------------------------------------------------------------------

enum Note {
    Frame(Received),
    Event(u32, u32),
}

struct Received {
    frame_id: u32,
    key: bool,
    recovery: bool,
    data: Vec<u8>,
    host: Option<rdx_direct_media::viewer::HostTimes>,
    recv_first_us: i64,
    recv_last_us: i64,
    complete_us: i64,
}

fn receive(options: &Options) -> Result<(), String> {
    let out = options.path("out")?;
    std::fs::create_dir_all(&out).map_err(|error| error.to_string())?;
    let target: IpAddr = options
        .text("target")
        .unwrap_or("127.0.0.1")
        .parse()
        .map_err(|_| "--target must be an IP literal")?;
    let seconds = options.number("seconds")?;
    let (tx, notes) = channel::<Note>();
    let frame_tx = Mutex::new(tx.clone());
    let event_tx = Mutex::new(tx);
    let viewer = ViewerEndpoint::new(
        ALLOW_LOOPBACK,
        Box::new(move |frame| {
            let note = Note::Frame(Received {
                frame_id: frame.frame_id,
                key: frame.key,
                recovery: frame.recovery,
                data: frame.data.to_vec(),
                host: frame.host_times,
                recv_first_us: frame.recv_first_us,
                recv_last_us: frame.recv_last_us,
                complete_us: frame.complete_us,
            });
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
    .map_err(|error| format!("viewer: {error}"))?;
    let offer = viewer
        .offer(target, 0)
        .map_err(|error| format!("offer: {error:?}"))?;
    print_line(&hex(&offer));
    let input = stdin_lines();
    let started = now_us();
    let mut entries = Vec::new();
    let mut latencies: Vec<i64> = Vec::new();
    let mut transit: Vec<i64> = Vec::new();
    let mut key_frames = 0u64;
    let mut bytes = 0u64;
    let mut first_capture: Option<i64> = None;
    let mut done = false;
    while !done {
        match notes.recv_timeout(Duration::from_millis(5)) {
            Ok(Note::Frame(frame)) => {
                let file = format!("{:06}.h264", entries.len() + 1);
                std::fs::write(out.join(&file), &frame.data).map_err(|error| error.to_string())?;
                let now = now_us();
                let _ = viewer.decoded(frame.frame_id, now, false);
                let _ = viewer.presented(frame.frame_id, now, 0);
                key_frames += u64::from(frame.key);
                bytes += frame.data.len() as u64;
                let base = *first_capture
                    .get_or_insert(frame.host.map_or(frame.recv_first_us, |h| h.capture_us));
                if let Some(host) = frame.host {
                    latencies.push(frame.complete_us - host.capture_us);
                }
                transit.push(frame.complete_us - frame.recv_first_us);
                entries.push(frame_entry(&file, &frame, base));
            }
            Ok(Note::Event(kind, detail)) => {
                if kind == EVENT_CONTROL || kind == EVENT_STATE {
                    while let Some(message) = viewer.take_control() {
                        print_line(&hex(&message));
                    }
                }
                if kind == EVENT_STATE && matches!(detail & 0xff, STATE_FAILED | STATE_STOPPED) {
                    done = true;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => done = true,
        }
        while let Ok(line) = input.try_recv() {
            match line {
                Input::Line(line) => {
                    if let Some(bytes) = unhex(&line) {
                        let _ = viewer.control(&bytes);
                    }
                }
                Input::End => {
                    viewer.stop(Reason::UserStopped);
                    done = true;
                }
            }
        }
        if seconds.is_some_and(|limit| now_us() - started > (limit * 1e6) as i64) {
            viewer.stop(Reason::UserStopped);
            done = true;
        }
    }
    while let Some(message) = viewer.take_control() {
        print_line(&hex(&message));
    }
    write_manifest(&out, &entries)?;
    let stats = viewer.stats();
    drop(viewer);
    print_line(&receive_summary(
        &stats,
        entries.len(),
        key_frames,
        bytes,
        &mut latencies,
        &mut transit,
    ));
    Ok(())
}

fn frame_entry(file: &str, frame: &Received, base: i64) -> String {
    let mut writer = Writer::default();
    writer
        .text("file", file)
        .boolean("key", frame.key)
        .integer(
            "capture_offset_us",
            frame.host.map_or(frame.recv_first_us, |h| h.capture_us) - base,
        )
        .integer("width", 0)
        .integer("height", 0)
        .integer("frame_id", frame.frame_id)
        .boolean("recovery", frame.recovery)
        .integer("bytes", frame.data.len() as i64)
        .integer("recv_first_us", frame.recv_first_us)
        .integer("recv_last_us", frame.recv_last_us)
        .integer("complete_us", frame.complete_us);
    if let Some(host) = frame.host {
        writer
            .integer("capture_us", host.capture_us)
            .integer("encoded_us", host.encoded_us)
            .integer("sent_first_us", host.sent_first_us)
            .integer("sent_last_us", host.sent_last_us)
            .integer("clock_error_us", host.clock_error_us);
    }
    writer.finish()
}

/// (p50, p90, p99) in microseconds.
fn percentiles(values: &mut [i64]) -> Option<(i64, i64, i64)> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let at = |q: f64| values[((values.len() - 1) as f64 * q).round() as usize];
    Some((at(0.5), at(0.9), at(0.99)))
}

fn percentile_json(values: &mut [i64]) -> String {
    match percentiles(values) {
        Some((p50, p90, p99)) => Writer::default()
            .integer("count", values.len() as i64)
            .integer("p50_us", p50)
            .integer("p90_us", p90)
            .integer("p99_us", p99)
            .finish(),
        None => "null".into(),
    }
}

fn receive_summary(
    stats: &ViewerStats,
    frames: usize,
    key_frames: u64,
    bytes: u64,
    latencies: &mut [i64],
    transit: &mut [i64],
) -> String {
    Writer::default()
        .text("mode", "receive")
        .integer("frames", frames as i64)
        .integer("key_frames", key_frames)
        .integer("bytes", bytes)
        .raw("capture_to_complete", &percentile_json(latencies))
        .raw("recv_first_to_complete", &percentile_json(transit))
        .integer("state", stats.state)
        .text("reason", reason_name(stats.reason))
        .text("host_reason", reason_name(stats.host_reason))
        .integer("datagram_size", stats.datagram_size)
        .integer("srtt_us", stats.srtt_us)
        .integer("min_rtt_us", stats.min_rtt_us)
        .integer("rtt_gate_us", stats.rtt_gate_us)
        .integer("packets_received", stats.packets_received)
        .integer("packets_rejected", stats.packets_rejected)
        .integer("frames_complete", stats.frames_complete)
        .integer("frames_recovered", stats.frames_recovered)
        .integer("loss_events", stats.loss_events)
        .integer("frames_dropped_waiting", stats.frames_dropped_waiting)
        .integer("recover_requests", stats.recover_requests)
        .integer("send_errors", stats.send_errors)
        .finish()
}

// ---- roundtrip -----------------------------------------------------------------------------------------------------

/// Runs `send` and `receive` as child processes of this executable and relays their hex lines both ways.
fn roundtrip(options: &Options) -> Result<(), String> {
    use std::process::{Command, Stdio};
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut send_args = vec![
        "send".to_string(),
        "--frames".into(),
        options.path("frames")?.display().to_string(),
    ];
    for name in ["fps", "loop", "impair", "seconds"] {
        if let Some(value) = options.text(name) {
            send_args.extend([format!("--{name}"), value.to_string()]);
        }
    }
    let spawn = |args: &[String]| {
        Command::new(&exe)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|error| error.to_string())
    };
    let mut receiver = spawn(&[
        "receive".into(),
        "--out".into(),
        options.path("out")?.display().to_string(),
    ])?;
    let mut sender = spawn(&send_args)?;
    let (tx, rx) = channel::<(bool, Option<String>)>();
    let forward = |stdout: std::process::ChildStdout,
                   from_sender: bool,
                   tx: Sender<(bool, Option<String>)>| {
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
            {
                let _ = tx.send((from_sender, Some(line)));
            }
            let _ = tx.send((from_sender, None));
        })
    };
    forward(
        sender.stdout.take().ok_or("sender stdout")?,
        true,
        tx.clone(),
    );
    forward(receiver.stdout.take().ok_or("receiver stdout")?, false, tx);
    let mut to_sender = sender.stdin.take();
    let mut to_receiver = receiver.stdin.take();
    let mut summaries: VecDeque<String> = VecDeque::new();
    let mut open = 2;
    while open > 0 {
        let Ok((from_sender, line)) = rx.recv() else {
            break;
        };
        let Some(line) = line else {
            open -= 1;
            // One side ended: close the other's stdin so it ends too.
            drop(if from_sender {
                to_receiver.take()
            } else {
                to_sender.take()
            });
            continue;
        };
        if line.starts_with('{') {
            summaries.push_back(line);
            continue;
        }
        let peer = if from_sender {
            &mut to_receiver
        } else {
            &mut to_sender
        };
        if let Some(pipe) = peer {
            let _ = writeln!(pipe, "{line}");
            let _ = pipe.flush();
        }
    }
    let _ = sender.wait();
    let _ = receiver.wait();
    for summary in summaries {
        print_line(&summary);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(keys: &[bool]) -> Vec<SourceFrame> {
        keys.iter()
            .map(|&key| SourceFrame {
                data: vec![0; 8],
                key,
                offset_us: 0,
                width: 1,
                height: 1,
            })
            .collect()
    }

    #[test]
    fn a_key_request_skips_ahead_to_the_next_key_frame_and_wraps() {
        let frames = frames(&[true, false, false, true, false]);
        let mut cursor = Cursor {
            next: 1,
            loops_done: 0,
            loops: 3,
            needs_key: true,
        };
        assert_eq!(cursor.skip_to_key(&frames), 2);
        assert_eq!(cursor.next, 3);
        cursor.next = 4;
        assert_eq!(cursor.skip_to_key(&frames), 1, "wraps to the first frame");
        assert_eq!((cursor.next, cursor.loops_done), (0, 1));
    }

    #[test]
    fn hex_round_trips_and_rejects_junk() {
        assert_eq!(
            unhex(&hex(&[0, 1, 0xab, 0xff])),
            Some(vec![0, 1, 0xab, 0xff])
        );
        assert_eq!(unhex("abc"), None);
        assert_eq!(unhex("zz"), None);
        assert_eq!(unhex("é1"), None);
    }
}
