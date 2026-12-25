//! A guest-link host as its owner and its guests meet it: the service mints links, dials a
//! local splice, and reports what it did; guests dial the same splice as the page does.

use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        mpsc as std_mpsc, Arc, Condvar, Mutex,
    },
    time::{Duration, Instant, SystemTime},
};

use ed25519_dalek::SigningKey;
use futures_util::{SinkExt, StreamExt};
use rdx_control::guest::GuestSound;
use rdx_guest::{
    ButtonPointer, Buttons, Codec, Control, CursorKeyword, CursorMode, CursorShape, CursorUpdate,
    GuestAnswer, GuestLink, GuestRefusal, GuestRequest, GuestViewport, HandshakeError, Key, Media,
    Motion, PaceLaneKind, PageSession, PageStep, Picture, Pointer, QualityAudio, QualityRequest,
    ReceiveProgress, Sound, Video, VideoCodec, Wheel, GUEST_REFUSAL, MAX_VIDEO, OFFERS_EXT_CURSOR,
    OFFERS_EXT_DIAGNOSTICS, OFFERS_KEYS, OFFERS_POINTER, OFFERS_QUALITY, OFFERS_RECEIVE_PROGRESS,
};
use rdx_guest_link::{
    cursor_feed, sign, sound_feed, Clock, CursorFeed, CursorSample, CursorSender, DesktopFault,
    DialFault, FrameWake, GuestService, Latched, LinkClose, LinkEvent, LinkEventKind, MintRefusal,
    MintRequest, Minted, NotAdmitted, ServiceConfig, SessionEnd, SessionSummary, SharedDesktop,
    SoundFeed, SoundSender, SoundSent, Splice, VideoFault, VideoFrame, VideoRate, VideoSource,
    MAX_LINKS,
};
use rdx_input::quality::Settings;
use rdx_input::{KeyTransition, PhysicalKey};
use tokio::{net::TcpStream, sync::mpsc};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};

type GuestSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type GuestWrite = futures_util::stream::SplitSink<GuestSocket, Message>;
type GuestRead = futures_util::stream::SplitStream<GuestSocket>;

const HOST_FEATURES: u8 = OFFERS_QUALITY | OFFERS_RECEIVE_PROGRESS;

const WAIT: Duration = Duration::from_secs(10);
/// How long a host that is still sending usually goes without taking a picture: it asks every
/// 40 ms, and a noise picture is sent in milliseconds. A loaded machine can hold it quiet longer,
/// so a quiet spell is a hint that the host has stopped, never proof: a test that needs the host
/// stopped confirms it, as `stuck` does with a probe.
const QUIET: Duration = Duration::from_millis(750);
/// The most probes `stuck` sends before it calls a host that keeps sending endless.
const MOST_PROBES: u16 = 20;

/// A clock the test moves by hand. Both halves start at the real time.
struct Manual {
    mono: Instant,
    wall: SystemTime,
    offset_ms: AtomicU64,
    wall_extra_ms: AtomicU64,
}

impl Manual {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            mono: Instant::now(),
            wall: SystemTime::now(),
            offset_ms: AtomicU64::new(0),
            wall_extra_ms: AtomicU64::new(0),
        })
    }

    fn advance(&self, by: Duration) {
        let ms = u64::try_from(by.as_millis()).expect("a test step");
        self.offset_ms.fetch_add(ms, Ordering::SeqCst);
    }

    /// Moves only the wall clock, as setting the date does.
    fn advance_wall(&self, by: Duration) {
        let ms = u64::try_from(by.as_millis()).expect("a test step");
        self.wall_extra_ms.fetch_add(ms, Ordering::SeqCst);
    }

    fn clock(self: &Arc<Self>) -> Clock {
        let manual = Arc::clone(self);
        Arc::new(move || {
            let offset = Duration::from_millis(manual.offset_ms.load(Ordering::SeqCst));
            let extra = Duration::from_millis(manual.wall_extra_ms.load(Ordering::SeqCst));
            rdx_guest::Now {
                mono: manual.mono + offset,
                wall: manual.wall + offset + extra,
            }
        })
    }
}

fn key() -> SigningKey {
    SigningKey::from_bytes(&[0x11; 32])
}

fn plan_until(end: SystemTime) -> Vec<u8> {
    sign(end, &[7; 16], &key()).expect("sign")
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    Begin,
    Picture,
    Point(Pointer, (u16, u16)),
    Key(PhysicalKey, KeyTransition),
    Pointer(ButtonPointer, (u16, u16)),
    Motion(Motion),
    Wheel(Wheel),
    Tick,
    End,
}

/// Holds the desktop thread inside `point`, `pointer`, `motion` and `wheel` while closed, as a
/// desktop that falls behind does.
#[derive(Clone, Default)]
struct Gate(Arc<(Mutex<bool>, Condvar)>);

impl Gate {
    fn close(&self) {
        *self.0 .0.lock().unwrap() = true;
    }

    fn open(&self) {
        *self.0 .0.lock().unwrap() = false;
        self.0 .1.notify_all();
    }

    fn pass(&self) {
        let (closed, changed) = &*self.0;
        let mut closed = closed.lock().unwrap();
        while *closed {
            closed = changed.wait(closed).unwrap();
        }
    }
}

/// What the test's screen captured last, and how many pictures it has captured. A picture shown
/// replaces the one before, as a capture keeps only its newest frame.
#[derive(Default)]
struct Captured {
    newest: Option<Picture>,
    count: u64,
    /// When the newest picture was shown, which is when the capture had it.
    arrived: Option<Instant>,
}

/// A screen the test fills: `picture` gives the newest picture once, and none while nothing new
/// was shown, as a Mac's capture sends none while the screen is still; its video source sees
/// every newest picture too, whatever `picture` gave. Every call to `picture` that gives one is
/// reported.
#[derive(Clone)]
struct Probe {
    screen: Arc<Mutex<Captured>>,
    /// The count of the last picture `picture` gave.
    given: u64,
    /// While set, every picture asked for is a new one of noise, which JPEG cannot make small.
    noise: Arc<AtomicBool>,
    seen_pictures: u32,
    seen: std_mpsc::Sender<Seen>,
    gate: Gate,
    /// While set, the screen is the owner's: the desktop says so instead of a picture.
    owner_took: Arc<AtomicBool>,
    /// Holds the desktop thread inside `begin` while closed, as a Mac waits on its main thread.
    begin_gate: Gate,
    /// While set, `begin` refuses with this fault.
    begin_refusal: Arc<Mutex<Option<DesktopFault>>>,
    encoding: Encoding,
    /// Every session's summary, kept apart from `seen`, since it may come before or after `end`.
    summaries: std_mpsc::Sender<SessionSummary>,
    pointing: Pointing,
}

/// Whether the test's desktop applies the pointer's buttons, movement and wheel, and how it
/// answers them.
#[derive(Clone, Default)]
struct Pointing {
    /// Read when a session begins: set, the desktop applies them.
    applies: Arc<AtomicBool>,
    /// While set, `motion` fails, as a desktop whose input broke does.
    motion_fails: Arc<AtomicBool>,
    /// While set, every tick is reported in `seen`.
    reports_ticks: Arc<AtomicBool>,
}

/// Whether the test's desktop can encode video and share sound, and whether its encoder fails,
/// drops pictures or makes no key frame.
#[derive(Clone, Default)]
struct Encoding {
    /// Read when a session begins: the offer bits of the codecs the desktop's video source
    /// encodes, or none for a desktop with no source.
    codecs: Arc<AtomicU8>,
    /// While set, the encoder fails.
    failing: Arc<AtomicBool>,
    /// Set, the encoder drops the next picture, as rate control does, and clears it.
    drop_next: Arc<AtomicBool>,
    /// While set, the encoder makes only frames that are not key frames.
    deltas_only: Arc<AtomicBool>,
    keys_only: Arc<AtomicBool>,
    /// Read when a session begins: set, the desktop hands the session a sound feed, whose sender
    /// the test then holds in `sound`.
    has_sound: Arc<AtomicBool>,
    /// Read when a session begins: set, the desktop hands the session a cursor feed, whose sender
    /// the test then holds in `cursor`.
    has_cursor: Arc<AtomicBool>,
    cursor: Arc<Mutex<Option<CursorSender>>>,
    cursor_visible_calls: Arc<Mutex<Vec<bool>>>,
    /// Read when a session begins: whether the desktop applies keys.
    applies_keys: Arc<AtomicBool>,
    sound: Arc<Mutex<Option<SoundSender>>>,
    /// Read when a session begins: set, the desktop keeps the wake its session hands over in
    /// `wake`, and every picture shown calls it, as a desktop's capture does.
    wakes: Arc<AtomicBool>,
    wake: Arc<Mutex<Option<FrameWake>>>,
    /// Every rate the session asked of the video source, in turn.
    rates: Arc<Mutex<Vec<VideoRate>>>,
    frame_bytes: Arc<AtomicU64>,
    /// How many times the session had the video source latch a frame.
    latches: Arc<AtomicU64>,
    hold_output: Arc<AtomicBool>,
    pending_output: Arc<Mutex<Option<rdx_guest_link::VideoPoll>>>,
    output_wake: Arc<Mutex<Option<FrameWake>>>,
    /// While set, the frames it names are as long as it says, whatever the rate's budget.
    oversize: Arc<Mutex<Option<Oversize>>>,
    /// Milliseconds an encode takes, whatever its size: the output is not polled out until this
    /// long after its submission, as a slow hardware encoder's is.
    encode_delay_ms: Arc<AtomicU64>,
}

/// Frames the video source makes longer than its rate's budget, as a rich full-screen change
/// makes them.
#[derive(Clone, Copy)]
enum Oversize {
    /// A frame of a picture of this colour is as many bytes long as the rate last set is bits a
    /// second, as a hardware encoder lets one frame of a rich change take a share of its data-rate
    /// limit: over the wire's limit at a few Mbit/s, within it once the rate is lowered by the
    /// overshoot.
    Of([u8; 3]),
    /// Every frame takes this many bytes, whatever the rate.
    Every(usize),
}

impl Oversize {
    fn bytes(self, colour: &[u8], bits_per_second: u32) -> Option<usize> {
        match self {
            Self::Of(of) if of == colour => Some(bits_per_second as usize),
            Self::Of(_) => None,
            Self::Every(bytes) => Some(bytes),
        }
    }
}

/// A video source whose frame is a start code, a slice of the kind asked for (an IDR slice for a
/// key frame) and the colour of the latched picture's first pixel, so a guest can tell what it was
/// sent, padded to the bytes a frame of the rate it was last asked for may take, as a busy
/// screen's encoder spends its rate. It latches the screen's newest picture, as a desktop's own
/// capture does.
struct Painter {
    screen: Arc<Mutex<Captured>>,
    latched: Option<Picture>,
    /// The count of the picture latched.
    seen: u64,
    /// When the picture latched was shown.
    latched_at: Option<Instant>,
    codecs: u8,
    encoding: Encoding,
    owner_took: Arc<AtomicBool>,
    /// The bytes a frame of the last rate asked for may take.
    budget: usize,
    /// The last rate asked for, in bits a second.
    bits_per_second: u32,
    /// When the encode now outstanding was submitted.
    submitted_at: Instant,
}

impl VideoSource for Painter {
    fn codecs(&self) -> u8 {
        self.codecs
    }

    fn latch(&mut self) -> Result<Option<Latched>, VideoFault> {
        self.encoding.latches.fetch_add(1, Ordering::SeqCst);
        // A screen taken for the owner captures nothing more for the guest.
        if self.owner_took.load(Ordering::SeqCst) {
            return Err(VideoFault::Failed);
        }
        let screen = self.screen.lock().unwrap();
        let is_new = screen.count > self.seen;
        if is_new {
            self.seen = screen.count;
            self.latched = screen.newest.clone();
            self.latched_at = screen.arrived;
        }
        Ok(self.latched.as_ref().map(|picture| Latched {
            width: picture.width,
            height: picture.height,
            is_new,
        }))
    }

    fn captured_at(&self) -> Option<Instant> {
        self.latched_at
    }

    fn submit(&mut self, size: (u16, u16), codec: VideoCodec, key: bool) -> Result<(), VideoFault> {
        let Some(picture) = self.latched.as_ref() else {
            return Err(VideoFault::Failed);
        };
        let fits = size.0 <= picture.width && size.1 <= picture.height;
        let is_even = [size.0, size.1]
            .iter()
            .all(|side| *side > 0 && side.is_multiple_of(2));
        let is_known = self.codecs & codec.bit() != 0;
        if self.encoding.failing.load(Ordering::SeqCst) || !fits || !is_even || !is_known {
            return Err(VideoFault::Failed);
        }
        let output = if self.encoding.drop_next.swap(false, Ordering::SeqCst) {
            rdx_guest_link::VideoPoll::Dropped
        } else {
            let key = (key || self.encoding.keys_only.load(Ordering::SeqCst))
                && !self.encoding.deltas_only.load(Ordering::SeqCst);
            let slice = match (codec, key) {
                (VideoCodec::H264, true) => 0x65,
                (VideoCodec::H264, false) => 0x41,
                (VideoCodec::Hevc, true) => 0x26,
                (VideoCodec::Hevc, false) => 0x02,
                // A sequence header's or a frame's OBU header; the bytes are never decoded.
                (VideoCodec::Av1, true) => 0x0a,
                (VideoCodec::Av1, false) => 0x32,
            };
            let mut annex_b = vec![0, 0, 0, 1, slice];
            annex_b.extend_from_slice(&picture.rgba[..3]);
            let bytes = self.encoding.frame_bytes.load(Ordering::SeqCst) as usize;
            annex_b.resize(annex_b.len().max(self.budget).max(bytes), 0);
            let oversize = *self.encoding.oversize.lock().unwrap();
            if let Some(long) =
                oversize.and_then(|rule| rule.bytes(&picture.rgba[..3], self.bits_per_second))
            {
                annex_b.resize(long, 0);
            }
            rdx_guest_link::VideoPoll::Frame(VideoFrame { key, annex_b })
        };
        *self.encoding.pending_output.lock().unwrap() = Some(output);
        self.submitted_at = Instant::now();
        if !self.encoding.hold_output.load(Ordering::SeqCst) {
            if let Some(wake) = self.encoding.output_wake.lock().unwrap().as_ref() {
                wake.frame();
            }
        }
        Ok(())
    }

    fn poll(&mut self) -> rdx_guest_link::VideoPoll {
        let delay = Duration::from_millis(self.encoding.encode_delay_ms.load(Ordering::SeqCst));
        if self.encoding.hold_output.load(Ordering::SeqCst) || self.submitted_at.elapsed() < delay {
            return rdx_guest_link::VideoPoll::Pending;
        }
        self.encoding
            .pending_output
            .lock()
            .unwrap()
            .take()
            .unwrap_or(rdx_guest_link::VideoPoll::Pending)
    }

    fn watch_output(&mut self, wake: FrameWake) {
        *self.encoding.output_wake.lock().unwrap() = Some(wake);
    }

    fn set_rate(&mut self, rate: VideoRate) {
        let per_frame = rate.bits_per_second / rate.frames_per_second.max(1) / 8;
        self.budget = usize::try_from(per_frame).expect("a frame's bytes");
        self.bits_per_second = rate.bits_per_second;
        self.encoding.rates.lock().unwrap().push(rate);
    }
}

fn noise(seed: u32) -> Picture {
    let side = 256u16;
    let mut state = seed.wrapping_mul(2_654_435_761) | 1;
    let rgba = (0..usize::from(side) * usize::from(side) * 4)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect();
    Picture {
        width: side,
        height: side,
        rgba,
    }
}

impl SharedDesktop for Probe {
    fn begin(&mut self) -> Result<(), DesktopFault> {
        let _ = self.seen.send(Seen::Begin);
        self.begin_gate.pass();
        match *self.begin_refusal.lock().unwrap() {
            Some(fault) => Err(fault),
            None => Ok(()),
        }
    }

    fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
        if self.owner_took.load(Ordering::SeqCst) {
            return Err(DesktopFault::OwnerSession);
        }
        let mut picture = {
            let screen = self.screen.lock().unwrap();
            let is_new = screen.count > self.given;
            self.given = screen.count;
            screen.newest.clone().filter(|_| is_new)
        };
        if picture.is_none() && self.noise.load(Ordering::SeqCst) {
            picture = Some(noise(self.seen_pictures));
        }
        if picture.is_some() {
            self.seen_pictures += 1;
            let _ = self.seen.send(Seen::Picture);
        }
        Ok(picture)
    }

    fn point(&mut self, pointer: Pointer, size: (u16, u16)) -> Result<(), DesktopFault> {
        let _ = self.seen.send(Seen::Point(pointer, size));
        self.gate.pass();
        Ok(())
    }

    fn end(&mut self) {
        let _ = self.seen.send(Seen::End);
    }

    fn video(&mut self) -> Option<Box<dyn VideoSource>> {
        let codecs = self.encoding.codecs.load(Ordering::SeqCst);
        (codecs != 0).then(|| {
            Box::new(Painter {
                screen: Arc::clone(&self.screen),
                latched: None,
                seen: 0,
                latched_at: None,
                codecs,
                encoding: self.encoding.clone(),
                owner_took: Arc::clone(&self.owner_took),
                budget: 0,
                bits_per_second: 0,
                submitted_at: Instant::now(),
            }) as Box<dyn VideoSource>
        })
    }

    fn sound(&mut self) -> Option<SoundFeed> {
        if !self.encoding.has_sound.load(Ordering::SeqCst) {
            return None;
        }
        let (sender, feed) = sound_feed();
        *self.encoding.sound.lock().unwrap() = Some(sender);
        Some(feed)
    }

    fn cursor(&mut self) -> Option<CursorFeed> {
        if !self.encoding.has_cursor.load(Ordering::SeqCst) {
            return None;
        }
        let (sender, feed) = cursor_feed();
        *self.encoding.cursor.lock().unwrap() = Some(sender);
        Some(feed)
    }

    fn set_cursor_visible(&mut self, visible: bool) {
        self.encoding
            .cursor_visible_calls
            .lock()
            .unwrap()
            .push(visible);
    }

    fn applies_keys(&self) -> bool {
        self.encoding.applies_keys.load(Ordering::SeqCst)
    }

    fn key(&mut self, key: PhysicalKey, transition: KeyTransition) -> Result<(), DesktopFault> {
        let _ = self.seen.send(Seen::Key(key, transition));
        Ok(())
    }

    fn watch(&mut self, wake: FrameWake) {
        if self.encoding.wakes.load(Ordering::SeqCst) {
            *self.encoding.wake.lock().unwrap() = Some(wake);
        }
    }

    fn summary(&mut self, summary: &SessionSummary) {
        let _ = self.summaries.send(summary.clone());
    }

    fn applies_pointer(&self) -> bool {
        self.pointing.applies.load(Ordering::SeqCst)
    }

    fn pointer(&mut self, pointer: ButtonPointer, size: (u16, u16)) -> Result<(), DesktopFault> {
        let _ = self.seen.send(Seen::Pointer(pointer, size));
        self.gate.pass();
        Ok(())
    }

    fn motion(&mut self, motion: Motion) -> Result<(), DesktopFault> {
        let _ = self.seen.send(Seen::Motion(motion));
        self.gate.pass();
        if self.pointing.motion_fails.load(Ordering::SeqCst) {
            return Err(DesktopFault::Failed);
        }
        Ok(())
    }

    fn wheel(&mut self, wheel: Wheel) -> Result<(), DesktopFault> {
        let _ = self.seen.send(Seen::Wheel(wheel));
        self.gate.pass();
        Ok(())
    }

    fn tick(&mut self) {
        if self.pointing.reports_ticks.load(Ordering::SeqCst) {
            let _ = self.seen.send(Seen::Tick);
        }
    }
}

/// Hands a blocking receiver's items to async code.
fn forward<T: Send + 'static>(from: std_mpsc::Receiver<T>) -> mpsc::UnboundedReceiver<T> {
    let (to, received) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for item in from {
            if to.send(item).is_err() {
                break;
            }
        }
    });
    received
}

struct Host {
    splice: Splice,
    service: GuestService,
    events: mpsc::UnboundedReceiver<LinkEvent>,
    /// Events of other links, kept for when the test asks for them.
    held: VecDeque<LinkEvent>,
    screen: Arc<Mutex<Captured>>,
    seen: mpsc::UnboundedReceiver<Seen>,
    gate: Gate,
    noise: Arc<AtomicBool>,
    /// What the host's gate reads: whether one of the owner's own sessions is open.
    owner_open: Arc<AtomicBool>,
    owner_took: Arc<AtomicBool>,
    begin_gate: Gate,
    begin_refusal: Arc<Mutex<Option<DesktopFault>>>,
    encoding: Encoding,
    /// Whether the links minted from now on carry sound (`rdx host guest --audio`).
    mints_sound: AtomicBool,
    summaries: mpsc::UnboundedReceiver<SessionSummary>,
    pointing: Pointing,
}

impl Host {
    async fn start(clock: Clock) -> Self {
        let splice = Splice::bind(SocketAddr::from(([127, 0, 0, 1], 0)), None)
            .await
            .expect("bind");
        let (seen, seen_rx) = std_mpsc::channel();
        let screen = Arc::new(Mutex::new(Captured::default()));
        let gate = Gate::default();
        let noise = Arc::new(AtomicBool::new(false));
        let owner_open = Arc::new(AtomicBool::new(false));
        let owner_took = Arc::new(AtomicBool::new(false));
        let begin_gate = Gate::default();
        let begin_refusal = Arc::new(Mutex::new(None));
        let encoding = Encoding::default();
        let (summaries, summaries_rx) = std_mpsc::channel();
        let pointing = Pointing::default();
        let probe = Probe {
            screen: Arc::clone(&screen),
            given: 0,
            noise: Arc::clone(&noise),
            seen_pictures: 0,
            seen,
            gate: gate.clone(),
            owner_took: Arc::clone(&owner_took),
            begin_gate: begin_gate.clone(),
            begin_refusal: Arc::clone(&begin_refusal),
            encoding: encoding.clone(),
            summaries,
            pointing: pointing.clone(),
        };
        let gate_reads = Arc::clone(&owner_open);
        let config = ServiceConfig {
            plan_key: key().verifying_key(),
            clock,
            owner_session: Arc::new(move || gate_reads.load(Ordering::SeqCst)),
            host_name: "studio".into(),
        };
        let (service, events) = GuestService::start(config, Box::new(probe)).expect("start");
        Self {
            splice,
            service,
            events: forward(events),
            held: VecDeque::new(),
            screen,
            seen: forward(seen_rx),
            gate,
            noise,
            owner_open,
            owner_took,
            begin_gate,
            begin_refusal,
            encoding,
            mints_sound: AtomicBool::new(false),
            summaries: forward(summaries_rx),
            pointing,
        }
    }

    fn splice_url(&self) -> String {
        format!("ws://{}", self.splice.local_addr())
    }

    fn mint_with(
        &self,
        plan: &[u8],
        seconds: u64,
        control: Control,
    ) -> Result<Minted, MintRefusal> {
        let splice = self.splice_url();
        self.service.mint(&MintRequest {
            splice: &splice,
            page: "http://127.0.0.1:9",
            plan,
            seconds,
            control,
            sound: self.mints_sound.load(Ordering::SeqCst),
            mic: false,
            billing: None,
        })
    }

    fn mint(&self, control: Control) -> Minted {
        let plan = plan_until(SystemTime::now() + Duration::from_secs(7200));
        self.mint_with(&plan, 3600, control).expect("mint")
    }

    /// Puts `picture` on the screen, in place of the one before, and wakes the session when the
    /// desktop was handed a wake.
    fn show(&self, picture: Picture) {
        {
            let mut screen = self.screen.lock().unwrap();
            screen.newest = Some(picture);
            screen.count += 1;
            screen.arrived = Some(Instant::now());
        }
        if let Some(wake) = self.encoding.wake.lock().unwrap().as_ref() {
            wake.frame();
        }
    }

    fn hold_video_output(&self, hold: bool) {
        self.encoding.hold_output.store(hold, Ordering::SeqCst);
        if !hold {
            if let Some(wake) = self.encoding.output_wake.lock().unwrap().as_ref() {
                wake.frame();
            }
        }
    }

    /// The next event of `link`, skipping its dials.
    async fn next_of(&mut self, link: &Minted) -> LinkEventKind {
        self.next_of_within(link, WAIT).await
    }

    async fn next_of_within(&mut self, link: &Minted, wait: Duration) -> LinkEventKind {
        loop {
            let event = match self.held.iter().position(|event| event.link == link.id) {
                Some(index) => self.held.remove(index).expect("just found"),
                None => {
                    let event = tokio::time::timeout(wait, self.events.recv())
                        .await
                        .expect("an event in time")
                        .expect("the host reports");
                    if event.link != link.id {
                        self.held.push_back(event);
                        continue;
                    }
                    event
                }
            };
            if !matches!(event.kind, LinkEventKind::Dialing) {
                return event.kind;
            }
        }
    }

    async fn waiting(&mut self, link: &Minted) {
        assert_eq!(self.next_of(link).await, LinkEventKind::Waiting);
    }

    async fn next_summary(&mut self) -> SessionSummary {
        tokio::time::timeout(WAIT, self.summaries.recv())
            .await
            .expect("the desktop was told what the session did in time")
            .expect("the desktop reports")
    }

    async fn next_seen(&mut self) -> Seen {
        tokio::time::timeout(WAIT, self.seen.recv())
            .await
            .expect("the desktop was used in time")
            .expect("the desktop reports")
    }

    /// Everything the desktop saw up to and with the next pointer.
    async fn seen_through_point(&mut self) -> Vec<Seen> {
        let mut seen = Vec::new();
        loop {
            let next = self.next_seen().await;
            let is_point = matches!(next, Seen::Point(..));
            seen.push(next);
            if is_point {
                return seen;
            }
        }
    }

    /// Everything the desktop saw up to the end of the session now running.
    async fn seen_until_end(&mut self) -> Vec<Seen> {
        let mut seen = Vec::new();
        loop {
            match self.next_seen().await {
                Seen::End => return seen,
                other => seen.push(other),
            }
        }
    }
}

/// A picture as the guest decodes it, with the size its frame header gave.
#[derive(Debug)]
struct Shown {
    size: (u16, u16),
    rgb: Vec<u8>,
}

impl Shown {
    fn of(jpeg: &rdx_guest::Jpeg) -> Self {
        let mut decoder = jpeg_decoder::Decoder::new(jpeg.bytes.as_slice());
        let rgb = decoder.decode().expect("the frame is a JPEG");
        let info = decoder.info().expect("its header");
        assert_eq!(
            (info.width, info.height),
            (jpeg.width, jpeg.height),
            "the JPEG is the size its frame header says"
        );
        Self {
            size: (jpeg.width, jpeg.height),
            rgb,
        }
    }

    /// JPEG is lossy, so red is near red.
    fn is_red(&self) -> bool {
        self.rgb
            .chunks(3)
            .all(|pixel| pixel[0] >= 220 && pixel[1] <= 40 && pixel[2] <= 40)
    }

    fn is_blue(&self) -> bool {
        self.rgb
            .chunks(3)
            .all(|pixel| pixel[0] <= 40 && pixel[1] <= 40 && pixel[2] >= 220)
    }
}

fn red_of(width: u16, height: u16) -> Picture {
    Picture {
        width,
        height,
        rgba: [0xff, 0x00, 0x00, 0xff].repeat(usize::from(width) * usize::from(height)),
    }
}

fn red() -> Picture {
    Picture {
        width: 2,
        height: 2,
        rgba: [0xff, 0x00, 0x00, 0xff].repeat(4),
    }
}

/// The size of [`red`], and other pixels.
fn blue() -> Picture {
    Picture {
        width: 2,
        height: 2,
        rgba: [0x00, 0x00, 0xff, 0xff].repeat(4),
    }
}

/// The id and fragment of a minted link, as the page reads them from its address.
fn parts(minted: &Minted) -> (String, String) {
    let (path, fragment) = minted.url.split_once('#').expect("a fragment");
    let id = path.rsplit('/').next().expect("an id");
    (id.to_string(), fragment.to_string())
}

fn link_of(minted: &Minted) -> GuestLink {
    let (id, fragment) = parts(minted);
    GuestLink::parse(id.as_bytes(), fragment.as_bytes()).expect("a link")
}

