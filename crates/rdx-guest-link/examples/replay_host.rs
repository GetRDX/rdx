use std::{
    collections::BTreeMap,
    io::Write,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc,
    },
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime},
};

use ed25519_dalek::SigningKey;
use rdx_guest::{Control, Picture, Pointer, VideoCodec};
use rdx_guest_link::{
    sign, system_clock, DesktopFault, FrameWake, GuestService, Latched, LinkEventKind, MintRequest,
    ServiceConfig, SharedDesktop, Splice, VideoFault, VideoFrame, VideoSource,
};

struct Options {
    manifest: PathBuf,
    assets: PathBuf,
    fps: u32,
    seconds: u64,
}

#[derive(Clone)]
struct AccessUnit {
    key: bool,
    bytes: Arc<[u8]>,
}

struct ReplayStream {
    codec: VideoCodec,
    width: u16,
    height: u16,
    fps: u32,
    first_key: usize,
    frames: Vec<AccessUnit>,
}

struct ReplayDesktop {
    stream: Arc<ReplayStream>,
    generation: Arc<AtomicU64>,
    encoded: Arc<AtomicU64>,
    clock: Option<ClockThread>,
    fallback_given: bool,
}

struct ClockThread {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

struct ReplayVideo {
    stream: Arc<ReplayStream>,
    generation: Arc<AtomicU64>,
    encoded: Arc<AtomicU64>,
    seen: u64,
    cursor: usize,
    pending: Option<VideoFrame>,
}

type StreamKey = (String, u16, u16, u32);
type ManifestRow = (u32, bool, PathBuf);

impl SharedDesktop for ReplayDesktop {
    fn begin(&mut self) -> Result<(), DesktopFault> {
        self.stop_clock();
        self.generation.store(1, Ordering::Release);
        self.encoded.store(0, Ordering::Release);
        self.fallback_given = false;
        Ok(())
    }

    fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
        if self.fallback_given {
            return Ok(None);
        }
        self.fallback_given = true;
        Ok(Some(Picture {
            width: 2,
            height: 2,
            rgba: [0x18, 0x20, 0x2a, 0xff].repeat(4),
        }))
    }

    fn point(&mut self, _: Pointer, _: (u16, u16)) -> Result<(), DesktopFault> {
        Ok(())
    }

    fn end(&mut self) {
        self.stop_clock();
    }

    fn video(&mut self) -> Option<Box<dyn VideoSource>> {
        Some(Box::new(ReplayVideo {
            stream: Arc::clone(&self.stream),
            generation: Arc::clone(&self.generation),
            encoded: Arc::clone(&self.encoded),
            seen: 0,
            cursor: self.stream.first_key,
            pending: None,
        }))
    }

    fn watch(&mut self, wake: FrameWake) {
        self.stop_clock();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let generation = Arc::clone(&self.generation);
        let encoded = Arc::clone(&self.encoded);
        let fps = self.stream.fps;
        let thread = std::thread::Builder::new()
            .name("rdx-replay-clock".into())
            .spawn(move || replay_clock(fps, wake, generation, encoded, thread_stop))
            .expect("start replay clock");
        self.clock = Some(ClockThread { stop, thread });
    }
}

impl ReplayDesktop {
    fn stop_clock(&mut self) {
        if let Some(clock) = self.clock.take() {
            clock.stop.store(true, Ordering::Release);
            let _ = clock.thread.join();
        }
    }
}

impl Drop for ReplayDesktop {
    fn drop(&mut self) {
        self.stop_clock();
    }
}

impl VideoSource for ReplayVideo {
    fn codecs(&self) -> u8 {
        self.stream.codec.bit()
    }

    fn latch(&mut self) -> Result<Option<Latched>, VideoFault> {
        let generation = self.generation.load(Ordering::Acquire);
        if generation == self.seen {
            return Ok(None);
        }
        self.seen = generation;
        Ok(Some(Latched {
            width: self.stream.width,
            height: self.stream.height,
            is_new: true,
        }))
    }

    fn submit(&mut self, size: (u16, u16), codec: VideoCodec, key: bool) -> Result<(), VideoFault> {
        if size != (self.stream.width, self.stream.height) || codec != self.stream.codec {
            return Err(VideoFault::Failed);
        }
        if key {
            self.cursor = self.stream.first_key;
        }
        let index = self.cursor;
        self.cursor = self.next(index);
        let frame = &self.stream.frames[index];
        self.encoded.fetch_add(1, Ordering::Relaxed);
        self.pending = Some(VideoFrame {
            key: frame.key,
            annex_b: frame.bytes.to_vec(),
        });
        Ok(())
    }

