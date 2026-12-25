//! A guest link's datagram lane end to end on one machine (`docs/guest-latency.md`, "Trying the
//! datagram lane locally"): a splice with a rig's WebTransport endpoint (`--rig` with a
//! self-signed certificate) serving the page package, and a host whose stand-in desktop encodes a
//! moving picture as real H.264 (OpenH264, built from source) that a browser's WebCodecs decodes.
//! It mints a link, prints `page: <url>`, and prints every link event and the host's
//! `guest_session` line when a session ends. Everything listens on 127.0.0.1.
//!
//!   scripts/guest_pkg.sh <dir>
//!   cargo run -p rdx-guest-link --features webtransport --example datagram_probe -- --assets <dir>
//!
//! The page's carrier goes through a UDP forwarder this probe holds between the page and the
//! endpoint, which can stand in for a network:
//!
//! - `--block-udp`: the forwarder carries nothing, a carrier that cannot be reached;
//! - `--cut AT,FOR`: it carries nothing for FOR seconds from AT seconds after its first packet,
//!   and prints `udp: cut <from> <to>` (Unix time in ms) as the cut begins;
//! - `--no-lane`: the host's seat reaches the splice through a proxy that drops its
//!   `x-rdx-lane` header, so the splice takes it for a host from before the lane (an older host);
//! - `--stall AT,FOR,COUNT,EVERY` (seconds, ms, count, ms): through the same proxy (which then
//!   keeps the header), the host's bytes toward the splice pause for FOR ms, COUNT times, the
//!   first AT seconds after the seat's upgrade and each next EVERY ms after the last one began.
//!   A pause is due at its time but begins after the next WebSocket message that carries a full
//!   chunk of a frame (4 KiB or 16 KiB; the proxy reads the WebSocket framing, not what is inside), so
//!   it lands inside a frame; nothing is dropped, what the host sends meanwhile goes on afterwards. It prints `tcp: stall <from> <to>` (Unix time in ms) as each
//!   pause begins. The picture then carries noise, so that its frames are several chunks long.
//!
//! `scripts/datagram_lane_probe.py` drives it with headless Chrome. Nothing here reaches a real
//! relay, the account service or an installed RDX.
//!
//! `--route` stands up the direct route's rig instead (`route_rig`, driven by
//! `scripts/route_handout_probe.py`): a protected relay that hands out the direct route, the
//! direct machine it names, each behind a TLS front with a self-signed certificate for
//! 127.0.0.1, and the same host and picture. `--cut` and `--block-udp` then act on the direct
//! machine's carrier, and `--block-direct` and `--no-direct-host` on its front.