async fn next_bin(read: &mut GuestRead) -> Result<Vec<u8>, ()> {
    loop {
        match tokio::time::timeout(WAIT, read.next())
            .await
            .map_err(|_| ())?
        {
            Some(Ok(Message::Binary(bytes))) => return Ok(bytes.to_vec()),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            _ => return Err(()),
        }
    }
}

/// Waits until the splice has closed this guest, which it does after freeing its seat.
async fn closed(mut read: GuestRead) {
    // A newly admitted session may enqueue both `Offer` and `OfferExt` before closing.
    let mut capabilities = 2u8;
    loop {
        match tokio::time::timeout(WAIT, read.next())
            .await
            .expect("the guest was closed in time")
        {
            Some(Ok(Message::Binary(_))) if capabilities > 0 => capabilities -= 1,
            Some(Ok(Message::Binary(_))) => panic!("a closed guest was sent a frame"),
            Some(Ok(_)) => continue,
            _ => return,
        }
    }
}

/// Whatever a guest dials through: a splice on this computer.
trait SpliceAt {
    fn splice_url(&self) -> String;
}

impl SpliceAt for Host {
    fn splice_url(&self) -> String {
        Host::splice_url(self)
    }
}

impl SpliceAt for Splice {
    fn splice_url(&self) -> String {
        format!("ws://{}", self.local_addr())
    }
}

async fn dial_guest(host: &impl SpliceAt, id: &str) -> (GuestWrite, GuestRead) {
    let url = format!("{}/g/{id}?side=guest", host.splice_url());
    let (socket, _) = connect_async(&url).await.expect("guest connect");
    socket.split()
}

struct OpenGuest {
    page: PageSession,
    write: GuestWrite,
    read: GuestRead,
    answer: GuestAnswer,
}

impl OpenGuest {
    /// The next offer or frame as the page hands it on, not yet said to be shown.
    async fn media(&mut self) -> Media {
        loop {
            let frame = next_bin(&mut self.read).await.expect("a frame");
            match self.page.take(&frame).expect("a frame opens") {
                PageStep::Media(media) => return media,
                PageStep::Pending | PageStep::Receiving(_) => continue,
                other => panic!("the host sends media: {other:?}"),
            }
        }
    }

    async fn feedback(&mut self) {
        while let Some(sealed) = self.page.take_feedback().expect("feedback") {
            self.write
                .send(Message::Binary(sealed.into()))
                .await
                .expect("send feedback");
        }
    }

    /// The next frame as the page hands it on, not yet said to be shown.
    async fn frame(&mut self) -> rdx_guest::Jpeg {
        loop {
            match self.media().await {
                Media::Jpeg(jpeg) => return jpeg,
                Media::Offer(_) | Media::OfferExt(_) => {}
                other => panic!("the host sends JPEG pictures: {other:?}"),
            }
        }
    }

    /// The next frame, which is a video frame, not yet said to be shown.
    async fn video(&mut self) -> Video {
        loop {
            match self.media().await {
                Media::Video(video) => return video,
                Media::Offer(_) | Media::OfferExt(_) => {}
                other => panic!("the host sends video: {other:?}"),
            }
        }
    }

    async fn choose(&mut self, codec: Codec) {
        self.send(&Media::Choose(codec)).await;
    }

    /// Seals `media` as the page does, which tells the page's reader of it, and sends it.
    async fn send(&mut self, media: &Media) {
        let sealed = self.page.seal(media).expect("seal");
        self.write
            .send(Message::Binary(sealed.into()))
            .await
            .expect("send");
    }

    /// The next picture, decoded as the browser decodes it, and said to be shown as the browser
    /// says once it has drawn it.
    async fn picture(&mut self) -> Shown {
        let jpeg = self.frame().await;
        self.shown(jpeg.frame.expect("a numbered frame")).await;
        Shown::of(&jpeg)
    }

    /// Says the page is done with every frame up to and including `frame`.
    async fn shown(&mut self, frame: u32) {
        let sealed = self.page.seal(&Media::Shown(frame)).expect("seal");
        self.write
            .send(Message::Binary(sealed.into()))
            .await
            .expect("send shown");
    }

    async fn point(&mut self, pointer: Pointer) {
        let sealed = self.page.seal(&Media::Pointer(pointer)).expect("seal");
        self.write
            .send(Message::Binary(sealed.into()))
            .await
            .expect("send pointer");
    }

    async fn leave(mut self) {
        let _ = self.write.close().await;
        drop(self.write);
        closed(self.read).await;
    }
}

enum Leg {
    Refused(GuestRead),
    Open(Box<OpenGuest>),
}

/// The page's side of a dial with `link`, asking for `request`.
async fn open_request(host: &impl SpliceAt, link: &GuestLink, request: GuestRequest) -> Leg {
    let fragment = link.fragment();
    let id = link.id().text();
    let (mut page, hello) =
        PageSession::start(id.as_bytes(), fragment.as_bytes(), request).expect("link");
    let (mut write, mut read) = dial_guest(host, &id).await;
    write
        .send(Message::Binary(hello.into()))
        .await
        .expect("hello");
    let reply = next_bin(&mut read).await.expect("host reply");
    if reply.as_slice() == rdx_guest::refusal_frame() {
        let error = page.take(&reply).expect_err("refusal");
        assert!(matches!(error, HandshakeError::Refused));
        assert_eq!(error.to_string(), GUEST_REFUSAL);
        return Leg::Refused(read);
    }
    let PageStep::Send(proof) = page.take(&reply).expect("message 2") else {
        panic!("message 2 is answered with message 3");
    };
    write
        .send(Message::Binary(proof.into()))
        .await
        .expect("proof");
    let sealed = next_bin(&mut read).await.expect("answer");
    // A guest refused once it proved itself is sent the same refusal in place of the answer.
    if sealed.as_slice() == rdx_guest::refusal_frame() {
        assert!(page.take(&sealed).is_err(), "a refusal opens as no answer");
        return Leg::Refused(read);
    }
    let PageStep::Answer(answer) = page.take(&sealed).expect("answer") else {
        panic!("the page reads the host answer");
    };
    Leg::Open(Box::new(OpenGuest {
        page,
        write,
        read,
        answer,
    }))
}

/// The page's side of a dial with `link`, asking for input or not.
async fn open(host: &impl SpliceAt, link: &GuestLink, input: bool) -> Leg {
    open_request(host, link, GuestRequest::new(input)).await
}

async fn admitted_request(
    host: &impl SpliceAt,
    link: &GuestLink,
    request: GuestRequest,
) -> OpenGuest {
    match open_request(host, link, request).await {
        Leg::Open(guest) => *guest,
        Leg::Refused(_) => panic!("the guest was refused"),
    }
}

async fn admitted(host: &impl SpliceAt, link: &GuestLink, input: bool) -> OpenGuest {
    match open(host, link, input).await {
        Leg::Open(guest) => *guest,
        Leg::Refused(_) => panic!("the guest was refused"),
    }
}

#[tokio::test]
async fn a_pointer_reaches_the_desktop_only_with_input_granted_and_a_picture_sent() {
    let pointer = Pointer {
        x: 1,
        y: 1,
        down: false,
    };
    // (the link's control, whether the guest asks for input, whether a picture is sent first)
    let cases = [
        (Control::Input, true, true),
        (Control::ViewOnly, true, true),
        (Control::Input, false, true),
        (Control::Input, true, false),
    ];
    for (control, asks, pictured) in cases {
        let mut host = Host::start(rdx_guest_link::system_clock()).await;
        host.encoding.has_sound.store(!pictured, Ordering::SeqCst);
        host.mints_sound.store(!pictured, Ordering::SeqCst);
        let minted = host.mint(control);
        let mut guest = admitted(&host, &link_of(&minted), asks).await;
        let granted = control == Control::Input && asks;
        assert_eq!(guest.answer, GuestAnswer::Accepted { input: granted });
        assert_eq!(
            host.next_of(&minted).await,
            LinkEventKind::Waiting,
            "the dial reached the splice before the guest was admitted"
        );
        assert_eq!(
            host.next_of(&minted).await,
            LinkEventKind::Admitted {
                input: granted,
                sound: if pictured {
                    GuestSound::NotAsked
                } else {
                    GuestSound::Offered
                }
            }
        );
        if pictured {
            host.show(red());
            let shown = guest.picture().await;
            assert_eq!(shown.size, (2, 2));
            assert!(shown.is_red(), "{shown:?}");
        }
        let first = if pictured {
            pointer
        } else {
            Pointer { x: 0, ..pointer }
        };
        guest.point(first).await;
        // A session that has ended drops what it queued, so the guest stays until what it
        // sent was taken. The session reads a guest's messages in order: a pointer that
        // reaches the desktop after the one under test shows that one was judged first.
        let mut seen = Vec::new();
        if granted {
            if !pictured {
                assert_eq!(
                    guest.media().await,
                    Media::Offer(rdx_guest::OFFERS_SOUND | HOST_FEATURES)
                );
                let sender = host.encoding.sound.lock().unwrap().take().expect("a feed");
                guest.send(&Media::Listen).await;
                tokio::time::timeout(WAIT, async {
                    while !sender.is_listening() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("the host judged the early pointer before the first picture");
                host.show(red());
                guest.picture().await;
                guest.point(pointer).await;
            }
            loop {
                let next = host.next_seen().await;
                let reached = next == Seen::Point(pointer, (2, 2));
                seen.push(next);
                if reached {
                    break;
                }
            }
        } else {
            // Nothing reaches a desktop here to say the pointer was judged; a picture taken
            // after it gives the session that time. It differs from the first, or it would not
            // be sent.
            host.show(blue());
            guest.picture().await;
        }
        guest.leave().await;
        seen.extend(host.seen_until_end().await);
        seen.retain(|seen| matches!(seen, Seen::Point(..)));
        // One pointer reaches the desktop when granted: the one sent after a picture.
        let expected = if granted {
            vec![Seen::Point(pointer, (2, 2))]
        } else {
            Vec::new()
        };
        assert_eq!(
            seen, expected,
            "{control:?} asks={asks} pictured={pictured}"
        );
        assert_eq!(
            host.next_of(&minted).await,
            LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
        );
    }
}

#[tokio::test]
async fn a_link_waits_for_a_late_guest_and_dials_again_after_a_bad_hello_and_a_session() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let minted = host.mint(Control::ViewOnly);
    host.waiting(&minted).await;
    // Fifty minutes of an hour pass with nobody dialling.
    manual.advance(Duration::from_secs(3000));
    let stranger = GuestLink::mint().expect("random source");
    let (id, _) = parts(&minted);
    let wrong = GuestLink::parse(id.as_bytes(), stranger.fragment().as_bytes()).expect("link");
    let Leg::Refused(read) = open(&host, &wrong, false).await else {
        panic!("a wrong secret is refused");
    };
    closed(read).await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::NotAdmitted(NotAdmitted::Refused(GuestRefusal::Unproven))
    );
    let guest = admitted(&host, &link_of(&minted), false).await;
    host.waiting(&minted).await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::Admitted {
            input: false,
            sound: GuestSound::NotAsked
        }
    );
    guest.leave().await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
    host.waiting(&minted).await;
    let again = admitted(&host, &link_of(&minted), false).await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::Admitted {
            input: false,
            sound: GuestSound::NotAsked
        }
    );
    manual.advance(Duration::from_secs(601));
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::LinkExpired)
    );
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::Closed(LinkClose::Expired)
    );
    closed(again.read).await;
}

#[tokio::test]
async fn either_clock_ends_a_waiting_link() {
    // (the plan's life, the link's seconds, whether only the wall clock moves, how far)
    // The plan's end passes on the wall clock alone; then a duration passes on both.
    let cases = [(10, 3600, true, 11), (86_400, 60, false, 61)];
    for (plan_secs, seconds, wall_only, by) in cases {
        let manual = Manual::new();
        let mut host = Host::start(manual.clock()).await;
        let plan = plan_until(manual.wall + Duration::from_secs(plan_secs));
        let minted = host
            .mint_with(&plan, seconds, Control::ViewOnly)
            .expect("mint");
        host.waiting(&minted).await;
        if wall_only {
            manual.advance_wall(Duration::from_secs(by));
        } else {
            manual.advance(Duration::from_secs(by));
        }
        assert_eq!(
            host.next_of(&minted).await,
            LinkEventKind::Closed(LinkClose::Expired)
        );
    }
}

#[tokio::test]
async fn turning_a_link_off_ends_its_waiting_dial_and_its_session() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let waiting = host.mint(Control::ViewOnly);
    host.waiting(&waiting).await;
    assert!(host.service.turn_off(waiting.id));
    assert_eq!(
        host.next_of(&waiting).await,
        LinkEventKind::Closed(LinkClose::TurnedOff)
    );
    assert!(!host.service.turn_off(waiting.id), "a link is held once");

    let open = host.mint(Control::ViewOnly);
    let guest = admitted(&host, &link_of(&open), false).await;
    host.waiting(&open).await;
    host.next_of(&open).await;
    assert!(host.service.turn_off(open.id));
    assert_eq!(
        host.next_of(&open).await,
        LinkEventKind::SessionEnded(SessionEnd::LinkOff)
    );
    assert_eq!(
        host.next_of(&open).await,
        LinkEventKind::Closed(LinkClose::TurnedOff)
    );
    closed(guest.read).await;
}

#[tokio::test]
async fn every_link_of_a_host_shares_one_screen() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let first = host.mint(Control::ViewOnly);
    let second = host.mint(Control::ViewOnly);
    let holder = admitted(&host, &link_of(&first), false).await;
    host.waiting(&first).await;
    host.next_of(&first).await;
    let refused = admitted(&host, &link_of(&second), false).await;
    assert_eq!(refused.answer, GuestAnswer::Busy);
    host.waiting(&second).await;
    assert_eq!(
        host.next_of(&second).await,
        LinkEventKind::NotAdmitted(NotAdmitted::Busy)
    );
    closed(refused.read).await;
    holder.leave().await;
    assert_eq!(
        host.next_of(&first).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
    let taken = admitted(&host, &link_of(&second), false).await;
    assert_eq!(taken.answer, GuestAnswer::Accepted { input: false });
    // The first link's earlier guest no longer holds the seat, and frees nothing now.
    let late = admitted(&host, &link_of(&first), false).await;
    assert_eq!(late.answer, GuestAnswer::Busy);
}

/// While one of the owner's own sessions is open, a guest that proves it holds the link is
/// told the one sentence and let in once the owner's session is gone; the owner hears why.
#[tokio::test]
async fn a_guest_is_refused_while_an_owner_session_is_open_and_let_in_after_it() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let minted = host.mint(Control::ViewOnly);
    host.waiting(&minted).await;
    host.owner_open.store(true, Ordering::SeqCst);
    let Leg::Refused(read) = open(&host, &link_of(&minted), false).await else {
        panic!("a guest is let in beside the owner's own session");
    };
    closed(read).await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::NotAdmitted(NotAdmitted::OwnerSession)
    );
    host.owner_open.store(false, Ordering::SeqCst);
    host.waiting(&minted).await;
    let guest = admitted(&host, &link_of(&minted), false).await;
    assert_eq!(guest.answer, GuestAnswer::Accepted { input: false });
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::Admitted {
            input: false,
            sound: GuestSound::NotAsked
        }
    );
}

/// An owner's session that begins while a guest is in takes the screen: the guest is
/// disconnected with that reason, which is no fault, and its link goes on and admits again.
#[tokio::test]
async fn an_owner_session_disconnects_the_guest_and_leaves_the_link_and_the_screen() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let minted = host.mint(Control::ViewOnly);
    let mut guest = admitted(&host, &link_of(&minted), false).await;
    host.waiting(&minted).await;
    host.next_of(&minted).await;
    host.show(red());
    guest.picture().await;
    host.owner_took.store(true, Ordering::SeqCst);
    let end = LinkEventKind::SessionEnded(SessionEnd::OwnerSession);
    assert_eq!(host.next_of(&minted).await, end);
    assert!(!SessionEnd::OwnerSession.is_fault());
    closed(guest.read).await;
    host.owner_took.store(false, Ordering::SeqCst);
    host.waiting(&minted).await;
    let again = admitted(&host, &link_of(&minted), false).await;
    assert_eq!(again.answer, GuestAnswer::Accepted { input: false });
}

/// How a guest's begin on the desktop goes.
#[derive(Debug, Clone, Copy)]
enum Beginning {
    /// The desktop refuses: one of the owner's own sessions holds the screen.
    RefusedForTheOwner,
    /// The desktop refuses: the screen cannot be captured.
    Failed,
    /// The desktop holds the begin until the link is turned off.
    HeldUntilOff,
}

/// A guest is reported as in only once the desktop has begun showing it the screen: a begin the
/// desktop refuses, or holds until the link is turned off, is never reported as admitted.
#[tokio::test]
async fn a_guest_is_reported_in_only_once_the_desktop_has_begun() {
    for beginning in [
        Beginning::RefusedForTheOwner,
        Beginning::Failed,
        Beginning::HeldUntilOff,
    ] {
        let mut host = Host::start(rdx_guest_link::system_clock()).await;
        match beginning {
            Beginning::RefusedForTheOwner => {
                *host.begin_refusal.lock().unwrap() = Some(DesktopFault::OwnerSession);
            }
            Beginning::Failed => *host.begin_refusal.lock().unwrap() = Some(DesktopFault::Failed),
            Beginning::HeldUntilOff => host.begin_gate.close(),
        }
        let minted = host.mint(Control::ViewOnly);
        host.waiting(&minted).await;
        let guest = admitted(&host, &link_of(&minted), false).await;
        assert_eq!(host.next_seen().await, Seen::Begin, "{beginning:?}");
        let expected = match beginning {
            Beginning::RefusedForTheOwner => LinkEventKind::NotAdmitted(NotAdmitted::OwnerSession),
            Beginning::Failed => LinkEventKind::NotAdmitted(NotAdmitted::Unavailable),
            Beginning::HeldUntilOff => {
                assert!(host.service.turn_off(minted.id));
                LinkEventKind::Closed(LinkClose::TurnedOff)
            }
        };
        assert_eq!(host.next_of(&minted).await, expected, "{beginning:?}");
        if matches!(beginning, Beginning::Failed) {
            assert_eq!(
                host.next_of(&minted).await,
                LinkEventKind::Closed(LinkClose::ScreenFailed)
            );
        }
        host.begin_gate.open();
        closed(guest.read).await;
    }
}

#[tokio::test]
async fn every_dial_refused_before_admission_is_sent_the_refusal() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let minted = host.mint(Control::ViewOnly);
    let (id, _) = parts(&minted);
    let stranger = GuestLink::mint().expect("random source");
    let wrong = GuestLink::parse(id.as_bytes(), stranger.fragment().as_bytes()).expect("link");
    let hello_of = |link: &GuestLink| {
        let fragment = link.fragment();
        PageSession::start(
            link.id().text().as_bytes(),
            fragment.as_bytes(),
            GuestRequest::new(false),
        )
        .expect("link")
        .1
    };
    let cases = [
        (vec![9, 9, 9], GuestRefusal::Unproven),
        (hello_of(&wrong), GuestRefusal::Unproven),
        (hello_of(&stranger), GuestRefusal::Unknown),
    ];
    for (hello, reason) in cases {
        host.waiting(&minted).await;
        let (mut write, mut read) = dial_guest(&host, &id).await;
        write
            .send(Message::Binary(hello.into()))
            .await
            .expect("hello");
        assert_eq!(
            next_bin(&mut read).await.as_deref(),
            Ok(rdx_guest::refusal_frame())
        );
        closed(read).await;
        assert_eq!(
            host.next_of(&minted).await,
            LinkEventKind::NotAdmitted(NotAdmitted::Refused(reason))
        );
    }
}

#[tokio::test]
async fn a_second_guest_on_a_live_pipe_is_closed() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let minted = host.mint(Control::ViewOnly);
    let _guest = admitted(&host, &link_of(&minted), false).await;
    host.waiting(&minted).await;
    host.next_of(&minted).await;
    let (id, _) = parts(&minted);
    let (_write, read) = dial_guest(&host, &id).await;
    closed(read).await;
}

/// One DER element: its tag, its length and its content.
fn der(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    match content.len() {
        short @ 0..=0x7f => out.push(short as u8),
        long @ 0x80..=0xff => out.extend_from_slice(&[0x81, long as u8]),
        long => {
            let long = u16::try_from(long).expect("a short element");
            out.push(0x82);
            out.extend_from_slice(&long.to_be_bytes());
        }
    }
    out.extend_from_slice(content);
    out
}

/// A self-signed ECDSA P-256 certificate for `localhost`, made here from a key drawn at test
/// time so no key is checked in, and its key as PKCS#8. Nothing any trust store holds signed
/// it. P-256 rather than Ed25519, because Windows' certificate chain engine cannot judge an
/// Ed25519 certificate at all, and a host refusing one would not show that it refuses an
/// untrusted issuer.
fn self_signed() -> (Vec<u8>, Vec<u8>) {
    use ring::{
        rand::SystemRandom,
        signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING},
    };
    let random = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &random)
        .expect("random source");
    let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &random)
        .expect("a key it made");
    let ecdsa_with_sha256 = der(
        0x30,
        &der(0x06, &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02]),
    );
    let name = der(
        0x30,
        &der(
            0x31,
            &der(
                0x30,
                &[
                    der(0x06, &[0x55, 0x04, 0x03]),
                    der(0x0c, b"guest-link test"),
                ]
                .concat(),
            ),
        ),
    );
    let validity = der(
        0x30,
        &[der(0x17, b"250101000000Z"), der(0x18, b"99991231235959Z")].concat(),
    );
    let p256 = der(
        0x30,
        &[
            der(0x06, &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]),
            der(0x06, &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]),
        ]
        .concat(),
    );
    let public = [&[0][..], key.public_key().as_ref()].concat();
    let spki = der(0x30, &[p256, der(0x03, &public)].concat());
    let san = der(0x30, &der(0x82, b"localhost"));
    let extension = der(
        0x30,
        &[der(0x06, &[0x55, 0x1d, 0x11]), der(0x04, &san)].concat(),
    );
    let tbs = der(
        0x30,
        &[
            der(0xa0, &der(0x02, &[2])),
            der(0x02, &[1]),
            ecdsa_with_sha256.clone(),
            name.clone(),
            validity,
            name,
            spki,
            der(0xa3, &der(0x30, &extension)),
        ]
        .concat(),
    );
    let signed = key.sign(&random, &tbs).expect("a signature");
    let signature = [&[0][..], signed.as_ref()].concat();
    let certificate = der(
        0x30,
        &[tbs, ecdsa_with_sha256, der(0x03, &signature)].concat(),
    );
    (certificate, pkcs8.as_ref().to_vec())
}

/// A `wss` splice that serves TLS 1.3 with [`self_signed`] and then a WebSocket, so a host that
/// trusted the certificate would reach it and wait. Each connection's TLS result is reported.
async fn untrusted_splice() -> (u16, mpsc::UnboundedReceiver<Result<(), rustls::Error>>) {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    let (certificate, pkcs8) = self_signed();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .expect("TLS 1.3")
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from(certificate)],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8)),
    )
    .expect("a certificate and its key");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bind");
    let port = listener.local_addr().expect("address").port();
    let (report, reports) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let report = report.clone();
            tokio::spawn(async move {
                match acceptor.accept(stream).await {
                    Ok(tls) => {
                        let _ = report.send(Ok(()));
                        if let Ok(mut socket) = tokio_tungstenite::accept_async(tls).await {
                            while socket.next().await.is_some() {}
                        }
                    }
                    Err(error) => {
                        let cause = error
                            .get_ref()
                            .and_then(|inner| inner.downcast_ref::<rustls::Error>())
                            .cloned()
                            .unwrap_or(rustls::Error::General(error.to_string()));
                        let _ = report.send(Err(cause));
                    }
                }
            });
        }
    });
    (port, reports)
}

#[tokio::test]
async fn a_wss_splice_is_dialled_over_tls_and_admits_nobody_unverified() {
    let (port, mut reports) = untrusted_splice().await;
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let splice = format!("wss://localhost:{port}");
    let plan = plan_until(SystemTime::now() + Duration::from_secs(7200));
    let minted = host
        .service
        .mint(&MintRequest {
            splice: &splice,
            page: "https://127.0.0.1:9",
            plan: &plan,
            seconds: 3600,
            control: Control::ViewOnly,
            sound: false,
            mic: false,
            billing: None,
        })
        .expect("mint");
    // The next event after the dial: never Waiting, which would mean the splice was trusted.
    assert!(matches!(
        host.next_of(&minted).await,
        LinkEventKind::Unreachable {
            cause: DialFault::Tls,
            ..
        }
    ));
    // The splice sent its certificate, and the host refused it with an alert of its own.
    let served = tokio::time::timeout(WAIT, reports.recv())
        .await
        .expect("the host dialled")
        .expect("the splice reports");
    assert!(
        matches!(served, Err(rustls::Error::AlertReceived(alert)) if is_certificate_alert(alert)),
        "{served:?}"
    );
}

fn is_certificate_alert(alert: rustls::AlertDescription) -> bool {
    use rustls::AlertDescription::*;
    matches!(
        alert,
        BadCertificate | UnsupportedCertificate | CertificateUnknown | UnknownCA
    )
}

#[tokio::test]
async fn a_mint_the_plan_or_the_addresses_do_not_allow_is_refused() {
    let host = Host::start(rdx_guest_link::system_clock()).await;
    let good = plan_until(SystemTime::now() + Duration::from_secs(3600));
    let mut forged = good.clone();
    *forged.last_mut().expect("a signature") ^= 0xff;
    let ended = plan_until(SystemTime::now() - Duration::from_secs(5));
    let splice = host.splice_url();
    let cases: [(&[u8], u64, &str, &str, MintRefusal); 8] = [
        (
            &forged,
            60,
            &splice,
            "http://127.0.0.1:9",
            MintRefusal::PlanRejected,
        ),
        (
            &ended,
            60,
            &splice,
            "http://127.0.0.1:9",
            MintRefusal::PlanEnded,
        ),
        (&good, 0, &splice, "http://127.0.0.1:9", MintRefusal::Empty),
        (
            &good,
            60,
            "http://127.0.0.1:9",
            "http://127.0.0.1:9",
            MintRefusal::SpliceAddress,
        ),
        (
            &good,
            60,
            &splice,
            "ws://127.0.0.1:9",
            MintRefusal::PageAddress,
        ),
        // Addresses with a ws scheme that no WebSocket request can be made for: refused at
        // mint, never dialled again and again until the link ends.
        (
            &good,
            60,
            "ws://exa^mple:1",
            "http://127.0.0.1:9",
            MintRefusal::SpliceAddress,
        ),
        (
            &good,
            60,
            "ws://[::1",
            "http://127.0.0.1:9",
            MintRefusal::SpliceAddress,
        ),
        (
            &good,
            60,
            "ws://:80",
            "http://127.0.0.1:9",
            MintRefusal::SpliceAddress,
        ),
    ];
    for (plan, seconds, splice, page, refusal) in cases {
        let minted = host.service.mint(&MintRequest {
            splice,
            page,
            plan,
            seconds,
            control: Control::ViewOnly,
            sound: false,
            mic: false,
            billing: None,
        });
        assert_eq!(
            minted.map(|minted| minted.id),
            Err(refusal),
            "{splice} {page}"
        );
    }
}

#[tokio::test]
async fn the_seventeenth_link_is_refused_until_one_is_turned_off() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let held: Vec<Minted> = (0..MAX_LINKS)
        .map(|_| host.mint(Control::ViewOnly))
        .collect();
    let plan = plan_until(SystemTime::now() + Duration::from_secs(3600));
    assert_eq!(
        host.mint_with(&plan, 60, Control::ViewOnly)
            .map(|minted| minted.id),
        Err(MintRefusal::Full)
    );
    assert!(host.service.turn_off(held[0].id));
    loop {
        if host.next_of(&held[0]).await == LinkEventKind::Closed(LinkClose::TurnedOff) {
            break;
        }
    }
    assert!(host.mint_with(&plan, 60, Control::ViewOnly).is_ok());
}

/// What happens to a dial between message 2 and the host's answer.
#[derive(Debug, Clone, Copy)]
enum Midway {
    /// The link is turned off before message 3.
    TurnedOff,
    /// The link's deadline passes just before message 3 arrives, sooner than the host's own
    /// tick reads the clock.
    Expired,
    /// Message 3 does not open.
    Damaged,
}