    fn poll(&mut self) -> rdx_guest_link::VideoPoll {
        self.pending.take().map_or(
            rdx_guest_link::VideoPoll::Pending,
            rdx_guest_link::VideoPoll::Frame,
        )
    }
}

impl ReplayVideo {
    fn next(&self, index: usize) -> usize {
        if index + 1 < self.stream.frames.len() {
            index + 1
        } else {
            self.stream.first_key
        }
    }
}

fn replay_clock(
    fps: u32,
    wake: FrameWake,
    generation: Arc<AtomicU64>,
    encoded: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
) {
    let interval = Duration::from_secs_f64(1.0 / f64::from(fps));
    let started = Instant::now();
    let mut tick = 1u64;
    let mut last_report = 0u64;
    while !stop.load(Ordering::Acquire) {
        let due = started + interval.mul_f64(tick as f64);
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        if stop.load(Ordering::Acquire) {
            break;
        }
        generation.fetch_add(1, Ordering::Release);
        wake.frame();
        tick += 1;
        if tick.is_multiple_of(u64::from(fps)) {
            let total = encoded.load(Ordering::Relaxed);
            eprintln!(
                "replay encoded_per_second={} total={total}",
                total - last_report
            );
            last_report = total;
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("replay host: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
    let options = options()?;
    let stream = Arc::new(load_stream(&options.manifest, options.fps)?);
    eprintln!(
        "replay selected codec={} size={}x{} fps={} frames={}",
        codec_name(stream.codec),
        stream.width,
        stream.height,
        stream.fps,
        stream.frames.len()
    );
    let splice = Splice::bind(SocketAddr::from(([127, 0, 0, 1], 0)), Some(options.assets))
        .await
        .map_err(|error| format!("bind splice: {error}"))?;
    let key = SigningKey::from_bytes(&[0x51; 32]);
    let plan = sign(
        SystemTime::now() + Duration::from_secs(options.seconds + 60),
        &[0x27; 16],
        &key,
    )
    .map_err(|_| "make local plan".to_string())?;
    let desktop = ReplayDesktop {
        stream,
        generation: Arc::new(AtomicU64::new(0)),
        encoded: Arc::new(AtomicU64::new(0)),
        clock: None,
        fallback_given: false,
    };
    let config = ServiceConfig {
        plan_key: key.verifying_key(),
        clock: system_clock(),
        owner_session: Arc::new(|| false),
        host_name: String::new(),
    };
    let (service, events) = GuestService::start(config, Box::new(desktop))
        .map_err(|error| format!("start guest service: {error}"))?;
    let base = format!("http://{}", splice.local_addr());
    let socket = format!("ws://{}", splice.local_addr());
    let minted = service
        .mint(&MintRequest {
            splice: &socket,
            page: &base,
            plan: &plan,
            seconds: options.seconds,
            control: Control::ViewOnly,
            sound: false,
            mic: false,
            billing: None,
        })
        .map_err(|error| format!("mint local link: {error}"))?;
    wait_until_waiting(&events, minted.id)?;
    println!("{}", minted.url.as_str());
    std::io::stdout()
        .flush()
        .map_err(|error| format!("print link: {error}"))?;

    tokio::select! {
        result = tokio::signal::ctrl_c() => {
            result.map_err(|error| format!("wait for ctrl-c: {error}"))?;
        }
        () = tokio::time::sleep(Duration::from_secs(options.seconds)) => {}
    }
    drop(minted);
    tokio::task::spawn_blocking(move || service.stop())
        .await
        .map_err(|error| format!("stop guest service: {error}"))?;
    splice.close().await;
    Ok(())
}

fn wait_until_waiting(
    events: &mpsc::Receiver<rdx_guest_link::LinkEvent>,
    link: rdx_guest_link::LinkId,
) -> Result<(), String> {
    loop {
        let event = events
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| "the host did not reach the splice".to_string())?;
        eprintln!("{event}");
        if event.link == link && matches!(event.kind, LinkEventKind::Waiting) {
            return Ok(());
        }
        if event.link == link && matches!(event.kind, LinkEventKind::Closed(_)) {
            return Err("the link closed before it was ready".into());
        }
    }
}

fn options() -> Result<Options, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let frames = flag(&args, "--frames").ok_or_else(usage)?;
    let assets = flag(&args, "--assets").ok_or_else(usage)?;
    let fps = flag(&args, "--fps")
        .ok_or_else(usage)?
        .parse()
        .map_err(|_| usage())?;
    if !matches!(fps, 60 | 120) {
        return Err(usage());
    }
    let seconds = flag(&args, "--seconds")
        .map_or(Ok(120), |value| value.parse())
        .map_err(|_| usage())?;
    if !(1..=3600).contains(&seconds) {
        return Err(usage());
    }
    let frames = PathBuf::from(frames);
    let manifest = if frames.is_dir() {
        frames.join("manifest.csv")
    } else {
        frames
    };
    Ok(Options {
        manifest,
        assets: PathBuf::from(assets),
        fps,
        seconds,
    })
}

fn usage() -> String {
    "usage: replay_host --frames MANIFEST_OR_DIRECTORY --assets WASM_PACKAGE_DIRECTORY --fps 60|120 [--seconds 120]".into()
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

fn load_stream(manifest: &Path, fps: u32) -> Result<ReplayStream, String> {
    let directory = manifest
        .parent()
        .ok_or_else(|| "the manifest has no directory".to_string())?;
    let text = std::fs::read_to_string(manifest)
        .map_err(|error| format!("read {}: {error}", manifest.display()))?;
    let mut groups: BTreeMap<StreamKey, Vec<ManifestRow>> = BTreeMap::new();
    for (line_number, line) in text.lines().enumerate().skip(1) {
        let fields: Vec<&str> = line.split(',').collect();
        if fields.len() != 7 {
            return Err(format!(
                "manifest line {} has seven fields",
                line_number + 1
            ));
        }
        let target_fps = parse(fields[3], line_number, "target_fps")?;
        if target_fps != fps {
            continue;
        }
        let width = parse(fields[1], line_number, "width")?;
        let height = parse(fields[2], line_number, "height")?;
        let frame = parse(fields[4], line_number, "frame")?;
        let key = fields[5]
            .parse()
            .map_err(|_| format!("manifest line {} has an invalid key", line_number + 1))?;
        let file = Path::new(fields[6]);
        if file.is_absolute() || file.components().count() != 1 {
            return Err(format!(
                "manifest line {} has an unsafe file",
                line_number + 1
            ));
        }
        groups
            .entry((fields[0].to_owned(), width, height, target_fps))
            .or_default()
            .push((frame, key, directory.join(file)));
    }
    let ((codec, width, height, fps), mut rows) = groups
        .into_iter()
        .max_by_key(|((codec, width, height, _), _)| {
            (u32::from(*width) * u32::from(*height), codec == "h264")
        })
        .ok_or_else(|| format!("the manifest has no {fps} fps stream"))?;
    rows.sort_by_key(|(frame, _, _)| *frame);
    let mut frames = Vec::with_capacity(rows.len());
    for (_, key, path) in rows {
        let bytes = std::fs::read(&path)
            .map_err(|error| format!("read replay frame {}: {error}", path.display()))?;
        if bytes.is_empty() {
            return Err(format!("replay frame {} is empty", path.display()));
        }
        frames.push(AccessUnit {
            key,
            bytes: bytes.into(),
        });
    }
    let first_key = frames
        .iter()
        .position(|frame| frame.key)
        .ok_or_else(|| "the selected stream has no key frame".to_string())?;
    Ok(ReplayStream {
        codec: parse_codec(&codec)?,
        width,
        height,
        fps,
        first_key,
        frames,
    })
}

fn parse<T: std::str::FromStr>(text: &str, line: usize, field: &str) -> Result<T, String> {
    text.parse()
        .map_err(|_| format!("manifest line {} has an invalid {field}", line + 1))
}

fn parse_codec(codec: &str) -> Result<VideoCodec, String> {
    match codec.to_ascii_lowercase().as_str() {
        "h264" => Ok(VideoCodec::H264),
        "hevc" => Ok(VideoCodec::Hevc),
        "av1" => Ok(VideoCodec::Av1),
        _ => Err(format!("unsupported replay codec {codec}")),
    }
}

fn codec_name(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => "h264",
        VideoCodec::Hevc => "hevc",
        VideoCodec::Av1 => "av1",
    }
}