use std::{
    collections::HashMap,
    io::Write,
    net::SocketAddr,
    path::PathBuf,
    process::ExitCode,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use ed25519_dalek::SigningKey;
use openh264::{
    encoder::{BitRate, Encoder, EncoderConfig, FrameRate, FrameType, RateControlMode, UsageType},
    formats::YUVBuffer,
    OpenH264API,
};
use rdx_guest_link::{
    sign, system_clock, Codec, Control, DesktopFault, FrameWake, GuestService, Latched,
    LinkEventKind, MintRequest, Picture, Pointer, ServiceConfig, SessionSummary, SharedDesktop,
    Splice, VideoCodec, VideoFault, VideoFrame, VideoPoll, VideoSource, WebTransport,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
};

const WIDTH: u16 = 1280;
const HEIGHT: u16 = 720;
const FPS: u32 = 60;
const BITRATE: u32 = 8_000_000;
/// The header a lane-capable host's seat carries (§10.1), which `--no-lane` drops.
const LANE_HEADER: &str = "x-rdx-lane";
/// The most of a request head the seat's proxy reads.
const HEAD_LIMIT: usize = 16 * 1024;
/// Set by `--stall`: a band of the picture carries noise that changes every frame, so a frame is
/// multiple chunks long instead of the few KB the plain picture takes, and a pause can
/// land between the chunks of one frame.
static IS_NOISY: AtomicBool = AtomicBool::new(false);
/// The payload of a WebSocket message that carries a full chunk of a frame (4 KiB below 2 Mbps or
/// 16 KiB at/above 2 Mbps, plus 5-byte chunk header and 16-byte Noise AEAD tag), so more of that
/// frame follows it: a stall begins after the first full chunk that is due.
const FULL_CHUNK_4K_MESSAGE: usize = 5 + 4096 + 16;
const FULL_CHUNK_16K_MESSAGE: usize = 5 + 16_384 + 16;

fn is_full_chunk_message(payload: usize) -> bool {
    payload == FULL_CHUNK_4K_MESSAGE || payload == FULL_CHUNK_16K_MESSAGE
}

/// `--stall`: pauses of the host's bytes toward the splice.
#[derive(Clone, Copy)]
struct Stall {
    at: Duration,
    length: Duration,
    count: u32,
    every: Duration,
}

struct Options {
    assets: PathBuf,
    seconds: u64,
    is_blocked: bool,
    cut: Option<(Duration, Duration)>,
    has_no_lane: bool,
    stall: Option<Stall>,
    /// `--route`: the direct route's rig.
    is_route: bool,
    /// `--block-direct` (with `--route`): the direct machine's front drops every TLS connection,
    /// a direct machine the browser cannot reach.
    blocks_direct: bool,
    /// `--no-direct-host` (with `--route`): the direct machine's front drops every plain
    /// connection, so the host's dial of it never arrives.
    has_no_direct_host: bool,
}

fn usage() -> String {
    "usage: datagram_probe --assets PAGE_PACKAGE [--seconds 600] [--block-udp] [--cut AT,FOR] [--no-lane] [--stall AT,FOR,COUNT,EVERY] [--route [--block-direct] [--no-direct-host]]".into()
}

fn options() -> Result<Options, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let value = |name: &str| {
        args.iter()
            .position(|arg| arg == name)
            .and_then(|at| args.get(at + 1))
            .cloned()
    };
    let assets = PathBuf::from(value("--assets").ok_or_else(usage)?);
    let seconds = value("--seconds")
        .map_or(Ok(600), |text| text.parse())
        .map_err(|_| usage())?;
    let cut = value("--cut")
        .map(|text| {
            let (at, length) = text.split_once(',').ok_or_else(usage)?;
            let seconds = |part: &str| part.parse::<f64>().map_err(|_| usage());
            Ok::<_, String>((
                Duration::from_secs_f64(seconds(at)?),
                Duration::from_secs_f64(seconds(length)?),
            ))
        })
        .transpose()?;
    let stall = value("--stall")
        .map(|text| {
            let parts: Vec<&str> = text.split(',').collect();
            let [at, length, count, every] = parts[..] else {
                return Err(usage());
            };
            let (at, length, count, every) = (
                at.parse::<f64>().map_err(|_| usage())?,
                length.parse::<u64>().map_err(|_| usage())?,
                count.parse::<u32>().map_err(|_| usage())?,
                every.parse::<u64>().map_err(|_| usage())?,
            );
            Ok::<_, String>(Stall {
                at: Duration::from_secs_f64(at),
                length: Duration::from_millis(length),
                count,
                every: Duration::from_millis(every),
            })
        })
        .transpose()?;
    let is = |name: &str| args.iter().any(|arg| arg == name);
    let options = Options {
        assets,
        seconds,
        is_blocked: is("--block-udp"),
        cut,
        has_no_lane: is("--no-lane"),
        stall,
        is_route: is("--route"),
        blocks_direct: is("--block-direct"),
        has_no_direct_host: is("--no-direct-host"),
    };
    // The seat's proxy stands between the host and a single relay; the rig's host seats at its
    // protected relay directly, and the front's faults belong to the rig alone.
    let is_seat_proxied = options.has_no_lane || options.stall.is_some();
    let is_front_fault = options.blocks_direct || options.has_no_direct_host;
    if (options.is_route && is_seat_proxied) || (!options.is_route && is_front_fault) {
        return Err(usage());
    }
    Ok(options)
}

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis())
}

// ---------------------------------------------------------------------------------------------
// The stand-in desktop: a moving picture, encoded on a thread of its own.