/// Every one of them is refused with the refusal frame, and none is admitted.
#[tokio::test]
async fn a_dial_that_fails_between_message_2_and_the_answer_is_refused() {
    let cases = [
        (
            Midway::TurnedOff,
            LinkEventKind::Closed(LinkClose::TurnedOff),
        ),
        (Midway::Expired, LinkEventKind::Closed(LinkClose::Expired)),
        (
            Midway::Damaged,
            LinkEventKind::NotAdmitted(NotAdmitted::Unfinished),
        ),
    ];
    for (midway, reported) in cases {
        let manual = Manual::new();
        let mut host = Host::start(manual.clock()).await;
        let minted = host.mint(Control::ViewOnly);
        host.waiting(&minted).await;
        let link = link_of(&minted);
        let fragment = link.fragment();
        let id = link.id().text();
        let (mut page, hello) =
            PageSession::start(id.as_bytes(), fragment.as_bytes(), GuestRequest::new(false))
                .expect("link");
        let (mut write, mut read) = dial_guest(&host, &id).await;
        write
            .send(Message::Binary(hello.into()))
            .await
            .expect("hello");
        let reply = next_bin(&mut read).await.expect("message 2");
        let Ok(PageStep::Send(proof)) = page.take(&reply) else {
            panic!("message 2 is answered with message 3");
        };
        let third = match midway {
            Midway::TurnedOff => {
                assert!(host.service.turn_off(minted.id));
                None
            }
            Midway::Expired => {
                manual.advance(Duration::from_secs(3601));
                Some(proof)
            }
            Midway::Damaged => Some(vec![0x5a; proof.len()]),
        };
        if let Some(third) = third {
            write
                .send(Message::Binary(third.into()))
                .await
                .expect("message 3");
        }
        assert_eq!(
            next_bin(&mut read).await.as_deref(),
            Ok(rdx_guest::refusal_frame()),
            "{midway:?}"
        );
        assert_eq!(host.next_of(&minted).await, reported, "{midway:?}");
    }
}

/// A guest admitted with input, shown the red picture, so its pointers reach the desktop.
async fn pointing_guest(host: &mut Host) -> (Minted, OpenGuest) {
    let minted = host.mint(Control::Input);
    let mut guest = admitted(host, &link_of(&minted), true).await;
    host.waiting(&minted).await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::Admitted {
            input: true,
            sound: GuestSound::NotAsked
        }
    );
    host.show(red());
    guest.picture().await;
    assert_eq!(host.next_seen().await, Seen::Begin);
    assert_eq!(host.next_seen().await, Seen::Picture);
    (minted, guest)
}

/// Presses and releases in turn, ending pressed, far more than the desktop's queue holds.
fn clicks() -> Vec<Pointer> {
    (0..=300u16)
        .map(|x| Pointer {
            x,
            y: 1,
            down: x % 2 == 0,
        })
        .collect()
}

fn up_at(pointer: Pointer) -> Seen {
    Seen::Point(
        Pointer {
            down: false,
            ..pointer
        },
        (2, 2),
    )
}

#[tokio::test]
async fn a_button_still_down_when_the_guest_leaves_comes_up_where_it_went_down() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let (minted, mut guest) = pointing_guest(&mut host).await;
    let down = Pointer {
        x: 1,
        y: 0,
        down: true,
    };
    guest.point(down).await;
    assert_eq!(host.next_seen().await, Seen::Point(down, (2, 2)));
    guest.leave().await;
    assert_eq!(host.seen_until_end().await, vec![up_at(down)]);
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
}

/// The desktop falls behind while a guest clicks: every press and release still reaches it,
/// in order, and the last press is released when the guest leaves.
#[tokio::test]
async fn no_press_or_release_is_dropped_while_the_desktop_falls_behind() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let (minted, mut guest) = pointing_guest(&mut host).await;
    host.gate.close();
    let clicks = clicks();
    for pointer in &clicks {
        guest.point(*pointer).await;
    }
    assert_eq!(host.next_seen().await, Seen::Point(clicks[0], (2, 2)));
    // A host that dropped pointers would have read and dropped the rest by now. A host that
    // keeps them all stops reading at a full queue, so nothing here waits on it, and how long
    // this pause is decides only whether a dropping host is caught.
    tokio::time::sleep(Duration::from_millis(200)).await;
    host.gate.open();
    let mut applied = Vec::new();
    for _ in 1..clicks.len() {
        applied.push(host.next_seen().await);
    }
    let expected: Vec<Seen> = clicks
        .iter()
        .skip(1)
        .map(|pointer| Seen::Point(*pointer, (2, 2)))
        .collect();
    assert_eq!(applied, expected);
    guest.leave().await;
    assert_eq!(
        host.seen_until_end().await,
        vec![up_at(clicks[clicks.len() - 1])]
    );
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
}

/// Pointers a guest sent while the desktop was behind are dropped once its link is turned
/// off: after the session has ended, the desktop sees only the held button come up.
#[tokio::test]
async fn turning_a_link_off_drops_the_pointers_still_queued_and_releases_the_button() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let (minted, mut guest) = pointing_guest(&mut host).await;
    host.gate.close();
    let clicks = clicks();
    for pointer in &clicks {
        guest.point(*pointer).await;
    }
    assert_eq!(host.next_seen().await, Seen::Point(clicks[0], (2, 2)));
    assert!(host.service.turn_off(minted.id));
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::LinkOff)
    );
    host.gate.open();
    assert_eq!(host.seen_until_end().await, vec![up_at(clicks[0])]);
    drop(guest);
}

#[tokio::test]
async fn a_stale_session_releases_input_before_the_same_link_admits_again() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let (minted, mut guest) = pointing_guest(&mut host).await;
    guest.feedback().await;
    host.show(blue());
    let blue = guest.frame().await;
    assert!(Shown::of(&blue).is_blue());
    host.gate.close();
    let clicks = clicks();
    for pointer in &clicks {
        guest.point(*pointer).await;
    }
    assert_eq!(host.next_seen().await, Seen::Picture);
    assert_eq!(host.next_seen().await, Seen::Point(clicks[0], (2, 2)));
    manual.advance(Duration::from_secs(6));
    let ended = host.next_of(&minted).await;
    assert_eq!(ended, LinkEventKind::SessionEnded(SessionEnd::Stale));
    let report = rdx_control::guest::GuestReport::from(ended);
    assert_eq!(
        serde_json::to_value(report).unwrap(),
        serde_json::json!({ "step": "session_ended", "end": "stale" })
    );
    assert_eq!(
        rdx_control::guest::report_line("ABCD", report),
        "The guest connection on link ABCD stalled. It ended so the guest can reconnect."
    );
    assert!(!SessionEnd::Stale.is_fault());
    closed(guest.read).await;
    host.show(red());
    host.waiting(&minted).await;
    let mut next = admitted(&host, &link_of(&minted), true).await;
    assert!(
        tokio::time::timeout(QUIET, host.next_of(&minted))
            .await
            .is_err(),
        "the fresh desktop waits for the old input release"
    );
    host.gate.open();
    assert_eq!(host.seen_until_end().await, vec![up_at(clicks[0])]);
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::Admitted {
            input: true,
            sound: GuestSound::NotAsked
        }
    );
    let picture = next.frame().await;
    assert_eq!(picture.frame, Some(1));
    assert!(Shown::of(&picture).is_red());
    next.shown(1).await;
    assert_eq!(host.next_seen().await, Seen::Begin);
    assert_eq!(host.next_seen().await, Seen::Picture);
    let fresh = Pointer {
        x: 1,
        y: 0,
        down: false,
    };
    next.point(fresh).await;
    assert_eq!(
        host.next_seen().await,
        Seen::Point(fresh, (picture.width, picture.height))
    );
    next.leave().await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
}

#[tokio::test]
async fn retirement_keeps_slow_keys_prior_rtt_and_idle_sessions() {
    for (bitrate, quiet) in [(500, 120), (0, 120)] {
        let manual = Manual::new();
        let mut host = Host::start(manual.clock()).await;
        host.encoding
            .codecs
            .store(Codec::H264.bit(), Ordering::SeqCst);
        host.encoding
            .frame_bytes
            .store(1024 * 1024, Ordering::SeqCst);
        let minted = host.mint(Control::Input);
        let mut guest = admitted(&host, &link_of(&minted), true).await;
        host.waiting(&minted).await;
        host.next_of(&minted).await;
        assert_eq!(
            guest.media().await,
            Media::Offer(Codec::H264.bit() | HOST_FEATURES)
        );
        host.show(red());
        let first = guest.frame().await;
        manual.advance(Duration::from_millis(500));
        guest.shown(first.frame.unwrap()).await;
        guest
            .send(&Media::QualityRequest(QualityRequest {
                serial: 7,
                settings: Settings {
                    max_bitrate_kbps: bitrate,
                    ..Settings::default()
                },
            }))
            .await;
        choose(&mut host, &mut guest, Codec::H264).await;
        let key = loop {
            match guest.media().await {
                Media::QualityState(state) => assert_eq!(state.serial, 7),
                Media::Jpeg(jpeg) => guest.shown(jpeg.frame.unwrap()).await,
                Media::Video(video) => break video,
                other => panic!("a key frame or its quality, got {other:?}"),
            }
        };
        assert!(key.key);
        assert!(key.bytes.len() >= 1024 * 1024);
        manual.advance(Duration::from_secs(quiet));
        let pointer = Pointer {
            x: 1,
            y: 1,
            down: false,
        };
        guest.point(pointer).await;
        assert_eq!(
            host.seen_through_point().await.last(),
            Some(&Seen::Point(pointer, (2, 2)))
        );
        guest.shown(key.frame).await;
        guest.point(pointer).await;
        assert_eq!(
            host.seen_through_point().await.last(),
            Some(&Seen::Point(pointer, (2, 2)))
        );
        assert!(host.service.turn_off(minted.id));
        assert_eq!(
            host.next_of(&minted).await,
            LinkEventKind::SessionEnded(SessionEnd::LinkOff)
        );
    }

    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let minted = host.mint(Control::Input);
    let mut guest = admitted(&host, &link_of(&minted), true).await;
    host.waiting(&minted).await;
    host.next_of(&minted).await;
    guest.media().await;
    guest.feedback().await;
    host.show(red());
    let first = guest.frame().await;
    manual.advance(Duration::from_secs(2));
    guest.shown(first.frame.unwrap()).await;
    let pointer = Pointer {
        x: 1,
        y: 1,
        down: false,
    };
    guest.point(pointer).await;
    host.seen_through_point().await;
    host.show(blue());
    guest.frame().await;
    manual.advance(Duration::from_secs(6));
    guest.point(pointer).await;
    host.seen_through_point().await;
    manual.advance(Duration::from_secs(3));
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::Stale),
        "complete-frame feedback establishes a measured idle allowance without partial receipts"
    );

    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let (minted, mut guest) = pointing_guest(&mut host).await;
    guest.feedback().await;
    let pointer = Pointer {
        x: 1,
        y: 1,
        down: false,
    };
    guest.point(pointer).await;
    host.seen_through_point().await;
    manual.advance(Duration::from_secs(60));
    assert!(guest.picture().await.is_red());
    guest.point(pointer).await;
    assert_eq!(
        host.seen_through_point().await.last(),
        Some(&Seen::Point(pointer, (2, 2)))
    );
    host.show(blue());
    let older = guest.frame().await;
    manual.advance(Duration::from_millis(300));
    host.show(red());
    let _newer = guest.frame().await;
    manual.advance(Duration::from_millis(3700));
    guest.shown(older.frame.unwrap()).await;
    guest.point(pointer).await;
    assert_eq!(
        host.seen_through_point().await.last(),
        Some(&Seen::Point(pointer, (2, 2)))
    );
    manual.advance(Duration::from_secs(27));
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::Stale)
    );
}

#[tokio::test]
async fn authenticated_frame_progress_keeps_a_slow_key_alive_without_freeing_its_window() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    host.encoding
        .frame_bytes
        .store(2 * 1024 * 1024 - 1024, Ordering::SeqCst);
    let (minted, mut guest) = offered_guest(&mut host).await;
    guest.feedback().await;
    choose(&mut host, &mut guest, Codec::H264).await;
    let pointer = Pointer {
        x: 1,
        y: 1,
        down: false,
    };
    let mut elapsed = Duration::ZERO;
    let step = Duration::from_secs(1);
    let key = loop {
        let bytes = next_bin(&mut guest.read).await.expect("a progressing key");
        match guest.page.take(&bytes).expect("authenticated frame data") {
            PageStep::Receiving(_) => {
                manual.advance(step);
                elapsed += step;
                guest.feedback().await;
                guest.point(pointer).await;
                host.seen_through_point().await;
            }
            PageStep::Media(Media::Video(frame)) => break frame,
            PageStep::Media(Media::Jpeg(frame)) => guest.shown(frame.frame.unwrap()).await,
            PageStep::Pending => {}
            other => panic!("a compressed key, got {other:?}"),
        }
    };
    assert!(
        key.key && elapsed > Duration::from_secs(60),
        "the key progresses for over a minute"
    );
    guest.feedback().await;
    guest.point(pointer).await;
    host.seen_through_point().await;
    assert!(
        tokio::time::timeout(QUIET, guest.media()).await.is_err(),
        "receive completion does not free the frame window"
    );
    let duplicate = Media::ReceiveProgress(ReceiveProgress {
        frame: key.frame,
        received: key.bytes.len() as u32,
    });
    manual.advance(Duration::from_secs(4));
    guest.send(&duplicate).await;
    guest.point(pointer).await;
    host.seen_through_point().await;
    manual.advance(Duration::from_secs(2));
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::Stale),
        "duplicate receive completion cannot keep an unconsumed picture alive"
    );
    closed(guest.read).await;
    host.waiting(&minted).await;
    let mut replacement = admitted(&host, &link_of(&minted), true).await;
    host.next_of(&minted).await;
    host.show(blue());
    replacement.picture().await;
    choose(&mut host, &mut replacement, Codec::H264).await;
    replacement.video().await;
    assert_eq!(
        host.encoding
            .rates
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .bits_per_second,
        500_000,
        "a replacement retains its link's conservative rate instead of restarting at 8 Mbps"
    );
}

#[tokio::test]
async fn receive_progress_requires_negotiation_and_a_sent_payload() {
    for case in 0..4 {
        let mut host = Host::start(rdx_guest_link::system_clock()).await;
        let (minted, mut guest) = pointing_guest(&mut host).await;
        if case != 0 {
            guest.feedback().await;
        }
        host.show(blue());
        let frame = guest.frame().await;
        let message = match case {
            0 => Media::ReceiveProgress(ReceiveProgress {
                frame: frame.frame.unwrap(),
                received: 1,
            }),
            1 => Media::ReceiveProgressEnabled,
            2 => Media::ReceiveProgress(ReceiveProgress {
                frame: frame.frame.unwrap() + 1,
                received: 1,
            }),
            _ => Media::ReceiveProgress(ReceiveProgress {
                frame: frame.frame.unwrap(),
                received: frame.bytes.len() as u32 + 1,
            }),
        };
        guest.send(&message).await;
        assert_eq!(
            host.next_of(&minted).await,
            LinkEventKind::SessionEnded(SessionEnd::Damaged),
            "invalid receipt case {case}"
        );
    }

    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let (minted, mut guest) = pointing_guest(&mut host).await;
    guest.feedback().await;
    host.show(blue());
    let frame = guest.frame().await;
    guest.shown(frame.frame.unwrap()).await;
    guest
        .send(&Media::ReceiveProgress(ReceiveProgress {
            frame: frame.frame.unwrap(),
            received: frame.bytes.len() as u32,
        }))
        .await;
    let pointer = Pointer {
        x: 1,
        y: 1,
        down: false,
    };
    guest.point(pointer).await;
    host.seen_through_point().await;
    host.show(red());
    guest.frame().await;
    manual.advance(Duration::from_secs(4));
    guest
        .send(&Media::ReceiveProgress(ReceiveProgress {
            frame: frame.frame.unwrap(),
            received: frame.bytes.len() as u32,
        }))
        .await;
    guest.point(pointer).await;
    host.seen_through_point().await;
    manual.advance(Duration::from_secs(2));
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::Stale),
        "a late receipt is harmless but cannot renew another frame's deadline"
    );
}

#[tokio::test]
async fn a_link_end_or_owner_session_wins_over_stale_retirement() {
    for expected in [
        SessionEnd::LinkOff,
        SessionEnd::LinkExpired,
        SessionEnd::OwnerSession,
    ] {
        let manual = Manual::new();
        let mut host = Host::start(manual.clock()).await;
        let plan = plan_until(SystemTime::now() + Duration::from_secs(7200));
        let lifetime = if expected == SessionEnd::LinkExpired {
            5
        } else {
            3600
        };
        let minted = host.mint_with(&plan, lifetime, Control::Input).unwrap();
        let mut guest = admitted(&host, &link_of(&minted), true).await;
        host.waiting(&minted).await;
        host.next_of(&minted).await;
        host.show(red());
        guest.picture().await;
        guest.feedback().await;
        let pointer = Pointer {
            x: 1,
            y: 1,
            down: false,
        };
        guest.point(pointer).await;
        host.seen_through_point().await;
        host.show(blue());
        guest.frame().await;
        match expected {
            SessionEnd::LinkOff => {
                assert!(host.service.turn_off(minted.id));
            }
            SessionEnd::OwnerSession => host.owner_open.store(true, Ordering::SeqCst),
            SessionEnd::LinkExpired => {}
            _ => unreachable!(),
        }
        manual.advance(Duration::from_secs(31));
        assert_eq!(
            host.next_of(&minted).await,
            LinkEventKind::SessionEnded(expected)
        );
        if expected == SessionEnd::OwnerSession {
            host.waiting(&minted).await;
            assert!(matches!(
                open(&host, &link_of(&minted), true).await,
                Leg::Refused(_)
            ));
            assert_eq!(
                host.next_of(&minted).await,
                LinkEventKind::NotAdmitted(NotAdmitted::OwnerSession)
            );
        }
    }
}

#[tokio::test]
#[allow(
    clippy::result_large_err,
    reason = "tungstenite requires an HTTP response as the callback error"
)]
async fn host_dials_prove_continuity_after_failed_upgrades() {
    use ed25519_dalek::{Signature, VerifyingKey};
    use tokio_tungstenite::{
        accept_hdr_async,
        tungstenite::{handshake::server::Request, http::Response},
    };

    fn bytes<const N: usize>(text: &str) -> [u8; N] {
        assert_eq!(text.len(), N * 2);
        std::array::from_fn(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).unwrap())
    }

    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let plan = plan_until(SystemTime::now() + Duration::from_secs(7200));
    let minted = host
        .service
        .mint(&MintRequest {
            splice: &format!("ws://{}", listener.local_addr().unwrap()),
            page: "http://127.0.0.1:9",
            plan: &plan,
            seconds: 3600,
            control: Control::ViewOnly,
            sound: false,
            mic: false,
            billing: None,
        })
        .unwrap();
    let mut pinned = None;
    let mut previous = 0;
    for _ in 0..3 {
        let (stream, _) = tokio::time::timeout(WAIT, listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut received = None;
        let refused = accept_hdr_async(stream, |request: &Request, _response| {
            received = request
                .headers()
                .get("x-rdx-relay-claim")
                .map(|header| header.to_str().unwrap().to_owned());
            Err(Response::builder().status(503).body(None).unwrap())
        })
        .await;
        assert!(refused.is_err());
        let received = received.expect("each host dial proves its relay continuity");
        let fields: Vec<_> = received.split('.').collect();
        assert_eq!(fields.len(), 4);
        assert_eq!(fields[0], "1");
        let public_key = bytes::<32>(fields[1]);
        assert_eq!(*pinned.get_or_insert(public_key), public_key);
        let generation = fields[2].parse::<u64>().unwrap();
        assert!(
            generation > previous,
            "a failed upgrade consumes its generation"
        );
        previous = generation;
        let signature = Signature::from_bytes(&bytes(fields[3]));
        let message = [
            b"RDX-RELAY-CLAIM\x01".as_slice(),
            &minted.id.as_bytes(),
            &public_key,
            &generation.to_be_bytes(),
        ]
        .concat();
        VerifyingKey::from_bytes(&public_key)
            .unwrap()
            .verify_strict(&message, &signature)
            .unwrap();
        assert!(matches!(
            host.next_of(&minted).await,
            LinkEventKind::Unreachable {
                cause: DialFault::Upgrade,
                ..
            }
        ));
    }
    assert!(host.service.turn_off(minted.id));
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::Closed(LinkClose::TurnedOff)
    );
}

#[tokio::test]
async fn stale_recovery_bounds_connect_attempts_without_shortening_the_guest_wait() {
    async fn relay(mut incoming: TcpStream, upstream: SocketAddr) {
        let mut outgoing = TcpStream::connect(upstream).await.unwrap();
        let _ = tokio::io::copy_bidirectional(&mut incoming, &mut outgoing).await;
    }

    async fn accepted(from: &mut mpsc::UnboundedReceiver<TcpStream>) -> TcpStream {
        tokio::time::timeout(WAIT, from.recv())
            .await
            .expect("a new host connection")
            .unwrap()
    }

    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let (to_test, mut connections) = mpsc::unbounded_channel();
    let accepting = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            if to_test.send(stream).is_err() {
                break;
            }
        }
    });
    let plan = plan_until(SystemTime::now() + Duration::from_secs(7200));
    let minted = host
        .service
        .mint(&MintRequest {
            splice: &format!("ws://{address}"),
            page: "http://127.0.0.1:9",
            plan: &plan,
            seconds: 3600,
            control: Control::Input,
            sound: false,
            mic: false,
            billing: None,
        })
        .unwrap();
    let first = accepted(&mut connections).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(2500), host.next_of(&minted))
            .await
            .is_err(),
        "the initial connect keeps its ordinary deadline"
    );
    let first_relay = tokio::spawn(relay(first, host.splice.local_addr()));
    host.waiting(&minted).await;
    let mut guest = admitted(&host, &link_of(&minted), true).await;
    host.next_of(&minted).await;
    host.show(red());
    guest.frame().await;
    guest.feedback().await;
    manual.advance(Duration::from_secs(31));
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::Stale)
    );
    closed(guest.read).await;
    first_relay.await.unwrap();

    let probe = accepted(&mut connections).await;
    let event = tokio::time::timeout(Duration::from_millis(3500), host.next_of(&minted))
        .await
        .expect("one short probe abandons the retained connection attempt");
    assert!(matches!(
        event,
        LinkEventKind::Unreachable {
            cause: DialFault::Timeout,
            ..
        }
    ));
    drop(probe);

    let delayed = accepted(&mut connections).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(2500), host.next_of(&minted))
            .await
            .is_err(),
        "after one short probe, recovery tolerates the same slow upgrade as an initial connection"
    );
    let second_relay = tokio::spawn(relay(delayed, host.splice.local_addr()));
    host.waiting(&minted).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(2500), host.next_of(&minted))
            .await
            .is_err(),
        "a connected host keeps waiting for its guest"
    );
    let mut guest = admitted(&host, &link_of(&minted), true).await;
    assert!(matches!(
        host.next_of(&minted).await,
        LinkEventKind::Admitted { input: true, .. }
    ));
    host.show(blue());
    guest.frame().await;
    guest.feedback().await;
    let pointer = Pointer {
        x: 1,
        y: 1,
        down: false,
    };
    guest.point(pointer).await;
    host.seen_through_point().await;
    manual.advance(Duration::from_secs(31));
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::Stale)
    );
    closed(guest.read).await;
    second_relay.await.unwrap();

    manual.advance(Duration::from_secs(5));
    let probe = accepted(&mut connections).await;
    let event = tokio::time::timeout(Duration::from_millis(3500), host.next_of(&minted))
        .await
        .expect("a fresh admission ending stale earns one new short probe");
    assert!(matches!(
        event,
        LinkEventKind::Unreachable {
            cause: DialFault::Timeout,
            ..
        }
    ));
    drop(probe);

    let blocked = accepted(&mut connections).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(2500), host.next_of(&minted))
            .await
            .is_err(),
        "a failed short probe does not rearm another short probe"
    );
    let event = host.next_of_within(&minted, Duration::from_secs(17)).await;
    assert!(matches!(
        event,
        LinkEventKind::Unreachable {
            cause: DialFault::Timeout,
            ..
        }
    ));
    drop(blocked);
    assert!(host.service.turn_off(minted.id));
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::Closed(LinkClose::TurnedOff)
    );
    accepting.abort();
}

/// A guest admitted while the desktop is wedged behind a full queue cannot begin there, and
/// still sees its link turned off: the session's begin waits on the queue and on the link.
#[tokio::test]
async fn a_session_whose_begin_waits_on_a_wedged_desktop_still_ends_at_turn_off() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let (first, mut holder) = pointing_guest(&mut host).await;
    host.gate.close();
    for pointer in clicks() {
        holder.point(pointer).await;
    }
    assert!(matches!(host.next_seen().await, Seen::Point(..)));
    // The holder's session fills the desktop's queue and then stops reading. Nothing outside
    // the host says when; this pause decides only whether a begin that waits on a full queue
    // is caught, and a shorter one makes the test pass, never fail.
    tokio::time::sleep(Duration::from_millis(200)).await;
    // The holder's session ends at once; its pointers stay queued behind the wedged desktop.
    assert!(host.service.turn_off(first.id));
    assert_eq!(
        host.next_of(&first).await,
        LinkEventKind::SessionEnded(SessionEnd::LinkOff)
    );
    let second = host.mint(Control::Input);
    let _guest = admitted(&host, &link_of(&second), true).await;
    host.waiting(&second).await;
    // The begin never reached the desktop, so the guest was never reported in, and the
    // turn-off closes the link at once.
    assert!(host.service.turn_off(second.id));
    assert_eq!(
        host.next_of(&second).await,
        LinkEventKind::Closed(LinkClose::TurnedOff)
    );
    host.gate.open();
    drop(holder);
}

/// `stop` returns while the desktop thread is behind a full queue, and the desktop applies
/// none of the queued pointers after it: the button the guest still holds comes up, and the
/// session ends, before the desktop is dropped.
#[tokio::test]
async fn stop_returns_while_the_desktop_is_behind_and_applies_only_the_release() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let (minted, mut guest) = pointing_guest(&mut host).await;
    host.gate.close();
    let clicks = clicks();
    for pointer in &clicks {
        guest.point(*pointer).await;
    }
    assert_eq!(host.next_seen().await, Seen::Point(clicks[0], (2, 2)));
    assert_eq!(stopped(host, &minted).await, vec![up_at(clicks[0])]);
    drop(guest);
}

fn buttons(bits: u8) -> Buttons {
    Buttons::new(bits).expect("buttons")
}

fn moved(dx: i16, dy: i16, bits: u8) -> Motion {
    Motion::new(dx, dy, buttons(bits)).expect("within MAX_MOTION")
}

/// What a desktop that applies the pointer is handed when a session ends with a button held.
fn let_go() -> Seen {
    Seen::Motion(moved(0, 0, 0))
}

/// A guest admitted with input on a desktop that applies the pointer, shown the red picture, so
/// its pointer messages reach the desktop.
async fn pointer_guest(host: &mut Host) -> (Minted, OpenGuest) {
    host.pointing.applies.store(true, Ordering::SeqCst);
    pointing_guest(host).await
}

/// The movements the desktop is handed until the wheel step `marker`, which the guest sent last.
async fn motions_until(host: &mut Host, marker: Wheel) -> Vec<Motion> {
    let mut motions = Vec::new();
    loop {
        match host.next_seen().await {
            Seen::Motion(motion) => motions.push(motion),
            Seen::Wheel(wheel) if wheel == marker => return motions,
            other => panic!("the desktop was handed {other:?} among the movements"),
        }
    }
}

/// The sum of `motions` on each axis.
fn sum_of(motions: &[Motion]) -> (i64, i64) {
    motions.iter().fold((0, 0), |(dx, dy), motion| {
        (dx + i64::from(motion.dx()), dy + i64::from(motion.dy()))
    })
}

/// A host offers its guest the pointer's buttons, movement and wheel only when its desktop
/// applies them and the guest was granted input.
#[tokio::test]
async fn the_pointer_is_offered_only_by_a_desktop_that_applies_it_to_a_guest_granted_input() {
    // (whether the desktop applies the pointer, the link's control, whether the guest asks for
    // input)
    let cases = [
        (true, Control::Input, true),
        (true, Control::ViewOnly, true),
        (true, Control::Input, false),
        (false, Control::Input, true),
    ];
    for (applies, control, asks) in cases {
        let host = Host::start(rdx_guest_link::system_clock()).await;
        host.pointing.applies.store(applies, Ordering::SeqCst);
        let minted = host.mint(control);
        let mut guest = admitted(&host, &link_of(&minted), asks).await;
        let is_offered = applies && control == Control::Input && asks;
        let pointer = if is_offered { OFFERS_POINTER } else { 0 };
        assert_eq!(
            guest.media().await,
            Media::Offer(HOST_FEATURES | pointer),
            "applies={applies} {control:?} asks={asks}"
        );
    }
}

/// A guest that sends the pointer with buttons, a movement or a wheel step to a host that did not
/// offer them ends its session as damaged, and none of them reaches the desktop: neither on a
/// desktop that does not apply them, nor for a view-only guest of one that does.
#[tokio::test]
async fn a_pointer_message_its_host_did_not_offer_ends_the_session_and_reaches_nothing() {
    let messages = [
        Media::ButtonPointer(ButtonPointer {
            x: 1,
            y: 1,
            buttons: Buttons::PRIMARY,
        }),
        Media::Motion(moved(1, 1, 0b001)),
        Media::Wheel(Wheel::new(0, 1).expect("in bounds")),
    ];
    // (whether the desktop applies the pointer, the link's control, whether the guest asks for
    // input)
    let hosts = [
        (false, Control::Input, true),
        (true, Control::ViewOnly, false),
    ];
    for (applies, control, asks) in hosts {
        for message in &messages {
            let mut host = Host::start(rdx_guest_link::system_clock()).await;
            host.pointing.applies.store(applies, Ordering::SeqCst);
            let minted = host.mint(control);
            let mut guest = admitted(&host, &link_of(&minted), asks).await;
            host.waiting(&minted).await;
            host.next_of(&minted).await;
            host.show(red());
            guest.picture().await;
            guest.send(message).await;
            assert_eq!(
                host.next_of(&minted).await,
                LinkEventKind::SessionEnded(SessionEnd::Damaged),
                "{message:?} applies={applies}"
            );
            let mut seen = host.seen_until_end().await;
            seen.retain(|seen| !matches!(seen, Seen::Begin | Seen::Picture));
            assert_eq!(seen, Vec::new(), "{message:?} applies={applies}");
        }
    }
}

/// With the pointer offered, the older pointer reaches the desktop's `pointer` with its one
/// button as the primary, and the pointer with buttons, a movement and a wheel step each reach
/// their own method, in the order the guest sent them; the buttons still held come up when the
/// guest leaves.
#[tokio::test]
async fn with_the_pointer_offered_each_pointer_message_reaches_its_method_in_order() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let (minted, mut guest) = pointer_guest(&mut host).await;
    let right = ButtonPointer {
        x: 1,
        y: 1,
        buttons: Buttons::SECONDARY,
    };
    let wheel = Wheel::new(0, -120).expect("in bounds");
    let sent = [
        (
            Media::Pointer(Pointer {
                x: 1,
                y: 0,
                down: true,
            }),
            Seen::Pointer(
                ButtonPointer {
                    x: 1,
                    y: 0,
                    buttons: Buttons::PRIMARY,
                },
                (2, 2),
            ),
        ),
        (
            Media::Pointer(Pointer {
                x: 0,
                y: 1,
                down: false,
            }),
            Seen::Pointer(
                ButtonPointer {
                    x: 0,
                    y: 1,
                    buttons: Buttons::NONE,
                },
                (2, 2),
            ),
        ),
        (Media::ButtonPointer(right), Seen::Pointer(right, (2, 2))),
        (
            Media::Motion(moved(5, -3, 0b010)),
            Seen::Motion(moved(5, -3, 0b010)),
        ),
        (Media::Wheel(wheel), Seen::Wheel(wheel)),
    ];
    for (media, _) in &sent {
        guest.send(media).await;
    }
    for (media, seen) in sent {
        assert_eq!(host.next_seen().await, seen, "{media:?}");
    }
    guest.leave().await;
    assert_eq!(host.seen_until_end().await, vec![let_go()]);
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
}

/// A guest admitted with input on a desktop that applies the pointer, with a link that carries
/// sound, shown the red picture; and the desktop's end of its sound feed, which says when the
/// session has read the guest's listen ([`read_through`]).
async fn listening_pointer_guest(host: &mut Host) -> (Minted, OpenGuest, SoundSender) {
    host.pointing.applies.store(true, Ordering::SeqCst);
    host.encoding.has_sound.store(true, Ordering::SeqCst);
    host.mints_sound.store(true, Ordering::SeqCst);
    let minted = host.mint(Control::Input);
    let mut guest = admitted(host, &link_of(&minted), true).await;
    host.waiting(&minted).await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::Admitted {
            input: true,
            sound: GuestSound::Offered
        }
    );
    host.show(red());
    guest.picture().await;
    assert_eq!(host.next_seen().await, Seen::Begin);
    assert_eq!(host.next_seen().await, Seen::Picture);
    let sender = host.encoding.sound.lock().unwrap().take().expect("a feed");
    (minted, guest, sender)
}

/// Sends the guest's listen and waits until the session has read it, and so everything the
/// guest sent before it: a session reads its guest's messages in order, and the desktop has no
/// part in a listen.
async fn read_through(guest: &mut OpenGuest, sender: &SoundSender) {
    guest.send(&Media::Listen).await;
    tokio::time::timeout(WAIT, async {
        while !sender.is_listening() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the session read its guest while the desktop was held");
}

/// While the desktop thread is held, the session goes on reading its guest, and movements of the
/// same buttons wait for the desktop added together: once it goes on, it is handed movements
/// whose sums are exactly what the guest sent, though the sum that waited was far past
/// `MAX_MOTION` (every `Motion` is within it by construction), and then what the guest sent
/// after them.
#[tokio::test]
async fn a_desktop_that_falls_behind_is_handed_the_exact_sum_of_the_guest_s_movements() {
    const SENT: i64 = 300;
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let (minted, mut guest, sender) = listening_pointer_guest(&mut host).await;
    host.gate.close();
    for _ in 0..SENT {
        guest.send(&Media::Motion(moved(1_000, -700, 0))).await;
    }
    read_through(&mut guest, &sender).await;
    let marker = Wheel::new(0, 1).expect("in bounds");
    guest.send(&Media::Wheel(marker)).await;
    host.gate.open();
    let motions = motions_until(&mut host, marker).await;
    assert!(motions
        .iter()
        .all(|motion| motion.buttons() == Buttons::NONE));
    assert_eq!(sum_of(&motions), (1_000 * SENT, -700 * SENT));
    guest.leave().await;
    assert_eq!(
        host.seen_until_end().await,
        Vec::new(),
        "no button was held"
    );
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
    let summary = host.next_summary().await;
    assert_eq!(summary.motions, SENT as u64);
    // The desktop's queue holds 64 commands, so most of the movements waited.
    assert!(
        summary.summed > SENT as u64 / 2 && summary.summed < summary.motions,
        "{}",
        summary.summed
    );
}

/// A press and a release made with no movement, as a page holding the pointer locked sends them,
/// keep their place among the movements while the desktop falls behind: the press, which comes
/// while movements wait added together, reaches the desktop after every movement before it and
/// before any after it, and the release after all of those.
#[tokio::test]
async fn a_press_and_its_release_keep_their_place_among_movements_while_the_desktop_falls_behind() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let (minted, mut guest, sender) = listening_pointer_guest(&mut host).await;
    host.gate.close();
    let press = moved(0, 0, 0b010);
    let release = moved(0, 0, 0);
    for _ in 0..100 {
        guest.send(&Media::Motion(moved(10, 0, 0))).await;
    }
    read_through(&mut guest, &sender).await;
    guest.send(&Media::Motion(press)).await;
    for _ in 0..100 {
        guest.send(&Media::Motion(moved(0, 10, 0b010))).await;
    }
    guest.send(&Media::Motion(release)).await;
    let marker = Wheel::new(0, 1).expect("in bounds");
    guest.send(&Media::Wheel(marker)).await;
    // The session stops reading once the press waits too, so nothing says when it has. This
    // pause decides only whether the press is read while the movements before it wait, and a
    // shorter one makes the test pass, never fail.
    tokio::time::sleep(Duration::from_millis(200)).await;
    host.gate.open();
    let motions = motions_until(&mut host, marker).await;
    let pressed = motions
        .iter()
        .position(|motion| motion.buttons() == Buttons::SECONDARY)
        .expect("the press");
    let (before, after) = motions.split_at(pressed);
    assert_eq!(after[0], press);
    let (last, between) = after[1..].split_last().expect("the release");
    assert_eq!(*last, release);
    assert!(before
        .iter()
        .all(|motion| motion.buttons() == Buttons::NONE));
    assert!(between
        .iter()
        .all(|motion| motion.buttons() == Buttons::SECONDARY));
    assert_eq!(sum_of(before), (1_000, 0));
    assert_eq!(sum_of(between), (0, 1_000));
    guest.leave().await;
    assert_eq!(
        host.seen_until_end().await,
        Vec::new(),
        "no button was held"
    );
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
}

/// A key the guest sends while movements wait for a desktop that fell behind waits behind them
/// and keeps the movements on either side of it apart: the desktop is handed every movement
/// before the key, summed to exactly what the guest sent before it, then the key, then the
/// movements after it, and none is dropped. When the guest leaves holding a button and a key,
/// the buttons come up before the key is let go.
#[tokio::test]
async fn a_key_between_movements_waits_its_turn_and_keeps_them_apart_while_the_desktop_falls_behind(
) {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    host.encoding.applies_keys.store(true, Ordering::SeqCst);
    let (minted, mut guest, sender) = listening_pointer_guest(&mut host).await;
    let key = |usage, transition| Key {
        key: PhysicalKey::new(usage).expect("a usage RDXI carries"),
        transition,
    };
    let (a_down, a_up) = (key(0x04, KeyTransition::Down), key(0x04, KeyTransition::Up));
    host.gate.close();
    for _ in 0..100 {
        guest.send(&Media::Motion(moved(10, 0, 0))).await;
    }
    // Read while the movements wait added together, so the key comes behind a movement that
    // takes adds.
    read_through(&mut guest, &sender).await;
    guest.send(&Media::Key(a_down)).await;
    for _ in 0..100 {
        guest.send(&Media::Motion(moved(10, 0, 0))).await;
    }
    guest.send(&Media::Key(a_up)).await;
    let marker = Wheel::new(0, 1).expect("in bounds");
    guest.send(&Media::Wheel(marker)).await;
    // The session stops reading once the key waits, so nothing says when it has read it. This
    // pause decides only whether the key is read while the movements before it wait, and a
    // shorter one makes the test pass, never fail.
    tokio::time::sleep(Duration::from_millis(200)).await;
    host.gate.open();
    // (the movements handed on since the last key, every key with the movements before it)
    let mut since = Vec::new();
    let mut handed = Vec::new();
    loop {
        match host.next_seen().await {
            Seen::Motion(motion) => since.push(motion),
            Seen::Key(key, transition) => {
                handed.push((sum_of(&since), Key { key, transition }));
                since.clear();
            }
            Seen::Wheel(wheel) if wheel == marker => break,
            other => panic!("the desktop was handed {other:?} among the movements"),
        }
    }
    assert_eq!(handed, [((1_000, 0), a_down), ((1_000, 0), a_up)]);
    assert_eq!(sum_of(&since), (0, 0), "nothing moved after the last key");

    let b_down = key(0x05, KeyTransition::Down);
    guest.send(&Media::Motion(moved(0, 0, 0b010))).await;
    guest.send(&Media::Key(b_down)).await;
    assert_eq!(host.next_seen().await, Seen::Motion(moved(0, 0, 0b010)));
    assert_eq!(
        host.next_seen().await,
        Seen::Key(b_down.key, KeyTransition::Down)
    );
    guest.leave().await;
    assert_eq!(
        host.seen_until_end().await,
        vec![let_go(), Seen::Key(b_down.key, KeyTransition::Up)]
    );
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
}

/// How a session whose guest holds buttons ends.
#[derive(Debug, Clone, Copy)]
enum HeldEnd {
    GuestLeaves,
    TurnedOff,
    OwnerSession,
    MotionFails,
    HostStops,
}

/// Stops `host`'s service on a thread of its own, since stopping waits for its desktop, opens
/// the gate once `minted`'s session has ended for it, and gives what the desktop saw from then
/// until that session ended, which comes before the desktop is dropped.
async fn stopped(host: Host, minted: &Minted) -> Vec<Seen> {
    let Host {
        splice: _splice,
        service,
        mut events,
        mut seen,
        gate,
        ..
    } = host;
    let (stopped, has_stopped) = std_mpsc::channel();
    std::thread::spawn(move || {
        service.stop();
        let _ = stopped.send(());
    });
    // The session ends without waiting for the desktop; then the desktop may go on.
    loop {
        let event = tokio::time::timeout(WAIT, events.recv())
            .await
            .expect("the session ended in time")
            .expect("the host reports");
        if event.link == minted.id
            && event.kind == LinkEventKind::SessionEnded(SessionEnd::HostStopped)
        {
            break;
        }
    }
    gate.open();
    tokio::task::spawn_blocking(move || has_stopped.recv_timeout(WAIT))
        .await
        .expect("the wait ran")
        .expect("stop returned");
    let mut after = Vec::new();
    loop {
        match tokio::time::timeout(WAIT, seen.recv())
            .await
            .expect("the desktop reported in time")
        {
            Some(Seen::End) => return after,
            Some(other) => after.push(other),
            None => panic!("the desktop was dropped before its session ended"),
        }
    }
}

/// However a session ends while its guest holds buttons, the desktop is handed a movement of
/// nothing with no buttons before it is told the session ended, and nothing the session had
/// queued behind a desktop that fell behind reaches it after the end. The buttons count as held
/// from the moment the desktop is handed them, so a movement that presses them and fails still
/// lets them go.
#[tokio::test]
async fn every_button_held_comes_up_at_every_end_and_nothing_queued_reaches_the_desktop_after_it() {
    let held = moved(1, 0, 0b011);
    for ending in [
        HeldEnd::GuestLeaves,
        HeldEnd::TurnedOff,
        HeldEnd::OwnerSession,
        HeldEnd::MotionFails,
        HeldEnd::HostStops,
    ] {
        let mut host = Host::start(rdx_guest_link::system_clock()).await;
        let (minted, mut guest) = pointer_guest(&mut host).await;
        // A desktop whose movement fails ends the session over the first, which pressed the
        // buttons; any other is held in that movement with more queued behind.
        let queued = if let HeldEnd::MotionFails = ending {
            host.pointing.motion_fails.store(true, Ordering::SeqCst);
            1
        } else {
            host.gate.close();
            5
        };
        for _ in 0..queued {
            guest.send(&Media::Motion(held)).await;
        }
        assert_eq!(host.next_seen().await, Seen::Motion(held), "{ending:?}");
        let end = match ending {
            HeldEnd::HostStops => {
                assert_eq!(stopped(host, &minted).await, vec![let_go()], "{ending:?}");
                continue;
            }
            HeldEnd::GuestLeaves => {
                guest.leave().await;
                SessionEnd::GuestLeft
            }
            HeldEnd::TurnedOff => {
                assert!(host.service.turn_off(minted.id));
                SessionEnd::LinkOff
            }
            HeldEnd::OwnerSession => {
                host.owner_open.store(true, Ordering::SeqCst);
                SessionEnd::OwnerSession
            }
            HeldEnd::MotionFails => SessionEnd::ScreenFailed,
        };
        assert_eq!(
            host.next_of(&minted).await,
            LinkEventKind::SessionEnded(end),
            "{ending:?}"
        );
        host.gate.open();
        assert_eq!(host.seen_until_end().await, vec![let_go()], "{ending:?}");
    }
}

/// A session whose guest was granted input ticks its desktop, also while it cannot ask for a
/// picture: here its guest has said nothing of the frames it was sent, so its window is full,
/// and ticks follow each other with no picture between them though every picture asked for
/// would be new. A session of a view-only guest never ticks, though its ticks ask for picture
/// after picture.
#[tokio::test]
async fn a_session_ticks_its_desktop_only_for_a_guest_granted_input_even_when_it_cannot_ask_for_a_picture(
) {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let (_minted, _guest) = pointing_guest(&mut host).await;
    host.pointing.reports_ticks.store(true, Ordering::SeqCst);
    host.noise.store(true, Ordering::SeqCst);
    let mut ticks_since_picture = 0;
    while ticks_since_picture < 10 {
        match host.next_seen().await {
            Seen::Tick => ticks_since_picture += 1,
            Seen::Picture => ticks_since_picture = 0,
            other => panic!("the desktop was used while the window filled: {other:?}"),
        }
    }

    let mut host = Host::start(manual.clock()).await;
    let (minted, mut guest) = viewing_guest(&mut host).await;
    host.pointing.reports_ticks.store(true, Ordering::SeqCst);
    host.noise.store(true, Ordering::SeqCst);
    // A desktop that keeps no wake is asked for a picture only on a tick, so each frame after
    // the first followed one.
    for _ in 0..6 {
        let jpeg = guest.frame().await;
        guest.shown(jpeg.frame.expect("a numbered frame")).await;
    }
    guest.leave().await;
    let seen = host.seen_until_end().await;
    assert!(!seen.contains(&Seen::Tick), "{seen:?}");
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
}

/// A desktop thread that is held is not sent a tick on every turn of its session: at most one
/// waits for it, so its queue never fills with ticks.
#[tokio::test]
async fn at_most_one_tick_waits_for_a_desktop_that_is_held() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let (_minted, mut guest) = pointing_guest(&mut host).await;
    host.pointing.reports_ticks.store(true, Ordering::SeqCst);
    host.gate.close();
    let first = Pointer {
        x: 1,
        y: 0,
        down: false,
    };
    guest.point(first).await;
    loop {
        match host.next_seen().await {
            Seen::Tick => {}
            other => {
                assert_eq!(other, Seen::Point(first, (2, 2)));
                break;
            }
        }
    }
    // A session that queued a tick on every turn would queue about twelve in this pause. It
    // decides only whether one is caught, and a shorter one makes the test pass, never fail.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let second = Pointer { x: 0, ..first };
    guest.point(second).await;
    host.gate.open();
    let mut ticks = 0;
    loop {
        match host.next_seen().await {
            Seen::Tick => ticks += 1,
            other => {
                assert_eq!(other, Seen::Point(second, (2, 2)));
                break;
            }
        }
    }
    assert!(ticks <= 1, "{ticks} ticks waited for the desktop");
}

/// The session's line counts the movements and wheel steps it took from its guest and the
/// presses of each button it handed on, the older pointer's included, and nothing else of them.
#[tokio::test]
async fn a_session_counts_the_movements_wheel_steps_and_presses_it_took() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let (minted, mut guest) = pointer_guest(&mut host).await;
    let wheel = Wheel::new(0, 3).expect("in bounds");
    let at = |down| Pointer { x: 1, y: 1, down };
    let sent = [
        // The primary goes down, then up.
        Media::Pointer(at(true)),
        Media::Pointer(at(false)),
        // The secondary goes down, then the middle beside it.
        Media::ButtonPointer(ButtonPointer {
            x: 1,
            y: 1,
            buttons: Buttons::SECONDARY,
        }),
        Media::Motion(moved(1, 1, 0b110)),
        // The primary goes down again as the secondary comes up, then all come up.
        Media::Motion(moved(1, 1, 0b101)),
        Media::Motion(moved(1, 1, 0)),
        Media::Wheel(wheel),
        Media::Wheel(wheel),
    ];
    for media in &sent {
        guest.send(media).await;
    }
    guest.leave().await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
    let summary = host.next_summary().await;
    assert_eq!(
        (
            summary.motions,
            summary.summed,
            summary.wheels,
            summary.presses
        ),
        (3, 0, 2, [2, 1, 1])
    );
    let line = summary.to_string();
    assert!(
        line.ends_with(" motions=3 summed=0 wheels=2 presses=2/1/1 route=proxied"),
        "{line}"
    );
}

/// A guest admitted with or without input, and its desktop's begin seen.
async fn admitted_guest(host: &mut Host, input: bool) -> (Minted, OpenGuest) {
    let control = if input {
        Control::Input
    } else {
        Control::ViewOnly
    };
    let minted = host.mint(control);
    let guest = admitted(host, &link_of(&minted), input).await;
    host.waiting(&minted).await;
    // A guest is offered sound only by a link minted with it on a desktop that has a feed, and
    // its owner is told when the link asked for sound that the desktop does not share.
    let is_asked = host.mints_sound.load(Ordering::SeqCst);
    let is_given = is_asked && host.encoding.has_sound.load(Ordering::SeqCst);
    let sound = GuestSound::of(is_asked, is_given);
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::Admitted { input, sound }
    );
    assert_eq!(host.next_seen().await, Seen::Begin);
    (minted, guest)
}

/// A view-only guest admitted, and its desktop's begin seen.
async fn viewing_guest(host: &mut Host) -> (Minted, OpenGuest) {
    admitted_guest(host, false).await
}

/// An input-enabled guest with keys applied, admitted and its desktop's begin seen, so tests can
/// synchronize ordered messages through [`sync_messages`].
async fn keyed_guest(host: &mut Host) -> (Minted, OpenGuest) {
    host.encoding.applies_keys.store(true, Ordering::SeqCst);
    admitted_guest(host, true).await
}

/// The frames the guest reads until none comes for `quiet`, waiting as long as a test does for
/// the first, and the number of the last.
async fn frames_until_quiet(guest: &mut OpenGuest, quiet: Duration) -> (u32, u32) {
    let first = loop {
        match guest.media().await {
            Media::Offer(_) | Media::OfferExt(_) | Media::QualityState(_) => {}
            media => break media,
        }
    };
    let mut count = 1;
    let mut last = number_of(first);
    while let Ok(media) = tokio::time::timeout(quiet, guest.media()).await {
        if matches!(media, Media::QualityState(_)) {
            continue;
        }
        last = number_of(media);
        count += 1;
        assert!(count < 100_000, "the host never stopped sending");
    }
    (count, last)
}

fn number_of(media: Media) -> u32 {
    match media {
        Media::Jpeg(jpeg) => jpeg.frame.expect("a numbered frame"),
        Media::Video(video) => video.frame,
        other => panic!("the host sends frames: {other:?}"),
    }
}

/// A host keeps more than three frames unshown once its guest has shown them as fast as the path
/// carries them, so a long round trip does not cap the frame rate: the window grows with each
/// round trip of the host's clock its guest shows promptly, to at most fifteen, one to spare
/// below the sixteen a guest holds before it calls its host damaged for one more, and a guest
/// that says nothing is sent fifteen
/// and no more. Every picture is new noise, so a frame is due whenever the window has room.
#[tokio::test]
async fn the_window_grows_past_three_while_frames_are_shown_promptly_and_stops_at_fifteen() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let (minted, mut guest) = viewing_guest(&mut host).await;
    host.noise.store(true, Ordering::SeqCst);
    // Manual, so that the window's bytes are not held down by Automatic's ceiling, which a picture
    // as small as this noise would have at its least, and the count alone is what is measured.
    guest
        .send(&Media::QualityRequest(QualityRequest {
            serial: 1,
            settings: Settings::default(),
        }))
        .await;
    let mut rounds = Vec::new();
    // Past twelve the window's bytes, not the count, set the pace of growth: fifteen takes about
    // fourteen rounds.
    for _ in 0..16 {
        let (count, last) = frames_until_quiet(&mut guest, QUIET).await;
        rounds.push(count);
        manual.advance(Duration::from_millis(200));
        guest.shown(last).await;
    }
    let (held, _) = frames_until_quiet(&mut guest, QUIET).await;
    assert_eq!(
        rounds[0], 3,
        "three before any round trip is known: {rounds:?}"
    );
    assert!((4..=14).contains(&rounds[1]), "{rounds:?}");
    assert!(
        rounds[2..].iter().all(|count| (4..=15).contains(count)),
        "{rounds:?}"
    );
    assert_eq!(rounds.last(), Some(&15), "{rounds:?}");
    assert_eq!(held, 15, "a guest that says nothing is sent fifteen frames");
    guest.leave().await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
}

/// The pointer of the `n`th probe [`stuck`] sends, where no pointer a caller sends afterwards is:
/// the noise picture is 256 pixels on a side, and the callers point at y of 1 and 21.
fn probe_of(n: u16) -> Pointer {
    Pointer {
        x: 100 + n,
        y: 200,
        down: false,
    }
}

/// Fills the pipe to a guest that is not reading, with every picture but the last said to be
/// shown so the window never stops the host, until the host is stuck in a send; returns the
/// pictures taken. A quiet spell of [`QUIET`] is not proof of that: a loaded machine can hold a
/// host that is still sending quiet longer. So a quiet spell sends a probe pointer, and the host
/// is stuck once the probe has reached the desktop and a further quiet spell passes without a
/// picture: a host stuck in a send still reads its guest and takes no picture, while one that
/// read the probe and was only late asks for its next picture at once. A picture at any point
/// means the host was still sending, and the next quiet spell probes again. The host delivers a
/// guest's pointers in order, so once the latest probe is seen no earlier one can follow it.
async fn stuck(host: &mut Host, guest: &mut OpenGuest, shown_frame: u32) -> u32 {
    host.noise.store(true, Ordering::SeqCst);
    let mut taken = 0;
    let mut probes = 0;
    let mut is_answered = false;
    loop {
        match tokio::time::timeout(QUIET, host.seen.recv()).await {
            Ok(Some(Seen::Picture)) => {
                is_answered = false;
                taken += 1;
                if taken > 1 {
                    guest.shown(shown_frame + taken - 1).await;
                }
                assert!(taken < 100_000, "the host never filled the pipe");
            }
            Ok(Some(Seen::Point(pointer, _))) => {
                assert!(
                    (1..=probes).any(|n| pointer == probe_of(n)),
                    "a pointer that no probe sent: {pointer:?}"
                );
                is_answered = pointer == probe_of(probes);
            }
            Ok(other) => panic!("the desktop was used while the pipe filled: {other:?}"),
            Err(_) if is_answered => return taken,
            Err(_) => {
                probes += 1;
                assert!(probes <= MOST_PROBES, "the host never stopped sending");
                guest.point(probe_of(probes)).await;
            }
        }
    }
}

/// A session reads its guest while a frame is stuck in a send to a guest that stopped reading:
/// a pointer still reaches the desktop, and a shown for a frame never sent, a turn-off and the
/// deadline each end the session then, without waiting for the send.
#[tokio::test]
async fn a_session_reads_its_guest_while_a_frame_is_stuck_in_a_send() {
    #[derive(Debug)]
    enum Ending {
        ShownNotSent,
        TurnOff,
        Deadline,
    }
    let pointer = Pointer {
        x: 1,
        y: 1,
        down: false,
    };
    let cases = [
        (Ending::ShownNotSent, SessionEnd::Damaged),
        (Ending::TurnOff, SessionEnd::LinkOff),
        (Ending::Deadline, SessionEnd::LinkExpired),
    ];
    for (ending, end) in cases {
        let manual = Manual::new();
        let mut host = Host::start(manual.clock()).await;
        let (minted, mut guest) = pointing_guest(&mut host).await;
        let taken = stuck(&mut host, &mut guest, 1).await;
        // Without the shown said, the window would have stopped it at the third picture.
        assert!(
            taken > 6,
            "{ending:?}: the host stopped at its window, not in a send"
        );
        guest.point(pointer).await;
        assert_eq!(
            host.next_seen().await,
            Seen::Point(pointer, (256, 256)),
            "{ending:?}"
        );
        match ending {
            Ending::ShownNotSent => guest.shown(u32::MAX).await,
            Ending::TurnOff => assert!(host.service.turn_off(minted.id)),
            Ending::Deadline => manual.advance(Duration::from_secs(3601)),
        }
        assert_eq!(
            host.next_of(&minted).await,
            LinkEventKind::SessionEnded(end),
            "{ending:?}"
        );
        drop(guest);
    }
}