/// A picture of `size` (each side rounded down to even, as I420 needs) that changes every frame:
/// a gradient that scrolls, a bright square that crosses the screen, and a band of blocks that
/// change, so every frame carries real motion and some detail.
fn draw(number: u64, size: (u16, u16)) -> YUVBuffer {
    let width = usize::from(size.0 & !1).max(16);
    let height = usize::from(size.1 & !1).max(16);
    let mut yuv = vec![0u8; width * height * 3 / 2];
    let (luma, chroma) = yuv.split_at_mut(width * height);
    let shift = (number * 4) as usize;
    let is_noisy = IS_NOISY.load(Ordering::Relaxed);
    let side = width / 8;
    let square = (number as usize * width / 160) % (width - side);
    let (top, band) = (height * 2 / 5, height / 18..height / 6);
    for y in 0..height {
        for x in 0..width {
            let mut value = ((x + y + shift) / 4 % 200 + 28) as u8;
            if (square..square + side).contains(&x) && (top..top + side).contains(&y) {
                value = 235;
            } else if band.contains(&y) {
                let block = (x / 16) as u64 * 31 + (y / 16) as u64 * 17 + number;
                value = if block.is_multiple_of(3) { 220 } else { 40 };
            }
            if is_noisy && (height / 2..height).contains(&y) {
                let hash = (x as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
                    ^ (y as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F)
                    ^ number.wrapping_mul(0x1656_67B1_9E37_79F9);
                value = value.saturating_add(((hash ^ (hash >> 29)) & 0x3f) as u8);
            }
            luma[y * width + x] = value;
        }
    }
    let (cb, cr) = chroma.split_at_mut(width * height / 4);
    for y in 0..height / 2 {
        for x in 0..width / 2 {
            cb[y * width / 2 + x] = ((x + shift / 2) % 128 + 64) as u8;
            cr[y * width / 2 + x] = ((y + shift / 3) % 128 + 64) as u8;
        }
    }
    YUVBuffer::from_vec(yuv, width, height)
}

/// One request of the encoder thread: the picture's number, the size the session asked for (the
/// capture fitted to the page) and whether it must be a key frame.
struct Ask {
    number: u64,
    size: (u16, u16),
    key: bool,
}

/// Encodes on a thread of its own, so a submission never blocks the session's desktop thread.
fn encoder_thread(asks: mpsc::Receiver<Ask>, done: mpsc::Sender<VideoPoll>, wake: WakeSlot) {
    let config = EncoderConfig::new()
        .usage_type(UsageType::ScreenContentRealTime)
        .rate_control_mode(RateControlMode::Bitrate)
        .bitrate(BitRate::from_bps(BITRATE))
        .max_frame_rate(FrameRate::from_hz(FPS as f32))
        .skip_frames(false)
        .scene_change_detect(false);
    let Ok(mut encoder) = Encoder::with_api_config(OpenH264API::from_source(), config) else {
        let _ = done.send(VideoPoll::Failed);
        return;
    };
    for ask in asks {
        if ask.key {
            encoder.force_intra_frame();
        }
        // OpenH264 starts again at a new size, with a key frame.
        let picture = draw(ask.number, ask.size);
        let result = match encoder.encode(&picture) {
            Ok(stream) => VideoPoll::Frame(VideoFrame {
                key: matches!(stream.frame_type(), FrameType::IDR),
                annex_b: stream.to_vec(),
            }),
            Err(_) => VideoPoll::Failed,
        };
        if done.send(result).is_err() {
            return;
        }
        wake.frame();
    }
}

/// The session's wake for a finished submission, set once it watches.
#[derive(Clone, Default)]
struct WakeSlot(Arc<Mutex<Option<FrameWake>>>);

impl WakeSlot {
    fn frame(&self) {
        let wake = self.0.lock().expect("wake").clone();
        if let Some(wake) = wake {
            wake.frame();
        }
    }
}

struct Moving {
    generation: Arc<AtomicU64>,
    seen: u64,
    asks: Option<mpsc::Sender<Ask>>,
    done: mpsc::Receiver<VideoPoll>,
    wake: WakeSlot,
    encoder: Option<JoinHandle<()>>,
}

impl VideoSource for Moving {
    fn codecs(&self) -> u8 {
        Codec::H264.bit()
    }

    fn latch(&mut self) -> Result<Option<Latched>, VideoFault> {
        let generation = self.generation.load(Ordering::Acquire);
        let is_new = generation != self.seen;
        self.seen = generation;
        Ok((generation > 0).then_some(Latched {
            width: WIDTH,
            height: HEIGHT,
            is_new,
        }))
    }

    fn submit(&mut self, size: (u16, u16), codec: VideoCodec, key: bool) -> Result<(), VideoFault> {
        if codec != VideoCodec::H264 {
            return Err(VideoFault::Failed);
        }
        let asks = self.asks.as_ref().ok_or(VideoFault::Failed)?;
        asks.send(Ask {
            number: self.seen,
            size,
            key,
        })
        .map_err(|_| VideoFault::Failed)
    }

    fn poll(&mut self) -> VideoPoll {
        self.done.try_recv().unwrap_or(VideoPoll::Pending)
    }

    fn watch_output(&mut self, wake: FrameWake) {
        *self.wake.0.lock().expect("wake") = Some(wake);
    }
}

impl Drop for Moving {
    fn drop(&mut self) {
        self.asks = None;
        if let Some(encoder) = self.encoder.take() {
            let _ = encoder.join();
        }
    }
}

struct Clock {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

struct Desktop {
    generation: Arc<AtomicU64>,
    clock: Option<Clock>,
    has_given_picture: bool,
}

impl Desktop {
    fn stop_clock(&mut self) {
        if let Some(clock) = self.clock.take() {
            clock.stop.store(true, Ordering::Release);
            let _ = clock.thread.join();
        }
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.stop_clock();
    }
}

impl SharedDesktop for Desktop {
    fn begin(&mut self) -> Result<(), DesktopFault> {
        self.has_given_picture = false;
        Ok(())
    }

    /// A small still picture, once a session: what the session shows before its video, or as
    /// JPEG where it must.
    fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
        if self.has_given_picture {
            return Ok(None);
        }
        self.has_given_picture = true;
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
        let (asks, asked) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let wake = WakeSlot::default();
        let thread_wake = wake.clone();
        let encoder = std::thread::Builder::new()
            .name("rdx-probe-encoder".into())
            .spawn(move || encoder_thread(asked, finished, thread_wake))
            .ok()?;
        Some(Box::new(Moving {
            generation: Arc::clone(&self.generation),
            seen: 0,
            asks: Some(asks),
            done,
            wake,
            encoder: Some(encoder),
        }))
    }

    fn watch(&mut self, wake: FrameWake) {
        self.stop_clock();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let generation = Arc::clone(&self.generation);
        let thread = std::thread::Builder::new()
            .name("rdx-probe-clock".into())
            .spawn(move || {
                let interval = Duration::from_secs_f64(1.0 / f64::from(FPS));
                let started = Instant::now();
                let mut tick = 1u32;
                while !thread_stop.load(Ordering::Acquire) {
                    let due = started + interval * tick;
                    std::thread::sleep(due.saturating_duration_since(Instant::now()));
                    generation.fetch_add(1, Ordering::Release);
                    wake.frame();
                    tick += 1;
                }
            })
            .expect("start the picture's clock");
        self.clock = Some(Clock { stop, thread });
    }

    fn summary(&mut self, summary: &SessionSummary) {
        println!("{summary}");
        let _ = std::io::stdout().flush();
    }
}

// ---------------------------------------------------------------------------------------------
// The network between the page and the endpoint.

/// Whether the forwarder carries a packet now: never when blocked, and not inside the cut.
struct Faults {
    is_blocked: bool,
    cut: Option<(Duration, Duration)>,
    first: Mutex<Option<Instant>>,
}

impl Faults {
    fn carries(&self, now: Instant) -> bool {
        if self.is_blocked {
            return false;
        }
        let Some((at, length)) = self.cut else {
            return true;
        };
        let first = *self.first.lock().expect("faults").get_or_insert_with(|| {
            let begins = unix_ms() + at.as_millis();
            let ends = begins + length.as_millis();
            println!("udp: cut {begins} {ends}");
            now
        });
        let since = now.duration_since(first);
        !(at..at + length).contains(&since)
    }
}

/// A UDP forwarder: every address that sends to `front` gets a socket of its own toward
/// `endpoint`, so the endpoint sees one peer for each page connection.
async fn forward(front: Arc<UdpSocket>, endpoint: SocketAddr, faults: Arc<Faults>) {
    let mut toward: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::new();
    let mut buffer = vec![0u8; 65536];
    loop {
        let Ok((length, from)) = front.recv_from(&mut buffer).await else {
            return;
        };
        let upstream = match toward.get(&from) {
            Some(upstream) => Arc::clone(upstream),
            None => {
                let Ok(upstream) = UdpSocket::bind(("127.0.0.1", 0)).await else {
                    continue;
                };
                if upstream.connect(endpoint).await.is_err() {
                    continue;
                }
                let upstream = Arc::new(upstream);
                tokio::spawn(back(
                    Arc::clone(&upstream),
                    Arc::clone(&front),
                    from,
                    Arc::clone(&faults),
                ));
                toward.insert(from, Arc::clone(&upstream));
                upstream
            }
        };
        if faults.carries(Instant::now()) {
            let _ = upstream.send(&buffer[..length]).await;
        }
    }
}

async fn back(
    upstream: Arc<UdpSocket>,
    front: Arc<UdpSocket>,
    to: SocketAddr,
    faults: Arc<Faults>,
) {
    let mut buffer = vec![0u8; 65536];
    while let Ok(length) = upstream.recv(&mut buffer).await {
        if faults.carries(Instant::now()) {
            let _ = front.send_to(&buffer[..length], to).await;
        }
    }
}

/// The seat's proxy: each connection's request head (without its `x-rdx-lane` header when
/// `drops_lane`), then both directions as they come, the host's with `stall`'s pauses.
async fn proxy_seat(
    listener: TcpListener,
    splice: SocketAddr,
    drops_lane: bool,
    stall: Option<Stall>,
) {
    while let Ok((mut from, _)) = listener.accept().await {
        tokio::spawn(async move {
            let Ok(mut to) = TcpStream::connect(splice).await else {
                return;
            };
            let mut head = Vec::new();
            let mut chunk = [0u8; 4096];
            let end = loop {
                let Ok(read) = from.read(&mut chunk).await else {
                    return;
                };
                if read == 0 || head.len() > HEAD_LIMIT {
                    return;
                }
                head.extend_from_slice(&chunk[..read]);
                if let Some(at) = head.windows(4).position(|w| w == b"\r\n\r\n") {
                    break at + 4;
                }
            };
            let text = String::from_utf8_lossy(&head[..end]).into_owned();
            let kept: String = text
                .split_inclusive("\r\n")
                .filter(|line| {
                    let name = line.split(':').next().unwrap_or("").trim();
                    !(drops_lane && name.eq_ignore_ascii_case(LANE_HEADER))
                })
                .collect();
            if to.write_all(kept.as_bytes()).await.is_err()
                || to.write_all(&head[end..]).await.is_err()
            {
                return;
            }
            let _ = match stall {
                Some(stall) => carry_with_stalls(from, to, stall).await,
                None => tokio::io::copy_bidirectional(&mut from, &mut to)
                    .await
                    .map(|_| ()),
            };
        });
    }
}

/// The first WebSocket frame in `bytes`, if it is whole: its length with its head, and its
/// payload's length.
fn whole_frame(bytes: &[u8]) -> Option<(usize, usize)> {
    let second = *bytes.get(1)?;
    let (head, payload) = match second & 0x7f {
        126 => (
            4,
            usize::from(u16::from_be_bytes([*bytes.get(2)?, *bytes.get(3)?])),
        ),
        127 => (
            10,
            usize::try_from(u64::from_be_bytes(bytes.get(2..10)?.try_into().ok()?)).ok()?,
        ),
        short => (2, usize::from(short)),
    };
    let head = head + if second & 0x80 == 0 { 0 } else { 4 };
    (bytes.len() >= head + payload).then_some((head + payload, payload))
}

/// Both directions of one seat connection, the host's toward the splice pausing as `stall` says:
/// frame by frame, so that a pause can follow a whole chunk message and lands inside a frame.
async fn carry_with_stalls(
    from: TcpStream,
    to: TcpStream,
    stall: Stall,
) -> Result<(), std::io::Error> {
    let (mut host_in, mut host_out) = from.into_split();
    let (mut splice_in, mut splice_out) = to.into_split();
    let back = tokio::io::copy(&mut splice_in, &mut host_out);
    let forth = async {
        let mut due = tokio::time::Instant::now() + stall.at;
        let mut left = stall.count;
        let mut pending: Vec<u8> = Vec::new();
        let mut buffer = [0u8; 4096];
        let mut is_open = true;
        while is_open {
            while let Some((length, payload)) = whole_frame(&pending) {
                let frame: Vec<u8> = pending.drain(..length).collect();
                splice_out.write_all(&frame).await?;
                if left == 0 || !is_full_chunk_message(payload) || tokio::time::Instant::now() < due
                {
                    continue;
                }
                let begun = tokio::time::Instant::now();
                let from_ms = unix_ms();
                println!(
                    "tcp: stall {from_ms} {}",
                    from_ms + stall.length.as_millis()
                );
                while is_open {
                    tokio::select! {
                        read = host_in.read(&mut buffer) => {
                            let read = read?;
                            is_open = read > 0;
                            pending.extend_from_slice(&buffer[..read]);
                        }
                        () = tokio::time::sleep_until(begun + stall.length) => break,
                    }
                }
                left -= 1;
                due = begun + stall.every;
            }
            let read = host_in.read(&mut buffer).await?;
            is_open = read > 0;
            pending.extend_from_slice(&buffer[..read]);
        }
        splice_out.write_all(&pending).await
    };
    tokio::select! {
        result = back => result.map(|_| ()),
        result = forth => result,
    }
}

// ---------------------------------------------------------------------------------------------

mod route_rig;

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("datagram probe: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
    let options = options()?;
    if options.is_route {
        return route_rig::run(&options).await;
    }
    IS_NOISY.store(options.stall.is_some(), Ordering::Relaxed);
    let local = SocketAddr::from(([127, 0, 0, 1], 0));
    let front = UdpSocket::bind(local)
        .await
        .map_err(|error| format!("bind the forwarder: {error}"))?;
    let front_addr = front.local_addr().map_err(|error| error.to_string())?;
    let origin = format!("https://{front_addr}");
    let endpoint =
        WebTransport::self_signed_rig(local, &origin).map_err(|error| error.to_string())?;
    let splice = Splice::bind_webtransport(local, Some(options.assets.clone()), endpoint)
        .await
        .map_err(|error| format!("bind the splice: {error}"))?;
    let endpoint_addr = splice
        .webtransport_addr()
        .ok_or("the splice has no endpoint")?;
    let faults = Arc::new(Faults {
        is_blocked: options.is_blocked,
        cut: options.cut,
        first: Mutex::new(None),
    });
    tokio::spawn(forward(Arc::new(front), endpoint_addr, faults));

    let seat = if options.has_no_lane || options.stall.is_some() {
        let listener = TcpListener::bind(local)
            .await
            .map_err(|error| format!("bind the proxy: {error}"))?;
        let addr = listener.local_addr().map_err(|error| error.to_string())?;
        tokio::spawn(proxy_seat(
            listener,
            splice.local_addr(),
            options.has_no_lane,
            options.stall,
        ));
        addr
    } else {
        splice.local_addr()
    };

    let page = format!("http://{}", splice.local_addr());
    let (service, minted) = start_host(seat, &page, options.seconds).await?;
    println!("page: {}", minted.url.as_str());
    std::io::stdout()
        .flush()
        .map_err(|error| format!("print the link: {error}"))?;

    wait_for_the_end(options.seconds).await?;
    drop(minted);
    tokio::task::spawn_blocking(move || service.stop())
        .await
        .map_err(|error| format!("stop the host: {error}"))?;
    splice.close().await;
    Ok(())
}

/// Until ctrl-c, or `seconds` at most.
async fn wait_for_the_end(seconds: u64) -> Result<(), String> {
    tokio::select! {
        result = tokio::signal::ctrl_c() => {
            result.map_err(|error| format!("wait for ctrl-c: {error}"))?;
        }
        () = tokio::time::sleep(Duration::from_secs(seconds)) => {}
    }
    Ok(())
}

/// The host with the moving picture, a link of `seconds` minted for the splice at `seat` and
/// the page at `page`, once the host's seat waits there. Every link event goes to stderr.
async fn start_host(
    seat: SocketAddr,
    page: &str,
    seconds: u64,
) -> Result<(GuestService, rdx_guest_link::Minted), String> {
    let key = SigningKey::from_bytes(&[0x51; 32]);
    let plan = sign(
        SystemTime::now() + Duration::from_secs(seconds + 60),
        &[0x27; 16],
        &key,
    )
    .map_err(|_| "make a local plan".to_string())?;
    let config = ServiceConfig {
        plan_key: key.verifying_key(),
        clock: system_clock(),
        owner_session: Arc::new(|| false),
        host_name: String::new(),
    };
    let desktop = Desktop {
        generation: Arc::new(AtomicU64::new(0)),
        clock: None,
        has_given_picture: false,
    };
    let (service, events) = GuestService::start(config, Box::new(desktop))
        .map_err(|error| format!("start the host: {error}"))?;
    let minted = service
        .mint(&MintRequest {
            splice: &format!("ws://{seat}"),
            page,
            plan: &plan,
            seconds,
            control: Control::ViewOnly,
            sound: false,
            mic: false,
            billing: None,
        })
        .map_err(|error| format!("mint a link: {error}"))?;
    let link = minted.id;
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut ready = Some(ready_tx);
        while let Ok(event) = events.recv() {
            eprintln!("host: {event}");
            if event.link == link && matches!(event.kind, LinkEventKind::Waiting) {
                if let Some(ready) = ready.take() {
                    let _ = ready.send(());
                }
            }
        }
    });
    tokio::task::spawn_blocking(move || ready_rx.recv_timeout(Duration::from_secs(10)))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|_| "the host did not reach the splice".to_string())?;
    Ok((service, minted))
}