/// A guest that says it has shown a frame the host has not sent ends its session as damaged:
/// a frame counts as sent once it is, not when its picture is asked for. Which numbers a shown
/// may carry is `InFlight`'s, and its table in `rdx-guest` holds the rest of them.
#[tokio::test]
async fn a_shown_for_a_frame_not_sent_ends_the_session_as_damaged() {
    // (name, whether the guest is sent a picture first, the number it says)
    let cases = [
        ("before any frame", false, 1),
        ("past the last sent", true, 2),
    ];
    for (name, pictured, said) in cases {
        let mut host = Host::start(rdx_guest_link::system_clock()).await;
        let (minted, mut guest) = viewing_guest(&mut host).await;
        if pictured {
            host.show(red());
            guest.frame().await;
        }
        // The host asks for pictures meanwhile and is given none. Nothing outside the host says
        // when it has asked; this pause decides only whether a host that counts a frame when it
        // asks for its picture is caught, and a shorter one makes the test pass, never fail.
        tokio::time::sleep(Duration::from_millis(200)).await;
        guest.shown(said).await;
        assert_eq!(
            host.next_of(&minted).await,
            LinkEventKind::SessionEnded(SessionEnd::Damaged),
            "{name}"
        );
        closed(guest.read).await;
    }
}

/// A picture the same as the last one its session sent, in size and pixels, is not sent again
/// and takes no frame's number. A session's first picture is always sent, so the next guest is
/// sent an unchanged screen too.
#[tokio::test]
async fn an_unchanged_picture_is_sent_once_a_session() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let (minted, mut guest) = viewing_guest(&mut host).await;
    host.show(red());
    let first = guest.frame().await;
    assert_eq!((first.frame, Shown::of(&first).is_red()), (Some(1), true));
    assert_eq!(host.next_seen().await, Seen::Picture);
    host.show(red());
    assert_eq!(host.next_seen().await, Seen::Picture);
    host.show(blue());
    let second = guest.frame().await;
    assert_eq!(
        (second.frame, Shown::of(&second).is_blue()),
        (Some(2), true),
        "the same red again took no number"
    );
    assert_eq!(host.next_seen().await, Seen::Picture);
    guest.leave().await;
    assert_eq!(host.next_seen().await, Seen::End);
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
    host.waiting(&minted).await;
    let mut next = admitted(&host, &link_of(&minted), false).await;
    host.show(blue());
    let again = next.frame().await;
    assert_eq!((again.frame, Shown::of(&again).is_blue()), (Some(1), true));
}

/// An unchanged picture is sent again once the last frame is five seconds old on the host's
/// clock, so a guest whose one frame of a still screen was never drawn sees the screen again. It
/// is sent again from the last picture the desktop gave, since a still screen gives none.
#[tokio::test]
async fn an_unchanged_picture_is_sent_again_once_the_last_frame_is_five_seconds_old() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let (_minted, mut guest) = viewing_guest(&mut host).await;
    host.show(red());
    assert!(guest.picture().await.is_red());
    assert_eq!(host.next_seen().await, Seen::Picture);
    host.show(red());
    assert_eq!(host.next_seen().await, Seen::Picture);
    manual.advance(Duration::from_secs(5));
    let again = guest.frame().await;
    assert_eq!((again.frame, Shown::of(&again).is_red()), (Some(2), true));
}

/// A screen wider than 1920 reaches the guest fitted to 1920 on its long edge, and a pointer
/// is handed on in pixels of that fitted picture, the one the guest points at.
#[tokio::test]
async fn a_quality_request_is_acknowledged_only_with_its_scaled_jpeg_frame() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let (_minted, mut guest) = keyed_guest(&mut host).await;
    assert_eq!(
        guest.media().await,
        Media::Offer(OFFERS_KEYS | HOST_FEATURES)
    );
    assert_eq!(guest.media().await, Media::OfferExt(OFFERS_EXT_DIAGNOSTICS));
    guest.send(&Media::Choose(Codec::Jpeg)).await;
    sync_messages(&mut host, &mut guest).await;
    host.show(red());
    let first = guest.frame().await.frame.expect("a numbered frame");
    guest.shown(first).await;
    guest
        .send(&Media::QualityRequest(QualityRequest {
            serial: 41,
            settings: Settings {
                scale_permille: 500,
                max_fps: 30,
                max_bitrate_kbps: 4000,
                ..Settings::default()
            },
        }))
        .await;
    sync_messages(&mut host, &mut guest).await;
    host.show(Picture {
        width: 1600,
        height: 900,
        rgba: [0x33, 0x44, 0x55, 0xff].repeat(1600 * 900),
    });
    let state = match guest.media().await {
        Media::QualityState(state) => state,
        other => panic!("applied state precedes its frame, got {other:?}"),
    };
    assert_eq!(
        (state.serial, state.native_width, state.native_height),
        (41, 1600, 900)
    );
    assert_eq!(
        (
            state.width,
            state.height,
            state.fps,
            state.bitrate_kbps,
            state.audio
        ),
        (800, 450, 25, 0, QualityAudio::Unavailable)
    );
    let frame = guest.frame().await;
    assert_eq!(
        (frame.width, frame.height, frame.frame),
        (800, 450, Some(2))
    );
}

#[tokio::test]
async fn a_quality_request_reduces_the_sound_encoder_at_a_constrained_rate() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    host.encoding.has_sound.store(true, Ordering::SeqCst);
    host.mints_sound.store(true, Ordering::SeqCst);
    let (_minted, mut guest) = keyed_guest(&mut host).await;
    assert_eq!(
        guest.media().await,
        Media::Offer(0x80 | OFFERS_KEYS | HOST_FEATURES)
    );
    assert_eq!(guest.media().await, Media::OfferExt(OFFERS_EXT_DIAGNOSTICS));
    host.show(red());
    let first = guest.frame().await.frame.expect("a numbered frame");
    guest.shown(first).await;
    guest.send(&Media::Listen).await;
    guest
        .send(&Media::QualityRequest(QualityRequest {
            serial: 42,
            settings: Settings {
                manual: true,
                max_bitrate_kbps: 1000,
                reduce_audio: true,
                ..Settings::default()
            },
        }))
        .await;
    sync_messages(&mut host, &mut guest).await;
    host.show(blue());
    let state = match guest.media().await {
        Media::QualityState(state) => state,
        other => panic!("applied state precedes its frame, got {other:?}"),
    };
    assert_eq!((state.serial, state.audio), (42, QualityAudio::Reduced));
    assert_eq!(
        host.encoding
            .sound
            .lock()
            .unwrap()
            .as_ref()
            .expect("sound sender")
            .quality(),
        rdx_guest_link::SoundQuality::Reduced
    );
    assert!(guest.picture().await.is_blue());
}

#[tokio::test]
async fn native_quality_requests_the_host_maximum_and_an_explicit_fps_caps_it() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    host.encoding
        .codecs
        .store(Codec::H264.bit(), Ordering::SeqCst);
    let (_minted, mut guest) = keyed_guest(&mut host).await;
    assert_eq!(
        guest.media().await,
        Media::Offer(Codec::H264.bit() | OFFERS_KEYS | HOST_FEATURES)
    );
    assert_eq!(guest.media().await, Media::OfferExt(OFFERS_EXT_DIAGNOSTICS));
    guest.choose(Codec::H264).await;
    guest
        .send(&Media::QualityRequest(QualityRequest {
            serial: 43,
            settings: Settings::preset(rdx_input::quality::Preset::Native),
        }))
        .await;
    sync_messages(&mut host, &mut guest).await;
    host.show(blue());
    let state = match guest.media().await {
        Media::QualityState(state) => state,
        other => panic!("applied state precedes its frame, got {other:?}"),
    };
    assert_eq!((state.serial, state.fps), (43, 240));
    let frame = guest.video().await;
    assert_eq!(painted(&frame), BLUE);
    let rate = host.encoding.rates.lock().unwrap().last().copied().unwrap();
    assert_eq!((rate.frames_per_second, rate.max_qp), (240, 28));
    guest.shown(frame.frame).await;
    sync_messages(&mut host, &mut guest).await;
    // Expire `blue()`'s 2 s settle window so serial 44 applies to `red()`.
    manual.advance(Duration::from_secs(2));
    guest
        .send(&Media::QualityRequest(QualityRequest {
            serial: 44,
            settings: Settings {
                max_fps: 30,
                ..Settings::preset(rdx_input::quality::Preset::Native)
            },
        }))
        .await;
    sync_messages(&mut host, &mut guest).await;
    host.show(red());
    let state = loop {
        match guest.media().await {
            Media::QualityState(state) => break state,
            Media::Video(video) => {
                assert!(
                    !video.key && painted(&video) == BLUE,
                    "the capped state precedes its frame, got {video:?}"
                );
                guest.shown(video.frame).await;
            }
            other => panic!("the capped state precedes its frame, got {other:?}"),
        }
    };
    assert_eq!((state.serial, state.fps), (44, 30));
    let frame = guest.video().await;
    assert_eq!(painted(&frame), RED);
    let rate = host.encoding.rates.lock().unwrap().last().copied().unwrap();
    assert_eq!((rate.frames_per_second, rate.max_qp), (30, 28));
}

/// Synchronizes with the host's `serve()` loop before any picture has been shown: keys need no
/// picture first and are processed strictly in order after preceding messages.
async fn sync_messages(host: &mut Host, guest: &mut OpenGuest) {
    let physical = PhysicalKey::new(0x04).expect("a usage RDXI carries");
    let key = Key {
        key: physical,
        transition: KeyTransition::Down,
    };
    guest.send(&Media::Key(key)).await;
    while !matches!(host.next_seen().await, Seen::Key(seen, _) if seen == physical) {}
    let up = Key {
        key: physical,
        transition: KeyTransition::Up,
    };
    guest.send(&Media::Key(up)).await;
    while !matches!(
        host.next_seen().await,
        Seen::Key(seen, KeyTransition::Up) if seen == physical
    ) {}
}

fn solid_of(width: u16, height: u16, rgb: [u8; 3]) -> Picture {
    Picture {
        width,
        height,
        rgba: [rgb[0], rgb[1], rgb[2], 0xff].repeat(usize::from(width) * usize::from(height)),
    }
}

/// Reads until the next `QualityState`, acknowledging any in-flight settle delta frames that
/// arrived before the host applied the new request (asserting none of them are unexpected
/// keyframes or resizes).
async fn next_quality_state(
    guest: &mut OpenGuest,
    expected_size: (u16, u16),
) -> rdx_guest::QualityState {
    loop {
        match guest.media().await {
            Media::QualityState(state) => return state,
            Media::Video(video) => {
                assert!(
                    !video.key,
                    "unexpected keyframe while waiting for QualityState"
                );
                assert_eq!((video.width, video.height), expected_size);
                guest.shown(video.frame).await;
            }
            other => panic!("unexpected media while waiting for QualityState: {other:?}"),
        }
    }
}

/// An initial viewport carried encrypted inside `GuestRequest` encodes frame 0 at `fitScale`
/// and caps frame pacing to `display_rate`. `QualityRequest #1` (sent on `Offer` before
/// `QualityState #1` with `scale_permille = 1000`) does not clobber frame 0's `fitScale`,
/// `QualityRequest #2` (`scale_permille = fitScale`) hands off seamlessly with 0 resizes and
/// 1 keyframe total, and a later `QualityRequest #3` (`scale_permille = 1000`) scales back up
/// to native.
#[tokio::test]
async fn initial_viewport_encodes_frame_zero_at_fit_scale_without_extra_keyframe() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    host.encoding
        .codecs
        .store(Codec::H264.bit(), Ordering::SeqCst);
    host.encoding.applies_keys.store(true, Ordering::SeqCst);
    let minted = host.mint(Control::Input);
    // 640x360 @ 1x against 1920x1080 -> scale=1/3 -> ceil(333.33)=334 -> stepped=350 -> 672x378.
    let viewport = GuestViewport::new(640, 360, 1000, 30).expect("valid viewport");
    let mut guest = admitted_request(
        &host,
        &link_of(&minted),
        GuestRequest {
            input: true,
            viewport: Some(viewport),
            codecs: 0,
        },
    )
    .await;
    host.waiting(&minted).await;
    host.next_of(&minted).await;
    assert_eq!(
        guest.media().await,
        Media::Offer(Codec::H264.bit() | OFFERS_KEYS | HOST_FEATURES)
    );

    // Choose H.264 before frame 0 is shown.
    guest.choose(Codec::H264).await;
    sync_messages(&mut host, &mut guest).await;

    // Frame 0: encoded directly at fitScale (672x378), 30 fps, keyframe #1.
    host.show(solid_of(1920, 1080, RED));
    let frame1 = guest.video().await;
    assert!(frame1.key, "frame 0 starts the video stream as a keyframe");
    assert_eq!((frame1.width, frame1.height), (672, 378));
    let rate1 = host.encoding.rates.lock().unwrap().last().copied().unwrap();
    assert_eq!(rate1.frames_per_second, 30);
    guest.shown(frame1.frame).await;

    // QualityRequest #1: browser's initial Automatic ask on Offer (scale=1000, max_fps=0).
    // Must NOT clobber initial_viewport because QualityState #1 has not been sent yet.
    guest
        .send(&Media::QualityRequest(QualityRequest {
            serial: 1,
            settings: Settings::guest_default(),
        }))
        .await;
    sync_messages(&mut host, &mut guest).await;
    host.show(solid_of(1920, 1080, BLUE));
    let state1 = next_quality_state(&mut guest, (672, 378)).await;
    assert_eq!(
        (
            state1.serial,
            state1.native_width,
            state1.native_height,
            state1.width,
            state1.height,
            state1.fps
        ),
        (1, 1920, 1080, 672, 378, 30)
    );
    let frame2 = guest.video().await;
    assert!(
        !frame2.key,
        "QualityRequest #1 must not cause a resize or extra keyframe"
    );
    assert_eq!((frame2.width, frame2.height), (672, 378));
    guest.shown(frame2.frame).await;

    // QualityRequest #2: browser learned native=1920x1080 and asks for fitScale=350, 30 fps.
    // Clears initial_viewport and continues seamlessly: 0 resizes, 1 keyframe total.
    guest
        .send(&Media::QualityRequest(QualityRequest {
            serial: 2,
            settings: Settings {
                scale_permille: 350,
                max_fps: 30,
                ..Settings::guest_default()
            },
        }))
        .await;
    sync_messages(&mut host, &mut guest).await;
    host.show(solid_of(1920, 1080, RED));
    let state2 = next_quality_state(&mut guest, (672, 378)).await;
    assert_eq!(
        (state2.serial, state2.width, state2.height, state2.fps),
        (2, 672, 378, 30)
    );
    let frame3 = guest.video().await;
    assert!(
        !frame3.key,
        "QualityRequest #2 at fitScale must produce 0 resizes and 0 extra keyframes"
    );
    assert_eq!((frame3.width, frame3.height), (672, 378));
    guest.shown(frame3.frame).await;

    // QualityRequest #3: browser resized to full screen and asks for native 1000, 60 fps.
    guest
        .send(&Media::QualityRequest(QualityRequest {
            serial: 3,
            settings: Settings {
                scale_permille: 1000,
                max_fps: 60,
                ..Settings::guest_default()
            },
        }))
        .await;
    sync_messages(&mut host, &mut guest).await;
    host.show(solid_of(1920, 1080, BLUE));
    let state3 = next_quality_state(&mut guest, (672, 378)).await;
    assert_eq!(
        (state3.serial, state3.width, state3.height, state3.fps),
        (3, 1920, 1080, 60)
    );
    let frame4 = guest.video().await;
    assert!(frame4.key, "scaling up to native starts a new keyframe");
    assert_eq!((frame4.width, frame4.height), (1920, 1080));
}

/// A Manual `QualityRequest` overrides `initial_viewport` immediately (scale and frame rate),
/// even when it arrives before `QualityState #1` (e.g. reconnecting with saved Manual settings).
#[tokio::test]
async fn manual_quality_request_overrides_initial_viewport_immediately() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    host.encoding
        .codecs
        .store(Codec::H264.bit(), Ordering::SeqCst);
    host.encoding.applies_keys.store(true, Ordering::SeqCst);
    let minted = host.mint(Control::Input);
    let viewport = GuestViewport::new(640, 360, 1000, 30).expect("valid viewport");
    let mut guest = admitted_request(
        &host,
        &link_of(&minted),
        GuestRequest {
            input: true,
            viewport: Some(viewport),
            codecs: 0,
        },
    )
    .await;
    host.waiting(&minted).await;
    host.next_of(&minted).await;
    assert_eq!(
        guest.media().await,
        Media::Offer(Codec::H264.bit() | OFFERS_KEYS | HOST_FEATURES)
    );
    assert_eq!(guest.media().await, Media::OfferExt(OFFERS_EXT_DIAGNOSTICS));

    guest.choose(Codec::H264).await;
    guest
        .send(&Media::QualityRequest(QualityRequest {
            serial: 1,
            settings: Settings::preset(rdx_input::quality::Preset::Native),
        }))
        .await;
    sync_messages(&mut host, &mut guest).await;

    host.show(solid_of(1920, 1080, RED));
    let Media::QualityState(state) = guest.media().await else {
        panic!("QualityState #1 precedes frame 1");
    };
    assert_eq!(
        (state.serial, state.width, state.height, state.fps),
        (1, 1920, 1080, 240)
    );
    let frame = guest.video().await;
    assert!(frame.key);
    assert_eq!((frame.width, frame.height), (1920, 1080));
    let rate = host.encoding.rates.lock().unwrap().last().copied().unwrap();
    assert_eq!(rate.frames_per_second, 240);
}

/// Regression test: in Automatic quality with a fitted viewport (`scale_permille < 1000`) and a
/// constrained bitrate below the lowest tier bound, feeding the tier-shrunk output frame size back
/// into `Pace::set_viewport_picture` shrinks `viewport_start_rate` and `bits_per_frame`, which
/// inflates `Tier::step_with_budget` above the 5/4 rise threshold on the next frame and oscillates
/// resolution, fps, and `QualityState` on every single frame.
#[tokio::test]
async fn fitted_viewport_at_low_bitrate_does_not_oscillate_resolution_or_fps_across_frames() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    host.encoding
        .codecs
        .store(Codec::H264.bit(), Ordering::SeqCst);
    host.encoding.applies_keys.store(true, Ordering::SeqCst);
    let minted = host.mint(Control::Input);
    let mut guest = admitted_request(
        &host,
        &link_of(&minted),
        GuestRequest {
            input: true,
            viewport: None,
            codecs: 0,
        },
    )
    .await;
    host.waiting(&minted).await;
    host.next_of(&minted).await;
    assert_eq!(
        guest.media().await,
        Media::Offer(Codec::H264.bit() | OFFERS_KEYS | HOST_FEATURES)
    );
    assert_eq!(guest.media().await, Media::OfferExt(OFFERS_EXT_DIAGNOSTICS));
    guest.choose(Codec::H264).await;
    guest
        .send(&Media::QualityRequest(QualityRequest {
            serial: 1,
            settings: Settings {
                manual: false,
                scale_permille: 800,
                max_fps: 60,
                max_bitrate_kbps: 1831,
                ..Settings::guest_default()
            },
        }))
        .await;
    sync_messages(&mut host, &mut guest).await;

    let mut sizes = Vec::new();
    let mut fps_limits = Vec::new();
    let mut quality_states = 0usize;
    for i in 0..6u8 {
        host.show(solid_of(1920, 1080, if i % 2 == 0 { RED } else { BLUE }));
        let video = loop {
            match guest.media().await {
                Media::QualityState(state) => {
                    quality_states += 1;
                    fps_limits.push(state.fps);
                }
                Media::Video(video) => break video,
                other => panic!("unexpected media during low-bitrate stream: {other:?}"),
            }
        };
        sizes.push((video.width, video.height));
        guest.shown(video.frame).await;
    }

    assert_eq!(
        sizes,
        vec![sizes[0]; sizes.len()],
        "resolution must stay stable at constant bitrate, got {sizes:?} (fps limits: {fps_limits:?})"
    );
    assert_eq!(
        quality_states, 1,
        "QualityState must not re-emit on constant bitrate, got {quality_states} ({fps_limits:?})"
    );
}

/// Carrying codec capabilities in Noise message 3 (`HOST_CAP_CODECS`) pre-negotiates video so
/// the host streams frame 1 directly as a video keyframe right after `Media::Offer` with ZERO
/// throwaway startup JPEG and ZERO `Media::Choose` round-trip.
#[tokio::test]
async fn guest_codec_capabilities_in_message_3_skip_startup_jpeg_and_extra_rtt() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    host.encoding
        .codecs
        .store(Codec::H264.bit() | Codec::Hevc.bit(), Ordering::SeqCst);
    host.encoding.applies_keys.store(true, Ordering::SeqCst);
    let minted = host.mint(Control::Input);
    let viewport = GuestViewport::new(1280, 720, 1000, 60).expect("valid viewport");
    let mut guest = admitted_request(
        &host,
        &link_of(&minted),
        GuestRequest {
            input: true,
            viewport: Some(viewport),
            codecs: Codec::H264.bit() | Codec::Hevc.bit(),
        },
    )
    .await;
    host.waiting(&minted).await;
    host.next_of(&minted).await;

    // Show a frame immediately — before sending ANY Media::Choose.
    host.show(solid_of(1920, 1080, RED));
    assert_eq!(
        guest.media().await,
        Media::Offer(Codec::H264.bit() | Codec::Hevc.bit() | OFFERS_KEYS | HOST_FEATURES)
    );
    assert_eq!(guest.media().await, Media::OfferExt(OFFERS_EXT_DIAGNOSTICS));
    // Next media message MUST be frame 1 video keyframe (HEVC) — never a startup JPEG.
    let first = guest.media().await;
    match first {
        Media::Video(video) => {
            assert_eq!(video.frame, 1);
            assert!(video.key);
            assert_eq!(video.codec, VideoCodec::Hevc);
        }
        other => panic!("expected immediate pre-negotiated HEVC keyframe, got {other:?}"),
    }
}

/// Automatic's ceiling for the 2x2 picture these tests show at 15 or fewer frames a second: a
/// picture too small to need more has the least ceiling, the rate from which Automatic sends the
/// full size (the pace's top tier, 8 Mbit/s raised by a quarter), above the 1.5 Mbit/s that
/// frame rate costs.
const TINY_PICTURE_CEILING: u32 = 10_000_000;

/// A busy session, as a guest sees it: each round the screen changes, the encoder spends what its
/// rate carries, and the guest shows the round's last frame 300 ms later on the test's clock.
/// Gives the rate the encoder was asked for after each round.
async fn busy_rounds(
    host: &mut Host,
    guest: &mut OpenGuest,
    manual: &Manual,
    rounds: u32,
) -> Vec<u32> {
    let mut rates = Vec::new();
    for shade in 0..rounds {
        host.show(solid([shade as u8, 0x33, 0]));
        let mut last_frame = None;
        loop {
            let wait = if last_frame.is_none() {
                WAIT
            } else {
                Duration::from_millis(300)
            };
            match tokio::time::timeout(wait, guest.media()).await {
                Ok(Media::QualityState(_)) => {}
                Ok(Media::Video(video)) => last_frame = Some(video.frame),
                Ok(other) => panic!("a video or its quality state, got {other:?}"),
                Err(_) => break,
            }
        }
        let last_frame = last_frame.expect("the changed picture reaches the guest");
        let rate = host.encoding.rates.lock().unwrap().last().copied().unwrap();
        rates.push(rate.bits_per_second);
        manual.advance(Duration::from_millis(300));
        guest.shown(last_frame).await;
    }
    rates
}

/// Automatic holds a session at the ceiling for its picture, and a switch to Manual with no cap
/// of its own takes the ceiling off: the rate climbs past it, as Manual always did.
#[tokio::test]
async fn automatic_holds_its_ceiling_and_manual_without_a_cap_goes_past_it() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    host.encoding
        .codecs
        .store(Codec::H264.bit(), Ordering::SeqCst);
    let (_minted, mut guest) = viewing_guest(&mut host).await;
    assert_eq!(
        guest.media().await,
        Media::Offer(Codec::H264.bit() | HOST_FEATURES)
    );
    assert_eq!(guest.media().await, Media::OfferExt(OFFERS_EXT_DIAGNOSTICS));
    guest.choose(Codec::H264).await;

    for (serial, is_manual) in [(60, false), (61, true)] {
        guest
            .send(&Media::QualityRequest(QualityRequest {
                serial,
                settings: Settings {
                    manual: is_manual,
                    max_fps: 10,
                    ..Settings::default()
                },
            }))
            .await;
        let rates = busy_rounds(&mut host, &mut guest, &manual, 40).await;
        if is_manual {
            let most = rates.iter().max().copied().unwrap();
            assert!(
                most > 2 * TINY_PICTURE_CEILING,
                "Manual without a cap climbs past Automatic's ceiling, to {most}"
            );
        } else {
            assert!(rates.iter().all(|rate| *rate <= TINY_PICTURE_CEILING));
            assert!(
                rates[rates.len() - 10..]
                    .iter()
                    .all(|rate| *rate == TINY_PICTURE_CEILING),
                "Automatic holds at its ceiling: {rates:?}"
            );
        }
    }
}

#[tokio::test]
async fn automatic_bandwidth_respects_caps_and_remeasures_after_they_are_lifted() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    host.encoding
        .codecs
        .store(Codec::H264.bit(), Ordering::SeqCst);
    let (_minted, mut guest) = viewing_guest(&mut host).await;
    assert_eq!(
        guest.media().await,
        Media::Offer(Codec::H264.bit() | HOST_FEATURES)
    );
    assert_eq!(guest.media().await, Media::OfferExt(OFFERS_EXT_DIAGNOSTICS));
    guest.choose(Codec::H264).await;

    for (serial, cap, count, first_rate) in [
        (47, u32::MAX, 200, 8_000_000),
        (48, 4000, 8, 4_000_000),
        (49, 0, 8, 8_000_000),
        (50, 4000, 8, 4_000_000),
        (51, 80_000, 8, 8_000_000),
    ] {
        guest
            .send(&Media::QualityRequest(QualityRequest {
                serial,
                settings: Settings {
                    manual: serial != 47,
                    max_fps: 10,
                    max_bitrate_kbps: cap,
                    ..Settings::default()
                },
            }))
            .await;
        let mut acknowledged = false;
        let mut applied_frames = 0;
        let mut at_ceiling = 0;
        let mut last_rate = 0;
        for shade in 0..count + 12 {
            host.show(solid([shade, serial as u8, 0]));
            let mut last_frame = None;
            loop {
                let wait = if last_frame.is_none() {
                    WAIT
                } else {
                    Duration::from_millis(300)
                };
                match tokio::time::timeout(wait, guest.media()).await {
                    Ok(Media::QualityState(state)) => {
                        acknowledged |= state.serial == serial;
                    }
                    Ok(Media::Video(video)) => last_frame = Some(video.frame),
                    Ok(other) => panic!("a video or its quality state, got {other:?}"),
                    Err(_) => break,
                }
            }
            let last_frame = last_frame.unwrap_or_else(|| {
                panic!("serial {serial}, round {shade}: the changed picture reaches the guest")
            });
            let rate = host.encoding.rates.lock().unwrap().last().copied().unwrap();
            let most = if serial == 47 {
                TINY_PICTURE_CEILING
            } else {
                120_000_000
            };
            assert!(rate.bits_per_second <= most, "serial {serial}: {rate:?}");
            if acknowledged {
                if applied_frames == 0 {
                    assert_eq!(
                        rate.bits_per_second, first_rate,
                        "first frame for serial {serial}"
                    );
                }
                if cap == 4000 {
                    assert!(rate.bits_per_second <= 4_000_000);
                }
                if matches!(serial, 49 | 51) && applied_frames < 2 {
                    assert_eq!(
                        rate.bits_per_second, 8_000_000,
                        "a lifted Manual cap starts at START_RATE and needs fresh delivery measurements to climb further"
                    );
                }
                applied_frames += 1;
                last_rate = rate.bits_per_second;
                if last_rate == most {
                    at_ceiling += 1;
                }
            }
            manual.advance(Duration::from_millis(300));
            guest.shown(last_frame).await;
            if at_ceiling >= 10 || applied_frames >= count {
                break;
            }
        }
        assert!(acknowledged, "the guest's quality request was applied");
        match serial {
            47 => assert_eq!(
                at_ceiling, 10,
                "a busy fast path reaches and holds Automatic's ceiling for its picture"
            ),
            49 | 51 => assert!(
                (8_000_001..24_000_000).contains(&last_rate),
                "the lifted Manual cap resumes a measured ramp above START_RATE, got {last_rate}"
            ),
            _ => assert_eq!(last_rate, 4_000_000),
        }
    }
}

#[tokio::test]
async fn an_unconfigured_guest_adapts_video_and_sound_without_unsolicited_quality_state() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    host.encoding.has_sound.store(true, Ordering::SeqCst);
    host.mints_sound.store(true, Ordering::SeqCst);
    host.encoding
        .codecs
        .store(Codec::H264.bit(), Ordering::SeqCst);
    let (_minted, mut guest) = viewing_guest(&mut host).await;
    assert_eq!(
        guest.media().await,
        Media::Offer(Codec::H264.bit() | HOST_FEATURES | 0x80)
    );
    assert_eq!(guest.media().await, Media::OfferExt(OFFERS_EXT_DIAGNOSTICS));
    guest.choose(Codec::H264).await;
    guest.send(&Media::Listen).await;

    let mut smallest = (1600, 900);
    for number in 0..24 {
        // Each round's one frame takes what the rate carries in FRAME_SPAN_MS, as a busy
        // screen's encoder spends it: more than half of what the rate carries in a slow round, so
        // the session's own sending can be the slow round trips' cause; less than a round, so the
        // frame's own time on the path leaves a queue that keeps sound paused; and more than the
        // byte window's least span (250 ms), so the frame fills the window alone.
        const FRAME_SPAN_MS: u64 = 300;
        let rate = host
            .encoding
            .rates
            .lock()
            .unwrap()
            .last()
            .map_or(8_000_000, |rate| rate.bits_per_second);
        host.encoding
            .frame_bytes
            .store(u64::from(rate) * FRAME_SPAN_MS / 1000 / 8, Ordering::SeqCst);
        host.show(Picture {
            width: 1600,
            height: 900,
            rgba: [number, 0x44, 0x55, 0xff].repeat(1600 * 900),
        });
        let frame = match guest.media().await {
            Media::Video(video) => video,
            Media::Jpeg(jpeg) if number == 0 => {
                guest
                    .shown(jpeg.frame.expect("a numbered first picture"))
                    .await;
                guest.video().await
            }
            other => panic!("a video frame without an unsolicited quality state, got {other:?}"),
        };
        if number == 0 {
            assert_eq!((frame.width, frame.height), (1600, 900));
            assert_eq!(
                host.encoding
                    .rates
                    .lock()
                    .unwrap()
                    .last()
                    .unwrap()
                    .bits_per_second,
                8_000_000
            );
        }
        assert_eq!(painted(&frame), [number, 0x44, 0x55], "one frame a round");
        smallest = smallest.min((frame.width, frame.height));
        manual.advance(Duration::from_millis(if number < 3 { 50 } else { 400 }));
        guest.shown(frame.frame).await;
    }
    let rate = host.encoding.rates.lock().unwrap().last().copied().unwrap();
    assert!(
        rate.bits_per_second < 1_000_000,
        "congested target {rate:?}"
    );
    assert_eq!(rate.frames_per_second, 15);
    assert_eq!(smallest, (800, 450));
    assert_eq!(
        host.encoding
            .sound
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .quality(),
        rdx_guest_link::SoundQuality::Paused
    );
}

#[tokio::test]
async fn manual_priority_changes_the_jpeg_encoding() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let (_minted, mut guest) = keyed_guest(&mut host).await;
    assert_eq!(
        guest.media().await,
        Media::Offer(OFFERS_KEYS | HOST_FEATURES)
    );
    assert_eq!(guest.media().await, Media::OfferExt(OFFERS_EXT_DIAGNOSTICS));
    let mut rgba = Vec::with_capacity(256 * 256 * 4);
    for y in 0..256u16 {
        for x in 0..256u16 {
            rgba.extend_from_slice(&[
                (x ^ y) as u8,
                x.wrapping_mul(7) as u8,
                y.wrapping_mul(11) as u8,
                0xff,
            ]);
        }
    }
    let picture = Picture {
        width: 256,
        height: 256,
        rgba,
    };
    let mut encoded = Vec::new();
    for (serial, priority) in [(45, 0), (46, 4)] {
        guest
            .send(&Media::QualityRequest(QualityRequest {
                serial,
                settings: Settings {
                    priority,
                    ..Settings::default()
                },
            }))
            .await;
        sync_messages(&mut host, &mut guest).await;
        if serial == 45 {
            host.show(picture.clone());
        } else {
            // Re-encode the unchanged picture under the new manual priority via REFRESH.
            manual.advance(Duration::from_secs(5));
        }
        let state = match guest.media().await {
            Media::QualityState(state) => state,
            other => panic!("applied state precedes its frame for serial {serial}, got {other:?}"),
        };
        assert_eq!(state.serial, serial);
        let frame = guest.frame().await;
        guest.shown(frame.frame.expect("a numbered frame")).await;
        encoded.push(frame.bytes);
    }
    assert_ne!(encoded[0], encoded[1]);
    assert!(encoded[1].len() > encoded[0].len());
}

#[tokio::test]
async fn a_wide_screen_is_sent_fitted_and_pointed_at_in_the_fitted_pixels() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let minted = host.mint(Control::Input);
    let mut guest = admitted(&host, &link_of(&minted), true).await;
    host.waiting(&minted).await;
    host.next_of(&minted).await;
    host.show(red_of(3840, 200));
    let shown = guest.picture().await;
    assert_eq!(shown.size, (1920, 100));
    assert!(shown.is_red());
    let corner = Pointer {
        x: 1919,
        y: 99,
        down: false,
    };
    guest.point(corner).await;
    let seen = host.seen_through_point().await;
    assert_eq!(
        seen,
        vec![Seen::Begin, Seen::Picture, Seen::Point(corner, (1920, 100))]
    );
    guest.leave().await;
}

/// The colour [`Painter`] wrote into a video frame: the first pixel's red, green and blue.
fn painted(video: &Video) -> [u8; 3] {
    video.bytes[5..8].try_into().expect("a painted frame")
}

const RED: [u8; 3] = [0xff, 0, 0];
const BLUE: [u8; 3] = [0, 0, 0xff];

/// A guest that was granted input, admitted by a host whose desktop can encode video, and
/// sent its offer and a first JPEG frame of red, which it has said it has shown.
async fn offered_guest(host: &mut Host) -> (Minted, OpenGuest) {
    offered_guest_of(host, Codec::H264.bit()).await
}

/// [`offered_guest`] of a host whose desktop's video source encodes the codecs of `codecs`.
async fn offered_guest_of(host: &mut Host, codecs: u8) -> (Minted, OpenGuest) {
    host.encoding.codecs.store(codecs, Ordering::SeqCst);
    let minted = host.mint(Control::Input);
    let mut guest = admitted(host, &link_of(&minted), true).await;
    host.waiting(&minted).await;
    host.next_of(&minted).await;
    assert_eq!(
        guest.media().await,
        Media::Offer(codecs | HOST_FEATURES),
        "its codecs are offered"
    );
    host.show(red());
    assert!(
        guest.picture().await.is_red(),
        "JPEG until the guest chooses"
    );
    (minted, guest)
}

/// Sends `codec` as the guest's choice, and waits until the host has read it: the host reads a
/// guest's messages in order, so a pointer that reaches the desktop after it says it was.
async fn choose(host: &mut Host, guest: &mut OpenGuest, codec: Codec) {
    guest.choose(codec).await;
    let pointer = Pointer {
        x: 0,
        y: 0,
        down: false,
    };
    guest.point(pointer).await;
    while !matches!(host.next_seen().await, Seen::Point(..)) {}
}

/// A host offers once, right after the desktop begins and before any frame, the codecs its
/// desktop's video source encodes that the host knows, and sound when the guest's link was
/// minted with it and the desktop has a sound feed, and sends JPEG until the guest chooses; a
/// host with neither to offer offers nothing.
#[tokio::test]
async fn a_host_offers_what_its_desktop_encodes_and_sound_before_any_frame() {
    const H264: u8 = 0x01;
    const HEVC: u8 = 0x02;
    const AV1: u8 = 0x04;
    const NOT_KNOWN: u8 = 0x08;
    const SOUND: u8 = 0x80;
    // (the source's codecs, whether there is a sound feed, whether the link carries sound, the
    // offer or none)
    let cases = [
        (0, false, false, Some(HOST_FEATURES)),
        (H264, false, false, Some(H264 | HOST_FEATURES)),
        (H264 | HEVC, false, false, Some(H264 | HEVC | HOST_FEATURES)),
        (HEVC | NOT_KNOWN, false, false, Some(HEVC | HOST_FEATURES)),
        (
            AV1 | HEVC | H264,
            false,
            false,
            Some(AV1 | HEVC | H264 | HOST_FEATURES),
        ),
        (NOT_KNOWN, false, false, Some(HOST_FEATURES)),
        (0, true, true, Some(SOUND | HOST_FEATURES)),
        (
            H264 | HEVC,
            true,
            true,
            Some(H264 | HEVC | SOUND | HOST_FEATURES),
        ),
        (0, false, true, Some(HOST_FEATURES)),
        (0, true, false, Some(HOST_FEATURES)),
        (H264, true, false, Some(H264 | HOST_FEATURES)),
    ];
    for (codecs, has_sound, link_sound, offer) in cases {
        let name = format!("codecs {codecs:#x}, sound {has_sound}, link sound {link_sound}");
        let mut host = Host::start(rdx_guest_link::system_clock()).await;
        host.encoding.codecs.store(codecs, Ordering::SeqCst);
        host.encoding.has_sound.store(has_sound, Ordering::SeqCst);
        host.mints_sound.store(link_sound, Ordering::SeqCst);
        let (minted, mut guest) = viewing_guest(&mut host).await;
        // A link minted without sound never has its desktop asked for a feed: nothing captures
        // sound for its guest.
        let was_asked = host.encoding.sound.lock().unwrap().is_some();
        assert_eq!(was_asked, has_sound && link_sound, "{name}");
        host.show(red());
        let mut first = guest.media().await;
        if let Some(offer) = offer {
            assert_eq!(first, Media::Offer(offer), "{name}");
            assert_eq!(
                guest.media().await,
                Media::OfferExt(OFFERS_EXT_DIAGNOSTICS),
                "{name}"
            );
            first = guest.media().await;
        }
        let Media::Jpeg(jpeg) = first else {
            panic!("{name}: a JPEG frame, not {first:?}");
        };
        assert_eq!(jpeg.frame, Some(1), "{name}");
        guest.leave().await;
        assert_eq!(
            host.next_of(&minted).await,
            LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
        );
    }
}

/// A step of a session in video, and what the guest is sent for it.
enum Step {
    Show(Picture),
    /// The guest chooses H.264 again, as a page that could not decode asks for a key frame.
    ChooseAgain,
}

/// Takes the video frame that starts a picture's settling and the two frames of the same picture
/// that sharpen it, as many as the window has room for while the guest says none is shown; then
/// moves the host's clock past the settling and says all three are shown. Every frame before the
/// first was said to be shown, and the screen stays still, so nothing is due after.
async fn settled(manual: &Manual, guest: &mut OpenGuest) -> Video {
    let first = guest.video().await;
    for number in first.frame + 1..=first.frame + 2 {
        let settling = guest.video().await;
        assert_eq!(
            (settling.frame, settling.key, painted(&settling)),
            (number, false, painted(&first)),
            "a frame that settles frame {}",
            first.frame
        );
    }
    guest.shown(first.frame + 2).await;
    // Let the host consume `Shown` (emptying `pace.unshown`) before advancing past SETTLE so
    // `manual.advance(2s)` expires settling cleanly without stalling unshown frames.
    tokio::time::sleep(Duration::from_millis(30)).await;
    manual.advance(Duration::from_secs(2));
    first
}

/// Once its guest chooses H.264, a host sends video frames numbered on from its JPEG frames, the
/// first a key frame and the next frames that need it; it starts from a key frame again on
/// another choice of H.264, which is how a page that could not decode asks for one, and when the
/// picture's size changes; and a choice of JPEG sends JPEG again. The screen is still when the
/// guest chooses, as a Mac's is between changes, so the key frame is of the last picture the
/// desktop gave. Every frame that changes the picture or is a key frame is followed by frames
/// that settle it. The guest says it has shown frames of both kinds in the one sequence.
#[tokio::test]
async fn a_guest_that_chooses_h264_is_sent_video_from_a_key_frame_until_it_chooses_jpeg() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let (minted, mut guest) = offered_guest(&mut host).await;
    choose(&mut host, &mut guest, Codec::H264).await;
    let first = settled(&manual, &mut guest).await;
    assert_eq!(
        (first.frame, painted(&first), first.key),
        (2, RED, true),
        "a key frame of the still screen"
    );
    // (the step, the colour of the frame it is sent, whether that is a key frame)
    let steps = [
        (Step::Show(blue()), BLUE, false),
        (Step::ChooseAgain, BLUE, true),
        (Step::Show(red_of(8, 2)), RED, true),
        (Step::Show(blue()), BLUE, true),
    ];
    for (number, (step, colour, key)) in (5..).step_by(3).zip(steps) {
        match step {
            Step::Show(picture) => host.show(picture),
            Step::ChooseAgain => choose(&mut host, &mut guest, Codec::H264).await,
        }
        let video = settled(&manual, &mut guest).await;
        assert_eq!(
            (video.frame, painted(&video), video.key),
            (number, colour, key),
            "frame {number}"
        );
    }
    // The screen changed since the last JPEG frame, so a choice of JPEG sends it as it is now.
    choose(&mut host, &mut guest, Codec::Jpeg).await;
    let jpeg = guest.frame().await;
    assert_eq!((jpeg.frame, Shown::of(&jpeg).is_blue()), (Some(17), true));
    guest.shown(17).await;
    guest.leave().await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
}

/// A session that sent its guest frames, which the guest said it showed, hands its desktop once
/// it ends a summary of what it sent: as many frames, JPEG frames, key frames and payload bytes as
/// the guest received, and one line that says so.
#[tokio::test]
async fn a_session_tells_its_desktop_what_it_sent_once_it_ends() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    host.encoding
        .codecs
        .store(Codec::H264.bit(), Ordering::SeqCst);
    let minted = host.mint(Control::Input);
    let mut guest = admitted(&host, &link_of(&minted), true).await;
    host.waiting(&minted).await;
    host.next_of(&minted).await;
    assert!(matches!(guest.media().await, Media::Offer(_)));
    host.show(red());
    let jpeg = guest.frame().await;
    guest.shown(jpeg.frame.expect("a numbered frame")).await;
    // (payload bytes, whether a key frame) of every frame the guest received
    let mut received = vec![(jpeg.bytes.len(), false)];
    choose(&mut host, &mut guest, Codec::H264).await;
    for picture in [None, Some(blue())] {
        if let Some(picture) = picture {
            host.show(picture);
        }
        // A picture is sent once and settled by two more frames of it, as `settled` says.
        let mut last = 0;
        for _ in 0..3 {
            let video = guest.video().await;
            received.push((video.bytes.len(), video.key));
            last = video.frame;
        }
        guest.shown(last).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        manual.advance(Duration::from_secs(2));
    }
    guest.leave().await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
    let summary = host.next_summary().await;
    let frames = received.len() as u64;
    let keys = received.iter().filter(|(_, key)| *key).count() as u64;
    let bytes = received.iter().map(|(bytes, _)| *bytes as u64).sum::<u64>();
    assert_eq!(
        (summary.frames, summary.jpeg, summary.keys, summary.bytes),
        (frames, 1, keys, bytes)
    );
    let line = summary.to_string();
    assert!(line.starts_with("guest_session "), "{line}");
    assert!(line.contains(&format!(" frames={frames} ")), "{line}");
}

/// A session counts the age only of the video frames whose picture was new to the guest: a
/// picture is sent once and then again to settle it, and only the first of those has a capture to
/// be old since, so two pictures shown are two frames aged however many frames settle them.
#[tokio::test]
async fn a_session_ages_only_the_video_frames_of_pictures_new_to_its_guest() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let (minted, mut guest) = offered_guest(&mut host).await;
    choose(&mut host, &mut guest, Codec::H264).await;
    settled(&manual, &mut guest).await;
    host.show(blue());
    settled(&manual, &mut guest).await;
    guest.leave().await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
    let summary = host.next_summary().await;
    assert_eq!(summary.aged, 2, "{summary}");
    assert!(summary.frames > summary.aged, "{summary}");
}

/// The rate the session last asked its video source for.
fn last_rate(host: &Host) -> VideoRate {
    *host
        .encoding
        .rates
        .lock()
        .unwrap()
        .last()
        .expect("a rate asked for")
}

/// A picture its encoder makes too large for the wire is not sent and does not end video: the
/// session lowers the rate by the overshoot and asks again, and the guest's next frame is a video
/// key frame of that picture, numbered on from the last frame sent, within the wire's limit.
#[tokio::test]
async fn a_frame_too_large_for_the_wire_is_made_again_smaller_and_video_goes_on() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let (minted, mut guest) = offered_guest(&mut host).await;
    choose(&mut host, &mut guest, Codec::H264).await;
    let first = settled(&manual, &mut guest).await;
    let before = last_rate(&host);
    *host.encoding.oversize.lock().unwrap() = Some(Oversize::Of(BLUE));
    host.show(blue());
    let video = guest.video().await;
    assert_eq!(
        (video.frame, video.key, painted(&video)),
        (first.frame + 3, true, BLUE)
    );
    assert!(video.bytes.len() <= MAX_VIDEO);
    assert!(last_rate(&host).bits_per_second < before.bits_per_second);
    guest.shown(video.frame).await;
    guest.leave().await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
    let summary = host.next_summary().await;
    // The one JPEG frame is the red one the guest was sent before it chose video.
    assert_eq!((summary.oversized, summary.jpeg), (1, 1));
}

/// A frame too large for the wire is not sent, so the guest's picture stops at the frame before
/// it: the frame made after it starts the stream again, and a source that answers it with a frame
/// that is not a key frame has failed. The guest is sent that picture as JPEG, never a frame that
/// refers to one it never had.
#[tokio::test]
async fn after_a_frame_too_large_for_the_wire_a_source_that_makes_no_key_frame_leaves_jpeg() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let (minted, mut guest) = offered_guest(&mut host).await;
    choose(&mut host, &mut guest, Codec::H264).await;
    let first = settled(&manual, &mut guest).await;
    *host.encoding.oversize.lock().unwrap() = Some(Oversize::Of(BLUE));
    host.encoding.deltas_only.store(true, Ordering::SeqCst);
    host.show(blue());
    let instead = match guest.media().await {
        Media::Jpeg(jpeg) => jpeg,
        Media::Video(video) => panic!(
            "frame {} sent as video (key {}) after the frame that was not sent",
            video.frame, video.key
        ),
        other => panic!("the picture as JPEG, got {other:?}"),
    };
    assert_eq!(
        (instead.frame, Shown::of(&instead).is_blue()),
        (Some(first.frame + 3), true)
    );
    guest.shown(first.frame + 3).await;
    guest.leave().await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
    let summary = host.next_summary().await;
    assert_eq!(summary.oversized, 1);
}

/// A source whose every frame is too large for the wire, whatever the rate, leaves video once
/// the rate can fall no further: the frame due goes as JPEG after a bounded number of asks, and
/// the session goes on in JPEG.
#[tokio::test]
async fn a_source_whose_every_frame_is_too_large_ends_in_jpeg_once_the_rate_is_least() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let (minted, mut guest) = offered_guest(&mut host).await;
    *host.encoding.oversize.lock().unwrap() = Some(Oversize::Every(2 * MAX_VIDEO));
    choose(&mut host, &mut guest, Codec::H264).await;
    let jpeg = guest.frame().await;
    assert!(Shown::of(&jpeg).is_red(), "the screen as it is, in JPEG");
    guest.shown(jpeg.frame.expect("a numbered frame")).await;
    host.show(blue());
    assert!(
        guest.picture().await.is_blue(),
        "the session goes on in JPEG"
    );
    guest.leave().await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
    let summary = host.next_summary().await;
    let rates = host.encoding.rates.lock().unwrap().clone();
    let first = rates.first().expect("a rate asked for").bits_per_second;
    let least = rates
        .iter()
        .map(|rate| rate.bits_per_second)
        .min()
        .expect("a rate asked for");
    assert!(least < first, "the rate fell: {rates:?}");
    // Each frame twice the limit lowers the rate to at most half of it, so the rate is at its
    // least within this many, and one more finds nothing left to lower.
    let halvings = (f64::from(first) / f64::from(least)).log2().ceil() as u64;
    assert!(
        (1..=halvings + 1).contains(&summary.oversized),
        "{} oversized frames from {first} to {least}",
        summary.oversized
    );
}

/// A guest may choose a codec only after its host's offer, and only one it offered (JPEG is in
/// every offer), and may say it listens only once, after an offer of sound: a host ends the
/// session as damaged over anything else.
#[tokio::test]
async fn a_choice_or_a_listen_its_host_did_not_offer_ends_the_session_as_damaged() {
    let (h264, sound) = (Codec::H264.bit(), true);
    // (name, the source's codecs, whether there is a sound feed, what the guest sends)
    let cases: [(&str, u8, bool, &[Media]); 5] = [
        (
            "H.264 with no offer",
            0,
            false,
            &[Media::Choose(Codec::H264)],
        ),
        (
            "HEVC when H.264 was offered",
            h264,
            false,
            &[Media::Choose(Codec::Hevc)],
        ),
        (
            "H.264 when sound was offered",
            0,
            sound,
            &[Media::Choose(Codec::H264)],
        ),
        (
            "a listen with no sound offered",
            h264,
            false,
            &[Media::Listen],
        ),
        ("a second listen", 0, sound, &[Media::Listen, Media::Listen]),
    ];
    for (name, codecs, has_sound, sent) in cases {
        let mut host = Host::start(rdx_guest_link::system_clock()).await;
        host.encoding.codecs.store(codecs, Ordering::SeqCst);
        host.encoding.has_sound.store(has_sound, Ordering::SeqCst);
        host.mints_sound.store(true, Ordering::SeqCst);
        let (minted, mut guest) = viewing_guest(&mut host).await;
        assert!(matches!(guest.media().await, Media::Offer(_)), "{name}");
        for media in sent {
            guest.send(media).await;
        }
        assert_eq!(
            host.next_of(&minted).await,
            LinkEventKind::SessionEnded(SessionEnd::Damaged),
            "{name}"
        );
        closed(guest.read).await;
    }
}

/// On a desktop that applies keys, a guest link offers keys to a guest it granted input, as the
/// owner decided on issue #763, and a key that guest sends reaches the desktop without ending the
/// session; a guest without input, whether the link was minted without it or the guest did not
/// ask, is offered none, and a key it sends anyway ends the session as damaged.
#[tokio::test]
async fn a_link_offers_keys_only_to_a_guest_granted_input_and_a_key_not_offered_ends_it() {
    let key = PhysicalKey::new(0x04).expect("a usage RDXI carries");
    // (the link's control, whether the guest asks for input)
    let cases = [
        (Control::Input, true),
        (Control::ViewOnly, true),
        (Control::Input, false),
    ];
    for (control, asks) in cases {
        let name = format!("{control:?}, asks {asks}");
        let mut host = Host::start(rdx_guest_link::system_clock()).await;
        host.encoding.applies_keys.store(true, Ordering::SeqCst);
        let minted = host.mint(control);
        let mut guest = admitted(&host, &link_of(&minted), asks).await;
        let granted = control == Control::Input && asks;
        assert_eq!(guest.answer, GuestAnswer::Accepted { input: granted });
        host.waiting(&minted).await;
        assert_eq!(
            host.next_of(&minted).await,
            LinkEventKind::Admitted {
                input: granted,
                sound: GuestSound::NotAsked
            }
        );
        assert_eq!(host.next_seen().await, Seen::Begin, "{name}");
        let offered = if granted { OFFERS_KEYS } else { 0 };
        assert_eq!(
            guest.media().await,
            Media::Offer(HOST_FEATURES | offered),
            "{name}"
        );
        guest
            .send(&Media::Key(Key {
                key,
                transition: KeyTransition::Down,
            }))
            .await;
        if granted {
            assert_eq!(
                host.next_seen().await,
                Seen::Key(key, KeyTransition::Down),
                "{name}"
            );
            guest.leave().await;
            assert_eq!(
                host.next_of(&minted).await,
                LinkEventKind::SessionEnded(SessionEnd::GuestLeft),
                "{name}"
            );
        } else {
            assert_eq!(
                host.next_of(&minted).await,
                LinkEventKind::SessionEnded(SessionEnd::Damaged),
                "{name}"
            );
            closed(guest.read).await;
        }
    }
}

/// An encoder that fails ends video for the rest of the session, not the session: the picture
/// it failed on and every one after are sent as JPEG in the same sequence, whatever the guest
/// chooses after.
#[tokio::test]
async fn an_encoder_that_fails_leaves_the_session_on_jpeg() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let (minted, mut guest) = offered_guest(&mut host).await;
    choose(&mut host, &mut guest, Codec::H264).await;
    assert!(settled(&manual, &mut guest).await.key);
    host.encoding.failing.store(true, Ordering::SeqCst);
    host.show(blue());
    let failed_on = guest.frame().await;
    assert_eq!(
        (failed_on.frame, Shown::of(&failed_on).is_blue()),
        (Some(5), true)
    );
    guest.shown(5).await;
    host.encoding.failing.store(false, Ordering::SeqCst);
    choose(&mut host, &mut guest, Codec::H264).await;
    host.show(red());
    let after = guest.frame().await;
    assert_eq!((after.frame, Shown::of(&after).is_red()), (Some(6), true));
    guest.leave().await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
}

/// In video, a picture is encoded again for half a second after it changed, though the desktop
/// gives nothing new, so the frames after a large change sharpen it; and then not until it
/// changes, the refresh is due, or the guest asks for a key frame.
#[tokio::test]
async fn an_unchanged_picture_is_encoded_again_only_while_it_settles() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let (_minted, mut guest) = offered_guest(&mut host).await;
    choose(&mut host, &mut guest, Codec::H264).await;
    settled(&manual, &mut guest).await;
    host.show(blue());
    let changed = settled(&manual, &mut guest).await;
    assert_eq!(
        (changed.frame, changed.key, painted(&changed)),
        (5, false, BLUE)
    );
    // Nothing outside the host says when it has asked for pictures; this pause decides only
    // whether a host that goes on settling is caught, and a shorter one makes the test pass,
    // never fail.
    tokio::time::sleep(Duration::from_millis(200)).await;
    host.show(red());
    let next = guest.video().await;
    assert_eq!(
        (next.frame, painted(&next)),
        (8, RED),
        "the settled picture was not sent again"
    );
}

/// A picture the encoder drops, as rate control does, is encoded again on a later tick, though
/// the desktop has nothing new by then: it handed the picture over once, and a desktop that wakes
/// its session does not wake it again for the same picture.
#[tokio::test]
async fn a_picture_the_encoder_drops_is_sent_on_a_later_tick() {
    for wakes in [false, true] {
        let manual = Manual::new();
        let mut host = Host::start(manual.clock()).await;
        host.encoding.wakes.store(wakes, Ordering::SeqCst);
        let (_minted, mut guest) = offered_guest(&mut host).await;
        choose(&mut host, &mut guest, Codec::H264).await;
        settled(&manual, &mut guest).await;
        host.encoding.drop_next.store(true, Ordering::SeqCst);
        host.show(blue());
        let video = guest.video().await;
        assert_eq!(
            (video.frame, video.key, painted(&video)),
            (5, false, BLUE),
            "wakes: {wakes}"
        );
        assert!(
            !host.encoding.drop_next.load(Ordering::SeqCst),
            "wakes: {wakes}: the encoder dropped the picture once"
        );
    }
}

#[tokio::test]
async fn pending_video_does_not_hold_input_or_outlive_its_session() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let (minted, mut guest) = offered_guest(&mut host).await;
    choose(&mut host, &mut guest, Codec::H264).await;
    settled(&manual, &mut guest).await;

    host.hold_video_output(true);
    host.show(blue());
    tokio::time::timeout(WAIT, async {
        while host.encoding.pending_output.lock().unwrap().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the encoder has one pending output");

    let down = Pointer {
        x: 1,
        y: 1,
        down: true,
    };
    guest.point(down).await;
    assert_eq!(host.next_seen().await, Seen::Point(down, (2, 2)));

    assert!(host.service.turn_off(minted.id));
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::LinkOff)
    );
    assert_eq!(host.seen_until_end().await, vec![up_at(down)]);

    host.hold_video_output(false);
    host.show(red());
    let next = host.mint(Control::Input);
    let mut next_guest = admitted(&host, &link_of(&next), true).await;
    host.waiting(&next).await;
    host.next_of(&next).await;
    assert!(next_guest.picture().await.is_red());
    choose(&mut host, &mut next_guest, Codec::H264).await;
    let video = next_guest.video().await;
    assert_eq!(painted(&video), RED, "the old blue output stayed retired");
}

#[tokio::test]
async fn video_keeps_4k_pixels_and_fits_larger_screens_with_even_sides() {
    for (source, jpeg, expected) in [
        ((2560, 1440), (1920, 1080), (2560, 1440)),
        ((3840, 2160), (1920, 1080), (3840, 2160)),
        ((5120, 271), (1920, 101), (4096, 216)),
    ] {
        let manual = Manual::new();
        let mut host = Host::start(manual.clock()).await;
        let (_minted, mut guest) = offered_guest(&mut host).await;
        host.show(red_of(source.0, source.1));
        assert_eq!(guest.picture().await.size, jpeg);
        choose(&mut host, &mut guest, Codec::H264).await;
        let video = guest.video().await;
        assert_eq!((video.width, video.height), expected);
        assert!(video.key);
        assert_eq!(painted(&video), RED);
        let corner = Pointer {
            x: expected.0 - 1,
            y: expected.1 - 1,
            down: false,
        };
        guest.point(corner).await;
        let seen = host.seen_through_point().await;
        assert_eq!(seen.last(), Some(&Seen::Point(corner, expected)));
    }
}

/// A screen of one colour whose first pixel [`painted`] reads back.
fn screen_of([red, green, blue]: [u8; 3], (width, height): (u16, u16)) -> Picture {
    Picture {
        width,
        height,
        rgba: [red, green, blue, 0xff].repeat(usize::from(width) * usize::from(height)),
    }
}

/// An encoder that takes far longer than a frame's time makes Automatic send a smaller picture:
/// the screen changes every frame, the encoder takes 40 ms whatever the size, and the guest, which
/// said nothing of its size or rate, is sent frames smaller than its first. Only the direction is
/// asserted: a slower machine than the test's lengthens every encode and cuts the same way.
#[tokio::test]
async fn automatic_sends_a_smaller_picture_once_the_encoder_cannot_keep_up() {
    const FULL: (u16, u16) = (1000, 600);
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    host.encoding.wakes.store(true, Ordering::SeqCst);
    host.encoding.encode_delay_ms.store(40, Ordering::SeqCst);
    let (minted, mut guest) = offered_guest(&mut host).await;
    host.show(screen_of([0, 0, 0], FULL));
    guest.picture().await;
    choose(&mut host, &mut guest, Codec::H264).await;
    let mut sizes = Vec::new();
    for shade in 1..=150u8 {
        host.show(screen_of([shade, 0, 0], FULL));
        loop {
            let video = guest.video().await;
            guest.shown(video.frame).await;
            sizes.push((video.width, video.height));
            if painted(&video) == [shade, 0, 0] {
                break;
            }
        }
        if sizes.last().is_some_and(|size| size.0 < FULL.0) {
            break;
        }
    }
    assert_eq!(sizes.first(), Some(&FULL), "the first frame is full size");
    let least = sizes.iter().map(|size| size.0).min().expect("frames");
    assert!(
        least < FULL.0,
        "a 40 ms encoder was still asked for full size after {} frames",
        sizes.len()
    );
    guest.leave().await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
    // The session's line carries what the encoder took, at least the delay it was given, and the
    // cut that followed.
    let summary = host.next_summary().await;
    assert!(summary.encode_ms[0] >= 40, "{:?}", summary.encode_ms);
    assert!(summary.size_cuts >= 1, "{summary}");
    assert!(summary.size_cap[0] < 1000, "{:?}", summary.size_cap);
}

/// A picture too thin to give H.264 two pixels on a side goes as JPEG, and a key frame the guest
/// asked for is answered by that JPEG frame: the screen is still, so it is not sent again on every
/// tick for a key frame that can never come.
#[tokio::test]
async fn a_key_frame_asked_for_of_a_picture_too_thin_for_video_is_answered_by_one_jpeg_frame() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let (_minted, mut guest) = offered_guest(&mut host).await;
    choose(&mut host, &mut guest, Codec::H264).await;
    settled(&manual, &mut guest).await;
    host.show(Picture {
        width: 1,
        height: 2,
        rgba: [0x00, 0x00, 0xff, 0xff].repeat(2),
    });
    // The thin picture is JPEG, and settles as long as a changed picture does.
    for number in 5..=7 {
        let thin = guest.frame().await;
        assert_eq!(
            (thin.frame, Shown::of(&thin).is_blue()),
            (Some(number), true)
        );
    }
    guest.shown(7).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    manual.advance(Duration::from_secs(2));
    choose(&mut host, &mut guest, Codec::H264).await;
    let answer = guest.frame().await;
    assert_eq!(
        (answer.frame, Shown::of(&answer).is_blue()),
        (Some(8), true),
        "the key frame asked for is answered"
    );
    guest.shown(8).await;
    // Nothing outside the host says when it has asked for pictures; this pause decides only
    // whether a host that answers again is caught, and a shorter one makes the test pass, never
    // fail.
    tokio::time::sleep(Duration::from_millis(200)).await;
    host.show(red_of(1, 2));
    let next = guest.frame().await;
    assert_eq!(
        (next.frame, Shown::of(&next).is_red()),
        (Some(9), true),
        "the thin picture was not answered with again"
    );
}

/// A guest that chooses HEVC is sent HEVC from a key frame, and one that then chooses H.264 is
/// sent H.264 from a key frame of the same still screen. Every frame names its codec, and the
/// page's reader, which refuses a new codec that does not start with a key frame, reads them all;
/// a switch the source cannot start with a key frame goes as JPEG.
#[tokio::test]
async fn a_guest_is_sent_the_codec_it_chose_from_a_key_frame_at_each_switch() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let both = Codec::H264.bit() | Codec::Hevc.bit();
    let (minted, mut guest) = offered_guest_of(&mut host, both).await;
    choose(&mut host, &mut guest, Codec::Hevc).await;
    let first = settled(&manual, &mut guest).await;
    assert_eq!(
        (first.frame, first.key, first.codec, painted(&first)),
        (2, true, VideoCodec::Hevc, RED)
    );
    choose(&mut host, &mut guest, Codec::H264).await;
    let switched = settled(&manual, &mut guest).await;
    assert_eq!(
        (
            switched.frame,
            switched.key,
            switched.codec,
            painted(&switched)
        ),
        (5, true, VideoCodec::H264, RED)
    );
    // A switch the source answers with a frame that is not a key frame is never sent as video:
    // the guest's reader would refuse it. The frame goes as JPEG.
    host.encoding.deltas_only.store(true, Ordering::SeqCst);
    choose(&mut host, &mut guest, Codec::Hevc).await;
    let instead = guest.frame().await;
    assert_eq!(
        (instead.frame, Shown::of(&instead).is_red()),
        (Some(8), true)
    );
    guest.shown(8).await;
    guest.leave().await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
}

/// In video the session asks the desktop for no JPEG picture until its source fails, so the
/// screen's fault reaches it through the JPEG picture it then asks for: an owner's session taken
/// while a guest is on video, the screen still, ends the guest's session as the owner's.
#[tokio::test]
async fn an_owner_session_ends_a_guest_on_video() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let (minted, mut guest) = offered_guest(&mut host).await;
    choose(&mut host, &mut guest, Codec::H264).await;
    settled(&manual, &mut guest).await;
    host.owner_took.store(true, Ordering::SeqCst);
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::OwnerSession)
    );
    closed(guest.read).await;
}

/// A source that answers a frame that must start the stream (the first in a codec, or of a new
/// size) with one that is not a key frame has failed: the guest is sent that picture as JPEG and
/// stays on JPEG, and is never sent a frame its reader would refuse.
#[tokio::test]
async fn a_source_that_makes_no_key_frame_where_one_must_start_the_stream_leaves_jpeg() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let (minted, mut guest) = offered_guest(&mut host).await;
    host.encoding.deltas_only.store(true, Ordering::SeqCst);
    guest
        .send(&Media::QualityRequest(QualityRequest {
            serial: 44,
            settings: Settings {
                scale_permille: 500,
                ..Settings::default()
            },
        }))
        .await;
    choose(&mut host, &mut guest, Codec::H264).await;
    let Media::QualityState(state) = guest.media().await else {
        panic!("the failed video's JPEG applies the pending quality")
    };
    assert_eq!((state.serial, state.width, state.height), (44, 1, 1));
    let instead = guest.frame().await;
    assert_eq!(
        (instead.frame, Shown::of(&instead).is_red()),
        (Some(2), true),
        "the key frame owed went as JPEG"
    );
    guest.shown(2).await;
    host.encoding.deltas_only.store(false, Ordering::SeqCst);
    host.show(blue());
    let after = guest.frame().await;
    assert_eq!((after.frame, Shown::of(&after).is_blue()), (Some(3), true));
    guest.leave().await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
}

/// A 2-by-2 picture of one colour.
fn solid([red, green, blue]: [u8; 3]) -> Picture {
    Picture {
        width: 2,
        height: 2,
        rgba: [red, green, blue, 0xff].repeat(4),
    }
}

/// A desktop that wakes its session is sent a frame of each picture it woke it for, and never
/// more than eighty frames a second however fast it wakes. The bound is read on the test's own
/// clock from before the guest chose video to after its last frame, a span a slower machine only
/// lengthens.
#[tokio::test]
async fn frames_follow_wakes_without_exceeding_the_requested_rate() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    host.encoding.wakes.store(true, Ordering::SeqCst);
    let (_minted, mut guest) = offered_guest(&mut host).await;
    let began = Instant::now();
    choose(&mut host, &mut guest, Codec::H264).await;
    let mut frames = 0u32;
    for shade in 1..=30 {
        host.show(solid([shade, 0, 0]));
        loop {
            let video = guest.video().await;
            guest.shown(video.frame).await;
            frames += 1;
            if painted(&video) == [shade, 0, 0] {
                break;
            }
        }
    }
    let most = began.elapsed().as_secs_f64() * 80.0 + 1.0;
    assert!(
        f64::from(frames) <= most,
        "{frames} frames where at most {most:.1} fit eighty a second"
    );
}

/// A desktop that wakes its session costs nothing while its screen is still: once a picture has
/// settled, the session neither has the source latch a frame nor sends one until the refresh is
/// due, and then sends that one frame.
#[tokio::test]
async fn a_still_screen_whose_desktop_wakes_costs_nothing_until_the_refresh() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    host.encoding.wakes.store(true, Ordering::SeqCst);
    let (_minted, mut guest) = offered_guest(&mut host).await;
    choose(&mut host, &mut guest, Codec::H264).await;
    settled(&manual, &mut guest).await;
    let latched = host.encoding.latches.load(Ordering::SeqCst);
    // Nothing outside the host says when it would have looked; this pause decides only whether a
    // host that polls a still screen is caught, and a shorter one makes the test pass, never fail.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        host.encoding.latches.load(Ordering::SeqCst),
        latched,
        "the still screen was looked at"
    );
    // Over reliable WebSocket with the last frame acknowledged, 5 s triggers no needless refresh.
    manual.advance(Duration::from_secs(5));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        host.encoding.latches.load(Ordering::SeqCst),
        latched,
        "reliable WS avoids needless 5 s static refresh once acknowledged"
    );
    manual.advance(Duration::from_secs(25));
    let refresh = guest.video().await;
    assert_eq!((refresh.frame, painted(&refresh)), (5, RED));
    guest.shown(5).await;
    host.show(blue());
    let next = guest.video().await;
    assert_eq!(
        (next.frame, painted(&next)),
        (6, BLUE),
        "the refresh was sent once"
    );
}

/// A desktop that woke its session and then drops its wake, as one whose capture restarted
/// might, is looked at on the tick again: a new picture still reaches the guest.
#[tokio::test]
async fn a_desktop_that_drops_its_wake_is_looked_at_on_the_tick_again() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    host.encoding.wakes.store(true, Ordering::SeqCst);
    let (_minted, mut guest) = offered_guest(&mut host).await;
    choose(&mut host, &mut guest, Codec::H264).await;
    settled(&manual, &mut guest).await;
    drop(host.encoding.wake.lock().unwrap().take());
    host.show(blue());
    let next = guest.video().await;
    assert_eq!((next.frame, painted(&next)), (5, BLUE));
}

/// One round trip of a guest on video: the screen changes to `shade`, the guest reads what the
/// host sends until it stops, at its window, and says it has shown the last frame once
/// `round_trip` has passed on the host's clock, which stands still otherwise.
async fn round_trip(
    host: &Host,
    guest: &mut OpenGuest,
    manual: &Manual,
    shade: u8,
    round_trip: Duration,
) {
    host.show(Picture {
        width: 160,
        height: 90,
        rgba: [shade, 0, 0, 0xff].repeat(160 * 90),
    });
    // Nothing outside the host says it has reached its window; a quiet that is too short only
    // leaves a frame for the next round, sent on the same clock.
    let (_, last) = frames_until_quiet(guest, Duration::from_millis(300)).await;
    manual.advance(round_trip);
    guest.shown(last).await;
}

/// A session asks its video source for 8 Mbit/s at 80 frames a second to begin with, lowers the
/// rate once its guest's shown come late, as a queue on the path grows, and raises it again once
/// they come back promptly.
#[tokio::test]
async fn a_growing_queue_lowers_the_rate_and_a_prompt_path_raises_it_again() {
    const BASE: Duration = Duration::from_millis(100);
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    host.encoding.has_sound.store(true, Ordering::SeqCst);
    host.mints_sound.store(true, Ordering::SeqCst);
    host.encoding
        .codecs
        .store(Codec::H264.bit(), Ordering::SeqCst);
    let minted = host.mint(Control::Input);
    let mut guest = admitted(&host, &link_of(&minted), true).await;
    host.waiting(&minted).await;
    host.next_of(&minted).await;
    assert_eq!(
        guest.media().await,
        Media::Offer(Codec::H264.bit() | HOST_FEATURES | 0x80)
    );
    guest.send(&Media::Listen).await;
    let sound = host
        .encoding
        .sound
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .clone();
    host.show(red());
    let first = guest.frame().await.frame.expect("a numbered frame");
    manual.advance(BASE);
    guest.shown(first).await;
    choose(&mut host, &mut guest, Codec::H264).await;
    let last_rate = |host: &Host| *host.encoding.rates.lock().unwrap().last().expect("a rate");
    let mut shade = 0;
    let mut next_shade = || {
        shade += 1;
        shade
    };
    // Spend enough bytes per round to exercise real delivery congestion (`Load::can_be_cause`)
    // rather than an app-limited calm trickle whose queue cuts are intentionally withheld.
    host.encoding.frame_bytes.store(60_000, Ordering::SeqCst);
    round_trip(&host, &mut guest, &manual, next_shade(), BASE).await;
    let start = VideoRate {
        bits_per_second: 8_000_000,
        frames_per_second: 80,
        max_qp: 36,
    };
    assert_eq!(host.encoding.rates.lock().unwrap()[0], start);
    for _ in 0..5 {
        if last_rate(&host).bits_per_second < start.bits_per_second {
            break;
        }
        round_trip(&host, &mut guest, &manual, next_shade(), BASE * 4).await;
    }
    let lowered = last_rate(&host);
    assert!(
        lowered.bits_per_second < start.bits_per_second,
        "{lowered:?}"
    );
    // The queue's mean falls over a few prompt shown, and the rate may go on falling until it has.
    let lowest = |host: &Host| {
        let rates = host.encoding.rates.lock().unwrap();
        rates
            .iter()
            .map(|rate| rate.bits_per_second)
            .min()
            .expect("a rate")
    };
    for _ in 0..20 {
        if last_rate(&host).bits_per_second > lowest(&host) {
            break;
        }
        round_trip(&host, &mut guest, &manual, next_shade(), BASE).await;
    }
    assert!(
        last_rate(&host).bits_per_second > lowest(&host),
        "{:?}",
        host.encoding.rates.lock().unwrap()
    );
    host.encoding.frame_bytes.store(0, Ordering::SeqCst);

    let rate_before_silence = last_rate(&host).bits_per_second;
    host.show(blue());
    let (_, stalled_frame) = frames_until_quiet(&mut guest, QUIET).await;
    manual.advance(Duration::from_secs(4));
    guest
        .point(Pointer {
            x: 7,
            y: 8,
            down: false,
        })
        .await;
    while !matches!(host.next_seen().await, Seen::Point(..)) {}
    assert_eq!(
        sound.quality(),
        rdx_guest_link::SoundQuality::Paused,
        "sound adapts while the picture window has no acknowledgements"
    );
    for seq in 1..=3 {
        sound.send(packet(seq));
    }
    assert!(tokio::time::timeout(QUIET, guest.media()).await.is_err());
    guest.shown(stalled_frame).await;
    host.encoding.keys_only.store(true, Ordering::SeqCst);
    host.show(red());
    let (_, recovered_frame) = frames_until_quiet(&mut guest, QUIET).await;
    let recovered_rate = last_rate(&host).bits_per_second;
    assert_eq!(
        sound.quality(),
        rdx_guest_link::SoundQuality::Paused,
        "draining the old epoch does not prove fresh audio capacity"
    );
    assert!(
        recovered_rate < rate_before_silence,
        "a late ACK cannot replace the old baseline and restore the pre-stall rate: {recovered_rate}"
    );
    manual.advance(BASE);
    guest.shown(recovered_frame).await;
    host.show(blue());
    let (_, prompt_frame) = frames_until_quiet(&mut guest, QUIET).await;
    assert!(
        last_rate(&host).bits_per_second <= recovered_rate,
        "prompt acknowledgements need a fresh measurement interval before raising capacity"
    );
    manual.advance(BASE);
    guest.shown(prompt_frame).await;
    guest
        .point(Pointer {
            x: 8,
            y: 9,
            down: false,
        })
        .await;
    while !matches!(host.next_seen().await, Seen::Point(..)) {}
    assert_eq!(
        sound.quality(),
        rdx_guest_link::SoundQuality::Reduced,
        "prompt fresh key-frame acknowledgements can restore reduced audio"
    );

    guest.choose(Codec::Jpeg).await;
    for shade in 101..=106 {
        round_trip(&host, &mut guest, &manual, shade, BASE).await;
    }
    guest
        .point(Pointer {
            x: 9,
            y: 10,
            down: false,
        })
        .await;
    while !matches!(host.next_seen().await, Seen::Point(..)) {}
    assert_eq!(
        sound.quality(),
        rdx_guest_link::SoundQuality::Reduced,
        "prompt small JPEGs restore sound without proving a higher video capacity"
    );
    sound.send(packet(4));
    assert_eq!(guest.media().await, Media::Sound(packet(4)));

    manual.advance(Duration::from_secs(5));
    let refresh = guest.frame().await;
    manual.advance(BASE);
    guest
        .shown(refresh.frame.expect("the still screen refresh"))
        .await;

    round_trip(&host, &mut guest, &manual, 107, BASE * 4).await;
    guest
        .point(Pointer {
            x: 9,
            y: 10,
            down: false,
        })
        .await;
    while !matches!(host.next_seen().await, Seen::Point(..)) {}
    assert_eq!(
        sound.quality(),
        rdx_guest_link::SoundQuality::Paused,
        "renewed queue pressure cancels the reduced-audio allowance"
    );
    for shade in 108..=110 {
        round_trip(&host, &mut guest, &manual, shade, BASE).await;
    }

    guest.choose(Codec::H264).await;
    guest
        .send(&Media::QualityRequest(QualityRequest {
            serial: 90,
            settings: Settings {
                max_bitrate_kbps: 500,
                ..Settings::guest_default()
            },
        }))
        .await;
    host.show(blue());
    let state = loop {
        match guest.media().await {
            Media::QualityState(state) => {
                assert_eq!(state.serial, 90);
                break state;
            }
            Media::Video(video) => guest.shown(video.frame).await,
            Media::Jpeg(jpeg) => guest.shown(jpeg.frame.expect("a numbered picture")).await,
            other => panic!("the capped video state, got {other:?}"),
        }
    };
    assert_eq!(
        (state.bitrate_kbps, state.audio),
        (442, QualityAudio::Reduced)
    );
    assert!(
        sound.dtx_enabled(),
        "narrow links (< 1 Mbps) enable Guest Opus DTX + mono"
    );
    assert_eq!(
        sound.opus_profile(),
        rdx_guest_link::SoundOpusProfile::NarrowMonoDtx {
            bitrate_bps: 28_000,
        }
    );
    let frame = guest.video().await;
    assert!(
        host.encoding
            .rates
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .bits_per_second
            <= recovered_rate
    );
    guest.shown(frame.frame).await;

    guest
        .send(&Media::QualityRequest(QualityRequest {
            serial: 91,
            settings: Settings {
                max_bitrate_kbps: 500,
                ..Settings::default()
            },
        }))
        .await;
    host.show(red());
    let state = loop {
        match guest.media().await {
            Media::QualityState(state) if state.serial == 91 => break state,
            Media::QualityState(state) => assert_eq!(state.serial, 90),
            Media::Video(video) => guest.shown(video.frame).await,
            other => panic!("the manual audio state, got {other:?}"),
        }
    };
    assert_eq!(state.audio, QualityAudio::Full);
    let frame = guest.video().await;
    manual.advance(Duration::from_secs(4));
    guest
        .point(Pointer {
            x: 11,
            y: 12,
            down: false,
        })
        .await;
    while !matches!(host.next_seen().await, Seen::Point(..)) {}
    assert_eq!(
        sound.quality(),
        rdx_guest_link::SoundQuality::Paused,
        "a manual quality override does not misreport suppressed audio as playing"
    );
    loop {
        match guest.media().await {
            Media::QualityState(state) => {
                assert_eq!((state.serial, state.audio), (91, QualityAudio::Paused));
                break;
            }
            Media::Video(video) => assert!(video.frame >= frame.frame),
            other => panic!("the queued video or its paused state, got {other:?}"),
        }
    }
}

/// Switching from a congestion-crushed Auto session (< 2 Mbps) into Manual mode immediately lifts
/// `pace.rate` out of the crushed Auto floor and forces a fresh keyframe at Manual's target rate
/// and `max_qp` instead of inheriting Auto's starved bitrate.
#[tokio::test]
async fn manual_mode_lifts_crushed_auto_rate_and_forces_keyframe() {
    const BASE: Duration = Duration::from_millis(50);
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    let (_minted, mut guest) = offered_guest(&mut host).await;
    choose(&mut host, &mut guest, Codec::H264).await;

    // Seed baseline RTT and crush Auto bitrate below 2 Mbps via sustained busy congestion.
    host.encoding.frame_bytes.store(60_000, Ordering::SeqCst);
    let mut shade = 1u8;
    round_trip(&host, &mut guest, &manual, shade, BASE).await;
    for _ in 0..12 {
        shade = shade.wrapping_add(1);
        round_trip(&host, &mut guest, &manual, shade, BASE * 6).await;
        if host
            .encoding
            .rates
            .lock()
            .unwrap()
            .last()
            .is_some_and(|r| r.bits_per_second < 2_000_000)
        {
            break;
        }
    }
    host.encoding.frame_bytes.store(0, Ordering::SeqCst);
    let crushed = host
        .encoding
        .rates
        .lock()
        .unwrap()
        .last()
        .copied()
        .expect("crushed Auto rate");
    assert!(
        crushed.bits_per_second < 2_000_000,
        "precondition: Auto rate crushed below 2 Mbps (got {crushed:?})"
    );

    // Switch to Manual Native (priority 4, unlimited bitrate, 60 fps): must lift rate to >= 12 Mbps,
    // apply max_qp 28, and force a fresh keyframe even on an unchanged picture.
    guest
        .send(&Media::QualityRequest(QualityRequest {
            serial: 77,
            settings: Settings {
                max_fps: 60,
                ..Settings::preset(rdx_input::quality::Preset::Native)
            },
        }))
        .await;
    let state = loop {
        match guest.media().await {
            Media::QualityState(state) if state.serial == 77 => break state,
            Media::QualityState(_) => {}
            Media::Video(video) => guest.shown(video.frame).await,
            other => panic!("expected Manual QualityState, got {other:?}"),
        }
    };
    let key = guest.video().await;
    assert!(key.key, "entering Manual mode must force a fresh keyframe");
    assert!(
        state.bitrate_kbps >= 12_000,
        "Manual Native must lift crushed rate to >= 12 Mbps, got {} kbps",
        state.bitrate_kbps
    );
    let lifted = host
        .encoding
        .rates
        .lock()
        .unwrap()
        .last()
        .copied()
        .expect("lifted Manual rate");
    assert!(lifted.bits_per_second >= 12_000_000, "{lifted:?}");
    assert_eq!((lifted.frames_per_second, lifted.max_qp), (60, 28));
}

#[tokio::test]
async fn blocked_video_coalesces_applied_audio_updates_before_the_next_picture() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    host.encoding.has_sound.store(true, Ordering::SeqCst);
    host.mints_sound.store(true, Ordering::SeqCst);
    let minted = host.mint(Control::Input);
    let mut guest = admitted(&host, &link_of(&minted), true).await;
    host.waiting(&minted).await;
    host.next_of(&minted).await;
    assert_eq!(guest.media().await, Media::Offer(HOST_FEATURES | 0x80));
    guest.send(&Media::Listen).await;
    host.show(red());
    assert!(guest.picture().await.is_red());
    assert_eq!(host.next_seen().await, Seen::Begin);
    assert_eq!(host.next_seen().await, Seen::Picture);
    let settings = Settings {
        max_bitrate_kbps: 3000,
        reduce_audio: true,
        ..Settings::default()
    };
    guest
        .send(&Media::QualityRequest(QualityRequest {
            serial: 1,
            settings,
        }))
        .await;
    let pointer = Pointer {
        x: 1,
        y: 1,
        down: false,
    };
    guest.point(pointer).await;
    assert_eq!(host.next_seen().await, Seen::Point(pointer, (2, 2)));
    host.show(blue());
    let Media::QualityState(state) = guest.media().await else {
        panic!("the applied starting quality")
    };
    assert_eq!((state.serial, state.audio), (1, QualityAudio::Reduced));
    let picture = guest.frame().await;
    assert!(Shown::of(&picture).is_blue());
    let shown_frame = picture.frame.expect("a numbered frame");
    guest.shown(shown_frame).await;
    assert_eq!(host.next_seen().await, Seen::Picture);
    assert!(
        stuck(&mut host, &mut guest, shown_frame).await > 6,
        "the socket writer is blocked"
    );
    let sound = host
        .encoding
        .sound
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .clone();
    for serial in 2..=65 {
        guest
            .send(&Media::QualityRequest(QualityRequest {
                serial: 1,
                settings: Settings {
                    reduce_audio: serial % 2 == 0,
                    ..settings
                },
            }))
            .await;
        let pointer = Pointer {
            x: serial,
            y: 21,
            down: false,
        };
        guest.point(pointer).await;
        assert_eq!(host.next_seen().await, Seen::Point(pointer, (256, 256)));
        assert_eq!(
            sound.quality(),
            if serial % 2 == 0 {
                rdx_guest_link::SoundQuality::Reduced
            } else {
                rdx_guest_link::SoundQuality::Full
            }
        );
    }
    let pointer = Pointer {
        x: 20,
        y: 21,
        down: false,
    };
    guest.point(pointer).await;
    assert_eq!(host.next_seen().await, Seen::Point(pointer, (256, 256)));
    host.noise.store(false, Ordering::SeqCst);
    host.show(blue());
    let mut updates = 0;
    loop {
        match guest.media().await {
            Media::QualityState(state) => {
                assert_eq!(state.serial, 1);
                updates += 1;
                assert!(
                    updates <= 4,
                    "a blocked writer retains bounded applied-audio updates"
                );
            }
            Media::Jpeg(jpeg) => {
                if Shown::of(&jpeg).is_blue() {
                    break;
                }
            }
            other => panic!("queued pictures and their quality, got {other:?}"),
        }
    }
    guest.leave().await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
}

#[tokio::test]
async fn a_large_video_frame_holds_the_window_until_shown_without_rushing_its_key_frame() {
    let manual = Manual::new();
    let mut host = Host::start(manual.clock()).await;
    host.encoding
        .frame_bytes
        .store(2 * 1024 * 1024 - 1024, Ordering::SeqCst);
    let (_minted, mut guest) = offered_guest(&mut host).await;
    guest.choose(Codec::H264).await;
    host.show(red());
    let key = guest.video().await;
    assert!(key.key);
    assert!(key.bytes.len() >= 1024 * 1024);
    assert!(
        tokio::time::timeout(QUIET, guest.media()).await.is_err(),
        "one large frame consumes the byte budget before the three-frame floor"
    );
    manual.advance(Duration::from_millis(900));
    guest.shown(key.frame).await;
    host.show(blue());
    let next = guest.video().await;
    assert_eq!(painted(&next), BLUE);
    assert_eq!(
        host.encoding
            .rates
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .bits_per_second,
        8_000_000,
        "a large key frame gets its expected transmission time"
    );
}

fn packet(seq: u32) -> Sound {
    Sound {
        seq,
        capture_us: u64::from(seq) * 10_000,
        reset: false,
        pause: false,
        opus: vec![0xfc, 0xff, 0xfe],
    }
}

/// A host whose desktop has a sound feed sends its guest what the feed gives once the guest said
/// it listens, and nothing before; a packet whose seq does not rise is not sent, so the guest's
/// reader never has one to refuse; and a feed that ends ends the sound, not the session.
#[tokio::test]
async fn sound_reaches_a_guest_once_it_listens_and_a_feed_that_ends_leaves_the_session() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    host.encoding.has_sound.store(true, Ordering::SeqCst);
    host.mints_sound.store(true, Ordering::SeqCst);
    let minted = host.mint(Control::Input);
    let mut guest = admitted(&host, &link_of(&minted), true).await;
    host.waiting(&minted).await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::Admitted {
            input: true,
            sound: GuestSound::Offered
        }
    );
    assert_eq!(
        guest.media().await,
        Media::Offer(0x80 | HOST_FEATURES),
        "sound is offered"
    );
    let sender = host.encoding.sound.lock().unwrap().take().expect("a feed");
    assert!(!sender.is_listening(), "not before the guest listens");
    host.show(red());
    assert!(guest.picture().await.is_red());
    // The packet is queued before the guest asks to listen, so the session drops it either
    // before reading `Media::Listen` or while draining the pre-listen feed on `Media::Listen`.
    sender.send(packet(1));
    guest.send(&Media::Listen).await;
    let pointer = Pointer {
        x: 0,
        y: 0,
        down: false,
    };
    guest.point(pointer).await;
    while !matches!(host.next_seen().await, Seen::Point(..)) {}
    assert!(
        sender.is_listening(),
        "the desktop may tell the guest listens"
    );
    for seq in [2, 2, 4] {
        sender.send(packet(seq));
    }
    for seq in [2, 4] {
        assert_eq!(guest.media().await, Media::Sound(packet(seq)));
    }
    drop(sender);
    host.show(blue());
    assert!(guest.picture().await.is_blue(), "the session goes on");
    guest.leave().await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
}

/// A desktop is asked for a link's sound feed before it begins, so that its capture can take
/// sound with the picture; a begin it refuses leaves no session, and the feed it made is let go:
/// its sender hears that nobody takes its packets.
#[tokio::test]
async fn a_sound_feed_made_for_a_begin_that_was_refused_is_let_go() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    host.encoding.has_sound.store(true, Ordering::SeqCst);
    host.mints_sound.store(true, Ordering::SeqCst);
    *host.begin_refusal.lock().unwrap() = Some(DesktopFault::OwnerSession);
    let minted = host.mint(Control::ViewOnly);
    host.waiting(&minted).await;
    let guest = admitted(&host, &link_of(&minted), false).await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::NotAdmitted(NotAdmitted::OwnerSession)
    );
    let sender = host.encoding.sound.lock().unwrap().take();
    let sender = sender.expect("the feed was asked for before the begin");
    assert_eq!(sender.send(packet(1)), SoundSent::Gone);
    closed(guest.read).await;
}

/// A desktop offering local OS cursor advertises `OfferExt(OFFERS_EXT_CURSOR)`, keeps its host
/// cursor visible until the guest sends `CursorMode::Local`, streams keyword/PNG/LRU/hidden
/// updates over the priority control path, and always restores `set_cursor_visible(true)` on
/// `CursorMode::Remote` and on session disconnect.
#[tokio::test]
async fn local_cursor_negotiates_suppresses_and_restores_host_cursor_on_end() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    host.encoding.has_cursor.store(true, Ordering::SeqCst);
    let minted = host.mint(Control::Input);
    host.waiting(&minted).await;
    let mut guest = admitted(&host, &link_of(&minted), true).await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::Admitted {
            input: true,
            sound: GuestSound::NotAsked,
        }
    );
    assert_eq!(guest.media().await, Media::Offer(HOST_FEATURES));
    assert_eq!(
        guest.media().await,
        Media::OfferExt(OFFERS_EXT_CURSOR | OFFERS_EXT_DIAGNOSTICS)
    );

    let sender = host
        .encoding
        .cursor
        .lock()
        .unwrap()
        .clone()
        .expect("desktop provided cursor feed");
    assert!(
        !sender.is_local(),
        "host keeps cursor visible before opt-in"
    );
    assert!(host
        .encoding
        .cursor_visible_calls
        .lock()
        .unwrap()
        .is_empty());
    // Unrequested samples before opt-in are dropped.
    sender.send(CursorSample::Keyword(CursorKeyword::Text));

    guest.send(&Media::CursorMode(CursorMode::Local)).await;
    // Wait until host desktop thread flips cursor visibility to false.
    let deadline = Instant::now() + WAIT;
    while host
        .encoding
        .cursor_visible_calls
        .lock()
        .unwrap()
        .as_slice()
        != [false]
    {
        assert!(Instant::now() < deadline, "host never hid OS cursor");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(sender.is_local());

    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend_from_slice(&13u32.to_be_bytes());
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&32u32.to_be_bytes());
    png.extend_from_slice(&32u32.to_be_bytes());
    png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    let expected_shape = CursorShape {
        id: 1,
        width: 32,
        height: 32,
        hotspot_x: 2,
        hotspot_y: 3,
        scale: 2,
        png: png.clone(),
    };

    sender.send(CursorSample::Keyword(CursorKeyword::Pointer));
    assert_eq!(
        guest.media().await,
        Media::Cursor(CursorUpdate::Keyword(CursorKeyword::Pointer))
    );
    sender.send(CursorSample::Image {
        hash: 42,
        width: 32,
        height: 32,
        hotspot_x: 2,
        hotspot_y: 3,
        scale: 2,
        png: png.clone(),
    });
    assert_eq!(
        guest.media().await,
        Media::Cursor(CursorUpdate::Shape(expected_shape))
    );
    sender.send(CursorSample::Hidden);
    assert_eq!(guest.media().await, Media::Cursor(CursorUpdate::Hidden));
    sender.send(CursorSample::Image {
        hash: 42,
        width: 32,
        height: 32,
        hotspot_x: 2,
        hotspot_y: 3,
        scale: 2,
        png,
    });
    assert_eq!(guest.media().await, Media::Cursor(CursorUpdate::Use(1)));

    // Toggle Remote -> host restores visibility; toggle Local -> host hides again.
    guest.send(&Media::CursorMode(CursorMode::Remote)).await;
    let deadline = Instant::now() + WAIT;
    while host
        .encoding
        .cursor_visible_calls
        .lock()
        .unwrap()
        .as_slice()
        != [false, true]
    {
        assert!(
            Instant::now() < deadline,
            "host never restored OS cursor on Remote"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    guest.send(&Media::CursorMode(CursorMode::Local)).await;
    let deadline = Instant::now() + WAIT;
    while host
        .encoding
        .cursor_visible_calls
        .lock()
        .unwrap()
        .as_slice()
        != [false, true, false]
    {
        assert!(
            Instant::now() < deadline,
            "host never re-hid OS cursor on Local"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Disconnecting while hidden MUST restore cursor visibility before `end()`.
    guest.leave().await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
    let deadline = Instant::now() + WAIT;
    while host
        .encoding
        .cursor_visible_calls
        .lock()
        .unwrap()
        .as_slice()
        != [false, true, false, true]
    {
        assert!(
            Instant::now() < deadline,
            "host never restored OS cursor on session end"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// View-only guests are never offered `OFFERS_EXT_CURSOR` even when the desktop has a cursor
/// feed, and sending `CursorMode` without an offer ends the session as damaged without hiding the
/// host cursor.
#[tokio::test]
async fn cursor_mode_without_cursor_offer_ends_session_as_damaged() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    host.encoding.has_cursor.store(true, Ordering::SeqCst);
    let minted = host.mint(Control::ViewOnly);
    host.waiting(&minted).await;
    let mut guest = admitted(&host, &link_of(&minted), false).await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::Admitted {
            input: false,
            sound: GuestSound::NotAsked,
        }
    );
    assert_eq!(guest.media().await, Media::Offer(HOST_FEATURES));
    assert_eq!(guest.media().await, Media::OfferExt(OFFERS_EXT_DIAGNOSTICS));
    guest.send(&Media::CursorMode(CursorMode::Local)).await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::Damaged)
    );
    assert!(
        host.encoding
            .cursor_visible_calls
            .lock()
            .unwrap()
            .is_empty(),
        "view-only guest never hides host cursor"
    );
    closed(guest.read).await;
}

/// Host advertises `OFFERS_EXT_DIAGNOSTICS` even to view-only guests, never emits `PaceStats`
/// (tag 35) to guests that do not opt in (preserving backwards compatibility with older viewers),
/// emits `PaceStats` after `DiagnosticsMode(true)`, and stops emitting after `DiagnosticsMode(false)`.
#[tokio::test]
async fn pace_stats_diagnostics_is_strictly_opt_in_and_backwards_compatible() {
    let mut host = Host::start(rdx_guest_link::system_clock()).await;
    let minted = host.mint(Control::ViewOnly);
    host.waiting(&minted).await;
    let mut guest = admitted(&host, &link_of(&minted), false).await;
    host.next_of(&minted).await;

    assert_eq!(guest.media().await, Media::Offer(HOST_FEATURES));
    assert_eq!(guest.media().await, Media::OfferExt(OFFERS_EXT_DIAGNOSTICS));

    // Without opting in, running frames across >1 s must never emit tag 35 (`PaceStats`).
    host.show(red());
    let first = guest.frame().await;
    guest.shown(first.frame.expect("numbered frame")).await;
    let silent = tokio::time::timeout(Duration::from_millis(1200), guest.media()).await;
    assert!(
        silent.is_err(),
        "host must never send PaceStats before DiagnosticsMode(true), got {silent:?}"
    );

    // Opting in via DiagnosticsMode(true) emits a PaceStats snapshot promptly.
    guest.send(&Media::DiagnosticsMode(true)).await;
    let stats = loop {
        match tokio::time::timeout(WAIT, guest.media())
            .await
            .expect("PaceStats after opt-in")
        {
            Media::PaceStats(stats) => break stats,
            Media::Jpeg(jpeg) => guest.shown(jpeg.frame.expect("frame")).await,
            other => panic!("unexpected media waiting for PaceStats: {other:?}"),
        }
    };
    assert!(!stats.on_datagrams);
    assert_eq!(stats.lane_kind, PaceLaneKind::None);
    assert!(stats.target_kbps > 0);
    assert_eq!(stats.sizer_cap_permille, 1000);

    // Opting back out stops PaceStats emission cleanly without ending the session.
    guest.send(&Media::DiagnosticsMode(false)).await;
    // Drain at most one in-flight PaceStats that raced with DiagnosticsMode(false).
    let deadline = tokio::time::Instant::now() + Duration::from_millis(1300);
    let mut after_off = 0usize;
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), guest.media()).await {
            Ok(Media::PaceStats(_)) => after_off += 1,
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert!(
        after_off <= 1,
        "PaceStats must stop after DiagnosticsMode(false), got {after_off}"
    );
    guest.leave().await;
    assert_eq!(
        host.next_of(&minted).await,
        LinkEventKind::SessionEnded(SessionEnd::GuestLeft)
    );
}

/// The local control connection a host is asked for a link on (`rdx_guest_link::control`) is
/// built for Unix only.
#[cfg(unix)]
mod asked {
    use super::*;
    use rdx_control::guest::{
        GuestLine, GuestLinkClient, GuestLinkRequest, GuestLinks, GuestOpen, GuestOpenRefusal,
        GuestPresence, GuestReport,
    };
    use rdx_guest_link::control::GuestHost;
    use std::os::unix::net::UnixStream;

    /// A guest-link host asked over local connections, as the RDX Host on a Mac is asked over its
    /// control socket: its screen is a probe, and what it says of its links is collected.
    struct Asked {
        splice: Splice,
        host: Option<GuestHost>,
        states: std_mpsc::Receiver<Option<GuestLinks>>,
        /// Holds the host's own thread inside its report of what it holds, while closed.
        state_gate: Gate,
        starts: Arc<AtomicU64>,
    }

    impl Asked {
        async fn start(refusal: Option<GuestOpenRefusal>) -> Self {
            Self::start_with(refusal, Encoding::default()).await
        }

        /// A host whose probe encodes and shares as `encoding` says.
        async fn start_with(refusal: Option<GuestOpenRefusal>, encoding: Encoding) -> Self {
            let splice = Splice::bind(SocketAddr::from(([127, 0, 0, 1], 0)), None)
                .await
                .expect("bind");
            let starts = Arc::new(AtomicU64::new(0));
            let counted = Arc::clone(&starts);
            let start: rdx_guest_link::control::Start = Box::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                if let Some(refusal) = refusal {
                    return Err(refusal);
                }
                let (seen, _) = std_mpsc::channel();
                let (summaries, _) = std_mpsc::channel();
                let probe = Probe {
                    screen: Arc::default(),
                    given: 0,
                    noise: Arc::default(),
                    seen_pictures: 0,
                    seen,
                    gate: Gate::default(),
                    owner_took: Arc::default(),
                    begin_gate: Gate::default(),
                    begin_refusal: Arc::default(),
                    encoding: encoding.clone(),
                    summaries,
                    pointing: Pointing::default(),
                };
                let config = ServiceConfig {
                    plan_key: key().verifying_key(),
                    clock: rdx_guest_link::system_clock(),
                    owner_session: Arc::new(|| false),
                    host_name: "studio".into(),
                };
                Ok((config, Box::new(probe) as Box<dyn SharedDesktop>))
            });
            let (said, states) = std_mpsc::channel();
            let state_gate = Gate::default();
            let held = state_gate.clone();
            let on_state = Box::new(move |state| {
                let _ = said.send(state);
                held.pass();
            });
            let host = GuestHost::start(start, on_state).expect("start");
            Self {
                splice,
                host: Some(host),
                states,
                state_gate,
                starts,
            }
        }

        /// Asks for a link over a connection of its own, as `rdx host guest` does.
        fn ask(&self, splice: &str, seconds: u64, plan: &[u8]) -> GuestLinkClient {
            self.ask_with(splice, seconds, plan, false)
        }

        /// [`Self::ask`], with `--audio` when `audio` is set.
        fn ask_with(
            &self,
            splice: &str,
            seconds: u64,
            plan: &[u8],
            audio: bool,
        ) -> GuestLinkClient {
            let (asker, host) = UnixStream::pair().expect("pair");
            let open = GuestOpen {
                splice,
                page: "http://127.0.0.1:9",
                plan,
                seconds,
                input: false,
                audio,
                mic: false,
                billing: None,
            };
            let client = GuestLinkClient::open(asker, &open).expect("ask");
            let request = GuestLinkRequest::read(host).expect("a request");
            (self.host.as_ref().expect("running").deliverer())(request);
            client
        }

        /// Asks for a link over a connection that holds a byte at most on its way to the asker,
        /// whose words the test never reads, so the host's first word to it waits.
        fn ask_and_never_read(&self) -> GuestLinkClient {
            let (asker, host) = UnixStream::pair().expect("pair");
            let smallest = |stream: &UnixStream, option| {
                let one: libc::c_int = 1;
                // SAFETY: a live socket, and an option that takes a C int.
                let set = unsafe {
                    libc::setsockopt(
                        std::os::fd::AsRawFd::as_raw_fd(stream),
                        libc::SOL_SOCKET,
                        option,
                        (&raw const one).cast(),
                        std::mem::size_of_val(&one) as libc::socklen_t,
                    )
                };
                assert_eq!(set, 0, "a socket buffer");
            };
            smallest(&host, libc::SO_SNDBUF);
            smallest(&asker, libc::SO_RCVBUF);
            let plan = plan_until(SystemTime::now() + Duration::from_secs(7200));
            let open = GuestOpen {
                splice: &SpliceAt::splice_url(&self.splice),
                page: "http://127.0.0.1:9",
                plan: &plan,
                seconds: 3600,
                input: false,
                audio: false,
                mic: false,
                billing: None,
            };
            let client = GuestLinkClient::open(asker, &open).expect("ask");
            let request = GuestLinkRequest::read(host).expect("a request");
            (self.host.as_ref().expect("running").deliverer())(request);
            client
        }

        fn ask_for_an_hour(&self) -> GuestLinkClient {
            let plan = plan_until(SystemTime::now() + Duration::from_secs(7200));
            self.ask(&SpliceAt::splice_url(&self.splice), 3600, &plan)
        }

        fn state(&self) -> Option<GuestLinks> {
            tokio::task::block_in_place(|| self.states.recv_timeout(WAIT)).expect("a state in time")
        }
    }

    fn line(client: &mut GuestLinkClient) -> GuestLine {
        tokio::task::block_in_place(|| client.next(WAIT))
            .expect("the host answers")
            .expect("in time")
    }

    fn report(client: &mut GuestLinkClient) -> GuestReport {
        match line(client) {
            GuestLine::Report { report, .. } => report,
            GuestLine::Ready { .. } => panic!("the address before a report"),
            GuestLine::Refused(refusal) => panic!("refused: {refusal:?}"),
            GuestLine::Unregistered => panic!("an unbilled link's address"),
        }
    }

    /// The link the address names, as the page reads it.
    fn link_at(url: &str) -> GuestLink {
        let (path, fragment) = url.split_once('#').expect("a fragment");
        let id = path.rsplit('/').next().expect("an id");
        GuestLink::parse(id.as_bytes(), fragment.as_bytes()).expect("a link")
    }

    /// The address goes to the asker once, right after the link says it waits at the splice; the
    /// host says how many links it holds and whether a guest is in; and the link goes when the
    /// connection that asked for it does.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_link_asked_over_a_connection_is_sent_once_it_waits_and_goes_with_the_connection() {
        let asked = Asked::start(None).await;
        let mut client = asked.ask_for_an_hour();
        assert_eq!(report(&mut client), GuestReport::Dialing);
        assert_eq!(report(&mut client), GuestReport::Waiting);
        let GuestLine::Ready { url, .. } = line(&mut client) else {
            panic!("the address right after the wait");
        };
        assert!(url.starts_with("http://127.0.0.1:9/g/"));
        let live = |guest| Some(GuestLinks { live: 1, guest });
        assert_eq!(asked.state(), live(None));
        let guest = admitted(&asked.splice, &link_at(&url), false).await;
        assert_eq!(guest.answer, GuestAnswer::Accepted { input: false });
        let viewing = GuestPresence {
            input: false,
            sound: false,
        };
        assert_eq!(asked.state(), live(Some(viewing)));
        // The link is turned off as its asker goes; the guest is in until its session ends, and
        // then the host holds nothing.
        drop(client);
        assert_eq!(
            asked.state(),
            None,
            "the guest is disconnected and the link is gone"
        );
        closed(guest.read).await;
    }

    /// Reads `client`'s words until the host sends its link's address.
    fn until_ready(client: &mut GuestLinkClient) {
        while !matches!(line(client), GuestLine::Ready { .. }) {}
    }

    /// `--audio` reaches the host with the request: on a desktop that shares sound, the guest of
    /// a link asked with it is offered sound, and its asker and the host's status say the guest
    /// may hear it; the guest of a link asked without is offered none and nothing says it may
    /// hear any; and a desktop that shares no sound offers none, and its asker is told so.
    #[tokio::test(flavor = "multi_thread")]
    async fn only_a_link_asked_with_audio_offers_its_guest_sound() {
        let cases = [
            (false, true, GuestSound::NotAsked),
            (true, true, GuestSound::Offered),
            (true, false, GuestSound::NotShared),
        ];
        for (audio, has_sound, sound) in cases {
            let name = format!("audio {audio}, sound {has_sound}");
            let encoding = Encoding::default();
            encoding.has_sound.store(has_sound, Ordering::SeqCst);
            let asked = Asked::start_with(None, encoding.clone()).await;
            let plan = plan_until(SystemTime::now() + Duration::from_secs(7200));
            let splice = SpliceAt::splice_url(&asked.splice);
            let mut client = asked.ask_with(&splice, 3600, &plan, audio);
            assert_eq!(report(&mut client), GuestReport::Dialing);
            assert_eq!(report(&mut client), GuestReport::Waiting);
            let GuestLine::Ready { url, .. } = line(&mut client) else {
                panic!("the address right after the wait");
            };
            let live = |guest| Some(GuestLinks { live: 1, guest });
            assert_eq!(asked.state(), live(None), "{name}");
            let mut guest = admitted(&asked.splice, &link_at(&url), false).await;
            assert_eq!(
                report(&mut client),
                GuestReport::Admitted {
                    input: false,
                    sound
                },
                "{name}"
            );
            let is_offered = sound == GuestSound::Offered;
            let presence = GuestPresence {
                input: false,
                sound: is_offered,
            };
            assert_eq!(asked.state(), live(Some(presence)), "{name}");
            assert_eq!(
                guest.media().await,
                Media::Offer(if is_offered {
                    0x80 | HOST_FEATURES
                } else {
                    HOST_FEATURES
                })
            );
            let was_asked = encoding.sound.lock().unwrap().is_some();
            assert_eq!(was_asked, audio && has_sound, "{name}");
            drop(client);
            closed(guest.read).await;
        }
    }

    /// What the host says it holds never passes the sixteen links it can hold, so a status read
    /// never fails on it: not when an asker that left still has its link's close on the way and a
    /// new link takes the place its link freed.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_count_of_links_a_host_says_never_passes_what_it_can_hold() {
        let asked = Asked::start(None).await;
        let mut clients: Vec<GuestLinkClient> =
            (1..MAX_LINKS).map(|_| asked.ask_for_an_hour()).collect();
        clients.iter_mut().for_each(until_ready);
        // The host's thread stops in its report of the sixteenth link, so the asker that leaves
        // next and the request after it wait for it together, and its link's close comes later.
        asked.state_gate.close();
        clients.push(asked.ask_for_an_hour());
        drop(clients.remove(0));
        // Nothing outside the host says when it has seen the asker leave. This pause decides only
        // whether the leave is waiting before the next request; a shorter one makes the test pass,
        // never fail.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut last = asked.ask_for_an_hour();
        asked.state_gate.open();
        until_ready(&mut last);
        let said: Vec<GuestLinks> = asked.states.try_iter().flatten().collect();
        assert!(!said.is_empty());
        for links in said {
            assert!(usize::from(links.live) <= MAX_LINKS, "{links:?}");
        }
    }

    /// An asker that never reads holds up only its own words: the host goes on answering another
    /// asker, and stops, while the first one's words wait.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_asker_that_never_reads_holds_up_neither_another_asker_nor_the_hosts_stop() {
        let mut asked = Asked::start(None).await;
        let unread = asked.ask_and_never_read();
        let mut client = asked.ask_for_an_hour();
        until_ready(&mut client);
        let host = asked.host.take().expect("running");
        let (stopped, has_stopped) = std_mpsc::channel();
        std::thread::spawn(move || {
            host.join();
            let _ = stopped.send(());
        });
        tokio::task::block_in_place(|| has_stopped.recv_timeout(WAIT)).expect("the host stopped");
        drop(unread);
    }

    /// A turn-off on the connection closes the link, which is the host's last word there.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_off_on_the_connection_closes_the_link_and_then_the_connection() {
        let asked = Asked::start(None).await;
        let mut client = asked.ask_for_an_hour();
        while report(&mut client) != GuestReport::Waiting {}
        assert!(matches!(line(&mut client), GuestLine::Ready { .. }));
        client.turn_off().expect("turn off");
        let close = rdx_control::guest::GuestLinkClose::TurnedOff;
        assert_eq!(report(&mut client), GuestReport::Closed { close });
        let after = tokio::task::block_in_place(|| client.next(WAIT));
        assert_eq!(
            after.err().map(|error| error.kind()),
            Some(std::io::ErrorKind::UnexpectedEof)
        );
    }

    /// A request the rules refuse is refused before the screen is started; a screen that cannot
    /// start and a plan this build does not accept are refused too, and nothing is held.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_is_refused_by_the_rules_before_the_screen_starts_and_then_by_start_or_plan()
    {
        let asked = Asked::start(None).await;
        let plan = plan_until(SystemTime::now() + Duration::from_secs(7200));
        let splice = SpliceAt::splice_url(&asked.splice);
        let cases = [
            (splice.as_str(), 0, GuestOpenRefusal::Empty),
            (splice.as_str(), 86_401, GuestOpenRefusal::PastADay),
            ("ws://192.0.2.1:9", 60, GuestOpenRefusal::SpliceAddress),
        ];
        for (splice, seconds, refusal) in cases {
            let mut client = asked.ask(splice, seconds, &plan);
            assert!(matches!(line(&mut client), GuestLine::Refused(said) if said == refusal));
        }
        assert_eq!(asked.starts.load(Ordering::SeqCst), 0);
        let mut client = asked.ask(&splice, 60, &[0; 106]);
        let rejected = GuestOpenRefusal::PlanRejected;
        assert!(matches!(line(&mut client), GuestLine::Refused(said) if said == rejected));

        let unstarted = Asked::start(Some(GuestOpenRefusal::ScreenUnavailable)).await;
        for _ in 0..2 {
            let mut client = unstarted.ask_for_an_hour();
            let unavailable = GuestOpenRefusal::ScreenUnavailable;
            assert!(matches!(line(&mut client), GuestLine::Refused(said) if said == unavailable));
        }
        assert_eq!(
            unstarted.starts.load(Ordering::SeqCst),
            2,
            "each request tries again"
        );
        assert!(
            unstarted.states.try_recv().is_err(),
            "no link was ever held"
        );
    }

    /// Stopping the host closes every link it holds as stopped with the host, which no owner asked
    /// for, and a request that comes after is told the host could not take it.
    #[tokio::test(flavor = "multi_thread")]
    async fn stopping_the_host_closes_its_links_as_stopped_and_refuses_what_comes_after() {
        let mut asked = Asked::start(None).await;
        let mut client = asked.ask_for_an_hour();
        while report(&mut client) != GuestReport::Waiting {}
        let deliver = asked.host.as_ref().expect("running").deliverer();
        let host = asked.host.take().expect("running");
        tokio::task::block_in_place(|| host.join());
        let close = rdx_control::guest::GuestLinkClose::HostStopped;
        loop {
            match line(&mut client) {
                GuestLine::Report {
                    report: GuestReport::Closed { close: said },
                    ..
                } => {
                    assert_eq!(said, close);
                    break;
                }
                _ => continue,
            }
        }
        let (asker, late) = UnixStream::pair().expect("pair");
        let plan = plan_until(SystemTime::now() + Duration::from_secs(7200));
        let open = GuestOpen {
            splice: "ws://127.0.0.1:9",
            page: "http://127.0.0.1:9",
            plan: &plan,
            seconds: 60,
            input: false,
            audio: false,
            mic: false,
            billing: None,
        };
        let mut late_client = GuestLinkClient::open(asker, &open).expect("ask");
        deliver(GuestLinkRequest::read(late).expect("a request"));
        let unavailable = GuestOpenRefusal::Unavailable;
        assert!(matches!(line(&mut late_client), GuestLine::Refused(said) if said == unavailable));
    }
}
