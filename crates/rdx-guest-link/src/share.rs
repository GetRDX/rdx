//! One admitted session: pictures out, pointers in, until the guest leaves or the link ends.
//! Pictures go as JPEG, or as video in the codec a guest chose of those its desktop encodes.
//! Capture, conversion, encoding and framing run on the desktop's own thread, never on the
//! runtime's (docs/superpowers/specs/2026-10-24-guest-video-smooth-design.md).

mod capacity;
mod ceiling;
mod cursor;
mod datagram;
mod lane_link;
mod pace;
mod sizer;
mod summary;
mod tier;
mod to_desktop;

use std::{
    collections::{BTreeSet, VecDeque},
    io,
    net::Ipv4Addr,
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc,
    },
    thread::JoinHandle,
    time::Instant,
};

use rdx_guest::datagram::{FromPage, CONSTRAINED_MAX_QP};
use rdx_guest::{
    encode, encode_jpeg_chunked, encode_mic_state, encode_offer, encode_offer_ext,
    encode_pace_stats, encode_quality_state, encode_sound, encode_video_chunked, p2p::PunchKeys,
    ButtonPointer, Buttons, Codec, CursorMode, GuestViewport, InFlight, Key, Media, MicAudio,
    MicHostState, MicRequest, MicState, Motion, P2pCandidate, P2pCandidateKind, P2pCandidates,
    P2pConsent, PaceBottleneck, PaceCutReason, PaceLaneKind, PaceStats, Picture, Pointer,
    QualityAudio, QualityState, Sound, VideoCodec, Wheel, KNOWN_CODECS, MAX_JPEG, MAX_MOTION,
    MAX_P2P_CANDIDATES, MAX_VIDEO, OFFERS_EXT_CURSOR, OFFERS_EXT_DIAGNOSTICS,
    OFFERS_EXT_MICROPHONE, OFFERS_KEYS, OFFERS_POINTER, OFFERS_QUALITY, OFFERS_RECEIVE_PROGRESS,
    OFFERS_SOUND,
};
use rdx_input::{quality::Settings, KeyTransition, PhysicalKey};
use tokio::{
    net::UdpSocket,
    sync::mpsc::{
        self,
        error::{TryRecvError, TrySendError},
    },
    task::JoinHandle as AsyncJoinHandle,
    time::{interval, sleep_until, Duration, Instant as TimerInstant, MissedTickBehavior},
};

use crate::{
    dial::{GuestPipe, Incoming, PipeError, PipeWriter, ProbeReply},
    lane::{AttachToken, RelayText},
    links::{EndReason, LinkWatch},
    p2p::{
        gather_lan_candidates, is_loopback_relay, probe_reflexive, probe_stun, punch_simultaneous,
        PunchOutcome,
    },
    route::RelayRoute,
};
use cursor::CursorEncoder;
pub use cursor::{cursor_feed, CursorFeed, CursorSample, CursorSender};
pub(crate) use datagram::{DatagramRecord, LaneLend};
use datagram::{Framed, LaneAsk, LaneHeard, Route, SessionLane};
use lane_link::LaneEvent;
pub(crate) use pace::PathSeed;
use pace::{Pace, Room};
use sizer::{frame_interval, long_edge_permille, Sizer};
pub use summary::SessionSummary;
use summary::{held_by, Aged, Sent, Tally, Wait};
use tier::{effective_scale, least_scale, Tier};
use to_desktop::{DesktopGone, ToDesktop};

/// Video stays within the browser and native viewer's decoded-picture bound.
pub const MAX_VIDEO_SIDE: u16 = 4096;
/// Capture and pacing never ask the video encoder for more than this rate.
pub const MAX_VIDEO_FPS: u32 = 240;
const JPEG_LONG_EDGE: u16 = 1920;
/// The JPEG qualities tried in turn, until a picture fits `MAX_JPEG`.
const JPEG_DEFAULT_QUALITY: u8 = 70;
const JPEG_FALLBACK_QUALITY: u8 = 40;
const JPEG_PRIORITY_QUALITY: [u8; 5] = [40, 55, 70, 85, 95];
/// How often a session looks at a desktop that does not wake it for a new picture. A session
/// whose desktop has woken it looks at its own clock this often, for a picture that settles, a
/// refresh due and a frame the encoder dropped, and asks the desktop only for those.
const TICK: Duration = Duration::from_millis(40);
/// The least time between two JPEG frames: each is compressed on the desktop thread, which also
/// moves the guest's pointer.
const JPEG_EVERY: Duration = Duration::from_millis(40);
/// How long an unchanged picture is not sent again on datagrams or unacknowledged paths.
const REFRESH: Duration = Duration::from_secs(5);
/// On reliable TCP/WebSocket where the last video frame has already been acknowledged as `Shown`,
/// TCP loses nothing, so avoid needless 5 s static re-encodes.
const RELIABLE_REFRESH: Duration = Duration::from_secs(30);
/// Maximum duration after the last changed picture or key frame during which convergence-gated
/// idle refinement frames may be sent to sharpen static text before going 0 fps.
const SETTLE: Duration = Duration::from_secs(2);
/// Pacing interval between consecutive unchanged idle refinement frames (~120 ms, aligned with
/// `3 × TICK`), giving both WAN ACKs and encoder VBV room to refill between refinement passes.
const SETTLE_INTERVAL: Duration = Duration::from_millis(120);
/// Maximum unchanged refinement frames per static settle pass before going 0 fps.
const SETTLE_MAX_FRAMES: u8 = 8;
/// Stop settling early once at least [`SETTLE_MIN_FRAMES`] refinement frames ran and the encoded
/// payload drops to skip-frame size (`<= 4 KiB`).
const SETTLE_MIN_FRAMES: u8 = 2;
const SETTLE_SKIP_BYTES: u32 = 4 * 1024;
/// Or once at least [`SETTLE_CONVERGED_FRAMES`] refinement frames ran and residual payload drops
/// to `<= 16 KiB`.
const SETTLE_CONVERGED_FRAMES: u8 = 4;
const SETTLE_RESIDUAL_BYTES: u32 = 16 * 1024;
/// Initial QP cap and startup rate cap for frame 0 when viewport-fitted startup is active,
/// preventing 26–50 s narrow-link IDR stalls (#814) before ACK throughput proves headroom.
const STARTUP_MAX_QP: u8 = 48;
const STARTUP_RATE_CAP: u32 = 2_000_000;
const STARTUP_RATE_FLOOR: u32 = 750_000;
/// Steady-state cadence for opt-in host-to-browser `PaceStats` telemetry (1 Hz).
const PACE_STATS_EVERY: Duration = Duration::from_secs(1);
/// Minimum interval between bottleneck/cut-reason transition `PaceStats` updates (4 Hz cap).
const PACE_STATS_MIN_GAP: Duration = Duration::from_millis(250);
/// Commands waiting for the desktop thread. What a session hands on past this waits in the
/// session, which stops reading its guest until there is room unless all that waits is a
/// movement it can add the next ones into (`ToDesktop`).
const COMMANDS: usize = 64;
/// Sound packets a feed holds for its session; past this a desktop's packet is dropped. 320 ms
/// of 10 ms packets.
const SOUND_QUEUE: usize = 32;
/// Nominal Opus payload bitrates (bits/s) for each guest sound profile (10 ms frames = 100 pps).
const FULL_SOUND_BITRATE: u32 = 128_000;
const REDUCED_SOUND_BITRATE: u32 = 64_000;
const NARROW_SOUND_BITRATE: u32 = 28_000;
const SOUND_PACKETS_PER_SEC: u32 = 100;
/// Per-packet tag-11 header bytes (`encode_sound`), TCP stream Noise+WS framing overhead, and
/// datagram packet header+AEAD overhead.
const SOUND_TAG11_HEADER_BYTES: u32 = 17;
const STREAM_SOUND_OVERHEAD_BYTES: u32 = 20;
const DATAGRAM_OVERHEAD_BYTES: u32 = 28;
/// Per-shard wire overhead (`OVERHEAD` 28 B + `SHARD_HEADER_LEN` 20 B) and minimum parity shards
/// (`MIN_M = 2` in `rdx_guest::datagram::Parity`).
const DATAGRAM_SHARD_OVERHEAD_BYTES: u64 = 48;
const DATAGRAM_MIN_PARITY_SHARDS: u64 = 2;
/// Minimum encoder video target floor so extreme narrow links never starve video to zero (aligned
/// with Direct v2 `ENCODER_MIN_BPS`).
const MIN_VIDEO_ENCODER_BPS: u32 = 100_000;
/// Maximum messages queued to the writer task in one batch (`feed` + single `flush`).
const WRITE_BATCH: usize = 16;
/// Byte cap for one sealed writer batch (once non-empty), bounding video bytes sealed ahead of
/// `Outbox::sound` to ~64 KiB (2 × 32 KiB chunks) while keeping flush overhead low.
const WRITE_BATCH_BYTES: usize = 65_536;
/// Number of writer batches that may sit in flight to the socket task (`1` pipelines the next
/// batch while `write_all` flushes the previous one without sealing excessive video ahead of audio).
const WRITER_SLOTS: usize = 1;
/// How long a session offering hardware video codecs (without a msg-3 pre-negotiated codec) holds
/// its initial JPEG fallback while waiting for the guest's first `Choose`, eliminating the startup
/// full-res JPEG waterfall without stalling legacy clients that never send `Choose`.
const CHOOSE_WAIT: Duration = Duration::from_millis(300);
/// Video frames larger than this on proxied TCP (>= 2 Mbit/s) are paced between chunks at
/// `1.5× pace.rate()` so keyframe bursts do not overflow Cloudflare's proxy buffer and collapse
/// TCP cwnd. Normal `<= 24 KiB` P-frames, narrow `< 2 Mbit/s` links, JPEG, and datagrams have zero
/// pacing delay.
const PACE_FRAME_THRESHOLD: u32 = 24 * 1024;
/// Minimum bitrate at which inter-chunk keyframe pacing activates (matches the 4 KiB narrow-link
/// threshold so weak-link paths incur zero extra pacing delay).
const PACE_MIN_RATE_BPS: u32 = 2_000_000;
/// Upper bound on a single paced chunk delay so a sudden rate drop cannot stall chunk flushing.
const PACE_MAX_CHUNK_DELAY: Duration = Duration::from_millis(15);

fn pace_chunk_delay(bytes: usize, rate_bps: u32) -> Duration {
    if bytes == 0 || rate_bps < PACE_MIN_RATE_BPS {
        return Duration::ZERO;
    }
    // 1.5x pace.rate(): bytes * 8 bits/byte * 2 / (3 * rate_bps) seconds.
    let denom = u128::from(rate_bps) * 3;
    let nanos = (bytes as u128) * 16_000_000_000 / denom;
    let delay = Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX));
    delay.min(PACE_MAX_CHUNK_DELAY)
}

/// Adaptive media chunk size for the TCP stream: keeps 4 KiB chunks below 2 Mbit/s so weak-link
/// `ReceiveProgress` and audio interleaving never regress, and scales up to 16 KiB / 32 KiB on
/// healthy links to slash Noise seals, WebSocket masks, and TLS flushes.
fn stream_chunk_payload(bits_per_second: u32) -> usize {
    if bits_per_second >= 6_000_000 {
        32_768
    } else if bits_per_second >= 2_000_000 {
        16_384
    } else {
        4_096
    }
}

/// How many outbox messages to seal per writer batch: 1 at narrow rates so sound and applied-audio
/// updates stay responsive behind a slow socket, up to [`WRITE_BATCH`] on healthy paths.
fn writer_batch_limit(bits_per_second: u32) -> usize {
    if bits_per_second < 2_000_000 {
        1
    } else {
        WRITE_BATCH
    }
}

/// The screen a host shares with a guest. A host has one, started before any link is offered,
/// and every method runs on the desktop's own thread.
pub trait SharedDesktop: Send + 'static {
    /// A guest was admitted.
    fn begin(&mut self) -> Result<(), DesktopFault>;
    /// The newest picture captured since this last gave one, or `None` when it gave the newest
    /// already or none is ready: a still screen gives none. A session asks for it only while it
    /// sends JPEG. A video source's [`VideoSource::latch`] does not take a picture from it: the
    /// two each see every newest picture.
    fn picture(&mut self) -> Result<Option<Picture>, DesktopFault>;
    /// One pointer from a guest that was granted input, in pixels of the last picture the
    /// guest was sent, whose size is `size`. A guest that was not granted input never
    /// reaches this.
    fn point(&mut self, pointer: Pointer, size: (u16, u16)) -> Result<(), DesktopFault>;
    /// The guest's session ended.
    fn end(&mut self);
    /// The video source of the session that just began, or `None` for a desktop that encodes
    /// no video: its guests are offered no codec and sent JPEG only. Asked once a session, right
    /// after [`begin`](Self::begin); the source is dropped when the session ends or its video
    /// fails.
    fn video(&mut self) -> Option<Box<dyn VideoSource>> {
        None
    }
    /// The sound feed of the session about to begin (from [`sound_feed`]), or `None` for a
    /// desktop that shares no sound. Asked only for a guest whose link was minted with sound
    /// (`rdx host guest --audio`), once a session, right before [`begin`](Self::begin), so that a
    /// desktop whose capture takes sound with the picture starts both together; a guest of any
    /// other link is never offered sound, and its desktop captures none for it. The desktop keeps
    /// the feed's sender while the session lasts and drops it at [`end`](Self::end), or at once
    /// when it refuses the begin, which no `end` follows.
    fn sound(&mut self) -> Option<SoundFeed> {
        None
    }
    /// Optional host-side receiver for reverse viewer-to-host microphone audio (`MicRequest`,
    /// `MicState`, `MicAudio`). Asked once per session right before [`begin`](Self::begin), only
    /// when the link was minted with `mic: true` and `Control::Input` (or Web Connect allows host
    /// mic). When `Some`, the session advertises [`rdx_guest::OFFERS_EXT_MICROPHONE`].
    fn mic(&mut self) -> Option<MicFeed> {
        None
    }
    /// A wake for the session that just began, which the desktop calls whenever its newest frame
    /// changes, for [`picture`](Self::picture) and its video source alike. Handed over once a
    /// session, after [`video`](Self::video). Once a desktop has woken a session, the session
    /// looks for a new picture only when woken, so a still screen costs nothing; a desktop that
    /// keeps no wake is looked at every 40 ms.
    fn watch(&mut self, _wake: FrameWake) {}
    /// What the session did on its video path, said once for a session that began, on the
    /// desktop thread, after the session ended: it may come before or after [`end`](Self::end).
    /// A desktop logs it or ignores it. It is queued without waiting, so a desktop whose queue
    /// is full when the session ends is not told. Linux's guest-link host keeps this default: it
    /// runs inside the CLI command, whose output is the user's.
    fn summary(&mut self, _summary: &SessionSummary) {}
    /// Whether this desktop applies a guest's keys ([`key`](Self::key)). Asked once a session,
    /// on the desktop thread, right after a [`begin`](Self::begin) that succeeded, as
    /// [`video`](Self::video) is. A session offers its guest keys ([`rdx_guest::OFFERS_KEYS`])
    /// only when this says yes, the guest was granted input and the session's pipe lets that
    /// guest use keys (Web Connect's does, and so does a guest link's). A guest that sends a key
    /// it was not offered ends its session as damaged, so a desktop that says no is never sent
    /// one.
    fn applies_keys(&self) -> bool {
        false
    }
    /// One key from a guest that was offered keys, by its HID usage, and whether it went down,
    /// came up or repeats. Keys reach this in the order the guest sent them, in that order too
    /// among its pointers, movements and wheel steps, need no picture sent first, are never
    /// added into a movement, and none is dropped while the session lasts; one queued by a
    /// session that has ended is dropped. When a session ends, every key its guest still holds
    /// is let go here with [`KeyTransition::Up`] before [`end`](Self::end), after its held
    /// buttons come up and the keys that are not modifiers first. That let-go can be withdrawn
    /// before it reaches the screen (a Mac's mailbox takes back the asks still queued at `end`),
    /// so a desktop also lets go at `end`, on its own, of every key it holds down, as it does a
    /// held button. A fault ends the session as a pointer's does. The default does nothing and
    /// is never reached: a session offers keys only to a desktop whose
    /// [`applies_keys`](Self::applies_keys) says yes.
    fn key(&mut self, _key: PhysicalKey, _transition: KeyTransition) -> Result<(), DesktopFault> {
        Ok(())
    }
    /// Whether this desktop applies a guest's button sets, movement and wheel
    /// ([`pointer`](Self::pointer), [`motion`](Self::motion), [`wheel`](Self::wheel)). Asked once
    /// a session, on the desktop thread, right after a [`begin`](Self::begin) that succeeded, as
    /// [`video`](Self::video) is. A session offers its guest the pointer
    /// ([`rdx_guest::OFFERS_POINTER`]) only when this says yes and the guest was granted input,
    /// and a guest that sends any of the three without that offer ends its session as damaged.
    /// A desktop that says yes is handed every pointer through `pointer`, the older pointer of
    /// the native guests and older pages too, with its one button as the primary, and never
    /// [`point`](Self::point).
    fn applies_pointer(&self) -> bool {
        false
    }
    /// One pointer, in pixels of the last picture the guest was sent, whose size is `size`, and
    /// the whole set of buttons the guest holds after it: the desktop works out each press and
    /// release from the set it was last handed. Pointers, movements and wheel steps reach a
    /// desktop in the order the guest sent them, only once the guest was sent a picture, and none
    /// is dropped while the session lasts; one queued by a session that has ended is dropped.
    /// When a session ends with a button held, every button is let go with a
    /// [`motion`](Self::motion) of nothing and no buttons, before its held keys are let go and
    /// before [`end`](Self::end). A fault ends the session as a pointer's does. The default
    /// refuses, and is never reached: only a desktop whose
    /// [`applies_pointer`](Self::applies_pointer) says yes is handed one.
    fn pointer(&mut self, _pointer: ButtonPointer, _size: (u16, u16)) -> Result<(), DesktopFault> {
        Err(DesktopFault::Failed)
    }
    /// A relative movement in the guest's counts, then the whole set of buttons held after it,
    /// in the order and under the rules of [`pointer`](Self::pointer). Within
    /// [`rdx_guest::MAX_MOTION`] on each axis, as a `Motion` always is: what the session added
    /// together while the desktop was behind comes as several, of the same buttons, whose sum is
    /// what the guest sent. The default refuses, and is never reached.
    fn motion(&mut self, _motion: Motion) -> Result<(), DesktopFault> {
        Err(DesktopFault::Failed)
    }
    /// Wheel steps in pixels at the desktop's current cursor, in the order and under the rules
    /// of [`pointer`](Self::pointer). The default refuses, and is never reached.
    fn wheel(&mut self, _wheel: Wheel) -> Result<(), DesktopFault> {
        Err(DesktopFault::Failed)
    }
    /// Called about every 40 ms while a session whose guest was granted input runs, whether or
    /// not the session asks for pictures or can send anything, so that a desktop can keep
    /// what lets it drive the screen alive without a picture to hang it on. Never for a guest
    /// that was not granted input, and never waits: a tick the desktop thread has not taken yet
    /// is not followed by another, and one of a session that ended is dropped.
    fn tick(&mut self) {}
    /// Optional hook run at the start of the service's worker threads (`rdx-guest-links` and
    /// `rdx-guest-desktop`) to configure interactive OS scheduling (e.g. macOS User Interactive QoS).
    fn thread_hook(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        None
    }
    /// Optional lightweight non-blocking input handle returned right after [`begin`](Self::begin)
    /// when this desktop can apply pointer, motion, wheel, and key input directly from the
    /// session's async task without waiting behind video capture/scaling/encoding on
    /// `rdx-guest-desktop`. Only `point`, `pointer`, `motion`, `wheel`, `key`, `withdraw_input`,
    /// and `end` are called on the returned handle.
    fn input_channel(&mut self) -> Option<Box<dyn SharedDesktop>> {
        None
    }
    /// Withdraws queued unapplied input on a direct input handle before session exit posts its
    /// button/key release events, so prior presses do not linger and releases stay queued.
    fn withdraw_input(&mut self) {}
    /// Optional feed of host cursor shape updates (from [`cursor_feed`]) for 0 ms local OS cursor
    /// rendering. Asked once a session, right after [`begin`](Self::begin). When `Some`, the
    /// session advertises [`rdx_guest::OFFERS_EXT_CURSOR`] and calls
    /// [`set_cursor_visible`](Self::set_cursor_visible) with `false` only after the viewer opts
    /// into [`rdx_guest::CursorMode::Local`].
    fn cursor(&mut self) -> Option<CursorFeed> {
        None
    }
    /// Controls whether captured frames draw the host OS cursor (`true` = drawn, the default;
    /// `false` = suppressed while the viewer renders a local OS cursor). Always restored to `true`
    /// on session end.
    fn set_cursor_visible(&mut self, _visible: bool) {}
    /// Called every 40 ms while the viewer has local OS cursor active so desktops without their own
    /// main-thread timer (such as Windows) can sample the OS cursor and publish to [`CursorSender`].
    fn cursor_tick(&mut self) {}
    /// Optional safe socket tuner hook called with each newly connected outbound TCP socket's raw
    /// fd before the TLS handshake (e.g., macOS `TCP_NOTSENT_LOWAT`), keeping `rdx-guest-link`
    /// `#![forbid(unsafe_code)]`.
    #[cfg(unix)]
    fn tcp_socket_hook(&self) -> Option<Arc<dyn Fn(std::os::fd::RawFd) + Send + Sync>> {
        None
    }
}

/// A desktop's video for one session: it encodes the desktop's own newest frame at the size and in
/// the codec the session asks for, on the desktop's own thread, where it was made. None of its
/// methods may wait on the session.
pub trait VideoSource: 'static {
    /// The codecs it encodes, as offer bits ([`Codec::bit`]). Bits the session does not know are
    /// ignored, and a source with none it knows is dropped.
    fn codecs(&self) -> u8;
    /// Takes the desktop's newest frame as the one the next [`submit`](Self::submit) codes, and
    /// says its size and whether it is new: captured since the previous latch. It keeps the frame
    /// it latched when nothing newer came, and gives `Ok(None)` before the first frame.
    fn latch(&mut self) -> Result<Option<Latched>, VideoFault>;
    /// When the desktop had the frame the last `latch` latched, on this process's monotonic
    /// clock; `None` when the source cannot say, and then no age is counted for its frames. The
    /// moment differs by platform: on a Mac it is when the capture handed the frame over; on
    /// Windows it is the desktop's own present time of the frame (DXGI's `LastPresentTime`),
    /// which is earlier than a hand-over, so a Windows frame's age reads longer by that gap.
    fn captured_at(&self) -> Option<Instant> {
        None
    }
    /// Starts encoding the latched frame. Exactly one submission may be outstanding.
    fn submit(&mut self, size: (u16, u16), codec: VideoCodec, key: bool) -> Result<(), VideoFault>;
    /// Takes the outstanding submission's result without waiting.
    fn poll(&mut self) -> VideoPoll;
    /// Installs the coalesced wake called when an outstanding submission may have changed.
    fn watch_output(&mut self, _wake: FrameWake) {}
    /// The rate the session wants from the next frame on: called before the first frame it asks
    /// for and whenever its pace changes the rate, always before a [`submit`](Self::submit). A
    /// source that ignores it keeps its own rate, and the session's window still holds what it
    /// sends.
    fn set_rate(&mut self, _rate: VideoRate) {}
}

/// What a nonblocking video poll found.
pub enum VideoPoll {
    Pending,
    Dropped,
    Frame(VideoFrame),
    Failed,
}

/// The newest frame a [`VideoSource`] latched: its size as captured, and whether it was captured
/// since the latch before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Latched {
    pub width: u16,
    pub height: u16,
    pub is_new: bool,
}

/// A rate a session asks of its video source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoRate {
    pub bits_per_second: u32,
    pub frames_per_second: u32,
    pub max_qp: u8,
}

/// A frame a source encoded, in Annex B: each NAL unit after a start code, a key frame's
/// parameter sets before its slices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    pub key: bool,
    pub annex_b: Vec<u8>,
}

/// Why a video source made no frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoFault {
    /// The source cannot go on, and is dropped: the frame due and every one after go as JPEG.
    /// A screen that no longer serves the guest says so through [`SharedDesktop::picture`],
    /// which the session asks for that frame.
    Failed,
}

/// A desktop's word that its newest frame changed, callable from any thread. It never blocks.
#[derive(Clone)]
pub struct FrameWake(Arc<dyn Fn() + Send + Sync>);

impl FrameWake {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(wake))
    }

    pub fn frame(&self) {
        (self.0)();
    }
}

/// The sound a desktop shares with one session, read by the session on its own task, and
/// whether its guest has said it listens, its quality level, and its Opus profile (stereo vs
/// narrow-link 24–32 kbit/s mono + DTX).
pub struct SoundFeed(
    mpsc::Receiver<Sound>,
    Arc<AtomicBool>,
    Arc<AtomicU8>,
    Arc<AtomicU8>,
);

/// The desktop's end of a [`SoundFeed`]. Dropping it ends the sound, never the session.
#[derive(Clone)]
pub struct SoundSender(
    mpsc::Sender<Sound>,
    Arc<AtomicBool>,
    Arc<AtomicU8>,
    Arc<AtomicU8>,
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundQuality {
    Full,
    Reduced,
    Paused,
}

/// Opus encoding profile selected by the session's shared audio/video bandwidth budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundOpusProfile {
    /// Full-rate stereo Opus (48 kHz).
    FullStereo,
    /// Reduced-rate stereo Opus (1–4 Mbit/s links).
    ReducedStereo,
    /// Narrow-link mono Opus with DTX enabled (24–32 kbit/s below 1 Mbit/s).
    NarrowMonoDtx { bitrate_bps: u32 },
}

impl SoundOpusProfile {
    fn encode(self) -> u8 {
        match self {
            Self::FullStereo => 0,
            Self::ReducedStereo => 1,
            Self::NarrowMonoDtx { .. } => 2,
        }
    }

    fn decode(code: u8) -> Self {
        match code {
            1 => Self::ReducedStereo,
            2 => Self::NarrowMonoDtx {
                bitrate_bps: NARROW_SOUND_BITRATE,
            },
            _ => Self::FullStereo,
        }
    }
}

impl SoundQuality {
    fn reported(self) -> QualityAudio {
        match self {
            Self::Full => QualityAudio::Full,
            Self::Reduced => QualityAudio::Reduced,
            Self::Paused => QualityAudio::Paused,
        }
    }
}

/// What became of a packet a desktop sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundSent {
    Taken,
    /// The feed held [`SOUND_QUEUE`] packets: this one was dropped.
    Dropped,
    /// The session is over.
    Gone,
}

impl SoundSender {
    /// Whether the session's guest has said it listens. Until it does, the session drops every
    /// packet, so a desktop may leave its sound unencoded; once it does, it listens until the
    /// session ends.
    pub fn is_listening(&self) -> bool {
        self.1.load(Ordering::Acquire)
    }

    pub fn quality(&self) -> SoundQuality {
        match self.2.load(Ordering::Acquire) {
            1 => SoundQuality::Reduced,
            2 => SoundQuality::Paused,
            _ => SoundQuality::Full,
        }
    }

    /// Opus profile (stereo vs narrow-link 24–32 kbit/s mono + DTX) for the current link budget.
    pub fn opus_profile(&self) -> SoundOpusProfile {
        SoundOpusProfile::decode(self.3.load(Ordering::Acquire))
    }

    /// Whether Opus discontinuous transmission (DTX) should be enabled on the guest sound encoder.
    pub fn dtx_enabled(&self) -> bool {
        matches!(self.opus_profile(), SoundOpusProfile::NarrowMonoDtx { .. })
    }

    /// Hands the session one packet. It never waits.
    pub fn send(&self, sound: Sound) -> SoundSent {
        match self.0.try_send(sound) {
            Ok(()) => SoundSent::Taken,
            Err(TrySendError::Full(_)) => SoundSent::Dropped,
            Err(TrySendError::Closed(_)) => SoundSent::Gone,
        }
    }
}

/// A feed for one session's sound, and the sender its desktop keeps.
pub fn sound_feed() -> (SoundSender, SoundFeed) {
    let (sender, receiver) = mpsc::channel(SOUND_QUEUE);
    let listens = Arc::new(AtomicBool::new(false));
    let quality = Arc::new(AtomicU8::new(0));
    let profile = Arc::new(AtomicU8::new(0));
    (
        SoundSender(
            sender,
            Arc::clone(&listens),
            Arc::clone(&quality),
            Arc::clone(&profile),
        ),
        SoundFeed(receiver, listens, quality, profile),
    )
}

impl SoundFeed {
    fn set_quality(&self, quality: SoundQuality) {
        let code = match quality {
            SoundQuality::Full => 0,
            SoundQuality::Reduced => 1,
            SoundQuality::Paused => 2,
        };
        self.2.store(code, Ordering::Release);
    }

    fn set_profile(&self, profile: SoundOpusProfile) {
        self.3.store(profile.encode(), Ordering::Release);
    }

    fn quality(&self) -> SoundQuality {
        match self.2.load(Ordering::Acquire) {
            1 => SoundQuality::Reduced,
            2 => SoundQuality::Paused,
            _ => SoundQuality::Full,
        }
    }

    fn profile(&self) -> SoundOpusProfile {
        SoundOpusProfile::decode(self.3.load(Ordering::Acquire))
    }
}

fn sound_profile(settings: Settings, pace: &Pace) -> SoundOpusProfile {
    let rate = pace.rate();
    if !settings.reduce_audio || rate.bits_per_second >= 4_000_000 {
        SoundOpusProfile::FullStereo
    } else if rate.bits_per_second < 1_000_000 {
        SoundOpusProfile::NarrowMonoDtx {
            bitrate_bps: NARROW_SOUND_BITRATE,
        }
    } else {
        SoundOpusProfile::ReducedStereo
    }
}

fn sound_wire_budget_bps(
    profile: SoundOpusProfile,
    on_datagrams: bool,
    audio_redundant: bool,
) -> u32 {
    let opus_bps = match profile {
        SoundOpusProfile::FullStereo => FULL_SOUND_BITRATE,
        SoundOpusProfile::ReducedStereo => REDUCED_SOUND_BITRATE,
        SoundOpusProfile::NarrowMonoDtx { bitrate_bps } => bitrate_bps,
    };
    // Bundled [seq-1, seq] carries two tag-11 frames inside one encrypted AUDIO datagram.
    let (copies, transport_overhead) = match (on_datagrams, audio_redundant) {
        (false, _) => (1, STREAM_SOUND_OVERHEAD_BYTES),
        (true, true) => (2, DATAGRAM_OVERHEAD_BYTES),
        (true, false) => (1, DATAGRAM_OVERHEAD_BYTES),
    };
    opus_bps.saturating_mul(copies).saturating_add(
        (SOUND_TAG11_HEADER_BYTES * copies + transport_overhead)
            .saturating_mul(SOUND_PACKETS_PER_SEC * 8),
    )
}

/// Computes the encoder target video bitrate from the link rate `total_bps` after reserving
/// realistic encrypted wire audio (`active_sound`), active datagram control wire (`PING`,
/// `VIDEO_RETX`, `INPUT_ACK`), and datagram shard expansion (`MIN_M = 2`, 48 B/shard framing,
/// 16 B frame prefix, and average half-shard tail padding), while keeping a sane floor so video
/// never starves to zero on narrow links.
fn encoder_video_bitrate_bps(
    total_bps: u32,
    fps: u32,
    active_sound: Option<SoundOpusProfile>,
    lane_ask: LaneAsk,
) -> u32 {
    let on_datagrams = lane_ask.parity_permille.is_some();
    let audio_bps = active_sound.map_or(0, |profile| {
        sound_wire_budget_bps(profile, on_datagrams, lane_ask.audio_redundant)
    });
    let control_bps = if on_datagrams {
        lane_ask.control_wire_bps.min(total_bps / 4)
    } else {
        0
    };
    let floor = MIN_VIDEO_ENCODER_BPS.min(total_bps);
    let video_wire_bps = total_bps
        .saturating_sub(audio_bps)
        .saturating_sub(control_bps);
    if let (Some(parity_permille), Some(datagram_size)) =
        (lane_ask.parity_permille, lane_ask.datagram_size)
    {
        let d = u64::from(datagram_size).max(DATAGRAM_SHARD_OVERHEAD_BYTES + 1);
        let s = d - DATAGRAM_SHARD_OVERHEAD_BYTES;
        let vw = u64::from(video_wire_bps);
        let fps_u64 = u64::from(fps.max(1));
        let prop_bps =
            vw.saturating_mul(s).saturating_mul(1000) / d.saturating_mul(1000 + parity_permille);
        let min_m_wire_bps = DATAGRAM_MIN_PARITY_SHARDS
            .saturating_mul(d)
            .saturating_mul(fps_u64)
            .saturating_mul(8);
        let min_m_bps = vw.saturating_sub(min_m_wire_bps).saturating_mul(s) / d;
        let pad_bps = (rdx_guest::datagram::PREFIX_LEN as u64 + s / 2)
            .saturating_mul(fps_u64)
            .saturating_mul(8);
        let encoder_bps = prop_bps.min(min_m_bps).saturating_sub(pad_bps);
        u32::try_from(encoder_bps).unwrap_or(u32::MAX).max(floor)
    } else {
        video_wire_bps.max(floor)
    }
}

fn is_narrow_proxied_keyframe_path(
    is_proxied: bool,
    on_datagrams: bool,
    lane_is_leaving: bool,
    pace_bps: u32,
    manual: bool,
) -> bool {
    is_proxied
        && (!on_datagrams || lane_is_leaving)
        && pace_bps < PACE_MIN_RATE_BPS
        && (!manual || lane_is_leaving)
}

/// Tightens a single mid-session keyframe's QP and bitrate budget on narrow (`< 2 Mbit/s`)
/// proxied TCP paths so replacement IDRs (tier drops, fallback `F'`, tab return, decoder reset)
/// stay compact and do not bury 4 KiB audio/cursor interleaving inside proxy buffers.
fn apply_narrow_proxied_keyframe_rate(rate: VideoRate) -> VideoRate {
    let floor = MIN_VIDEO_ENCODER_BPS.min(rate.bits_per_second);
    let tightened = u32::try_from(u64::from(rate.bits_per_second) * 2 / 3)
        .unwrap_or(rate.bits_per_second)
        .max(floor);
    VideoRate {
        bits_per_second: tightened,
        frames_per_second: rate.frames_per_second,
        max_qp: rate.max_qp.max(pace::NARROW_KEYFRAME_MAX_QP),
    }
}

fn sound_quality(settings: Settings, pace: &Pace) -> SoundQuality {
    let rate = pace.rate();
    if pace.is_stalled() && !pace.is_on_datagrams() {
        SoundQuality::Paused
    } else if !settings.reduce_audio {
        SoundQuality::Full
    } else if rate.bits_per_second < 1_000_000 && !pace.sound_recovered() {
        SoundQuality::Paused
    } else if rate.bits_per_second < 4_000_000 {
        SoundQuality::Reduced
    } else {
        SoundQuality::Full
    }
}

/// Host-side receiver for reverse viewer-to-host microphone signaling and audio on one guest or
/// Web Connect session. Methods run on the session task and must not block.
pub trait MicSink: Send + 'static {
    /// Handles a viewer's `MicRequest` (tag 36). Returns `Some(state)` to send a `MicState`
    /// reply (tag 37) immediately; `Active` enables datagram `0x31` acceptance on the lane.
    fn on_request(&mut self, request: MicRequest) -> Option<MicState>;
    /// Handles one deduplicated viewer-to-host mono Opus frame (stream tag 38 or datagram `0x31`).
    fn on_audio(&mut self, audio: MicAudio);
    /// Called once when the session ends so the host can flush/mute its virtual microphone sink.
    fn end(&mut self) {}
}

/// Host-side microphone attachment returned by [`SharedDesktop::mic`] for one session.
pub struct MicFeed {
    handler: Box<dyn MicSink>,
    states: Option<mpsc::Receiver<MicState>>,
}

impl MicFeed {
    pub fn new(handler: Box<dyn MicSink>) -> Self {
        Self {
            handler,
            states: None,
        }
    }

    /// Attaches an asynchronous `MicState` update channel (e.g. host toggled mic off or virtual
    /// mic driver errored mid-session) alongside the request/audio handler.
    pub fn with_states(handler: Box<dyn MicSink>, states: mpsc::Receiver<MicState>) -> Self {
        Self {
            handler,
            states: Some(states),
        }
    }
}

/// Deduplicates viewer-to-host `MicAudio` packets across stream tag 38 <-> datagram `0x31`
/// transitions while tolerating UDP reordering within a 64-frame sliding window.
#[derive(Default)]
struct MicDedupe {
    highest: Option<u32>,
    seen_mask: u64,
    last_reset: Option<(u32, u64)>,
}

impl MicDedupe {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn in_window_seen(&self, seq: u32) -> bool {
        let Some(highest) = self.highest else {
            return false;
        };
        let diff = seq.wrapping_sub(highest) as i32;
        if diff > 0 {
            return false;
        }
        let age = diff.unsigned_abs();
        age < 64 && (self.seen_mask & (1u64 << age)) != 0
    }

    fn accept(&mut self, audio: &MicAudio) -> bool {
        if audio.reset {
            if let Some((last_seq, last_capture_us)) = self.last_reset {
                if audio.capture_us < last_capture_us {
                    return false;
                }
                if audio.capture_us == last_capture_us
                    && audio.seq == last_seq
                    && self.in_window_seen(audio.seq)
                {
                    return false;
                }
            }
            self.highest = Some(audio.seq);
            self.seen_mask = 1;
            self.last_reset = Some((audio.seq, audio.capture_us));
            return true;
        }
        let Some(highest) = self.highest else {
            self.highest = Some(audio.seq);
            self.seen_mask = 1;
            return true;
        };
        let diff = audio.seq.wrapping_sub(highest) as i32;
        if diff == 0 {
            return false;
        }
        if diff > 0 {
            let shift = diff as u32;
            self.seen_mask = if shift >= 64 {
                1
            } else {
                (self.seen_mask << shift) | 1
            };
            self.highest = Some(audio.seq);
            true
        } else {
            let age = diff.unsigned_abs();
            if age >= 64 || (self.seen_mask & (1u64 << age)) != 0 {
                return false;
            }
            self.seen_mask |= 1u64 << age;
            true
        }
    }
}

/// Why the screen does not serve the guest it was serving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopFault {
    /// The screen can no longer be captured or driven.
    Failed,
    /// The host was taken for one of its owner's own sessions. The screen is not failed.
    OwnerSession,
}

/// How an admitted session ended. A guest that left and a link that ended are not faults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEnd {
    GuestLeft,
    Stale,
    LinkOff,
    LinkExpired,
    ScreenFailed,
    /// A frame from the guest did not open or did not decode.
    Damaged,
    /// The host was taken for one of its owner's own sessions, which comes before a guest.
    OwnerSession,
    /// The service stopped.
    HostStopped,
}

impl SessionEnd {
    pub fn is_fault(self) -> bool {
        matches!(self, Self::ScreenFailed | Self::Damaged)
    }
}

enum Command {
    /// A session begins: its shots, the wake its desktop is handed, whether its link carries
    /// sound, and whether its link allows reverse viewer-to-host microphone audio.
    Begin(mpsc::Sender<Shot>, mpsc::Sender<()>, bool, bool),
    /// A picture, framed with this number if it is sent, and sent even unchanged when
    /// `refresh` is set. `video` is set while the guest has chosen a video codec.
    Shoot {
        frame: u32,
        refresh: bool,
        video: Option<VideoAsk>,
        quality: Quality,
    },
    Point(Pointer, (u16, u16)),
    /// A key from a guest that was offered keys.
    Key(Key),
    /// A pointer and its buttons, for a desktop that applies them.
    Pointer(ButtonPointer, (u16, u16)),
    /// A movement, for a desktop that applies the pointer: one the guest sent, or several of the
    /// same buttons that waited added together, which may be past `MAX_MOTION`.
    Motion(Movement),
    Wheel(Wheel),
    /// The session's tick, for a desktop whose guest was granted input.
    Tick,
    /// Toggle host OS cursor visibility in captured frames (`false` once viewer opts into local
    /// cursor; restored to `true` on remote mode or session end).
    CursorVisible(bool),
    /// Periodic 40 ms cursor sample tick while local cursor mode is active.
    CursorTick,
    /// Look at the stop flag and the session again. One may be dropped when the queue is
    /// full, since a full queue is read to the end, and looked at again, anyway.
    Wake,
    /// What a session that ended did, for its desktop's [`SharedDesktop::summary`]. Queued
    /// without waiting: a full queue loses it, and the desktop is not told.
    Summary(Box<SessionSummary>),
}

/// A movement on its way to the desktop thread, on each axis the sum of what the guest sent, and
/// the buttons held after it.
#[derive(Debug, Clone, Copy)]
struct Movement {
    dx: i32,
    dy: i32,
    buttons: Buttons,
}

#[derive(Clone, Copy)]
struct Quality {
    settings: Settings,
    serial: Option<u16>,
    viewport: Option<GuestViewport>,
}

impl Default for Quality {
    fn default() -> Self {
        Self {
            settings: Settings::guest_default(),
            serial: None,
            viewport: None,
        }
    }
}

impl Quality {
    fn effective_scale(self, native: (u16, u16)) -> u16 {
        if self.settings.manual {
            return self.settings.scale_permille;
        }
        match self.viewport {
            Some(vp) => self.settings.scale_permille.min(fit_scale(native, vp)),
            None => self.settings.scale_permille,
        }
    }
}

/// The scale, in thousandths of `native`, matching the browser page's `fitScale`
/// (`page/quality.js:13-18`, `page/guest.js:232-238`) so frame 0 is encoded at the exact
/// fitted resolution the page would request once it learns `native`.
fn fit_scale(native: (u16, u16), vp: GuestViewport) -> u16 {
    if native.0 == 0 || native.1 == 0 || vp.width == 0 || vp.height == 0 || vp.dpr_permille == 0 {
        return 1000;
    }
    let nw = f64::from(native.0);
    let nh = f64::from(native.1);
    let scale = (f64::from(vp.width) / nw).min(f64::from(vp.height) / nh);
    let density = f64::from(vp.dpr_permille) / 1000.0;
    let shown_w = (nw * scale).round() * density;
    let shown_h = (nh * scale).round() * density;
    if !(shown_w > 0.0 && shown_h > 0.0) {
        return 1000;
    }
    let needed = ((shown_w * 1000.0 / nw).max(shown_h * 1000.0 / nh)).ceil();
    if !needed.is_finite() || needed <= 0.0 {
        return 1000;
    }
    let needed = needed.min(1000.0) as u16;
    let stepped = needed.div_ceil(50) * 50;
    stepped.clamp(100, 1000)
}

/// Applies the initial viewport's display refresh rate to Automatic quality's frame-rate limit
/// (matching `page/quality.js`'s `frameLimit`).
fn effective_max_fps(settings: Settings, viewport: Option<GuestViewport>) -> u8 {
    if settings.manual {
        return settings.max_fps;
    }
    match viewport.map(|vp| vp.display_rate).filter(|&rate| rate != 0) {
        None => settings.max_fps,
        Some(rate) if settings.max_fps == 0 => rate,
        Some(rate) => settings.max_fps.min(rate),
    }
}

/// Automatic quality settings after applying the initial viewport's fitted scale (once `native`
/// is known) and display refresh rate; Manual is never narrowed by the viewport.
fn effective_settings(
    settings: Settings,
    viewport: Option<GuestViewport>,
    native: Option<(u16, u16)>,
) -> Settings {
    if settings.manual {
        return settings;
    }
    let max_fps = effective_max_fps(settings, viewport);
    let scale_permille = match (viewport, native) {
        (Some(vp), Some(native)) => settings.scale_permille.min(fit_scale(native, vp)),
        _ => settings.scale_permille,
    };
    Settings {
        scale_permille,
        max_fps,
        ..settings
    }
}

/// What a session whose guest chose a video codec asks of the next picture.
#[derive(Debug, Clone, Copy)]
struct VideoAsk {
    /// The codec the guest chose last.
    codec: VideoCodec,
    /// The guest chose a video codec since the last picture was asked for, so the next video
    /// frame is a key frame.
    key: bool,
    /// The picture last changed less than [`SETTLE`] ago, so an unchanged one is encoded again.
    settling: bool,
    /// The rate the source is asked to encode at from this frame on.
    rate: VideoRate,
    /// Whether mid-session keyframes on this narrow (`< 2 Mbit/s`) proxied TCP path should apply
    /// bounded keyframe QP/size discipline without changing steady-state P-frame rate or
    /// `QualityState`.
    narrow_keyframe: bool,
}

enum Shot {
    /// The desktop began the session: the guest sees the screen from here on. `codecs` are the
    /// known codecs of the video source the desktop gave it, none without one, `sound` its
    /// sound feed, `pointer` whether it applies the pointer's buttons, movement and wheel, and
    /// `keys` whether it applies keys.
    Begun {
        codecs: u8,
        sound: Option<SoundFeed>,
        mic: Option<MicFeed>,
        cursor: Option<CursorFeed>,
        pointer: bool,
        keys: bool,
        input_channel: Option<Box<dyn SharedDesktop>>,
    },
    Frame {
        native: (u16, u16),
        size: (u16, u16),
        /// Compressed JPEG payload (chunked on the session task) or empty for video frames.
        jpeg: Vec<u8>,
        /// A video frame's codec and its access unit as the source made it, which is chunked on
        /// the session task only when routed over TCP (skipped on datagrams); none and empty for JPEG.
        codec: Option<VideoCodec>,
        access_unit: Vec<u8>,
        payload_bytes: u32,
        /// The picture differs from the last one sent, or the frame is a video key frame: the
        /// guest's settling starts at either.
        changed: bool,
        is_video: bool,
        is_key: bool,
        /// From the source's submission to its frame, for a video frame.
        encoded_in: Option<Duration>,
        fps: u8,
        bitrate_kbps: u32,
        quality_serial: Option<u16>,
        /// When the frame's picture was captured and its encode submitted, for a video frame of
        /// a picture new to the guest from a source that says when it captured.
        aged: Option<Aged>,
    },
    /// No frame. `is_due` when one is still owed that no new picture will wake the session for:
    /// a frame the encoder dropped.
    Nothing {
        is_due: bool,
    },
    /// The picture was tried and is too large to send at any quality. The session counts the
    /// attempt as it counts a frame, so the refresh does not try it again at once.
    Skipped,
    /// The source encoded the picture in `bytes`, past the wire's `MAX_VIDEO`: it was not sent,
    /// the picture stays unsent, and the next frame, of the newest picture latched then, must
    /// start the stream as a key frame, since a frame that is not one would refer to a frame the
    /// guest never had. The source is kept.
    Oversized {
        bytes: usize,
    },
    Fault(DesktopFault),
}

#[derive(Clone)]
pub(crate) struct DesktopWorker {
    commands: mpsc::Sender<Command>,
    stopping: Arc<AtomicBool>,
    /// A tick waits in the queue: set as one is sent, cleared as the desktop thread takes it.
    ticking: Arc<AtomicBool>,
    /// A cursor sample tick waits in the queue: coalesced like `ticking`.
    cursor_ticking: Arc<AtomicBool>,
}

impl DesktopWorker {
    pub(crate) fn start(desktop: Box<dyn SharedDesktop>) -> io::Result<(Self, JoinHandle<()>)> {
        let (commands, receiver) = mpsc::channel(COMMANDS);
        let output_wake = commands.downgrade();
        let stopping = Arc::new(AtomicBool::new(false));
        let ticking = Arc::new(AtomicBool::new(false));
        let cursor_ticking = Arc::new(AtomicBool::new(false));
        let flags = (
            Arc::clone(&stopping),
            Arc::clone(&ticking),
            Arc::clone(&cursor_ticking),
        );
        let hook = desktop.thread_hook();
        let thread = std::thread::Builder::new()
            .name("rdx-guest-desktop".into())
            .spawn(move || {
                if let Some(hook) = hook {
                    hook();
                }
                run_desktop(
                    desktop,
                    receiver,
                    output_wake,
                    (&flags.0, &flags.1, &flags.2),
                );
            })?;
        let worker = Self {
            commands,
            stopping,
            ticking,
            cursor_ticking,
        };
        Ok((worker, thread))
    }

    /// Asks the desktop thread to end any session and drop the desktop. It never waits: the
    /// flag is read before every command, and the wake is needed only when the queue is empty,
    /// which is when it has room.
    pub(crate) fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
        let _ = self.commands.try_send(Command::Wake);
    }

    /// Sends the desktop thread a tick unless one waits for it already, so that a desktop that is
    /// behind does not find its queue full of ticks. It never waits.
    fn tick(&self) {
        if self.ticking.swap(true, Ordering::AcqRel) {
            return;
        }
        if self.commands.try_send(Command::Tick).is_err() {
            self.ticking.store(false, Ordering::Release);
        }
    }

    /// Sends the desktop thread a cursor sample tick unless one waits for it already. Never waits.
    fn cursor_tick(&self) {
        if self.cursor_ticking.swap(true, Ordering::AcqRel) {
            return;
        }
        if self.commands.try_send(Command::CursorTick).is_err() {
            self.cursor_ticking.store(false, Ordering::Release);
        }
    }
}

/// The session the desktop thread is running, the buttons and the keys its guest holds down
/// there, the last picture the desktop gave it, and its video source while it has one.
struct Running {
    shots: mpsc::Sender<Shot>,
    held: Option<(Pointer, (u16, u16))>,
    /// The buttons the guest holds on a desktop that applies the pointer, as last handed to its
    /// `pointer` or `motion`: held from the moment one is handed on, so a call that faults still
    /// leaves them to come up in `finish`.
    buttons: Buttons,
    /// The keys the guest holds: a down or a repeat holds one, an up lets it go.
    keys: BTreeSet<PhysicalKey>,
    /// The last picture the desktop gave, as it gave it. A desktop hands each picture over once
    /// and gives none while the screen is still, so a JPEG frame due on a still screen is made
    /// of it.
    kept: Option<Picture>,
    /// The kept picture has not been sent yet: the guest shows an older one.
    unsent: bool,
    source: Option<Box<dyn VideoSource>>,
    /// The source latched a frame that has not been sent yet.
    video_unsent: bool,
    /// The guest chose a video codec and has not been sent a key frame since.
    key_owed: bool,
    /// The size and codec of the last key frame, which the frames after it share. None also once
    /// a frame was too large to send, since the frames after it would refer to it.
    keyed: Option<((u16, u16), VideoCodec)>,
    /// The rate the source was last asked for.
    rate: Option<VideoRate>,
    pending: Option<PendingShot>,
    /// Consecutive transient `VideoPoll::Failed` retries used since the last encoded video frame.
    video_retries: u8,
    /// Whether this session suppressed the host OS cursor in captured frames (`finish` always
    /// restores cursor visibility before `end`).
    cursor_hidden: bool,
}

struct PendingShot {
    frame: u32,
    native: (u16, u16),
    size: (u16, u16),
    codec: VideoCodec,
    starts_stream: bool,
    changed: bool,
    aged: Option<Aged>,
    rate: VideoRate,
    quality: Quality,
    /// When the source was handed the picture to encode.
    submitted: Instant,
}

fn run_desktop(
    mut desktop: Box<dyn SharedDesktop>,
    mut commands: mpsc::Receiver<Command>,
    output_wake: mpsc::WeakSender<Command>,
    (stopping, ticking, cursor_ticking): (&AtomicBool, &AtomicBool, &AtomicBool),
) {
    let mut running: Option<Running> = None;
    loop {
        if stopping.load(Ordering::Acquire) {
            break;
        }
        if running.as_ref().is_some_and(|run| run.shots.is_closed()) {
            finish(desktop.as_mut(), &mut running);
        }
        if let Some(run) = running.as_mut() {
            publish_video(desktop.as_mut(), run);
        }
        let command = match commands.try_recv() {
            Ok(command) => command,
            Err(TryRecvError::Disconnected) => break,
            Err(TryRecvError::Empty) if running.as_ref().is_some_and(|r| r.pending.is_some()) => {
                std::thread::park_timeout(std::time::Duration::from_millis(1));
                continue;
            }
            Err(TryRecvError::Empty) => match commands.blocking_recv() {
                Some(command) => command,
                None => break,
            },
        };
        if stopping.load(Ordering::Acquire) {
            break;
        }
        match command {
            Command::Begin(shots, wake, has_sound, has_mic) => {
                finish(desktop.as_mut(), &mut running);
                // Asked before the begin, so a capture that takes sound starts with the picture.
                // A feed whose begin is refused is let go before the refusal is said.
                let sound = if has_sound { desktop.sound() } else { None };
                let mic = if has_mic { desktop.mic() } else { None };
                // The session's channel is empty until it hears this, so the word fits.
                match desktop.begin() {
                    Ok(()) => {
                        let (source, codecs) = video_of(desktop.as_mut());
                        let cursor = desktop.cursor();
                        let keys = desktop.applies_keys();
                        let pointer = desktop.applies_pointer();
                        let input_channel = desktop.input_channel();
                        // A wake that finds one waiting already is the same word.
                        desktop.watch(FrameWake::new(move || {
                            let _ = wake.try_send(());
                        }));
                        let _ = shots.try_send(Shot::Begun {
                            codecs,
                            sound,
                            mic,
                            cursor,
                            keys,
                            pointer,
                            input_channel,
                        });
                        running = Some(Running {
                            shots,
                            held: None,
                            keys: BTreeSet::new(),
                            buttons: Buttons::NONE,
                            kept: None,
                            unsent: false,
                            source,
                            video_unsent: false,
                            key_owed: false,
                            keyed: None,
                            rate: None,
                            pending: None,
                            video_retries: 0,
                            cursor_hidden: false,
                        });
                        if let Some(run) = running.as_mut() {
                            let wake_commands = output_wake.clone();
                            let owner = std::thread::current();
                            if let Some(source) = run.source.as_mut() {
                                source.watch_output(FrameWake::new(move || {
                                    if let Some(commands) = wake_commands.upgrade() {
                                        let _ = commands.try_send(Command::Wake);
                                    }
                                    owner.unpark();
                                }));
                            }
                        }
                    }
                    Err(fault) => {
                        drop(sound);
                        drop(mic);
                        let _ = shots.try_send(Shot::Fault(fault));
                    }
                }
            }
            Command::Shoot {
                frame,
                refresh,
                video,
                quality,
            } => {
                // A session that has ended is not captured for.
                if let Some(run) = running.as_mut().filter(|run| !run.shots.is_closed()) {
                    if run.pending.is_none() {
                        if let Some(shot) =
                            shoot(desktop.as_mut(), run, frame, refresh, video, quality)
                        {
                            let _ = run.shots.blocking_send(shot);
                        }
                    }
                }
            }
            Command::Point(pointer, size) => {
                // A pointer queued by a session that has ended is dropped: access taken away
                // ends the session's effect now. Its held button still comes up in `finish`.
                if let Some(run) = running.as_mut().filter(|run| !run.shots.is_closed()) {
                    run.held = pointer.down.then_some((pointer, size));
                    if let Err(fault) = desktop.point(pointer, size) {
                        let _ = run.shots.try_send(Shot::Fault(fault));
                    }
                }
            }
            Command::Key(key) => {
                // Dropped once its session has ended, as a pointer is; a key it holds is still
                // let go in `finish`.
                if let Some(run) = running.as_mut().filter(|run| !run.shots.is_closed()) {
                    apply_key(desktop.as_mut(), run, key);
                }
            }
            // Each of the pointer's three is dropped once its session has ended, as a pointer
            // is; the buttons its guest holds still come up in `finish`.
            Command::Pointer(pointer, size) => {
                if let Some(run) = running.as_mut().filter(|run| !run.shots.is_closed()) {
                    run.buttons = pointer.buttons;
                    if let Err(fault) = desktop.pointer(pointer, size) {
                        let _ = run.shots.try_send(Shot::Fault(fault));
                    }
                }
            }
            Command::Motion(movement) => {
                if let Some(run) = running.as_mut().filter(|run| !run.shots.is_closed()) {
                    apply_motion(desktop.as_mut(), run, movement);
                }
            }
            Command::Wheel(wheel) => {
                if let Some(run) = running.as_mut().filter(|run| !run.shots.is_closed()) {
                    if let Err(fault) = desktop.wheel(wheel) {
                        let _ = run.shots.try_send(Shot::Fault(fault));
                    }
                }
            }
            // Taken, so the session may send the next; one of a session that has ended is
            // dropped.
            Command::Tick => {
                ticking.store(false, Ordering::Release);
                if running.as_ref().is_some_and(|run| !run.shots.is_closed()) {
                    desktop.tick();
                }
            }
            Command::CursorVisible(visible) => {
                if let Some(run) = running.as_mut().filter(|run| !run.shots.is_closed()) {
                    run.cursor_hidden = !visible;
                    desktop.set_cursor_visible(visible);
                    if !visible {
                        desktop.cursor_tick();
                    }
                }
            }
            Command::CursorTick => {
                cursor_ticking.store(false, Ordering::Release);
                if running
                    .as_ref()
                    .is_some_and(|run| !run.shots.is_closed() && run.cursor_hidden)
                {
                    desktop.cursor_tick();
                }
            }
            Command::Wake => {}
            Command::Summary(summary) => desktop.summary(&summary),
        }
    }
    finish(desktop.as_mut(), &mut running);
}

/// The desktop's video source for a session that just began, and the codecs of it the session
/// knows; none, and no source, when it knows none.
fn video_of(desktop: &mut dyn SharedDesktop) -> (Option<Box<dyn VideoSource>>, u8) {
    let source = desktop.video();
    let codecs = source
        .as_ref()
        .map_or(0, |source| source.codecs() & KNOWN_CODECS);
    if codecs == 0 {
        return (None, 0);
    }
    (source, codecs)
}

/// Hands the desktop one key of the running session, and keeps the keys its guest holds.
fn apply_key(desktop: &mut dyn SharedDesktop, run: &mut Running, key: Key) {
    match key.transition {
        KeyTransition::Down | KeyTransition::Repeat => {
            run.keys.insert(key.key);
        }
        KeyTransition::Up => {
            run.keys.remove(&key.key);
        }
    }
    if let Err(fault) = desktop.key(key.key, key.transition) {
        let _ = run.shots.try_send(Shot::Fault(fault));
    }
}

/// A movement of nothing with no buttons: every button comes up where the cursor is, and it does
/// not move.
const LET_GO: Motion = match Motion::new(0, 0, Buttons::NONE) {
    Some(motion) => motion,
    None => panic!("a movement of nothing is within MAX_MOTION"),
};

/// Hands the desktop one movement of the running session in pieces of at most `MAX_MOTION` each
/// way, whose sums are the movement's, every piece with its buttons: movements that waited are
/// added together only when they change no button, so no press or release moves within it. A
/// movement of nothing is one piece. A fault ends the session, so the pieces after it are not
/// handed on.
fn apply_motion(desktop: &mut dyn SharedDesktop, run: &mut Running, movement: Movement) {
    run.buttons = movement.buttons;
    let most = i32::from(MAX_MOTION);
    let (mut dx, mut dy) = (movement.dx, movement.dy);
    loop {
        let (x, y) = (dx.clamp(-most, most), dy.clamp(-most, most));
        dx -= x;
        dy -= y;
        let piece = i16::try_from(x)
            .ok()
            .zip(i16::try_from(y).ok())
            .and_then(|(x, y)| Motion::new(x, y, movement.buttons))
            .expect("a piece clamped to MAX_MOTION");
        if let Err(fault) = desktop.motion(piece) {
            let _ = run.shots.try_send(Shot::Fault(fault));
            return;
        }
        if (dx, dy) == (0, 0) {
            return;
        }
    }
}

/// Ends the running session: the buttons its guest still holds come up, then every key it holds
/// is let go, the keys that are not modifiers before the modifiers (the order
/// `rdx_input::Controller` lets go of keys in), then the desktop is told the session is over. On
/// a desktop that applies the pointer every button comes up at once where the cursor is
/// ([`LET_GO`]); on any other, its one button comes up at the last point the desktop was given
/// with it held.
fn finish(desktop: &mut dyn SharedDesktop, running: &mut Option<Running>) {
    let Some(run) = running.take() else {
        return;
    };
    if !run.buttons.is_empty() {
        let _ = desktop.motion(LET_GO);
    }
    if let Some((pointer, size)) = run.held {
        let up = Pointer {
            down: false,
            ..pointer
        };
        let _ = desktop.point(up, size);
    }
    let (modifiers, others): (Vec<_>, Vec<_>) =
        run.keys.into_iter().partition(|key| key.is_modifier());
    for key in others.into_iter().chain(modifiers) {
        let _ = desktop.key(key, KeyTransition::Up);
    }
    if run.cursor_hidden {
        desktop.set_cursor_visible(true);
    }
    desktop.end();
}

/// A frame due of the screen: in video while the guest chose a video codec and the session has
/// a source, in JPEG otherwise. A session whose source has gone is sent JPEG.
fn shoot(
    desktop: &mut dyn SharedDesktop,
    run: &mut Running,
    frame: u32,
    refresh: bool,
    video: Option<VideoAsk>,
    quality: Quality,
) -> Option<Shot> {
    match video.filter(|_| run.source.is_some()) {
        Some(ask) => shoot_video(desktop, run, frame, refresh, ask, quality),
        None => Some(shoot_jpeg(desktop, run, frame, refresh, quality)),
    }
}

/// A picture the same as the last one the session was sent, in size and pixels, is not
/// fitted, compressed or sent again unless `refresh` says it is due: the guest shows it
/// already. It is compared as the desktop gave it, so an unchanged screen costs no fitting. A
/// session's first picture is always sent.
///
/// A desktop hands each picture over once and gives none while the screen is still, so every
/// frame due without a new picture is made of the last one it gave.
fn shoot_jpeg(
    desktop: &mut dyn SharedDesktop,
    run: &mut Running,
    frame: u32,
    refresh: bool,
    quality: Quality,
) -> Shot {
    match desktop.picture() {
        Ok(Some(picture)) => keep(run, picture),
        Ok(None) => {}
        Err(fault) => return Shot::Fault(fault),
    }
    let changed = run.unsent;
    if !(changed || refresh) {
        return Shot::Nothing { is_due: false };
    }
    let Some(picture) = run.kept.as_ref() else {
        return Shot::Nothing { is_due: false };
    };
    let mut shot = prepare(picture, frame, quality);
    // Sent, or skipped as too large for JPEG, which it would be again: it is not tried again
    // until something else makes a frame due.
    run.unsent = false;
    if let Shot::Frame { changed: sent, .. } = &mut shot {
        *sent = changed;
    }
    shot
}

/// The source's newest frame, fitted to [`MAX_VIDEO_SIDE`] with even sides and encoded when it is
/// new, the refresh is due, it settles ([`SETTLE`]) or a key frame is owed, which a guest that
/// could not decode asks for whether or not the screen changes. The frame is a key frame when
/// one is owed and when its size or codec is not the last key frame's, since the frames after a
/// key frame share both. A frame the source dropped stays unsent and is encoded again at the
/// next ask. A frame must start the stream when it is the first in its size and codec, or the
/// first after a frame too large for the wire, which was not sent ([`finish_video`]). A source
/// that fails, or answers a frame that must start the stream with one that is not a key frame, is
/// dropped, and the frame due goes as JPEG, as does a frame too thin for two pixels on a side. A
/// key frame asked for only because the guest asked may come back as a frame that is not one; the
/// key frame stays owed.
fn shoot_video(
    desktop: &mut dyn SharedDesktop,
    run: &mut Running,
    frame: u32,
    refresh: bool,
    ask: VideoAsk,
    quality: Quality,
) -> Option<Shot> {
    // The session forgot the guest's ask for a key frame when it asked for this picture, so it
    // is owed from here even when the source has no frame now.
    if ask.key {
        run.key_owed = true;
    }
    let Some(source) = run.source.as_mut() else {
        return Some(shoot_jpeg(desktop, run, frame, refresh, quality));
    };
    // Before its first frame a source has nothing to latch; that frame wakes the session.
    let latched = match source.latch() {
        Ok(Some(latched)) => latched,
        Ok(None) => return Some(Shot::Nothing { is_due: false }),
        Err(VideoFault::Failed) => return Some(video_failed(desktop, run, frame, quality)),
    };
    run.video_unsent |= latched.is_new;
    let changed = run.video_unsent;
    if !(changed || refresh || ask.settling || run.key_owed) {
        return Some(Shot::Nothing { is_due: false });
    }
    let Some(size) = video_size(
        (latched.width, latched.height),
        quality.effective_scale((latched.width, latched.height)),
    ) else {
        // No key frame can be made of it, and the JPEG frame sent here is what the guest is
        // owed: a key frame still owed would make the same frame due on every tick.
        run.key_owed = false;
        run.video_unsent = false;
        return Some(shoot_jpeg(desktop, run, frame, true, quality));
    };
    let starts_stream = run.keyed != Some((size, ask.codec));
    let key = run.key_owed || starts_stream;
    let encode_rate = if key && run.keyed.is_some() && ask.narrow_keyframe {
        apply_narrow_proxied_keyframe_rate(ask.rate)
    } else {
        ask.rate
    };
    if run.rate != Some(encode_rate) {
        source.set_rate(encode_rate);
        run.rate = Some(encode_rate);
    }
    let captured = source.captured_at();
    let submitted = Instant::now();
    if source.submit(size, ask.codec, key).is_err() {
        return Some(video_failed(desktop, run, frame, quality));
    }
    // Only a picture new to the guest has a capture to be old since; a re-encode of one it has is
    // not counted.
    let aged = captured.filter(|_| changed).map(|captured| Aged {
        captured,
        submitted,
    });
    run.pending = Some(PendingShot {
        frame,
        native: (latched.width, latched.height),
        size,
        codec: ask.codec,
        starts_stream,
        changed,
        aged,
        rate: ask.rate,
        quality,
        submitted,
    });
    None
}

fn publish_video(desktop: &mut dyn SharedDesktop, run: &mut Running) {
    let Some(pending) = run.pending.take() else {
        return;
    };
    let polled = run.source.as_mut().map(|source| source.poll());
    let shot = match polled {
        Some(VideoPoll::Pending) => {
            run.pending = Some(pending);
            return;
        }
        Some(VideoPoll::Dropped) => Shot::Nothing { is_due: true },
        Some(VideoPoll::Frame(encoded)) => {
            let encoded_in = pending.submitted.elapsed();
            run.video_retries = 0;
            finish_video(desktop, run, pending, encoded, encoded_in)
        }
        Some(VideoPoll::Failed) => {
            // Allow one transient encoder reset/retry (e.g. macOS VideoToolbox watchdog during
            // sleep/wake or display mode switch) before permanently trapping the session in JPEG.
            // Return `Shot::Nothing { is_due: true }` so the next `shoot_video` re-latches and
            // recomputes `size` (critical if a display shrank) with a fresh `submitted` timestamp.
            if run.video_retries == 0 {
                run.video_retries = 1;
                run.key_owed = true;
                run.keyed = None;
                run.video_unsent = true;
                Shot::Nothing { is_due: true }
            } else {
                video_failed(desktop, run, pending.frame, pending.quality)
            }
        }
        None => video_failed(desktop, run, pending.frame, pending.quality),
    };
    if !run.shots.is_closed() {
        let _ = run.shots.blocking_send(shot);
    }
}

/// The shot of a frame the source encoded: validated for the wire (chunked on the session task
/// only when routed over TCP, skipped for datagrams), or [`Shot::Oversized`] for one longer than
/// the wire carries. That one keeps the source, leaves the picture unsent and breaks the encoder's
/// chain: the guest never had the frame the source's next frames refer to, so the next frame
/// starts the stream again, as a stream's first does, and a source that answers it with one that
/// is not a key frame has failed.
fn finish_video(
    desktop: &mut dyn SharedDesktop,
    run: &mut Running,
    pending: PendingShot,
    encoded: VideoFrame,
    encoded_in: Duration,
) -> Shot {
    if encoded.annex_b.len() > MAX_VIDEO {
        run.key_owed = true;
        run.video_unsent = true;
        run.keyed = None;
        return Shot::Oversized {
            bytes: encoded.annex_b.len(),
        };
    }
    // A frame that must start the stream and is not a key frame would be refused by the guest,
    // which reads a new codec only from a key frame: the source has failed.
    if encoded.annex_b.is_empty()
        || pending.size.0 == 0
        || pending.size.1 == 0
        || pending.frame == 0
        || (pending.starts_stream && !encoded.key)
    {
        return video_failed(desktop, run, pending.frame, pending.quality);
    }
    if encoded.key {
        run.key_owed = false;
        run.keyed = Some((pending.size, pending.codec));
    }
    run.video_unsent = false;
    Shot::Frame {
        native: pending.native,
        size: pending.size,
        jpeg: Vec::new(),
        codec: Some(pending.codec),
        payload_bytes: encoded.annex_b.len() as u32,
        access_unit: encoded.annex_b,
        changed: encoded.key || pending.changed,
        is_video: true,
        is_key: encoded.key,
        encoded_in: Some(encoded_in),
        fps: u8::try_from(pending.rate.frames_per_second.clamp(1, MAX_VIDEO_FPS))
            .unwrap_or(u8::MAX),
        bitrate_kbps: pending.rate.bits_per_second / 1000,
        quality_serial: pending.quality.serial,
        aged: pending.aged,
    }
}

/// Drops a source that failed, and sends the frame due as JPEG of the screen now, as every frame
/// after it. A screen that failed says so here, through `picture`.
fn video_failed(
    desktop: &mut dyn SharedDesktop,
    run: &mut Running,
    frame: u32,
    quality: Quality,
) -> Shot {
    run.source = None;
    shoot_jpeg(desktop, run, frame, true, quality)
}

/// Keeps a picture the desktop gave, unsent unless it is the one kept already.
fn keep(run: &mut Running, picture: Picture) {
    if run.kept.as_ref() != Some(&picture) {
        run.kept = Some(picture);
        run.unsent = true;
    }
}

/// Whether a picture's pixels are as many as its size says, which a desktop that gave one
/// with none or with others is at fault for.
fn is_whole(picture: &Picture) -> bool {
    let pixels = usize::from(picture.width) * usize::from(picture.height) * 4;
    pixels != 0 && picture.rgba.len() == pixels
}

/// Fits a picture to [`JPEG_LONG_EDGE`] and compresses it, on the desktop thread. The size of the
/// frame is the fitted size, the pixels a guest points in. A picture whose pixels do not match
/// its size is the desktop's fault; one still above `MAX_JPEG` at the lower quality is skipped.
fn prepare(picture: &Picture, frame: u32, quality: Quality) -> Shot {
    let (width, height) = (picture.width, picture.height);
    if !is_whole(picture) {
        return Shot::Fault(DesktopFault::Failed);
    }
    let requested = quality.effective_scale((width, height));
    let requested_edge = u32::from(width.max(height)) * u32::from(requested) / 1000;
    let size = fitted(
        width,
        height,
        u16::try_from(requested_edge.max(1))
            .unwrap_or(u16::MAX)
            .min(JPEG_LONG_EDGE),
    );
    let rgba = downscale(&picture.rgba, (width, height), size);
    let mut jpeg = None;
    let first_quality = if quality.settings.manual {
        JPEG_PRIORITY_QUALITY[usize::from(quality.settings.priority.min(4))]
    } else {
        JPEG_DEFAULT_QUALITY
    };
    for jpeg_quality in [first_quality, JPEG_FALLBACK_QUALITY] {
        match compress(&rgba, size, jpeg_quality) {
            Some(bytes) if bytes.len() <= MAX_JPEG => {
                jpeg = Some(bytes);
                break;
            }
            Some(_) => {}
            None => return Shot::Fault(DesktopFault::Failed),
        }
    }
    let Some(jpeg) = jpeg else {
        return Shot::Skipped;
    };
    if size.0 == 0 || size.1 == 0 || frame == 0 || jpeg.is_empty() || jpeg.len() > MAX_JPEG {
        return Shot::Fault(DesktopFault::Failed);
    }
    let payload_bytes = jpeg.len() as u32;
    Shot::Frame {
        native: (width, height),
        size,
        jpeg,
        codec: None,
        access_unit: Vec::new(),
        payload_bytes,
        changed: false,
        is_video: false,
        is_key: false,
        encoded_in: None,
        fps: if quality.settings.max_fps == 0 {
            25
        } else {
            quality.settings.max_fps.min(25)
        },
        bitrate_kbps: 0,
        quality_serial: quality.serial,
        aged: None,
    }
}

/// The size a video picture of a screen of `native` size is sent at when `scale_permille` of it
/// is asked for: fitted, within [`MAX_VIDEO_SIDE`], and even. `None` when no even size is left,
/// and a JPEG frame is sent instead.
fn video_size(native: (u16, u16), scale_permille: u16) -> Option<(u16, u16)> {
    let long_edge = u32::from(native.0.max(native.1)) * u32::from(scale_permille) / 1000;
    let size = fitted(
        native.0,
        native.1,
        u16::try_from(long_edge.max(1))
            .unwrap_or(u16::MAX)
            .min(MAX_VIDEO_SIDE),
    );
    even((size.0.max(2).min(native.0), size.1.max(2).min(native.1)))
}

/// A fitted size rounded down to even sides, as H.264's 4:2:0 needs, or `None` when a side
/// would be empty.
fn even((width, height): (u16, u16)) -> Option<(u16, u16)> {
    let size = (width & !1, height & !1);
    (size.0 > 0 && size.1 > 0).then_some(size)
}

fn fitted(width: u16, height: u16, long_edge: u16) -> (u16, u16) {
    let long = u32::from(width.max(height));
    if long <= u32::from(long_edge) {
        return (width, height);
    }
    let scale = |side: u16| {
        let side = (u32::from(side) * u32::from(long_edge) / long).max(1);
        u16::try_from(side).expect("no larger than the long edge")
    };
    (scale(width), scale(height))
}

fn effective_max_qp(settings: Settings, rate: VideoRate) -> u8 {
    let manual = [44, 40, 36, 32, 28][usize::from(settings.priority.min(4))];
    if settings.manual {
        manual
    } else {
        rate.max_qp
    }
}

/// `picture` scaled down to `size` as the session scales its JPEG pictures, for a video source
/// that encodes CPU pixels. `None` for a picture whose pixels are not as many as its size says,
/// and for a size that is empty or larger than the picture on either side.
pub fn scaled(picture: &Picture, size: (u16, u16)) -> Option<Picture> {
    let fits = size.0 > 0 && size.1 > 0 && size.0 <= picture.width && size.1 <= picture.height;
    if !fits || !is_whole(picture) {
        return None;
    }
    Some(Picture {
        width: size.0,
        height: size.1,
        rgba: downscale(&picture.rgba, (picture.width, picture.height), size),
    })
}

/// Each output pixel is the mean of the source pixels it covers.
fn downscale(rgba: &[u8], from: (u16, u16), to: (u16, u16)) -> Vec<u8> {
    if from == to {
        return rgba.to_vec();
    }
    let (sw, sh) = (usize::from(from.0), usize::from(from.1));
    let (dw, dh) = (usize::from(to.0), usize::from(to.1));
    let mut out = Vec::with_capacity(dw * dh * 4);
    for y in 0..dh {
        let rows = (y * sh / dh)..((y + 1) * sh / dh).max(y * sh / dh + 1).min(sh);
        for x in 0..dw {
            let columns = (x * sw / dw)..((x + 1) * sw / dw).max(x * sw / dw + 1).min(sw);
            let mut sum = [0u32; 4];
            let mut count = 0u32;
            for row in rows.clone() {
                for column in columns.clone() {
                    let at = (row * sw + column) * 4;
                    for (total, byte) in sum.iter_mut().zip(&rgba[at..at + 4]) {
                        *total += u32::from(*byte);
                    }
                    count += 1;
                }
            }
            out.extend(sum.map(|total| (total / count) as u8));
        }
    }
    out
}

fn compress(rgba: &[u8], size: (u16, u16), quality: u8) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    jpeg_encoder::Encoder::new(&mut bytes, quality)
        .encode(rgba, size.0, size.1, jpeg_encoder::ColorType::Rgba)
        .ok()?;
    Some(bytes)
}

/// Why a session the handshake let in never showed its guest the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotBegun {
    /// The desktop refused: the host is held for one of its owner's own sessions.
    OwnerSession,
    /// The desktop refused, or could not be asked: the screen cannot be captured.
    ScreenFailed,
    /// The link ended while the begin was asked or answered.
    Ended(EndReason),
}

/// Runs one session the handshake let in. `on_begun` runs once the desktop has begun it, and
/// not before: a begin the desktop refuses or still holds when the link ends is no session. It
/// is told whether the guest is offered sound, which only a link minted with `sound` and a
/// desktop that gave a feed for it allow.
/// A pointer is handed to the desktop only when the guest was granted input and has been sent
/// a picture to point at, and none is dropped while the session lasts: while the desktop's
/// queue is full, what the guest sends for it waits in order, movements of the same buttons
/// added together, and the guest's next message is not read unless all that waits is such a
/// movement ([`ToDesktop`]). What the session still has queued when it ends is dropped. A
/// desktop that applies the pointer's buttons, movement and wheel offers them to a guest that
/// was granted input, and any of them when they were not offered ends the session as damaged.
/// The guest is read while a frame is being written to it, and the session's pace ([`pace`])
/// says how many frames may be unshown; a shown for a frame not sent, or at or below the last
/// it said, ends the session as damaged. A desktop that gave the session
/// a video source or a sound feed offers its guest the source's codecs and sound before any
/// frame, and the guest's choice and listen are read in turn too: a choice of a codec not
/// offered, any choice when nothing was, and a listen when sound was not offered or a second
/// listen, end the session as damaged. A desktop that applies keys offers them to a guest that
/// was granted input when the pipe lets it use keys ([`GuestPipe::keys`]); a key is handed on
/// as a pointer is, in order and never dropped while the session lasts, but needs no picture
/// sent first, and a key when keys were not offered ends the session as damaged.
///
/// A guest link's session is lent its link's datagram record (`lane`): once begun it opens a
/// datagram lane when the relay offers one, and its video and sound may leave the stream for
/// datagrams while the stream stays the session (`datagram`). A Web Connect session has none.
pub(crate) async fn share(
    pipe: &mut GuestPipe,
    desktop: &DesktopWorker,
    sound: bool,
    mic: bool,
    owner_session: &crate::OwnerGate,
    (path, lane): (Option<PathSeed>, Option<LaneLend<'_>>),
    on_begun: impl FnOnce(bool),
) -> Result<(SessionEnd, PathSeed), NotBegun> {
    let (sender, mut shots) = mpsc::channel(2);
    // One wake waiting is as good as many.
    let (wake, wakes) = mpsc::channel(1);
    let mut ending = pipe.watch();
    // Defense-in-depth: never ask the desktop for a mic sink unless the guest holds input.
    let mic_allowed = mic && pipe.input();
    let asked = Command::Begin(sender, wake, sound, mic_allowed);
    let Begun {
        codecs,
        sound,
        mic,
        cursor,
        pointer: applies_pointer,
        keys: applies_keys,
        input_channel,
    } = match begin(&mut ending, desktop, asked, &mut shots).await {
        Ok(begun) => begun,
        Err(not) => {
            // The desktop thread ends a session whose side has gone; the wake makes it look
            // now.
            drop(shots);
            let _ = desktop.commands.try_send(Command::Wake);
            return Err(not);
        }
    };
    on_begun(sound.is_some());
    let offers_pointer = applies_pointer && pipe.input();
    let offers_keys = applies_keys && pipe.input() && pipe.keys();
    let bits = codecs
        | if sound.is_some() { OFFERS_SOUND } else { 0 }
        | if offers_pointer { OFFERS_POINTER } else { 0 }
        | if offers_keys { OFFERS_KEYS } else { 0 }
        | OFFERS_QUALITY
        | OFFERS_RECEIVE_PROGRESS;
    let offer = Some(bits);
    let media = FromDesktop {
        shots,
        wakes,
        sound,
        mic,
        cursor,
        input_channel: input_channel.map(DirectSessionInput::new),
    };
    Ok(run(
        pipe,
        desktop,
        &mut ending,
        media,
        offer,
        owner_session,
        (path, lane),
    )
    .await)
}

struct Begun {
    codecs: u8,
    sound: Option<SoundFeed>,
    mic: Option<MicFeed>,
    cursor: Option<CursorFeed>,
    pointer: bool,
    keys: bool,
    input_channel: Option<Box<dyn SharedDesktop>>,
}

/// Asks the desktop to begin and waits for its answer: the codecs of the video source it gave
/// the session, its sound feed, whether it applies the pointer, whether it applies keys, and an
/// optional non-blocking direct input handle. Neither the queue nor the answer holds the seat
/// past the deadline or the off flag.
async fn begin(
    ending: &mut LinkWatch,
    desktop: &DesktopWorker,
    asked: Command,
    shots: &mut mpsc::Receiver<Shot>,
) -> Result<Begun, NotBegun> {
    tokio::select! {
        biased;
        reason = ending.ended() => return Err(NotBegun::Ended(reason)),
        sent = desktop.commands.send(asked) => {
            if sent.is_err() {
                return Err(NotBegun::ScreenFailed);
            }
        }
    }
    let answer = tokio::select! {
        biased;
        reason = ending.ended() => return Err(NotBegun::Ended(reason)),
        answer = shots.recv() => answer,
    };
    match answer {
        Some(Shot::Begun {
            codecs,
            sound,
            mic,
            cursor,
            pointer,
            keys,
            input_channel,
        }) => Ok(Begun {
            codecs,
            sound,
            mic,
            cursor,
            pointer,
            keys,
            input_channel,
        }),
        Some(Shot::Fault(DesktopFault::OwnerSession)) => Err(NotBegun::OwnerSession),
        _ => Err(NotBegun::ScreenFailed),
    }
}

/// Direct non-blocking input state owned by the session task when the desktop provided an
/// `input_channel`, bypassing `rdx-guest-desktop` video work completely.
struct DirectSessionInput {
    desktop: Box<dyn SharedDesktop>,
    held: Option<(Pointer, (u16, u16))>,
    buttons: Buttons,
    keys: BTreeSet<PhysicalKey>,
    finished: bool,
}

impl DirectSessionInput {
    fn new(desktop: Box<dyn SharedDesktop>) -> Self {
        Self {
            desktop,
            held: None,
            buttons: Buttons::NONE,
            keys: BTreeSet::new(),
            finished: false,
        }
    }

    fn point(&mut self, pointer: Pointer, size: (u16, u16)) -> Result<(), DesktopFault> {
        self.held = pointer.down.then_some((pointer, size));
        self.desktop.point(pointer, size)
    }

    fn pointer(&mut self, pointer: ButtonPointer, size: (u16, u16)) -> Result<(), DesktopFault> {
        self.buttons = pointer.buttons;
        self.desktop.pointer(pointer, size)
    }

    fn motion(&mut self, motion: Motion) -> Result<(), DesktopFault> {
        self.buttons = motion.buttons();
        self.desktop.motion(motion)
    }

    fn wheel(&mut self, wheel: Wheel) -> Result<(), DesktopFault> {
        self.desktop.wheel(wheel)
    }

    fn key(&mut self, key: Key) -> Result<(), DesktopFault> {
        match key.transition {
            KeyTransition::Down | KeyTransition::Repeat => {
                self.keys.insert(key.key);
            }
            KeyTransition::Up => {
                self.keys.remove(&key.key);
            }
        }
        self.desktop.key(key.key, key.transition)
    }

    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        // Withdraw any queued unapplied presses/motion BEFORE posting release events so releases
        // stay queued for immediate delivery and never collide with queue bounds.
        self.desktop.withdraw_input();
        if !self.buttons.is_empty() {
            let _ = self.desktop.motion(LET_GO);
            self.buttons = Buttons::NONE;
        }
        if let Some((pointer, size)) = self.held.take() {
            let up = Pointer {
                down: false,
                ..pointer
            };
            let _ = self.desktop.point(up, size);
        }
        let keys = std::mem::take(&mut self.keys);
        let (modifiers, others): (Vec<_>, Vec<_>) = keys.into_iter().partition(|k| k.is_modifier());
        for key in others.into_iter().chain(modifiers) {
            let _ = self.desktop.key(key, KeyTransition::Up);
        }
        self.desktop.end();
    }
}

impl Drop for DirectSessionInput {
    fn drop(&mut self) {
        self.finish();
    }
}

/// What a begun session hears from its desktop: its shots, its wakes, its sound, its cursor feed,
/// and its optional direct input handle.
struct FromDesktop {
    shots: mpsc::Receiver<Shot>,
    wakes: mpsc::Receiver<()>,
    sound: Option<SoundFeed>,
    mic: Option<MicFeed>,
    cursor: Option<CursorFeed>,
    input_channel: Option<DirectSessionInput>,
}

/// Serves a begun session. `offer` is what is offered its guest, `None` when its desktop has
/// neither a video source nor a sound feed.
async fn run(
    pipe: &mut GuestPipe,
    desktop: &DesktopWorker,
    ending: &mut LinkWatch,
    mut media: FromDesktop,
    offer: Option<u8>,
    owner_session: &crate::OwnerGate,
    (path, lane): (Option<PathSeed>, Option<LaneLend<'_>>),
) -> (SessionEnd, PathSeed) {
    let mut pace = Pace::new_for_route(path, pipe.route() == RelayRoute::Proxied);
    let mut sizer = Sizer::default();
    let mut tally = Tally::default();
    let mut lane = lane.map(SessionLane::new);
    let end = serve(
        pipe,
        desktop,
        ending,
        &mut media,
        offer,
        owner_session,
        (&mut pace, &mut sizer, &mut tally, lane.as_mut()),
    )
    .await;
    if let Some(direct) = media.input_channel.as_mut() {
        direct.finish();
    }
    if let Some(mic) = media.mic.as_mut() {
        mic.handler.end();
    }
    // The lane closes with the session; an attempt it ends counts on neither side (§9.4).
    if let Some(mut lane) = lane {
        tally.datagrams(lane.finish(ending.now().mono));
    }
    // The session is marked ended before its end is reported: the desktop thread drops every
    // pointer, movement, wheel step and key it queued from here on. The wake makes the desktop
    // thread's next command come now, and a full queue brings one soon anyway; a full queue
    // loses the summary too.
    drop(media);
    let mut summary = tally.summary(&pace, &sizer, Instant::now());
    summary.route = pipe.route();
    let _ = desktop
        .commands
        .try_send(Command::Summary(Box::new(summary)));
    let _ = desktop.commands.try_send(Command::Wake);
    (end, pace.path_seed())
}

struct OutMessage {
    bytes: Vec<u8>,
    /// Present on the last message of a stream frame so `Pace::handed_off` stamps the exact moment
    /// the frame left the outbox.
    handoff_frame: Option<u32>,
    /// Non-zero on chunks of a large (`> 24 KiB`) proxied TCP video frame so `serve` paces
    /// consecutive chunks at `1.5× pace.rate()` without delaying sound, cursor, or control.
    pace_bytes: usize,
}

impl OutMessage {
    fn plain(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            handoff_frame: None,
            pace_bytes: 0,
        }
    }
}

#[derive(Default)]
struct Outbox {
    texts: VecDeque<String>,
    sound: VecDeque<Vec<u8>>,
    /// Coalesced priority cursor update, sent ahead of video/JPEG chunks.
    cursor: Option<Vec<u8>>,
    /// Coalesced opt-in `PaceStats` snapshot, sent ahead of video/JPEG chunks without delaying them.
    pace_stats: Option<Vec<u8>>,
    frames: VecDeque<OutMessage>,
    /// Number of complete stream frames still waiting in `frames`.
    frames_pending: usize,
    applied_audio: Option<Vec<u8>>,
}

enum OutNext {
    Text(String),
    Binary(OutMessage),
}

impl Outbox {
    fn is_empty(&self) -> bool {
        self.texts.is_empty()
            && self.sound.is_empty()
            && self.cursor.is_none()
            && self.pace_stats.is_none()
            && self.frames.is_empty()
            && self.applied_audio.is_none()
    }

    /// Whether the next outgoing message is a paced video chunk that must respect `pace_until`.
    fn next_is_paced(&self) -> bool {
        self.texts.is_empty()
            && self.sound.is_empty()
            && self.cursor.is_none()
            && self.pace_stats.is_none()
            && self
                .frames
                .front()
                .is_some_and(|message| message.pace_bytes > 0)
    }

    fn push_control(&mut self, bytes: Vec<u8>) {
        self.frames.push_back(OutMessage::plain(bytes));
    }

    fn extend_control(&mut self, messages: impl IntoIterator<Item = Vec<u8>>) {
        for bytes in messages {
            self.push_control(bytes);
        }
    }

    fn push_frame(&mut self, frame: u32, messages: Vec<Vec<u8>>, paced: bool) {
        let len = messages.len();
        if len == 0 {
            return;
        }
        self.frames_pending += 1;
        for (index, bytes) in messages.into_iter().enumerate() {
            let handoff_frame = (index + 1 == len).then_some(frame);
            // Index 0 is the tiny 15-byte VIDEO header; pace payload chunks (index >= 1) when
            // multi-chunk pacing is active so header+chunk0 go out together without head delay.
            let pace_bytes = if paced && index > 0 { bytes.len() } else { 0 };
            self.frames.push_back(OutMessage {
                bytes,
                handoff_frame,
                pace_bytes,
            });
        }
    }

    fn next(&mut self) -> Option<OutNext> {
        if let Some(text) = self.texts.pop_front() {
            return Some(OutNext::Text(text));
        }
        if let Some(bytes) = self.sound.pop_front() {
            return Some(OutNext::Binary(OutMessage::plain(bytes)));
        }
        if let Some(bytes) = self.cursor.take() {
            return Some(OutNext::Binary(OutMessage::plain(bytes)));
        }
        if let Some(bytes) = self.pace_stats.take() {
            return Some(OutNext::Binary(OutMessage::plain(bytes)));
        }
        if let Some(message) = self.frames.pop_front() {
            if message.handoff_frame.is_some() {
                self.frames_pending = self.frames_pending.saturating_sub(1);
            }
            return Some(OutNext::Binary(message));
        }
        self.applied_audio
            .take()
            .map(|bytes| OutNext::Binary(OutMessage::plain(bytes)))
    }
}

enum OutWire {
    Binary(Vec<u8>),
    Text(String),
}

impl OutWire {
    fn len(&self) -> usize {
        match self {
            Self::Binary(bytes) => bytes.len(),
            Self::Text(text) => text.len(),
        }
    }
}

/// How long the host waits for a splice `probe` / `no-probe` reply before falling back to LAN-only
/// candidate gathering.
const PROBE_ASK_WAIT: Duration = Duration::from_millis(300);
/// How long the host waits for the guest's `P2pCandidates` after sending its own.
const REMOTE_CANDIDATES_WAIT: Duration = Duration::from_secs(4);

struct Gathered {
    socket: Arc<UdpSocket>,
    candidates: Vec<P2pCandidate>,
}

#[cfg(feature = "webrtc-p2p")]
struct PendingRtcOffer {
    attempt_id: u8,
    offer_sdp: String,
    candidates: Vec<String>,
}

enum P2pPhase {
    Idle,
    AwaitingProbe {
        attempt_id: u8,
        deadline: TimerInstant,
        remote: Option<P2pCandidates>,
        #[cfg(feature = "webrtc-p2p")]
        pending_rtc: Option<PendingRtcOffer>,
    },
    #[cfg(feature = "webrtc-p2p")]
    WebRtcReady,
    Gathering {
        attempt_id: u8,
        task: AsyncJoinHandle<Option<Gathered>>,
        remote: Option<P2pCandidates>,
    },
    AwaitingRemote {
        attempt_id: u8,
        socket: Arc<UdpSocket>,
        punch_keys: PunchKeys,
        deadline: TimerInstant,
    },
    Punching {
        attempt_id: u8,
        socket: Arc<UdpSocket>,
        punch_keys: PunchKeys,
        task: AsyncJoinHandle<Option<PunchOutcome>>,
    },
    #[cfg(feature = "webrtc-p2p")]
    WebRtcAnswering {
        attempt_id: u8,
        pending_candidates: Vec<String>,
        task: AsyncJoinHandle<Option<(crate::p2p_webrtc::WebRtcP2pSession, String)>>,
    },
    #[cfg(feature = "webrtc-p2p")]
    WebRtcConnecting {
        attempt_id: u8,
        candidates: crate::p2p_webrtc::WebRtcCandidateSender,
        task: AsyncJoinHandle<Option<crate::p2p_webrtc::WebRtcP2pSession>>,
    },
    Active,
    Failed,
}

impl P2pPhase {
    fn abort(&mut self) {
        match std::mem::replace(self, Self::Idle) {
            Self::Gathering { task, .. } => task.abort(),
            Self::Punching { task, .. } => task.abort(),
            #[cfg(feature = "webrtc-p2p")]
            Self::WebRtcAnswering { task, .. } => task.abort(),
            #[cfg(feature = "webrtc-p2p")]
            Self::WebRtcConnecting { task, .. } => task.abort(),
            _ => {}
        }
    }
}

enum P2pDone {
    Gathered(Option<Gathered>),
    Punched(Option<PunchOutcome>),
    #[cfg(feature = "webrtc-p2p")]
    WebRtcAnswered(Option<(crate::p2p_webrtc::WebRtcP2pSession, String)>),
    #[cfg(feature = "webrtc-p2p")]
    WebRtcOpened(Option<crate::p2p_webrtc::WebRtcP2pSession>),
}

/// Reflexive address discovery target returned by the relay on `probe?`.
#[derive(Clone)]
enum ProbeTarget {
    /// Authenticated demuxed relay probe (`probe` with token).
    Token { addr: String, token: AttachToken },
    /// Standard RFC 5389 STUN endpoint advertised on `no-probe` (`"stun"`).
    Stun { addr: String },
}

impl ProbeTarget {
    fn addr(&self) -> &str {
        match self {
            Self::Token { addr, .. } | Self::Stun { addr } => addr,
        }
    }
}

/// Bilateral Direct UDP P2P controller for one guest-link session.
///
/// Strictly enforces:
/// - Older/browser peers that never send `Media::P2pConsent` never receive Tag 26 or Tag 27.
/// - No UDP socket is bound, no splice probe is sent, and no candidates are gathered or sent
///   until BOTH `allow` (host) AND `guest_allow` (guest) are true.
/// - Revoking either side immediately aborts gathering/punching and tears down the Direct UDP
///   lane, reverting video cleanly to the relayed stream without dropping the session.
struct HostP2p {
    allow: Arc<AtomicBool>,
    include_loopback: bool,
    guest_seen: bool,
    guest_allow: bool,
    guest_can_probe: bool,
    announced_allow: Option<bool>,
    next_attempt_id: u8,
    #[cfg(feature = "webrtc-p2p")]
    webrtc_attempts: u8,
    #[cfg(feature = "webrtc-p2p")]
    last_probe: Option<ProbeTarget>,
    phase: P2pPhase,
}

#[cfg(feature = "webrtc-p2p")]
const MAX_WEBRTC_ATTEMPTS: u8 = 16;

/// Resolves `probe_addr` for `socket`'s address family and filters out non-public IPs unless
/// `allow_non_public` is `true` (loopback test/dev splice). Returns the verified `SocketAddr` so
/// the subsequent probe sends directly to it without re-resolving DNS.
async fn resolve_probe_target(
    socket: &UdpSocket,
    probe_addr: &str,
    allow_non_public: bool,
) -> Option<std::net::SocketAddr> {
    let local_is_v6 = socket.local_addr().ok()?.is_ipv6();
    tokio::net::lookup_host(probe_addr)
        .await
        .ok()?
        .find(|addr| {
            addr.is_ipv6() == local_is_v6
                && (allow_non_public || !crate::wire::is_non_public_ip(addr.ip()))
        })
}

/// Resolves `probe` and discovers the socket's reflexive address via either the authenticated
/// relay probe or RFC 5389 STUN, returning `(resolved_target, observed_reflexive_addr)`.
async fn run_probe(
    socket: &UdpSocket,
    probe: &ProbeTarget,
    allow_non_public: bool,
) -> Option<(std::net::SocketAddr, std::net::SocketAddr)> {
    let target = resolve_probe_target(socket, probe.addr(), allow_non_public).await?;
    let target_str = target.to_string();
    let observed = match probe {
        ProbeTarget::Token { token, .. } => probe_reflexive(socket, &target_str, token).await?,
        ProbeTarget::Stun { .. } => probe_stun(socket, &target_str).await?,
    };
    Some((target, observed))
}

impl Drop for HostP2p {
    fn drop(&mut self) {
        self.phase.abort();
    }
}

impl HostP2p {
    fn new(allow: Arc<AtomicBool>, include_loopback: bool) -> Self {
        Self {
            allow,
            include_loopback,
            guest_seen: false,
            guest_allow: false,
            guest_can_probe: false,
            announced_allow: None,
            next_attempt_id: 0,
            #[cfg(feature = "webrtc-p2p")]
            webrtc_attempts: 0,
            #[cfg(feature = "webrtc-p2p")]
            last_probe: None,
            phase: P2pPhase::Idle,
        }
    }

    fn on_guest_consent(
        &mut self,
        consent: P2pConsent,
        out: &mut Outbox,
        lane: &mut SessionLane<'_>,
        now: Instant,
        pace: &mut Pace,
    ) -> bool {
        self.guest_seen = true;
        self.guest_allow = consent.allow;
        self.guest_can_probe = consent.can_probe;
        self.sync(out, lane, now, pace)
    }

    fn is_bilateral(&self) -> bool {
        self.guest_allow && self.allow.load(Ordering::Acquire)
    }

    fn sync(
        &mut self,
        out: &mut Outbox,
        lane: &mut SessionLane<'_>,
        now: Instant,
        pace: &mut Pace,
    ) -> bool {
        if !self.guest_seen {
            return false;
        }
        let local_allow = self.allow.load(Ordering::Acquire);
        if self.announced_allow != Some(local_allow) {
            self.announced_allow = Some(local_allow);
            if let Ok(message) = encode(&Media::P2pConsent(P2pConsent {
                allow: local_allow,
                can_probe: true,
            })) {
                out.push_control(message);
            }
        }
        let bilateral = local_allow && self.guest_allow;
        if !bilateral {
            out.texts.clear();
            #[cfg(feature = "webrtc-p2p")]
            {
                self.last_probe = None;
            }
            if !matches!(self.phase, P2pPhase::Idle) {
                self.phase.abort();
                let (over, key_owed) = lane.revoke_direct_udp(now, pace);
                out.extend_control(over);
                return key_owed;
            }
            return false;
        }
        if matches!(self.phase, P2pPhase::Active) && !lane.is_direct() {
            self.on_lane_ended();
        }
        match &mut self.phase {
            P2pPhase::Idle => {
                let attempt_id = self.next_attempt_id;
                self.next_attempt_id = self.next_attempt_id.wrapping_add(1);
                out.texts.push_back(RelayText::ProbeAsk.text());
                self.phase = P2pPhase::AwaitingProbe {
                    attempt_id,
                    deadline: TimerInstant::now() + PROBE_ASK_WAIT,
                    remote: None,
                    #[cfg(feature = "webrtc-p2p")]
                    pending_rtc: None,
                };
            }
            P2pPhase::AwaitingProbe { deadline, .. } if TimerInstant::now() >= *deadline => {
                let P2pPhase::AwaitingProbe {
                    attempt_id,
                    remote,
                    #[cfg(feature = "webrtc-p2p")]
                    pending_rtc,
                    ..
                } = std::mem::replace(&mut self.phase, P2pPhase::Idle)
                else {
                    unreachable!();
                };
                self.finish_probe_wait(
                    attempt_id,
                    None,
                    remote,
                    #[cfg(feature = "webrtc-p2p")]
                    pending_rtc,
                );
            }
            P2pPhase::AwaitingRemote { deadline, .. } if TimerInstant::now() >= *deadline => {
                self.phase = P2pPhase::Failed;
            }
            _ => {}
        }
        false
    }

    fn on_probe_reply(&mut self, reply: ProbeReply) {
        if !matches!(self.phase, P2pPhase::AwaitingProbe { .. }) {
            return;
        }
        if !self.is_bilateral() {
            self.phase.abort();
            return;
        }
        let P2pPhase::AwaitingProbe {
            attempt_id,
            remote,
            #[cfg(feature = "webrtc-p2p")]
            pending_rtc,
            ..
        } = std::mem::replace(&mut self.phase, P2pPhase::Idle)
        else {
            unreachable!();
        };
        let probe = match reply {
            ProbeReply::Offered { addr, token } => Some(ProbeTarget::Token { addr, token }),
            ProbeReply::StunOnly { addr } => Some(ProbeTarget::Stun { addr }),
            ProbeReply::Unavailable => None,
        };
        #[cfg(feature = "webrtc-p2p")]
        {
            self.last_probe = probe.clone();
        }
        self.finish_probe_wait(
            attempt_id,
            probe,
            remote,
            #[cfg(feature = "webrtc-p2p")]
            pending_rtc,
        );
    }

    fn finish_probe_wait(
        &mut self,
        attempt_id: u8,
        probe: Option<ProbeTarget>,
        remote: Option<P2pCandidates>,
        #[cfg(feature = "webrtc-p2p")] pending_rtc: Option<PendingRtcOffer>,
    ) {
        #[cfg(feature = "webrtc-p2p")]
        if let Some(offer) = pending_rtc {
            self.start_webrtc_answering(offer.attempt_id, offer.offer_sdp, offer.candidates);
            return;
        }
        #[cfg(feature = "webrtc-p2p")]
        if !self.guest_can_probe {
            self.phase = P2pPhase::WebRtcReady;
            return;
        }
        if !self.guest_can_probe {
            self.phase = P2pPhase::Failed;
            return;
        }
        self.start_gathering(attempt_id, probe, remote);
    }

    fn start_gathering(
        &mut self,
        attempt_id: u8,
        probe: Option<ProbeTarget>,
        remote: Option<P2pCandidates>,
    ) {
        let include_loopback = self.include_loopback;
        let task = tokio::spawn(async move {
            let socket = Arc::new(UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok()?);
            let local_port = socket.local_addr().ok()?.port();
            let mut candidates = gather_lan_candidates(local_port, include_loopback);
            if let Some(probe) = probe {
                if let Some((_target, observed)) =
                    run_probe(&socket, &probe, include_loopback).await
                {
                    let candidate = P2pCandidate {
                        kind: P2pCandidateKind::Reflexive,
                        addr: observed,
                    };
                    if candidate.is_wire_valid()
                        && !candidates.iter().any(|c| c.addr == observed)
                        && candidates.len() < MAX_P2P_CANDIDATES
                    {
                        candidates.push(candidate);
                    }
                }
            }
            Some(Gathered { socket, candidates })
        });
        self.phase = P2pPhase::Gathering {
            attempt_id,
            task,
            remote,
        };
    }

    fn on_guest_candidates(&mut self, candidates: P2pCandidates) {
        if !self.is_bilateral() {
            return;
        }
        match &mut self.phase {
            P2pPhase::AwaitingProbe {
                attempt_id, remote, ..
            }
            | P2pPhase::Gathering {
                attempt_id, remote, ..
            } if candidates.attempt_id == *attempt_id => {
                *remote = Some(candidates);
            }
            P2pPhase::AwaitingRemote { attempt_id, .. } if candidates.attempt_id == *attempt_id => {
                let P2pPhase::AwaitingRemote {
                    attempt_id,
                    socket,
                    punch_keys,
                    ..
                } = std::mem::replace(&mut self.phase, P2pPhase::Idle)
                else {
                    unreachable!();
                };
                self.start_punching(attempt_id, socket, punch_keys, candidates.candidates);
            }
            _ => {}
        }
    }

    fn on_gathered(&mut self, gathered: Option<Gathered>, binding: [u8; 32], out: &mut Outbox) {
        let P2pPhase::Gathering {
            attempt_id, remote, ..
        } = std::mem::replace(&mut self.phase, P2pPhase::Idle)
        else {
            return;
        };
        if !self.is_bilateral() {
            return;
        }
        let Some(gathered) = gathered else {
            self.phase = P2pPhase::Failed;
            return;
        };
        if let Ok(message) = encode(&Media::P2pCandidates(P2pCandidates {
            attempt_id,
            candidates: gathered.candidates,
        })) {
            out.push_control(message);
        }
        let punch_keys = PunchKeys::derive(&binding, attempt_id);
        if let Some(remote) = remote.filter(|r| r.attempt_id == attempt_id) {
            self.start_punching(attempt_id, gathered.socket, punch_keys, remote.candidates);
        } else {
            self.phase = P2pPhase::AwaitingRemote {
                attempt_id,
                socket: gathered.socket,
                punch_keys,
                deadline: TimerInstant::now() + REMOTE_CANDIDATES_WAIT,
            };
        }
    }

    fn start_punching(
        &mut self,
        attempt_id: u8,
        socket: Arc<UdpSocket>,
        punch_keys: PunchKeys,
        remote_candidates: Vec<P2pCandidate>,
    ) {
        let sock = Arc::clone(&socket);
        let keys = punch_keys.clone();
        let task = tokio::spawn(async move {
            punch_simultaneous(&sock, &remote_candidates, &keys, attempt_id, true).await
        });
        self.phase = P2pPhase::Punching {
            attempt_id,
            socket,
            punch_keys,
            task,
        };
    }

    fn on_punched(
        &mut self,
        outcome: Option<PunchOutcome>,
        out: &mut Outbox,
        lane: &mut SessionLane<'_>,
        now: Instant,
        pace: &mut Pace,
    ) -> bool {
        let P2pPhase::Punching {
            attempt_id,
            socket,
            punch_keys,
            ..
        } = std::mem::replace(&mut self.phase, P2pPhase::Idle)
        else {
            return false;
        };
        if !self.is_bilateral() {
            return false;
        }
        let Some(outcome) = outcome else {
            self.phase = P2pPhase::Failed;
            return false;
        };
        let was_leaving = lane.is_leaving();
        let over = lane.attach_direct_udp(socket, outcome.peer, punch_keys, attempt_id, now, pace);
        out.extend_control(over);
        self.phase = P2pPhase::Active;
        !was_leaving && lane.is_leaving()
    }

    #[cfg(feature = "webrtc-p2p")]
    fn start_webrtc_answering(
        &mut self,
        attempt_id: u8,
        offer_sdp: String,
        pending_candidates: Vec<String>,
    ) {
        self.phase.abort();
        let include_loopback = self.include_loopback;
        let probe = self.last_probe.clone();
        let task = tokio::spawn(async move {
            let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok()?;
            let local_port = socket.local_addr().ok()?.port();
            let mut addrs: Vec<std::net::SocketAddr> =
                gather_lan_candidates(local_port, include_loopback)
                    .into_iter()
                    .map(|c| std::net::SocketAddr::new(c.addr.ip(), 0))
                    .collect();
            if let Some(probe) = probe {
                if let Some((target, observed)) = run_probe(&socket, &probe, include_loopback).await
                {
                    // Place the local egress IP toward the STUN/probe target first so WebRTC's
                    // `primary_base` matches the exact NIC and IP family used for `srflx`.
                    if let Some(egress_ip) = crate::p2p::local_egress_ip(target, include_loopback) {
                        addrs.retain(|a| !(a.port() == 0 && a.ip() == egress_ip));
                        addrs.insert(0, std::net::SocketAddr::new(egress_ip, 0));
                    }
                    // Dedupe by `(ip, port)` rather than IP-only so NAT port remapping on a
                    // matching IP is not dropped.
                    let already_present = addrs.iter().any(|a| {
                        let port = if a.port() == 0 { local_port } else { a.port() };
                        (a.ip(), port) == (observed.ip(), observed.port())
                    });
                    if !already_present {
                        addrs.push(observed);
                    }
                }
            }
            let session =
                crate::p2p_webrtc::WebRtcP2pSession::start_with_socket(socket, addrs).ok()?;
            let answer_sdp = session.accept_offer(&offer_sdp).await.ok()?;
            Some((session, answer_sdp))
        });
        self.phase = P2pPhase::WebRtcAnswering {
            attempt_id,
            pending_candidates,
            task,
        };
    }

    #[cfg(feature = "webrtc-p2p")]
    fn on_rtc_signal(&mut self, signal: rdx_guest::P2pRtcSignal) {
        use rdx_guest::RtcSignalKind;
        if !self.is_bilateral() {
            return;
        }
        match signal.kind {
            RtcSignalKind::Offer => {
                if self.guest_can_probe || self.webrtc_attempts >= MAX_WEBRTC_ATTEMPTS {
                    return;
                }
                // If the splice reflexive probe is still in flight, hold at most one offer so the
                // Answer includes our server-reflexive candidate once the probe returns.
                if let P2pPhase::AwaitingProbe { pending_rtc, .. } = &mut self.phase {
                    if pending_rtc.is_none() {
                        self.webrtc_attempts = self.webrtc_attempts.saturating_add(1);
                        *pending_rtc = Some(PendingRtcOffer {
                            attempt_id: signal.attempt_id,
                            offer_sdp: signal.payload,
                            candidates: Vec::new(),
                        });
                    }
                    return;
                }
                if !matches!(
                    self.phase,
                    P2pPhase::Idle | P2pPhase::WebRtcReady | P2pPhase::Failed
                ) {
                    return;
                }
                self.webrtc_attempts = self.webrtc_attempts.saturating_add(1);
                self.start_webrtc_answering(signal.attempt_id, signal.payload, Vec::new());
            }
            RtcSignalKind::Candidate => match &mut self.phase {
                P2pPhase::AwaitingProbe {
                    pending_rtc: Some(pending),
                    ..
                } if pending.attempt_id == signal.attempt_id => {
                    if pending.candidates.len() < 32 {
                        pending.candidates.push(signal.payload);
                    }
                }
                P2pPhase::WebRtcAnswering {
                    attempt_id,
                    pending_candidates,
                    ..
                } if *attempt_id == signal.attempt_id => {
                    if pending_candidates.len() < 32 {
                        pending_candidates.push(signal.payload);
                    }
                }
                P2pPhase::WebRtcConnecting {
                    attempt_id,
                    candidates,
                    ..
                } if *attempt_id == signal.attempt_id => {
                    candidates.try_add_remote_candidate(&signal.payload);
                }
                _ => {}
            },
            RtcSignalKind::Answer | RtcSignalKind::EndOfCandidates => {}
        }
    }

    #[cfg(not(feature = "webrtc-p2p"))]
    fn on_rtc_signal(&mut self, _signal: rdx_guest::P2pRtcSignal) {}

    #[cfg(feature = "webrtc-p2p")]
    fn on_webrtc_answered(
        &mut self,
        answered: Option<(crate::p2p_webrtc::WebRtcP2pSession, String)>,
        out: &mut Outbox,
    ) {
        let P2pPhase::WebRtcAnswering {
            attempt_id,
            pending_candidates,
            ..
        } = std::mem::replace(&mut self.phase, P2pPhase::Idle)
        else {
            return;
        };
        if !self.is_bilateral() {
            return;
        }
        let Some((session, answer_sdp)) = answered else {
            self.phase = P2pPhase::Failed;
            return;
        };
        if let Ok(message) = encode(&Media::P2pRtcSignal(rdx_guest::P2pRtcSignal {
            attempt_id,
            kind: rdx_guest::RtcSignalKind::Answer,
            payload: answer_sdp,
        })) {
            out.push_control(message);
        }
        let candidates = session.candidate_sender();
        for cand in pending_candidates {
            candidates.try_add_remote_candidate(&cand);
        }
        let task = tokio::spawn(async move {
            match tokio::time::timeout(Duration::from_secs(10), session.wait_channel_open()).await {
                Ok(Ok(())) => Some(session),
                _ => None,
            }
        });
        self.phase = P2pPhase::WebRtcConnecting {
            attempt_id,
            candidates,
            task,
        };
    }

    #[cfg(feature = "webrtc-p2p")]
    fn on_webrtc_opened(
        &mut self,
        opened: Option<crate::p2p_webrtc::WebRtcP2pSession>,
        out: &mut Outbox,
        lane: &mut SessionLane<'_>,
        now: Instant,
        pace: &mut Pace,
    ) -> bool {
        let P2pPhase::WebRtcConnecting { .. } = std::mem::replace(&mut self.phase, P2pPhase::Idle)
        else {
            return false;
        };
        if !self.is_bilateral() {
            return false;
        }
        let Some(session) = opened else {
            self.phase = P2pPhase::Failed;
            return false;
        };
        let was_leaving = lane.is_leaving();
        let over = lane.attach_webrtc_dc(session, now, pace);
        out.extend_control(over);
        self.phase = P2pPhase::Active;
        !was_leaving && lane.is_leaving()
    }

    /// Transitions `P2pPhase::Active` back when an active Direct UDP or WebRTC DataChannel lane
    /// ends so future browser WebRTC offers (e.g. ICE restart / bounded retry) are accepted.
    fn on_lane_ended(&mut self) {
        if !matches!(self.phase, P2pPhase::Active) {
            return;
        }
        if !self.is_bilateral() {
            self.phase = P2pPhase::Idle;
            return;
        }
        #[cfg(feature = "webrtc-p2p")]
        if !self.guest_can_probe {
            self.phase = P2pPhase::WebRtcReady;
            return;
        }
        self.phase = P2pPhase::Failed;
    }

    fn wake_at(&self) -> Option<TimerInstant> {
        match self.phase {
            P2pPhase::AwaitingProbe { deadline, .. }
            | P2pPhase::AwaitingRemote { deadline, .. } => Some(deadline),
            _ => None,
        }
    }

    async fn next_done(&mut self) -> P2pDone {
        match &mut self.phase {
            P2pPhase::Gathering { task, .. } => P2pDone::Gathered(task.await.ok().flatten()),
            P2pPhase::Punching { task, .. } => P2pDone::Punched(task.await.ok().flatten()),
            #[cfg(feature = "webrtc-p2p")]
            P2pPhase::WebRtcAnswering { task, .. } => {
                P2pDone::WebRtcAnswered(task.await.ok().flatten())
            }
            #[cfg(feature = "webrtc-p2p")]
            P2pPhase::WebRtcConnecting { task, .. } => {
                P2pDone::WebRtcOpened(task.await.ok().flatten())
            }
            _ => std::future::pending().await,
        }
    }
}

/// Why a session would ask its desktop for a picture.
#[derive(Default)]
struct Wanted {
    /// The desktop woke the session, a desktop that does not wake was due a look, or the guest
    /// chose a codec.
    is_fresh: bool,
    /// The tick came in a session whose desktop wakes it: a picture is asked for only if the
    /// session's clock makes one due.
    is_ticked: bool,
    /// The desktop has woken this session: it is not looked at for new pictures on the tick.
    is_woken: bool,
    /// The last ask left a frame owed that no picture will wake the session for.
    is_due: bool,
}

/// Convergence-gated still-frame refinement schedule for static video screens: paces unchanged
/// refinement frames at [`SETTLE_INTERVAL`] (120 ms) for up to [`SETTLE_MAX_FRAMES`] (8) frames
/// within [`SETTLE`] (2 s), stopping early once residual payload drops to `<= 4 KiB` (after >= 2
/// refine frames) or `<= 16 KiB` (after >= 4 refine frames).
#[derive(Default)]
struct SettleSchedule {
    changed_at: Option<Instant>,
    next_at: Option<TimerInstant>,
    frames: u8,
    converged: bool,
}

impl SettleSchedule {
    fn on_changed(&mut self, now: Instant, now_timer: TimerInstant) {
        self.changed_at = Some(now);
        self.next_at = Some(now_timer + SETTLE_INTERVAL);
        self.frames = 0;
        self.converged = false;
    }

    fn reset_immediate(&mut self, now: Instant, now_timer: TimerInstant) {
        self.changed_at = Some(now);
        self.next_at = Some(now_timer);
        self.frames = 0;
        self.converged = false;
    }

    fn on_refined(&mut self, payload_bytes: u32, now_timer: TimerInstant) {
        if self.changed_at.is_none() || self.converged {
            return;
        }
        self.frames = self.frames.saturating_add(1);
        let converged = self.frames >= SETTLE_MAX_FRAMES
            || (self.frames >= SETTLE_MIN_FRAMES && payload_bytes <= SETTLE_SKIP_BYTES)
            || (self.frames >= SETTLE_CONVERGED_FRAMES && payload_bytes <= SETTLE_RESIDUAL_BYTES);
        if converged {
            self.converged = true;
            self.next_at = None;
        } else {
            self.next_at = Some(now_timer + SETTLE_INTERVAL);
        }
    }

    fn is_pending(&self, now: Instant) -> bool {
        !self.converged
            && self.frames < SETTLE_MAX_FRAMES
            && self
                .changed_at
                .is_some_and(|at| now.saturating_duration_since(at) < SETTLE)
    }

    fn is_due(&self, now: Instant, now_timer: TimerInstant) -> bool {
        self.is_pending(now) && self.next_at.is_none_or(|at| now_timer >= at)
    }

    fn wake_at(&self, now: Instant) -> Option<TimerInstant> {
        self.is_pending(now).then_some(self.next_at).flatten()
    }
}

/// Effective target frame rate for the current quality settings and pace, used both for the
/// encoder's `VideoRate` and for `Pace::room_for_fps` (so Manual 60 fps is not capped by Auto's
/// `fps_for_rate`).
fn effective_video_fps(
    settings: Settings,
    initial_viewport: Option<GuestViewport>,
    pace_fps: u32,
) -> u32 {
    let max_fps = effective_max_fps(settings, initial_viewport);
    let mut fps = if settings.manual {
        MAX_VIDEO_FPS
    } else {
        pace_fps
    };
    if max_fps != 0 {
        fps = fps.min(u32::from(max_fps));
    }
    fps.clamp(1, MAX_VIDEO_FPS)
}

/// Starting rate floor to lift `Pace` to when entering Manual mode or raising Manual's bitrate
/// cap, priority, or scale; `None` when no manual lift applies.
fn manual_lift_floor(prev: Settings, next: Settings, viewport_start_rate: u32) -> Option<u32> {
    if !next.manual {
        return None;
    }
    let cap = |kbps: u32| if kbps == 0 { u32::MAX } else { kbps };
    let should_lift = !prev.manual
        || cap(next.max_bitrate_kbps) > cap(prev.max_bitrate_kbps)
        || next.priority > prev.priority
        || next.scale_permille > prev.scale_permille;
    if !should_lift {
        return None;
    }
    Some(if next.priority >= 3 {
        pace::MANUAL_HIGH_PRIORITY_RATE.max(viewport_start_rate)
    } else {
        viewport_start_rate
    })
}

/// Startup frame-size gate (#814): gives viewport-fitted cold starts a tight initial frame
/// budget so narrow links never stall for 26–50 s on frame 0, then lifts the budget and triggers
/// a progressive sharpen/upgrade pass once ACK throughput proves headroom (even on static screens).
#[derive(Clone, Copy, PartialEq, Eq)]
enum StartupGate {
    /// No startup gate (Manual mode or no viewport hint).
    Inactive,
    /// Frame 0 has not been acknowledged yet: encode at fitted resolution with tight byte/QP cap.
    /// `capped` records whether `STARTUP_RATE_CAP` actually capped Frame 0's budget.
    PendingFirstAck { capped: bool },
    /// First ACK measured narrow headroom; keep waiting until ACK throughput proves headroom.
    AwaitingHeadroom,
    /// Headroom proven: lift cap and force one sharpen frame even if the screen is static.
    UpgradeDue,
    /// Upgraded to full steady-state pacing.
    Done,
}

impl StartupGate {
    fn new(viewport: Option<GuestViewport>, has_seed: bool) -> Self {
        if viewport.is_some() && !has_seed {
            Self::PendingFirstAck { capped: false }
        } else {
            Self::Inactive
        }
    }

    fn apply_rate(&mut self, rate: &mut VideoRate) {
        if let Self::PendingFirstAck { capped } = self {
            let cap = (rate.bits_per_second / 2).clamp(STARTUP_RATE_FLOOR, STARTUP_RATE_CAP);
            if cap < rate.bits_per_second {
                *capped = true;
            }
            rate.bits_per_second = rate.bits_per_second.min(cap);
            rate.max_qp = rate.max_qp.max(STARTUP_MAX_QP);
        }
    }

    fn on_ack(&mut self, pace: &mut Pace, now: Instant) -> bool {
        match *self {
            Self::PendingFirstAck { capped } => {
                // When Frame 0 was capped by `STARTUP_RATE_CAP` and acknowledged cleanly within
                // `ACK_GRACE`, `frame0_bytes / RTT` is app-limited by the cap itself (e.g. a
                // 15–35 KB AV1 keyframe over 100–140 ms WAN RTT) and must never snap `pace.rate`
                // down to Tier 0.
                if capped && pace.completed_within_ack_grace() {
                    *self = Self::UpgradeDue;
                    return true;
                }
                if let Some(measured) = pace.measured_bps() {
                    let current = u64::from(pace.rate().bits_per_second);
                    if measured < current / 2 {
                        pace.adapt_startup(measured, now);
                        *self = Self::AwaitingHeadroom;
                        return false;
                    }
                }
                *self = Self::UpgradeDue;
                true
            }
            Self::AwaitingHeadroom => {
                if let Some(measured) = pace.measured_bps() {
                    if measured >= u64::from(pace.rate().bits_per_second) {
                        *self = Self::UpgradeDue;
                        return true;
                    }
                }
                false
            }
            _ => false,
        }
    }

    fn take_upgrade(&mut self) -> bool {
        if *self == Self::UpgradeDue {
            *self = Self::Done;
            true
        } else {
            false
        }
    }
}

/// Offers the guest its codecs and sound, then sends pictures and sound and reads the guest's
/// messages until the session ends. The guest is read while a frame is being written to it: the
/// writer runs beside the rest, and nothing else waits on it. The tally counts what it does for
/// the session's summary and decides nothing.
async fn serve(
    pipe: &mut GuestPipe,
    desktop: &DesktopWorker,
    ending: &mut LinkWatch,
    media: &mut FromDesktop,
    offer: Option<u8>,
    owner_session: &crate::OwnerGate,
    (pace, sizer, tally, mut lane): (
        &mut Pace,
        &mut Sizer,
        &mut Tally,
        Option<&mut SessionLane<'_>>,
    ),
) -> SessionEnd {
    let input = pipe.input();
    let is_proxied = pipe.route() == RelayRoute::Proxied;
    let mut initial_viewport = pipe.viewport();
    let guest_codecs = pipe.codecs();
    let has_seed = pace.rate().bits_per_second < pace::START_RATE;
    if let Some(vp) = initial_viewport {
        pace.seed_viewport(vp);
    }
    let mut startup = StartupGate::new(initial_viewport, has_seed);
    let (mut line, mut writer) = pipe.split();
    // Bounded batches wait for the writer (`WRITER_SLOTS` batches of up to `WRITE_BATCH` messages
    // at healthy rates, 1 message at narrow rates so sound still passes a frame's chunks).
    let (to_writer, sealed) = mpsc::channel(WRITER_SLOTS);
    let writing = write_all(&mut writer, sealed);
    tokio::pin!(writing);
    let mut out = Outbox::default();
    let mut shown: Option<(u16, u16)> = None;
    let mut frames = InFlight::default();
    // When the last frame was sent or a picture too large to send was tried, and the
    // convergence-gated still-frame refinement schedule, on the link's clock.
    let mut sent_at: Option<Instant> = None;
    let mut settle = SettleSchedule::default();
    // When the next frame may be sent, at the most frames a second.
    let mut next_at = TimerInstant::now();
    let pre_chosen = offer
        .filter(|_| guest_codecs != 0)
        .map(|bits| rdx_guest::choose_codec(bits, guest_codecs & KNOWN_CODECS))
        .filter(|codec| codec.video().is_some());
    let mut asking = None;
    let mut chosen = pre_chosen.unwrap_or(Codec::Jpeg);
    // When hardware video codecs are offered without a msg-3 pre-negotiated codec, hold the
    // initial JPEG fallback briefly so the guest's first `Choose` (+ initial `QualityRequest`)
    // arrives before frame 1 is encoded, eliminating the startup full-res JPEG waterfall while
    // still serving legacy JPEG clients.
    let mut choose_until = (pre_chosen.is_none()
        && offer.is_some_and(|bits| bits & KNOWN_CODECS != 0))
    .then(|| TimerInstant::now() + CHOOSE_WAIT);
    // The guest chose a video codec since the last picture was asked for (or pre-negotiated it in
    // Noise message 3 so frame 0 encodes directly as a video key frame without a startup JPEG).
    let mut key_due = pre_chosen.is_some();
    // A frame was too large for the wire with the rate at its least: no video is asked for from
    // here on, as when a source fails, and the first JPEG frame is sent even of an unchanged
    // picture. The desktop keeps the source, unused, until the session ends.
    let mut is_video_over = false;
    let mut jpeg_due = false;
    let mut wanted = Wanted {
        is_fresh: pre_chosen.is_some(),
        ..Wanted::default()
    };
    let mut wakes = Some(&mut media.wakes);
    let mut listener = Listener::default();
    let mut quality = Quality {
        viewport: initial_viewport,
        ..Quality::default()
    };
    // The size of the screen as the last frame told it: nothing is known before the first, and
    // Automatic's ceiling on the rate (`ceiling.rs`) applies only from then.
    let mut native: Option<(u16, u16)> = None;
    // Automatic's resolution tier, from the rate the session starts at (a seed may start it low).
    let mut tier = Tier::of_budget(pace.rate().bits_per_second, pace.viewport_start_rate());
    let mut pending_quality: Option<u16> = None;
    let mut last_quality_state: Option<QualityState> = None;
    let offers_pointer = offer.is_some_and(|bits| bits & OFFERS_POINTER != 0);
    let offers_keys = offer.is_some_and(|bits| bits & OFFERS_KEYS != 0);
    // Local OS cursor suppresses the host cursor inside captured frames; only offer it to guests
    // granted input so view-only viewers always see the host's real cursor in the video stream.
    let offers_cursor = input && media.cursor.is_some();
    let offers_mic = offer.is_some() && input && media.mic.is_some();
    let mut mic_active = false;
    let mut mic_dedupe = MicDedupe::default();
    let offers_diagnostics = offer.is_some();
    let mut diagnostics_enabled = false;
    let mut last_pace_stats_at: Option<TimerInstant> = None;
    let mut last_pace_stats_state: Option<(PaceBottleneck, PaceCutReason)> = None;
    let mut cursor_local = false;
    let mut cursor_encoder = CursorEncoder::default();
    let mut pace_until: Option<TimerInstant> = None;
    let mut to_desktop = ToDesktop::default();
    let mut p2p = lane
        .as_deref()
        .map(|lane| HostP2p::new(lane.direct_p2p(), is_loopback_relay(lane.lane_url())));
    let mut tick = interval(TICK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    if let Some(codecs) = offer {
        match encode_offer(codecs) {
            Ok(message) => out.push_control(message),
            Err(_) => return SessionEnd::Damaged,
        }
        let offer_ext = (if offers_cursor { OFFERS_EXT_CURSOR } else { 0 })
            | OFFERS_EXT_DIAGNOSTICS
            | (if offers_mic { OFFERS_EXT_MICROPHONE } else { 0 });
        match encode_offer_ext(offer_ext) {
            Ok(message) => out.push_control(message),
            Err(_) => return SessionEnd::Damaged,
        }
    }
    loop {
        if let Some(end) = current_end(ending, owner_session, pace) {
            break end;
        }
        let now = ending.now().mono;
        if let Some(sound) = &media.sound {
            let next = sound_quality(quality.settings, pace);
            let next_profile = sound_profile(quality.settings, pace);
            if sound.profile() != next_profile {
                sound.set_profile(next_profile);
            }
            if sound.quality() != next {
                sound.set_quality(next);
                if let Some(state) = last_quality_state
                    .as_mut()
                    .filter(|state| state.audio != QualityAudio::Unavailable)
                {
                    state.audio = next.reported();
                    let Ok(message) = encode_quality_state(*state) else {
                        break SessionEnd::Damaged;
                    };
                    out.applied_audio = Some(message);
                }
            }
        }
        if pace.is_stalled() && !pace.is_on_datagrams() {
            out.sound.clear();
        }
        let is_video = chosen.video().is_some() && !is_video_over;
        let mut lane_wake = None;
        if let Some(lane) = lane.as_deref_mut() {
            if let Some(p2p) = p2p.as_mut() {
                if p2p.sync(&mut out, lane, now, pace) {
                    wanted.is_fresh = true;
                }
            }
            lane.open_when_offered(&mut line);
            let was_direct = lane.is_direct();
            let turned = lane.turn(is_video, now, pace);
            if was_direct && !lane.is_direct() {
                if let Some(p2p) = p2p.as_mut() {
                    p2p.on_lane_ended();
                }
            }
            out.extend_control(turned.send);
            wanted.is_fresh |= turned.key_owed;
            lane_wake = turned.wake_at;
        }
        if let Some(wake) = p2p.as_ref().and_then(HostP2p::wake_at) {
            lane_wake = Some(lane_wake.map_or(wake, |current| current.min(wake)));
        }
        let lane_ask = lane
            .as_deref_mut()
            .map(|lane| lane.ask(now))
            .unwrap_or_default();
        let now_timer = TimerInstant::now();
        if choose_until.is_some_and(|until| now_timer >= until) {
            choose_until = None;
            wanted.is_fresh = true;
        }
        let waiting_for_choose = choose_until.is_some();
        let since = |at: Instant| now.saturating_duration_since(at);
        let refresh_after = if is_video && !pace.is_on_datagrams() && pace.all_shown() {
            RELIABLE_REFRESH
        } else {
            REFRESH
        };
        let refresh = sent_at.is_some_and(|at| since(at) >= refresh_after);
        let startup_upgrade = startup == StartupGate::UpgradeDue && is_video;
        let settling = startup_upgrade || settle.is_due(now, now_timer);
        let target_fps = effective_video_fps(
            quality.settings,
            initial_viewport,
            pace.rate().frames_per_second,
        );
        // The frame a switch waits for goes by the other path than the ledger that would hold it,
        // and a RECOVER's key frame passes the datagram hold (§8.1).
        let room = if lane_ask.passes_room {
            Room::Yes
        } else {
            pace.room_for_fps(target_fps)
        };
        // On video, pipeline 1 encode while at most 1 previous frame drains through the batched
        // writer (still strictly bounded by `room == Room::Yes`), eliminating the encode/drain
        // bubble; JPEG keeps waiting for an empty outbox so blocked-writer tests and slow links
        // stay tight.
        let is_outbox_busy = if is_video {
            out.frames_pending > 1 || out.applied_audio.is_some() || lane_ask.is_sending
        } else {
            !out.frames.is_empty() || out.applied_audio.is_some() || lane_ask.is_sending
        };
        let can_ask =
            !waiting_for_choose && asking.is_none() && !is_outbox_busy && room == Room::Yes;
        let is_owed = refresh || settling || wanted.is_due || key_due || lane_ask.key;
        let wants = wanted.is_fresh || (wanted.is_ticked && is_owed);
        if !is_owed {
            wanted.is_ticked = false;
        }
        let is_early = now_timer < next_at;
        let mut has_asked = false;
        if wants && can_ask && !is_early {
            if let Some(frame) = frames.next() {
                let mut rate = pace.rate();
                let settings = Settings {
                    max_fps: effective_max_fps(quality.settings, initial_viewport),
                    ..quality.settings
                };
                rate.frames_per_second =
                    effective_video_fps(quality.settings, initial_viewport, rate.frames_per_second);
                rate.max_qp = effective_max_qp(settings, rate);
                let active_sound = (listener.is_listening && listener.is_audio_active)
                    .then(|| {
                        media
                            .sound
                            .as_ref()
                            .filter(|sound| sound.quality() != SoundQuality::Paused)
                            .map(SoundFeed::profile)
                    })
                    .flatten();
                rate.bits_per_second = encoder_video_bitrate_bps(
                    rate.bits_per_second,
                    rate.frames_per_second,
                    active_sound,
                    lane_ask,
                );
                if lane_ask.constrained {
                    rate.max_qp = rate.max_qp.max(CONSTRAINED_MAX_QP);
                }
                tier = tier.step_with_budget(
                    rate.bits_per_second,
                    pace.ceiling(),
                    pace.viewport_start_rate(),
                );
                // Startup frame-size gate (#814): cap frame 0's byte/QP budget at fitted
                // resolution without shrinking the resolution tier itself.
                if !settings.manual {
                    startup.apply_rate(&mut rate);
                }
                let lane_is_leaving = lane.as_deref().is_some_and(SessionLane::is_leaving);
                let narrow_keyframe = !matches!(startup, StartupGate::PendingFirstAck { .. })
                    && is_narrow_proxied_keyframe_path(
                        is_proxied,
                        pace.is_on_datagrams(),
                        lane_is_leaving,
                        pace.rate().bits_per_second,
                        settings.manual,
                    );
                let video = chosen
                    .video()
                    .filter(|_| !is_video_over && !lane_ask.jpeg)
                    .map(|codec| VideoAsk {
                        codec,
                        key: key_due || lane_ask.key,
                        settling,
                        rate,
                        narrow_keyframe,
                    });
                // Automatic's picture is also held to what the encoder's measured time allows.
                let scale = effective_scale(settings, tier);
                let scale = if settings.manual || video.is_none() {
                    scale
                } else {
                    scale.min(sizer.cap())
                };
                let applied_quality = Quality {
                    settings: Settings {
                        scale_permille: scale,
                        ..settings
                    },
                    ..quality
                };
                // A desktop with a full queue is behind: this picture is skipped, and the next
                // tick asks again, with a key frame due.
                match desktop.commands.try_send(Command::Shoot {
                    frame,
                    refresh: refresh || jpeg_due || lane_ask.jpeg,
                    video,
                    quality: applied_quality,
                }) {
                    Ok(()) => {
                        if let Some(lane) = lane.as_deref_mut() {
                            lane.asked();
                        }
                        if startup_upgrade {
                            startup.take_upgrade();
                        }
                        asking = Some(TimerInstant::now());
                        key_due = false;
                        jpeg_due = false;
                        wanted.is_due = false;
                        has_asked = true;
                    }
                    Err(TrySendError::Full(_)) => wanted.is_due = true,
                    Err(TrySendError::Closed(_)) => break SessionEnd::ScreenFailed,
                }
                wanted.is_fresh = false;
                wanted.is_ticked = false;
            }
        }
        let held = (wants && !has_asked && !waiting_for_choose)
            .then(|| held_by(asking.is_some(), is_outbox_busy, room, is_early))
            .flatten();
        tally.turn(Instant::now(), held);
        pace.turn(now, held.is_some_and(Wait::is_path));
        if diagnostics_enabled {
            let stats = build_pace_stats(PaceStatsInput {
                pace,
                sizer,
                lane: lane.as_deref(),
                is_proxied,
                startup,
                room,
                held,
                is_outbox_busy,
                parity_permille: lane_ask.parity_permille,
                settings: quality.settings,
                target_fps,
                now,
            });
            let state_key = (stats.bottleneck, stats.last_cut_reason);
            let should_emit = match last_pace_stats_at {
                None => true,
                Some(last) => {
                    let elapsed = now_timer.saturating_duration_since(last);
                    let changed = last_pace_stats_state.is_some_and(|prev| prev != state_key);
                    elapsed >= PACE_STATS_EVERY || (changed && elapsed >= PACE_STATS_MIN_GAP)
                }
            };
            if should_emit {
                out.pace_stats = Some(encode_pace_stats(&stats));
                last_pace_stats_at = Some(now_timer);
                last_pace_stats_state = Some(state_key);
            }
        }
        let is_waiting = wants && can_ask && is_early;
        if pace_until.is_some_and(|until| now_timer >= until) {
            pace_until = None;
        }
        let is_chunk_paced = out.next_is_paced() && pace_until.is_some();
        let can_write = !out.is_empty() && !is_chunk_paced;
        let settle_wake = (is_video && !wanted.is_fresh && !settling)
            .then(|| settle.wake_at(now))
            .flatten();
        tokio::select! {
            reason = ending.ended() => break end_of(PipeError::Ended(reason)),
            error = &mut writing => break end_of(error),
            done = next_p2p_done(&mut p2p) => {
                if let (Some(p2p), Some(lane)) = (p2p.as_mut(), lane.as_deref_mut()) {
                    match done {
                        P2pDone::Gathered(gathered) => {
                            p2p.on_gathered(gathered, line.binding(), &mut out);
                        }
                        P2pDone::Punched(outcome) => {
                            if p2p.on_punched(outcome, &mut out, lane, ending.now().mono, pace) {
                                wanted.is_fresh = true;
                            }
                        }
                        #[cfg(feature = "webrtc-p2p")]
                        P2pDone::WebRtcAnswered(answered) => {
                            p2p.on_webrtc_answered(answered, &mut out);
                        }
                        #[cfg(feature = "webrtc-p2p")]
                        P2pDone::WebRtcOpened(opened) => {
                            if p2p.on_webrtc_opened(opened, &mut out, lane, ending.now().mono, pace) {
                                wanted.is_fresh = true;
                            }
                        }
                    }
                }
            }
            incoming = line.open_media(), if to_desktop.is_reading() => {
                if let Some(end) = current_end(ending, owner_session, pace) {
                    break end;
                }
                let incoming = match incoming {
                    // The next turn opens a lane on it.
                    Ok(Incoming::Offered) => continue,
                    Ok(Incoming::Probe) => {
                        if let (Some(reply), Some(p2p)) = (line.take_probe(), p2p.as_mut()) {
                            p2p.on_probe_reply(reply);
                        }
                        continue;
                    }
                    Ok(Incoming::Lane(message)) => {
                        // Only a guest link's pipe reads one, and every guest link's session has a
                        // lane.
                        let Some(lane) = lane.as_deref_mut() else {
                            break SessionEnd::Damaged;
                        };
                        let now = ending.now().mono;
                        let was_direct = lane.is_direct();
                        let was_leaving = lane.is_leaving();
                        let reply = match message {
                            FromPage::Hello(hello) => lane
                                .hello(
                                    hello,
                                    line.binding(),
                                    is_video,
                                    u64::from(pace.rate().bits_per_second),
                                    now,
                                )
                                .map(Some),
                            FromPage::Silent(silent) => lane.silent(silent, now, pace),
                        };
                        if was_direct && !lane.is_direct() {
                            if let Some(p2p) = p2p.as_mut() {
                                p2p.on_lane_ended();
                            }
                        }
                        if !was_leaving && lane.is_leaving() {
                            wanted.is_fresh = true;
                        }
                        match reply {
                            Ok(reply) => out.extend_control(reply),
                            Err(()) => break SessionEnd::Damaged,
                        }
                        continue;
                    }
                    Ok(Incoming::Media(media)) => Ok(media),
                    Err(error) => Err(error),
                };
                match incoming {
                Ok(
                    item @ (Media::Pointer(_)
                    | Media::Key(_)
                    | Media::ButtonPointer(_)
                    | Media::Motion(_)
                    | Media::Wheel(_)),
                ) => {
                    if let Err(end) = dispatch_input_media(
                        item,
                        input,
                        offers_keys,
                        offers_pointer,
                        shown,
                        false,
                        &mut to_desktop,
                        &desktop.commands,
                        &mut media.input_channel,
                        tally,
                    ) {
                        break end;
                    }
                }
                // A shown for a frame not sent, or not past the last one, is a damaged guest.
                Ok(Media::Shown(frame)) => {
                    if frames.shown(frame).is_err() {
                        break SessionEnd::Damaged;
                    }
                    let ack_now = ending.now().mono;
                    pace.shown(frame, ack_now);
                    if startup.on_ack(pace, ack_now) {
                        wanted.is_fresh = true;
                        settle.reset_immediate(ack_now, TimerInstant::now());
                    }
                }
                Ok(Media::ReceiveProgressEnabled) => {
                    if !offer.is_some_and(|bits| bits & OFFERS_RECEIVE_PROGRESS != 0)
                        || pace.enable_progress().is_err()
                    {
                        break SessionEnd::Damaged;
                    }
                }
                Ok(Media::ReceiveProgress(receipt)) => {
                    if pace.received_through(receipt, ending.now().mono).is_err() {
                        break SessionEnd::Damaged;
                    }
                }
                // A choice of a codec not offered, any choice when none was, is a damaged guest.
                Ok(Media::Choose(codec)) => {
                    if !offer.is_some_and(|codecs| codec.is_offered(codecs)) {
                        break SessionEnd::Damaged;
                    }
                    choose_until = None;
                    chosen = codec;
                    key_due = codec.video().is_some();
                    wanted.is_fresh = true;
                }
                // A listen without an offer of sound, or a second one, is a damaged guest.
                Ok(Media::Listen) => {
                    if !offer.is_some_and(|bits| bits & OFFERS_SOUND != 0) || listener.is_listening {
                        break SessionEnd::Damaged;
                    }
                    listener.is_listening = true;
                    if let Some(SoundFeed(feed, listens, _, _)) = &mut media.sound {
                        // Drop packets queued before the guest asked to listen so no stale
                        // pre-listen audio leaks if `Media::Listen` wins `select!` over sound.
                        while feed.try_recv().is_ok() {}
                        listens.store(true, Ordering::Release);
                    }
                }
                Ok(Media::QualityRequest(request)) => {
                    if !offer.is_some_and(|bits| bits & OFFERS_QUALITY != 0) {
                        break SessionEnd::Damaged;
                    }
                    let req_now = ending.now().mono;
                    let prev_settings = quality.settings;
                    if request.settings.manual || last_quality_state.is_some() {
                        initial_viewport = None;
                    }
                    if request.settings.manual {
                        startup = StartupGate::Done;
                    }
                    pace.limit(request.settings.max_bitrate_kbps, req_now);
                    quality = Quality {
                        settings: request.settings,
                        serial: Some(request.serial),
                        viewport: initial_viewport,
                    };
                    let effective =
                        effective_settings(quality.settings, initial_viewport, native);
                    let fitted_viewport =
                        initial_viewport.is_some() || effective.scale_permille < 1000;
                    apply_viewport_budget(pace, effective, native, fitted_viewport, req_now);
                    if let Some(lane) = lane.as_deref_mut() {
                        lane.set_manual(request.settings.manual, req_now, pace);
                    }
                    if let Some(floor) =
                        manual_lift_floor(prev_settings, request.settings, pace.viewport_start_rate())
                    {
                        let user_cap = (request.settings.max_bitrate_kbps != 0)
                            .then(|| u64::from(request.settings.max_bitrate_kbps) * 1000);
                        if let Some(lane) = lane.as_deref_mut() {
                            lane.lift_for_manual(u64::from(floor), user_cap, req_now, pace);
                        }
                        pace.lift_for_manual(floor, req_now);
                        if chosen.video().is_some() {
                            key_due = true;
                        }
                        settle.reset_immediate(req_now, TimerInstant::now());
                    }
                    pending_quality = Some(request.serial);
                    wanted.is_fresh = true;
                }
                Ok(Media::CursorMode(mode)) => {
                    if !offers_cursor {
                        break SessionEnd::Damaged;
                    }
                    let want_local = mode == CursorMode::Local;
                    if cursor_local != want_local {
                        cursor_local = want_local;
                        if let Some(cursor) = &media.cursor {
                            cursor.set_local(want_local);
                        }
                        if want_local {
                            cursor_encoder.reset_last();
                        } else {
                            out.cursor = None;
                        }
                        if to_desktop
                            .hand_on(&desktop.commands, Command::CursorVisible(!want_local))
                            .is_err()
                        {
                            break SessionEnd::ScreenFailed;
                        }
                    }
                }
                Ok(Media::DiagnosticsMode(enabled)) => {
                    if !offers_diagnostics {
                        break SessionEnd::Damaged;
                    }
                    diagnostics_enabled = enabled;
                    if enabled {
                        last_pace_stats_at = None;
                    } else {
                        out.pace_stats = None;
                    }
                }
                Ok(Media::P2pConsent(consent)) => {
                    let (Some(p2p), Some(lane)) = (p2p.as_mut(), lane.as_deref_mut()) else {
                        break SessionEnd::Damaged;
                    };
                    if p2p.on_guest_consent(consent, &mut out, lane, ending.now().mono, pace) {
                        wanted.is_fresh = true;
                    }
                }
                Ok(Media::P2pCandidates(candidates)) => {
                    let Some(p2p) = p2p.as_mut() else {
                        break SessionEnd::Damaged;
                    };
                    if lane.as_deref().is_none_or(|lane| !lane.is_direct()) {
                        p2p.on_lane_ended();
                    }
                    p2p.on_guest_candidates(candidates);
                }
                Ok(Media::P2pRtcSignal(signal)) => {
                    let Some(p2p) = p2p.as_mut() else {
                        break SessionEnd::Damaged;
                    };
                    p2p.on_rtc_signal(signal);
                }
                Ok(Media::MicRequest(request)) => {
                    let Some(mic) = media.mic.as_mut().filter(|_| offers_mic) else {
                        break SessionEnd::Damaged;
                    };
                    if let Some(state) = mic.handler.on_request(request) {
                        apply_mic_state(
                            state,
                            &mut mic_active,
                            &mut mic_dedupe,
                            lane.as_deref_mut(),
                            &mut out,
                        );
                    }
                }
                Ok(Media::MicAudio(audio)) => {
                    let Some(mic) = media.mic.as_mut().filter(|_| offers_mic) else {
                        break SessionEnd::Damaged;
                    };
                    if mic_active && mic_dedupe.accept(&audio) {
                        mic.handler.on_audio(audio);
                    }
                }
                Ok(
                    Media::Jpeg(_)
                    | Media::Offer(_)
                    | Media::OfferExt(_)
                    | Media::Video(_)
                    | Media::Sound(_)
                    | Media::MicState(_)
                    | Media::QualityState(_)
                    | Media::Cursor(_)
                    | Media::PaceStats(_),
                ) => {}
                Err(error) => break end_of(error),
                }
            },
            room = desktop.commands.reserve(), if to_desktop.is_waiting() => {
                if let Some(end) = current_end(ending, owner_session, pace) {
                    break end;
                }
                match (room, to_desktop.next()) {
                    (Ok(room), Some(command)) => room.send(command),
                    _ => break SessionEnd::ScreenFailed,
                }
            },
            event = next_lane_event(&mut lane), if media.input_channel.is_some() || to_desktop.can_accept_reliable() => {
                if let Some(end) = current_end(ending, owner_session, pace) {
                    break end;
                }
                if let Some(lane) = lane.as_deref_mut() {
                    let was_direct = lane.is_direct();
                    let was_leaving = lane.is_leaving();
                    let ended_direct =
                        matches!(event, lane_link::LaneEvent::Ended(_)) && was_direct;
                    let heard = lane.lane_event(event, ending.now().mono, pace);
                    if let Some(p2p) = p2p
                        .as_mut()
                        .filter(|_| ended_direct || (was_direct && !lane.is_direct()))
                    {
                        p2p.on_lane_ended();
                    }
                    if !was_leaving && lane.is_leaving() {
                        wanted.is_fresh = true;
                    }
                    match heard {
                        LaneHeard::Send(message) => out.push_control(message),
                        LaneHeard::KeyOwed => wanted.is_fresh = true,
                        LaneHeard::Input(items) => {
                            let mut ended = None;
                            for item in items {
                                if let Err(end) = dispatch_input_media(
                                    item,
                                    input,
                                    offers_keys,
                                    offers_pointer,
                                    shown,
                                    true,
                                    &mut to_desktop,
                                    &desktop.commands,
                                    &mut media.input_channel,
                                    tally,
                                ) {
                                    ended = Some(end);
                                    break;
                                }
                            }
                            if let Some(end) = ended {
                                break end;
                            }
                        }
                        LaneHeard::MicAudio(audio) => {
                            if offers_mic && mic_active && mic_dedupe.accept(&audio) {
                                if let Some(mic) = media.mic.as_mut() {
                                    mic.handler.on_audio(audio);
                                }
                            }
                        }
                        LaneHeard::Nothing => {}
                    }
                }
            }
            shot = media.shots.recv(), if asking.is_some() => {
                let asked_at = asking.take().expect("a pending frame request");
                match shot {
                    // One picture is asked for at a time, so the number it was asked with is still
                    // `frames.next()` now. A picture that is not sent takes no number and leaves
                    // the window as it was.
                    Some(Shot::Frame { native: screen, size, jpeg, codec, access_unit, payload_bytes, changed, is_video, is_key, encoded_in, fps, bitrate_kbps, quality_serial, aged }) => {
                        let Some(number) = frames.next() else {
                            break SessionEnd::ScreenFailed;
                        };
                        let route = match lane.as_deref_mut() {
                            Some(lane) => {
                                let was_direct = lane.is_direct();
                                let framed = Framed {
                                    number, is_video, is_key, size, codec,
                                    captured: aged.map(|aged| aged.captured),
                                    access_unit: &access_unit,
                                };
                                let route = lane.route(&framed, ending.now().mono, pace);
                                if was_direct && !lane.is_direct() {
                                    if let Some(p2p) = p2p.as_mut() {
                                        p2p.on_lane_ended();
                                    }
                                }
                                route
                            }
                            None => Route::Stream(None),
                        };
                        // A frame of the old path after a switch's decision takes no number and
                        // is never sent; the key frame stays owed.
                        if matches!(route, Route::Drop) {
                            wanted.is_due = true;
                            continue;
                        }
                        if let Some(serial) = quality_serial.filter(|applied| {
                            pending_quality.is_none_or(|pending| pending == *applied)
                        }) {
                            let audio = if media.sound.is_none() || !listener.is_listening {
                                QualityAudio::Unavailable
                            } else {
                                media.sound.as_ref().map(|sound| sound.quality().reported()).unwrap_or(QualityAudio::Unavailable)
                            };
                            let state = QualityState {
                                serial, native_width: screen.0, native_height: screen.1,
                                width: size.0, height: size.1,
                                fps,
                                bitrate_kbps, audio,
                            };
                            if last_quality_state != Some(state) {
                                let Ok(message) = encode_quality_state(state) else { break SessionEnd::ScreenFailed; };
                                out.applied_audio = None;
                                out.push_control(message);
                                last_quality_state = Some(state);
                            }
                            if pending_quality == Some(serial) {
                                pending_quality = None;
                            }
                        }
                        let now = ending.now().mono;
                        match route {
                            Route::Datagrams(switch) => {
                                out.extend_control(switch);
                                frames.sent();
                            }
                            Route::Stream(before) => {
                                let chunk_size = stream_chunk_payload(pace.rate().bits_per_second);
                                let messages = if is_video {
                                    let Some(video_codec) = codec else {
                                        break SessionEnd::ScreenFailed;
                                    };
                                    encode_video_chunked(
                                        size.0,
                                        size.1,
                                        number,
                                        is_key,
                                        video_codec,
                                        &access_unit,
                                        chunk_size,
                                    )
                                } else {
                                    encode_jpeg_chunked(size.0, size.1, number, &jpeg, chunk_size)
                                };
                                let Ok(messages) = messages else {
                                    break SessionEnd::ScreenFailed;
                                };
                                let Ok(bytes) = u64::try_from(messages.iter().map(Vec::len).sum::<usize>()) else {
                                    break SessionEnd::ScreenFailed;
                                };
                                out.extend_control(before);
                                let pace_chunks = is_proxied
                                    && is_video
                                    && payload_bytes > PACE_FRAME_THRESHOLD
                                    && pace.rate().bits_per_second >= PACE_MIN_RATE_BPS
                                    && messages.len() > 2;
                                out.push_frame(number, messages, pace_chunks);
                                frames.sent();
                                pace.sent(number, bytes, payload_bytes, is_key, now);
                            }
                            Route::Drop => {}
                        }
                        native = Some(screen);
                        let effective =
                            effective_settings(quality.settings, initial_viewport, native);
                        let fitted_viewport =
                            initial_viewport.is_some() || effective.scale_permille < 1000;
                        apply_viewport_budget(pace, effective, native, fitted_viewport, now);
                        if let Some(encode) = encoded_in {
                            sizer.encoded(encode);
                            if changed && !is_key && !effective.manual {
                                sizer.observe(
                                    encode,
                                    long_edge_permille(size, screen),
                                    frame_interval(effective),
                                    least_scale(effective),
                                    now,
                                );
                            }
                        }
                        let sent = Sent { asked_at: asked_at.into_std(), aged, size, payload_bytes, is_video, is_key };
                        tally.frame_sent(sent, pace.rate().bits_per_second, Instant::now());
                        // A frame sent as datagrams left nothing for the writer.
                        if out.frames.is_empty() {
                            tally.outbox_drained(Instant::now());
                        }
                        sent_at = Some(now);
                        let frame_timer = TimerInstant::now();
                        if changed {
                            settle.on_changed(now, frame_timer);
                        } else {
                            settle.on_refined(payload_bytes, frame_timer);
                        }
                        shown = Some(size);
                        let fps = u32::from(fps).clamp(1, MAX_VIDEO_FPS);
                        let every = if is_video { Duration::from_secs(1) / fps } else { JPEG_EVERY.max(Duration::from_secs(1) / fps) };
                        next_at += every;
                        if next_at <= asked_at {
                            next_at = asked_at + every;
                        }
                    }
                    // A picture too large to send is tried again at the next refresh, not on
                    // every tick until then.
                    Some(Shot::Skipped) => sent_at = Some(ending.now().mono),
                    // The newest picture is asked for again at once, at the rate lowered by the
                    // overshoot; once the rate can fall no further, in JPEG.
                    Some(Shot::Oversized { bytes }) => {
                        if !pace.oversized(bytes, MAX_VIDEO, ending.now().mono) {
                            is_video_over = true;
                            jpeg_due = true;
                        }
                        wanted.is_due = true;
                        wanted.is_fresh = true;
                    }
                    Some(Shot::Nothing { is_due }) => wanted.is_due = is_due,
                    Some(Shot::Begun { .. }) => {}
                    Some(Shot::Fault(fault)) => break fault_end(fault),
                    None => break SessionEnd::ScreenFailed,
                }
            },
            permit = to_writer.reserve(), if can_write => {
                if let Some(end) = current_end(ending, owner_session, pace) {
                    break end;
                }
                let Ok(permit) = permit else {
                    break SessionEnd::GuestLeft;
                };
                let rate_bps = pace.rate().bits_per_second;
                let limit = writer_batch_limit(rate_bps);
                let mut messages = Vec::with_capacity(limit);
                let mut batch_bytes = 0usize;
                let mut handed_off = Vec::new();
                let mut paced_delay = Duration::ZERO;
                while messages.len() < limit {
                    if !messages.is_empty() && batch_bytes >= WRITE_BATCH_BYTES {
                        break;
                    }
                    // Keep sound/cursor/control priority bypasses from pulling the next paced
                    // video chunk ahead of `pace_until`.
                    if pace_until.is_some() && out.next_is_paced() {
                        break;
                    }
                    let Some(next_out) = out.next() else {
                        break;
                    };
                    match next_out {
                        OutNext::Text(text) => {
                            batch_bytes = batch_bytes.saturating_add(text.len());
                            messages.push(OutWire::Text(text));
                        }
                        OutNext::Binary(message) => {
                            let pace_bytes = message.pace_bytes;
                            match line.seal(&message.bytes) {
                                Ok(sealed) => {
                                    batch_bytes = batch_bytes.saturating_add(sealed.len());
                                    messages.push(OutWire::Binary(sealed));
                                    if let Some(frame) = message.handoff_frame {
                                        handed_off.push(frame);
                                    }
                                }
                                Err(error) => return end_of(error),
                            }
                            // When sending a chunk of a large (>24 KiB) proxied TCP video frame
                            // and another paced chunk follows, flush this chunk now and pace the
                            // next one at 1.5x rate.
                            if pace_bytes > 0 && out.next_is_paced() {
                                paced_delay = pace_chunk_delay(pace_bytes, rate_bps);
                                break;
                            }
                        }
                    }
                }
                if messages.is_empty() {
                    break SessionEnd::GuestLeft;
                }
                permit.send(WriteBatch {
                    messages,
                    coalesce: limit > 1 && paced_delay.is_zero(),
                });
                if !paced_delay.is_zero() {
                    pace_until = Some(TimerInstant::now() + paced_delay);
                }
                let now = ending.now().mono;
                for frame in handed_off {
                    pace.handed_off(frame, now);
                }
                if out.frames.is_empty() {
                    tally.outbox_drained(Instant::now());
                }
            },
            sample = next_cursor(&mut media.cursor), if media.cursor.is_some() && cursor_local && out.cursor.is_none() => match sample {
                Some(sample) => {
                    if let Some(message) = cursor_encoder.encode(sample) {
                        out.cursor = Some(message);
                    }
                }
                None => media.cursor = None,
            },
            packet = next_sound(&mut media.sound), if media.sound.is_some() && out.sound.len() < SOUND_QUEUE => match packet {
                Some(packet) => {
                    if let Some(message) = listener.take(packet) {
                        // While video is on datagrams sound goes as AUDIO, never waiting or dropped
                        // by stream video stalls (§8.3).
                        let is_datagram = lane
                            .as_deref_mut()
                            .is_some_and(|lane| lane.audio(&message, ending.now().mono, pace));
                        if !is_datagram && !pace.is_stalled() {
                            out.sound.push_back(message);
                        }
                    }
                }
                None => media.sound = None,
            },
            mic_state = next_mic_state(&mut media.mic), if offers_mic && media.mic.as_ref().is_some_and(|mic| mic.states.is_some()) => match mic_state {
                Some(state) => {
                    apply_mic_state(
                        state,
                        &mut mic_active,
                        &mut mic_dedupe,
                        lane.as_deref_mut(),
                        &mut out,
                    );
                }
                None => {
                    if let Some(mic) = media.mic.as_mut() {
                        mic.states = None;
                    }
                }
            },
            woke = next_wake(&mut wakes) => match woke {
                Some(()) => {
                    wanted.is_woken = true;
                    wanted.is_fresh = true;
                }
                // A desktop that keeps no wake, or drops the one it kept, is looked at on the
                // tick.
                None => {
                    wakes = None;
                    wanted.is_woken = false;
                }
            },
            _ = tick.tick() => {
                // Whether or not a picture can be asked for, so that a desktop keeps what lets
                // it drive the screen alive for a guest that drives it.
                if input {
                    desktop.tick();
                }
                if cursor_local {
                    desktop.cursor_tick();
                }
                if wanted.is_woken {
                    wanted.is_ticked = true;
                } else {
                    wanted.is_fresh = true;
                }
            }
            () = sleep_until(next_at), if is_waiting => {}
            () = sleep_until(settle_wake.unwrap_or(next_at)), if settle_wake.is_some() => {
                wanted.is_ticked = true;
            }
            () = sleep_until(pace_until.unwrap_or(next_at)), if is_chunk_paced => {}
            () = sleep_until(lane_wake.unwrap_or(next_at)), if lane_wake.is_some() => {}
            () = sleep_until(choose_until.unwrap_or(next_at)), if choose_until.is_some() => {}
        }
    }
}

/// Dispatches one guest input action (`Pointer`, `Key`, `ButtonPointer`, `Motion`, `Wheel`) to
/// the desktop, shared by both the ordered Noise stream and the L4 datagram input lane.
///
/// On the ordered stream (`on_datagram == false`), an unoffered `Key`, `ButtonPointer`, `Motion`,
/// or `Wheel` ends the session as `SessionEnd::Damaged`. On datagrams (`on_datagram == true`),
/// unoffered actions are silently ignored so datagram issues never end the session.
#[allow(clippy::too_many_arguments)]
fn dispatch_input_media(
    item: Media,
    input: bool,
    offers_keys: bool,
    offers_pointer: bool,
    shown: Option<(u16, u16)>,
    on_datagram: bool,
    to_desktop: &mut ToDesktop,
    commands: &mpsc::Sender<Command>,
    input_channel: &mut Option<DirectSessionInput>,
    tally: &mut Tally,
) -> Result<(), SessionEnd> {
    match item {
        Media::Pointer(pointer) => {
            if let (true, Some(size)) = (input, shown) {
                let buttons = if pointer.down {
                    Buttons::PRIMARY
                } else {
                    Buttons::NONE
                };
                if let Some(direct) = input_channel.as_mut() {
                    to_desktop.hold(buttons, tally);
                    let res = if offers_pointer {
                        direct.pointer(
                            ButtonPointer {
                                x: pointer.x,
                                y: pointer.y,
                                buttons,
                            },
                            size,
                        )
                    } else {
                        direct.point(pointer, size)
                    };
                    if let Err(fault) = res {
                        return Err(fault_end(fault));
                    }
                } else {
                    let command = if offers_pointer {
                        let (x, y) = (pointer.x, pointer.y);
                        Command::Pointer(ButtonPointer { x, y, buttons }, size)
                    } else {
                        Command::Point(pointer, size)
                    };
                    if on_datagram && !to_desktop.changes_buttons(buttons) {
                        if to_desktop
                            .hand_on_datagram_hover(commands, command)
                            .is_err()
                        {
                            return Err(SessionEnd::ScreenFailed);
                        }
                    } else {
                        to_desktop.hold(buttons, tally);
                        if to_desktop.hand_on(commands, command).is_err() {
                            return Err(SessionEnd::ScreenFailed);
                        }
                    }
                }
            }
        }
        Media::Key(key) => {
            if !offers_keys {
                return if on_datagram {
                    Ok(())
                } else {
                    Err(SessionEnd::Damaged)
                };
            }
            if let Some(direct) = input_channel.as_mut() {
                if let Err(fault) = direct.key(key) {
                    return Err(fault_end(fault));
                }
            } else if to_desktop.hand_on(commands, Command::Key(key)).is_err() {
                return Err(SessionEnd::ScreenFailed);
            }
        }
        Media::ButtonPointer(_) | Media::Motion(_) | Media::Wheel(_) if !offers_pointer => {
            return if on_datagram {
                Ok(())
            } else {
                Err(SessionEnd::Damaged)
            };
        }
        Media::ButtonPointer(pointer) => {
            if let Some(size) = shown {
                if let Some(direct) = input_channel.as_mut() {
                    to_desktop.hold(pointer.buttons, tally);
                    if let Err(fault) = direct.pointer(pointer, size) {
                        return Err(fault_end(fault));
                    }
                } else {
                    let command = Command::Pointer(pointer, size);
                    if on_datagram && !to_desktop.changes_buttons(pointer.buttons) {
                        if to_desktop
                            .hand_on_datagram_hover(commands, command)
                            .is_err()
                        {
                            return Err(SessionEnd::ScreenFailed);
                        }
                    } else {
                        to_desktop.hold(pointer.buttons, tally);
                        if to_desktop.hand_on(commands, command).is_err() {
                            return Err(SessionEnd::ScreenFailed);
                        }
                    }
                }
            }
        }
        Media::Motion(motion) => {
            let summed = match shown {
                Some(_) => {
                    if let Some(direct) = input_channel.as_mut() {
                        to_desktop.hold(motion.buttons(), tally);
                        if let Err(fault) = direct.motion(motion) {
                            return Err(fault_end(fault));
                        }
                        false
                    } else if on_datagram {
                        match to_desktop.move_by_datagram(commands, motion, tally) {
                            Ok(summed) => summed,
                            Err(DesktopGone) => return Err(SessionEnd::ScreenFailed),
                        }
                    } else {
                        match to_desktop.move_by(commands, motion, tally) {
                            Ok(summed) => summed,
                            Err(DesktopGone) => return Err(SessionEnd::ScreenFailed),
                        }
                    }
                }
                None => false,
            };
            tally.motion_taken(summed);
        }
        Media::Wheel(wheel) => {
            tally.wheel_taken();
            if shown.is_some() {
                if let Some(direct) = input_channel.as_mut() {
                    if let Err(fault) = direct.wheel(wheel) {
                        return Err(fault_end(fault));
                    }
                } else if to_desktop.hand_on(commands, Command::Wheel(wheel)).is_err() {
                    return Err(SessionEnd::ScreenFailed);
                }
            }
        }
        _ => {}
    }
    Ok(())
}

struct PaceStatsInput<'a> {
    pace: &'a Pace,
    sizer: &'a Sizer,
    lane: Option<&'a SessionLane<'a>>,
    is_proxied: bool,
    startup: StartupGate,
    room: Room,
    held: Option<Wait>,
    is_outbox_busy: bool,
    parity_permille: Option<u64>,
    settings: Settings,
    target_fps: u32,
    now: Instant,
}

fn pace_bottleneck(input: &PaceStatsInput<'_>) -> PaceBottleneck {
    if input.pace.is_stalled() {
        return PaceBottleneck::Stalled;
    }
    if input.pace.is_datagram_held() {
        return PaceBottleneck::DgHeld;
    }
    if matches!(
        input.startup,
        StartupGate::PendingFirstAck { .. } | StartupGate::AwaitingHeadroom
    ) {
        return PaceBottleneck::Startup;
    }
    if input.pace.is_after_loss_cut(input.now) {
        return PaceBottleneck::Loss;
    }
    if input.pace.is_queue_high() {
        return PaceBottleneck::Queue;
    }
    match input.room {
        Room::Stalled => return PaceBottleneck::Stalled,
        Room::Held => return PaceBottleneck::DgHeld,
        Room::Bytes => return PaceBottleneck::Bytes,
        Room::Most => return PaceBottleneck::Most,
        Room::Queue => return PaceBottleneck::Queue,
        Room::Window => return PaceBottleneck::Window,
        Room::Yes => {}
    }
    if input.held == Some(Wait::Outbox) || input.is_outbox_busy {
        return PaceBottleneck::Outbox;
    }
    if input.sizer.cap() < 1000 {
        return PaceBottleneck::Encoder;
    }
    if input.pace.is_carry_cap_binding() {
        return PaceBottleneck::CarryCap;
    }
    if input.pace.is_user_cap_binding() {
        return PaceBottleneck::UserCap;
    }
    if input.pace.is_ceiling_binding() {
        return PaceBottleneck::Ceiling;
    }
    if input.held == Some(Wait::Encoder) {
        return PaceBottleneck::Encoder;
    }
    PaceBottleneck::None
}

fn build_pace_stats(input: PaceStatsInput<'_>) -> PaceStats {
    let rate = input.pace.rate();
    let counted = input.pace.counted();
    let max_qp = effective_max_qp(input.settings, rate);
    let lane_kind = input
        .lane
        .map_or(PaceLaneKind::None, SessionLane::active_lane_kind);
    let measured_kbps = input
        .pace
        .live_measured_bps(input.now)
        .map_or(0, |bps| u32::try_from(bps / 1000).unwrap_or(u32::MAX));
    PaceStats {
        on_datagrams: input.pace.is_on_datagrams(),
        stalled: input.pace.is_stalled(),
        dg_held: input.pace.is_datagram_held(),
        proxied: input.is_proxied,
        lane_kind,
        bottleneck: pace_bottleneck(&input),
        last_cut_reason: counted.last_cut_reason(),
        max_qp,
        target_kbps: rate.bits_per_second / 1000,
        measured_kbps,
        carry_cap_kbps: input.pace.carry_cap().map_or(0, |bps| bps / 1000),
        ceiling_kbps: input.pace.ceiling().map_or(0, |bps| bps / 1000),
        rtt_ms: input.pace.latest_rtt_ms(),
        min_rtt_ms: input.pace.min_rtt_ms(),
        jitter_ms: u16::try_from(input.pace.jitter_us() / 1000).unwrap_or(u16::MAX),
        queue_ms: u16::try_from(input.pace.queue_ms()).unwrap_or(u16::MAX),
        fec_overhead_permille: input
            .parity_permille
            .map_or(0, |p| u16::try_from(p).unwrap_or(u16::MAX)),
        encode_ms: u16::try_from(input.sizer.recent_encode_ms()).unwrap_or(u16::MAX),
        sizer_cap_permille: input.sizer.cap(),
        target_fps: u8::try_from(input.target_fps).unwrap_or(u8::MAX),
        in_flight: u8::try_from(input.pace.in_flight()).unwrap_or(u8::MAX),
        cuts: (counted.cuts() & 0xffff) as u16,
        loss_cuts: (counted.loss_cuts() & 0xffff) as u16,
        stall_cuts: (counted.stall_cuts() & 0xffff) as u16,
        raises: (counted.raises() & 0xffff) as u16,
    }
}

/// The datagram lane's next word, for a session that has one.
async fn next_lane_event(lane: &mut Option<&mut SessionLane<'_>>) -> LaneEvent {
    match lane {
        Some(lane) => lane.next_event().await,
        None => std::future::pending().await,
    }
}

/// The Direct P2P background gather/punch task's completion, for a session running one.
async fn next_p2p_done(p2p: &mut Option<HostP2p>) -> P2pDone {
    match p2p {
        Some(p2p) => p2p.next_done().await,
        None => std::future::pending().await,
    }
}

/// Puts Automatic's ceiling and viewport-fitted picture budget on the pace from the guest's
/// requested `settings` and the screen's `native` size (never from the tier- or sizer-shrunk
/// output frame size, which would create a per-frame oscillation loop with
/// `Tier::step_with_budget`).
fn apply_viewport_budget(
    pace: &mut Pace,
    settings: Settings,
    native: Option<(u16, u16)>,
    fitted_viewport: bool,
    now: Instant,
) {
    pace.set_ceiling(
        native.and_then(|native| ceiling::of(settings, native, fitted_viewport)),
        now,
    );
    if let Some(screen) = native {
        let target = video_size(screen, settings.scale_permille).unwrap_or(screen);
        pace.set_viewport_picture(target.0, target.1, fitted_viewport);
    }
}

struct WriteBatch {
    messages: Vec<OutWire>,
    /// Whether `write_all` may coalesce an immediately queued next batch before flushing (`false`
    /// at narrow `< 2 Mbit/s` rates so each 4 KiB chunk flushes individually).
    coalesce: bool,
}

/// Writes sealed batches in order, feeding each batch (plus any immediately queued batch up to
/// [`WRITE_BATCH`] messages / [`WRITE_BATCH_BYTES`] when coalescing is enabled) before a single
/// WebSocket flush.
async fn write_all(
    writer: &mut PipeWriter<'_>,
    mut sealed: mpsc::Receiver<WriteBatch>,
) -> PipeError {
    while let Some(mut batch) = sealed.recv().await {
        let mut fed = 0usize;
        let mut fed_bytes = 0usize;
        loop {
            let coalesce = batch.coalesce;
            for message in batch.messages {
                fed_bytes = fed_bytes.saturating_add(message.len());
                let res = match message {
                    OutWire::Binary(bytes) => writer.feed(bytes).await,
                    OutWire::Text(text) => writer.feed_text(text).await,
                };
                if let Err(error) = res {
                    return error;
                }
                fed += 1;
            }
            if !coalesce || fed >= WRITE_BATCH || fed_bytes >= WRITE_BATCH_BYTES {
                break;
            }
            let Ok(next) = sealed.try_recv() else {
                break;
            };
            batch = next;
        }
        if let Err(error) = writer.flush().await {
            return error;
        }
    }
    // The session holds the sender while it runs, so this is never reached while it does.
    std::future::pending().await
}

async fn next_sound(sound: &mut Option<SoundFeed>) -> Option<Sound> {
    match sound {
        Some(SoundFeed(feed, _, _, _)) => feed.recv().await,
        None => std::future::pending().await,
    }
}

async fn next_mic_state(mic: &mut Option<MicFeed>) -> Option<MicState> {
    match mic.as_mut().and_then(|mic| mic.states.as_mut()) {
        Some(states) => states.recv().await,
        None => std::future::pending().await,
    }
}

fn apply_mic_state(
    state: MicState,
    mic_active: &mut bool,
    mic_dedupe: &mut MicDedupe,
    lane: Option<&mut SessionLane<'_>>,
    out: &mut Outbox,
) {
    let next_active = state.state == MicHostState::Active;
    if !*mic_active && next_active {
        mic_dedupe.reset();
    }
    *mic_active = next_active;
    if let Some(lane) = lane {
        lane.set_takes_mic(*mic_active);
    }
    out.push_control(encode_mic_state(state));
}

async fn next_cursor(cursor: &mut Option<CursorFeed>) -> Option<CursorSample> {
    match cursor {
        Some(feed) => feed.recv().await,
        None => std::future::pending().await,
    }
}

async fn next_wake(wakes: &mut Option<&mut mpsc::Receiver<()>>) -> Option<()> {
    match wakes {
        Some(wakes) => wakes.recv().await,
        None => std::future::pending().await,
    }
}

/// Whether the guest listens, the seq of the last packet it was sent, and whether active
/// (non-paused) host audio is currently flowing.
#[derive(Default)]
struct Listener {
    is_listening: bool,
    last_seq: Option<u32>,
    is_audio_active: bool,
}

impl Listener {
    /// The message for a packet the desktop gave, to a guest that listens. A packet before the
    /// guest listens is dropped, and so is one the guest would refuse, its seq not above the last
    /// sent or its Opus not one the wire carries: a desktop's fault costs that packet, never the
    /// session.
    fn take(&mut self, packet: Sound) -> Option<Vec<u8>> {
        let is_rising = self.last_seq.is_none_or(|last| packet.seq > last);
        if !self.is_listening || !is_rising {
            return None;
        }
        let pause = packet.pause;
        let message = encode_sound(&packet).ok()?;
        self.last_seq = Some(packet.seq);
        self.is_audio_active = !pause;
        Some(message)
    }
}

fn current_end(
    ending: &LinkWatch,
    owner_session: &crate::OwnerGate,
    pace: &mut Pace,
) -> Option<SessionEnd> {
    if let Some(reason) = ending.reason() {
        return Some(end_of(PipeError::Ended(reason)));
    }
    if owner_session() {
        return Some(SessionEnd::OwnerSession);
    }
    let now = ending.now().mono;
    pace.advance(now);
    pace.retirement_due(now).then_some(SessionEnd::Stale)
}

fn fault_end(fault: DesktopFault) -> SessionEnd {
    match fault {
        DesktopFault::OwnerSession => SessionEnd::OwnerSession,
        DesktopFault::Failed => SessionEnd::ScreenFailed,
    }
}

fn end_of(error: PipeError) -> SessionEnd {
    match error {
        PipeError::Closed => SessionEnd::GuestLeft,
        PipeError::Damaged => SessionEnd::Damaged,
        PipeError::Ended(EndReason::LinkOff) => SessionEnd::LinkOff,
        // Revoked or unbilled, the link was turned off; its close says why.
        #[cfg(feature = "billing")]
        PipeError::Ended(EndReason::Revoked | EndReason::Unbilled(_)) => SessionEnd::LinkOff,
        PipeError::Ended(EndReason::LinkExpired) => SessionEnd::LinkExpired,
        PipeError::Ended(EndReason::HostStopped) => SessionEnd::HostStopped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cross-language parity with `page/quality.js:fitScale` and `page/guest.js:feedFit`.
    #[test]
    fn fit_scale_matches_page_formula() {
        let vp = |width, height, dpr_permille| GuestViewport {
            width,
            height,
            dpr_permille,
            display_rate: 60,
        };
        assert_eq!(fit_scale((3840, 2160), vp(1280, 720, 1000)), 350);
        assert_eq!(fit_scale((3840, 2160), vp(1280, 720, 2000)), 700);
        assert_eq!(fit_scale((1920, 1080), vp(640, 360, 1000)), 350);
        assert_eq!(fit_scale((1920, 1080), vp(1920, 1080, 2000)), 1000);
        assert_eq!(fit_scale((3840, 2160), vp(100, 100, 1000)), 100);
        // Pillarboxed: height limits scale (900/2160 < 2000/3840).
        // shown_w = round(3840 * 900/2160) = 1600, shown_h = 900 -> 1600/3840 = 416.67 -> 417 -> 450.
        assert_eq!(fit_scale((3840, 2160), vp(2000, 900, 1000)), 450);
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Event {
        Pointer(Buttons),
        Motion(Buttons),
        Key(PhysicalKey, KeyTransition),
    }

    struct RecordingDirect {
        queued: Arc<std::sync::Mutex<Vec<Event>>>,
        ended: Arc<AtomicBool>,
    }

    impl SharedDesktop for RecordingDirect {
        fn begin(&mut self) -> Result<(), DesktopFault> {
            Ok(())
        }
        fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
            Ok(None)
        }
        fn point(&mut self, _: Pointer, _: (u16, u16)) -> Result<(), DesktopFault> {
            Ok(())
        }
        fn pointer(&mut self, pointer: ButtonPointer, _: (u16, u16)) -> Result<(), DesktopFault> {
            self.queued
                .lock()
                .unwrap()
                .push(Event::Pointer(pointer.buttons));
            Ok(())
        }
        fn motion(&mut self, motion: Motion) -> Result<(), DesktopFault> {
            self.queued
                .lock()
                .unwrap()
                .push(Event::Motion(motion.buttons()));
            Ok(())
        }
        fn key(&mut self, key: PhysicalKey, transition: KeyTransition) -> Result<(), DesktopFault> {
            self.queued
                .lock()
                .unwrap()
                .push(Event::Key(key, transition));
            Ok(())
        }
        fn withdraw_input(&mut self) {
            self.queued.lock().unwrap().clear();
        }
        fn end(&mut self) {
            self.ended.store(true, Ordering::Release);
        }
    }

    /// `DirectSessionInput::finish` withdraws prior queued unapplied presses BEFORE posting
    /// release events, leaving `LET_GO` and `KeyTransition::Up` intact after `end()`.
    #[test]
    fn direct_session_input_finish_withdraws_prior_presses_and_keeps_releases() {
        let queued = Arc::new(std::sync::Mutex::new(Vec::new()));
        let ended = Arc::new(AtomicBool::new(false));
        let mut direct = DirectSessionInput::new(Box::new(RecordingDirect {
            queued: Arc::clone(&queued),
            ended: Arc::clone(&ended),
        }));
        let key_a = PhysicalKey::new(0x04).expect("HID A");
        let shift = PhysicalKey::new(0xE1).expect("HID LeftShift");
        direct
            .pointer(
                ButtonPointer {
                    x: 10,
                    y: 20,
                    buttons: Buttons::PRIMARY,
                },
                (100, 100),
            )
            .unwrap();
        direct
            .key(Key {
                key: shift,
                transition: KeyTransition::Down,
            })
            .unwrap();
        direct
            .key(Key {
                key: key_a,
                transition: KeyTransition::Down,
            })
            .unwrap();

        direct.finish();

        assert!(ended.load(Ordering::Acquire));
        assert_eq!(
            *queued.lock().unwrap(),
            vec![
                Event::Motion(Buttons::NONE),
                Event::Key(key_a, KeyTransition::Up),
                Event::Key(shift, KeyTransition::Up),
            ]
        );
    }

    /// Priority sound and cursor messages bypass an active `pace_until` timer, and `next_is_paced`
    /// flips back to true right after they pop so the writer batch loop stops before popping the
    /// next paced video chunk early.
    #[test]
    fn outbox_priority_bypass_stops_before_paced_video_chunk() {
        let mut out = Outbox::default();
        out.push_frame(1, vec![vec![1; 15], vec![2; 16384], vec![3; 16384]], true);
        // Header (index 0) is not paced; chunk 1 is paced.
        assert!(!out.next_is_paced());
        let Some(OutNext::Binary(header)) = out.next() else {
            panic!("expected binary header");
        };
        assert_eq!(header.pace_bytes, 0);
        assert!(out.next_is_paced());

        // Inject priority sound and cursor while paced chunk 1 waits behind `pace_until`.
        out.sound.push_back(vec![11, 1, 2]);
        out.cursor = Some(vec![30, 1]);
        assert!(!out.next_is_paced());

        // Drain while `!out.next_is_paced()` (the writer loop's `pace_until.is_some()` guard):
        // only sound and cursor pop; paced video chunks remain queued.
        let mut popped = Vec::new();
        while !out.next_is_paced() {
            let Some(OutNext::Binary(msg)) = out.next() else {
                break;
            };
            popped.push(msg.bytes);
        }
        assert_eq!(popped, vec![vec![11, 1, 2], vec![30, 1]]);
        assert!(out.next_is_paced(), "paced chunk 1 stays queued");
        assert_eq!(out.frames.len(), 2);
    }

    /// StartupGate caps Frame 0 to `STARTUP_RATE_CAP` (2 Mbps / QP 48); on a 120–140 ms RTT WAN
    /// link an AV1 keyframe is ~20–25 KB (`~1.4 Mbps < current / 2`), which is app-limited by the
    /// startup cap itself. When Frame 0 completes cleanly within `ACK_GRACE`, StartupGate must
    /// upgrade cleanly without calling `adapt_startup` and crushing the session to Tier 0.
    #[test]
    fn startup_gate_does_not_crush_app_limited_frame0_within_ack_grace() {
        let start = Instant::now();
        let desktop_vp = GuestViewport::new(2560, 1440, 1000, 60).unwrap();
        let mut pace = Pace::new_for_route(None, true);
        pace.seed_viewport(desktop_vp);
        let mut startup = StartupGate::new(Some(desktop_vp), false);

        let mut rate = pace.rate();
        startup.apply_rate(&mut rate);
        assert_eq!(rate.bits_per_second, STARTUP_RATE_CAP);
        assert_eq!(rate.max_qp, STARTUP_MAX_QP);

        // Frame 0: 25 KB AV1 keyframe ACKed in 140 ms (cleanly within ACK_GRACE = 500 ms).
        pace.sent(1, 25_000, 25_000, true, start);
        let ack_at = start + Duration::from_millis(140);
        pace.shown(1, ack_at);
        assert!(
            startup.on_ack(&mut pace, ack_at),
            "clean Frame 0 within ACK_GRACE must trigger immediate upgrade"
        );
        assert_eq!(
            pace.rate().bits_per_second,
            pace::START_RATE,
            "app-limited Frame 0 must not crush pace.rate to Tier 0"
        );

        // Negative control: a genuinely narrow link where capped Frame 0 takes 700 ms (> ACK_GRACE)
        // still adapts startup downward immediately.
        let mut narrow_pace = Pace::new_for_route(None, true);
        narrow_pace.seed_viewport(desktop_vp);
        let mut narrow_startup = StartupGate::new(Some(desktop_vp), false);
        let mut narrow_rate = narrow_pace.rate();
        narrow_startup.apply_rate(&mut narrow_rate);
        narrow_pace.sent(1, 25_000, 25_000, true, start);
        let slow_ack = start + Duration::from_millis(700);
        narrow_pace.shown(1, slow_ack);
        assert!(!narrow_startup.on_ack(&mut narrow_pace, slow_ack));
        assert!(
            narrow_pace.rate().bits_per_second < 1_000_000,
            "genuinely slow Frame 0 past ACK_GRACE must adapt startup down (got {})",
            narrow_pace.rate().bits_per_second
        );
    }

    /// Convergence-gated still-frame refinement paces refine frames at `SETTLE_INTERVAL`, stops
    /// early after 2 frames when residuals drop `<= 4 KiB` or after 4 frames when `<= 16 KiB`,
    /// runs up to `SETTLE_MAX_FRAMES` (8) for larger residuals, and resets cleanly on new changes.
    #[test]
    fn settle_schedule_paces_refinement_and_stops_early_on_small_residuals() {
        let mono = Instant::now();
        let mut timer = TimerInstant::now();

        // Case 1: small residuals (<= 4 KiB) stop early after 2 refine frames.
        let mut small = SettleSchedule::default();
        small.on_changed(mono, timer);
        assert!(small.is_pending(mono));
        assert!(!small.is_due(mono, timer), "paced by SETTLE_INTERVAL");
        timer += SETTLE_INTERVAL;
        assert!(small.is_due(mono, timer));
        small.on_refined(2_048, timer);
        assert!(
            small.is_pending(mono),
            "at least 2 refine frames before early stop"
        );
        timer += SETTLE_INTERVAL;
        assert!(small.is_due(mono, timer));
        small.on_refined(4_096, timer);
        assert!(
            !small.is_pending(mono),
            "stops after 2 frames once <= 4 KiB"
        );
        assert!(small.wake_at(mono).is_none());

        // Case 2: medium residuals (8 KiB) refine past frame 2 and stop at frame 4 (<= 16 KiB).
        let mut medium = SettleSchedule::default();
        medium.on_changed(mono, timer);
        for step in 1..=4u8 {
            timer += SETTLE_INTERVAL;
            assert!(medium.is_due(mono, timer), "step {step} due");
            medium.on_refined(8 * 1024, timer);
            assert_eq!(medium.is_pending(mono), step < 4, "after step {step}");
        }

        // Case 3: large residuals (32 KiB) refine up to SETTLE_MAX_FRAMES (8), then stop, and
        // a new changed picture restarts the schedule cleanly.
        let mut large = SettleSchedule::default();
        large.on_changed(mono, timer);
        for step in 1..=SETTLE_MAX_FRAMES {
            timer += SETTLE_INTERVAL;
            assert!(large.is_due(mono, timer), "large step {step} due");
            large.on_refined(32 * 1024, timer);
            assert_eq!(
                large.is_pending(mono),
                step < SETTLE_MAX_FRAMES,
                "after large step {step}"
            );
        }
        large.on_changed(mono + Duration::from_secs(1), timer);
        assert!(large.is_pending(mono + Duration::from_secs(1)));
        assert!(!large.is_pending(mono + Duration::from_secs(1) + SETTLE));
    }

    /// When an active WebRTC DataChannel lane ends (`LaneEvent::Ended`), `HostP2p::on_lane_ended()`
    /// must transition `P2pPhase::Active` back to `WebRtcReady` so subsequent browser WebRTC offers
    /// are accepted instead of silently dropped forever.
    #[cfg(feature = "webrtc-p2p")]
    #[tokio::test]
    async fn host_p2p_transitions_out_of_active_on_lane_ended_for_future_webrtc_offers() {
        let mut p2p = HostP2p::new(Arc::new(AtomicBool::new(true)), true);
        p2p.guest_seen = true;
        p2p.guest_allow = true;
        p2p.guest_can_probe = false;
        p2p.phase = P2pPhase::Active;

        let offer = rdx_guest::P2pRtcSignal {
            attempt_id: 2,
            kind: rdx_guest::RtcSignalKind::Offer,
            payload: "v=0\r\n".to_owned(),
        };
        // While Active, new offers are ignored.
        p2p.on_rtc_signal(offer.clone());
        assert_eq!(p2p.webrtc_attempts, 0);
        assert!(matches!(p2p.phase, P2pPhase::Active));

        // After LaneEvent::Ended notifies HostP2p, phase returns to WebRtcReady and accepts Offers.
        p2p.on_lane_ended();
        assert!(matches!(p2p.phase, P2pPhase::WebRtcReady));
        p2p.on_rtc_signal(offer);
        assert_eq!(p2p.webrtc_attempts, 1);
        assert!(matches!(p2p.phase, P2pPhase::WebRtcAnswering { .. }));
    }

    /// On hosts without a direct input channel (Windows/X11, `input_channel == None`),
    /// `dispatch_input_media` on L4 datagrams must NEVER silently drop reliable discrete inputs
    /// (`Key`, button-edge `ButtonPointer`/`Pointer`/`Motion`, `Wheel`) when `commands` is
    /// temporarily full or `waiting` already holds an earlier command, while pure hover moves drop
    /// without growing `waiting` and `can_accept_reliable()` gates further datagrams until drained.
    #[test]
    fn datagram_dispatch_preserves_reliable_inputs_under_backpressure_without_input_channel() {
        let (commands, mut desktop) = mpsc::channel(1);
        let mut to_desktop = ToDesktop::default();
        let mut input_channel = None;
        let mut tally = Tally::default();
        let size = Some((1920, 1080));
        let key_a = PhysicalKey::new(0x04).expect("HID A");

        // Fill the 1-slot desktop channel so every subsequent input hits backpressure.
        assert!(commands.try_send(Command::Wake).is_ok());

        // Pure hover moves on datagrams must drop cleanly without growing `waiting` or pausing
        // `can_accept_reliable()` / `is_reading()`.
        for x in 0..32u16 {
            assert!(dispatch_input_media(
                Media::ButtonPointer(ButtonPointer {
                    x,
                    y: 20,
                    buttons: Buttons::NONE,
                }),
                true,
                true,
                true,
                size,
                true,
                &mut to_desktop,
                &commands,
                &mut input_channel,
                &mut tally,
            )
            .is_ok());
            assert!(to_desktop.can_accept_reliable());
            assert!(to_desktop.is_reading());
            assert!(!to_desktop.is_waiting());
        }

        // One `INPUT` datagram carrying reliable actions interleaved with a pure drag move:
        // every reliable action must survive into `waiting` in order, even after the first one
        // makes `waiting` non-empty, while the pure drag move drops without growing `waiting`.
        let burst = [
            Media::Key(Key {
                key: key_a,
                transition: KeyTransition::Down,
            }),
            Media::ButtonPointer(ButtonPointer {
                x: 10,
                y: 20,
                buttons: Buttons::PRIMARY,
            }),
            Media::ButtonPointer(ButtonPointer {
                x: 15,
                y: 25,
                buttons: Buttons::PRIMARY,
            }),
            Media::Key(Key {
                key: key_a,
                transition: KeyTransition::Up,
            }),
            Media::ButtonPointer(ButtonPointer {
                x: 15,
                y: 25,
                buttons: Buttons::NONE,
            }),
            Media::Wheel(Wheel::new(0, 120).expect("wheel")),
            Media::Motion(Motion::new(4, -2, Buttons::PRIMARY).expect("motion press")),
            Media::Motion(Motion::new(1, 1, Buttons::NONE).expect("motion release")),
        ];
        for item in burst {
            assert!(dispatch_input_media(
                item,
                true,
                true,
                true,
                size,
                true,
                &mut to_desktop,
                &commands,
                &mut input_channel,
                &mut tally,
            )
            .is_ok());
        }
        assert!(
            !to_desktop.can_accept_reliable(),
            "next_lane_event must pause while reliable datagram commands wait to drain"
        );
        assert!(matches!(desktop.try_recv(), Ok(Command::Wake)));

        let mut drained = Vec::new();
        while let Some(cmd) = to_desktop.next() {
            commands.try_send(cmd).expect("slot freed");
            drained.push(desktop.try_recv().expect("delivered"));
        }
        assert!(to_desktop.can_accept_reliable() && to_desktop.is_reading());
        assert_eq!(
            drained.len(),
            7,
            "all 7 reliable items preserved, 1 pure drag dropped"
        );
        assert!(matches!(
            drained[0],
            Command::Key(Key {
                key,
                transition: KeyTransition::Down
            }) if key == key_a
        ));
        assert!(matches!(
            drained[1],
            Command::Pointer(
                ButtonPointer {
                    x: 10,
                    y: 20,
                    buttons
                },
                (1920, 1080)
            ) if buttons == Buttons::PRIMARY
        ));
        assert!(matches!(
            drained[2],
            Command::Key(Key {
                key,
                transition: KeyTransition::Up
            }) if key == key_a
        ));
        assert!(matches!(
            drained[3],
            Command::Pointer(
                ButtonPointer {
                    x: 15,
                    y: 25,
                    buttons
                },
                (1920, 1080)
            ) if buttons == Buttons::NONE
        ));
        assert!(matches!(drained[4], Command::Wheel(w) if w.dy() == 120));
        assert!(matches!(
            drained[5],
            Command::Motion(Movement {
                dx: 4,
                dy: -2,
                buttons
            }) if buttons == Buttons::PRIMARY
        ));
        assert!(matches!(
            drained[6],
            Command::Motion(Movement {
                dx: 1,
                dy: 1,
                buttons
            }) if buttons == Buttons::NONE
        ));
    }

    #[test]
    fn encoder_budget_accounts_for_wire_audio_profiles_redundancy_and_small_frame_shard_expansion()
    {
        // Encrypted wire audio budgets match real framing across stream, clean datagrams, and
        // redundant [seq-1, seq] datagrams.
        assert_eq!(
            sound_wire_budget_bps(SoundOpusProfile::FullStereo, false, false),
            157_600
        );
        assert_eq!(
            sound_wire_budget_bps(SoundOpusProfile::ReducedStereo, false, false),
            93_600
        );
        assert_eq!(
            sound_wire_budget_bps(
                SoundOpusProfile::NarrowMonoDtx {
                    bitrate_bps: NARROW_SOUND_BITRATE,
                },
                false,
                false,
            ),
            57_600
        );
        assert_eq!(
            sound_wire_budget_bps(SoundOpusProfile::ReducedStereo, true, true),
            177_600,
            "64 kbps stereo with [seq-1, seq] datagram redundancy burns 177.6 kbps on the wire"
        );
        assert_eq!(
            sound_wire_budget_bps(
                SoundOpusProfile::NarrowMonoDtx {
                    bitrate_bps: NARROW_SOUND_BITRATE,
                },
                true,
                true,
            ),
            105_600
        );
        assert_eq!(
            sound_wire_budget_bps(
                SoundOpusProfile::NarrowMonoDtx {
                    bitrate_bps: NARROW_SOUND_BITRATE,
                },
                true,
                false,
            ),
            64_000
        );

        let dg_ask = |audio_redundant, control_wire_bps| LaneAsk {
            parity_permille: Some(200),
            datagram_size: Some(1148),
            audio_redundant,
            control_wire_bps,
            ..LaneAsk::default()
        };

        // At 900 kbps / 20 fps with redundant NarrowMonoDtx audio and 20 kbps PING/RETX,
        // MIN_M=2 parity + shard headers + padding must hold actual resulting wire <= 900 kbps.
        let target_900k = encoder_video_bitrate_bps(
            900_000,
            20,
            Some(SoundOpusProfile::NarrowMonoDtx {
                bitrate_bps: NARROW_SOUND_BITRATE,
            }),
            dg_ask(true, 20_000),
        );
        let frame_bytes = (target_900k as usize / (20 * 8)) + rdx_guest::datagram::PREFIX_LEN;
        let k = frame_bytes.div_ceil(1100);
        let m = 2usize.max((k * 200).div_ceil(1000));
        let actual_wire_bps = (k + m) * 1148 * 20 * 8 + 105_600 + 20_000;
        assert!(
            actual_wire_bps <= 900_000,
            "900 kbps target {target_900k} bps expanded to {actual_wire_bps} bps wire (k={k}, m={m})"
        );

        // Disabling redundancy or silencing audio reclaims wire headroom for video immediately.
        let target_clean = encoder_video_bitrate_bps(
            900_000,
            20,
            Some(SoundOpusProfile::NarrowMonoDtx {
                bitrate_bps: NARROW_SOUND_BITRATE,
            }),
            dg_ask(false, 20_000),
        );
        let target_silent = encoder_video_bitrate_bps(900_000, 20, None, dg_ask(true, 20_000));
        assert!(target_clean > target_900k);
        assert!(target_silent > target_clean);

        // Extreme narrow links (500 kbps) clamp cleanly to MIN_VIDEO_ENCODER_BPS instead of 0.
        let target_500k = encoder_video_bitrate_bps(
            500_000,
            15,
            Some(SoundOpusProfile::NarrowMonoDtx {
                bitrate_bps: NARROW_SOUND_BITRATE,
            }),
            dg_ask(true, 16_000),
        );
        assert_eq!(target_500k, MIN_VIDEO_ENCODER_BPS);

        // At 8 Mbps start rate with FullStereo datagrams, encoder target still stays well above
        // Tier 3 full resolution (>= 3 Mbps).
        let target_8m = encoder_video_bitrate_bps(
            8_000_000,
            60,
            Some(SoundOpusProfile::FullStereo),
            dg_ask(true, 8_000),
        );
        assert!(
            target_8m > 5_000_000,
            "8 Mbps budget must not starve high-rate video: {target_8m}"
        );
    }

    #[test]
    fn narrow_proxied_tcp_keyframes_apply_qp_and_size_discipline_without_affecting_p_frames_or_quality_state(
    ) {
        use std::sync::Mutex;

        struct RecordingSource {
            recorded: Arc<Mutex<Vec<(VideoRate, bool)>>>,
            current_rate: Option<VideoRate>,
            pending_key: Option<bool>,
        }
        impl VideoSource for RecordingSource {
            fn codecs(&self) -> u8 {
                Codec::H264.bit()
            }
            fn latch(&mut self) -> Result<Option<Latched>, VideoFault> {
                Ok(Some(Latched {
                    width: 1280,
                    height: 720,
                    is_new: true,
                }))
            }
            fn submit(
                &mut self,
                _size: (u16, u16),
                _codec: VideoCodec,
                key: bool,
            ) -> Result<(), VideoFault> {
                let rate = self.current_rate.expect("set_rate before submit");
                self.recorded.lock().unwrap().push((rate, key));
                self.pending_key = Some(key);
                Ok(())
            }
            fn poll(&mut self) -> VideoPoll {
                let Some(key) = self.pending_key.take() else {
                    return VideoPoll::Pending;
                };
                VideoPoll::Frame(VideoFrame {
                    key,
                    annex_b: vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }, 0x88],
                })
            }
            fn set_rate(&mut self, rate: VideoRate) {
                self.current_rate = Some(rate);
            }
        }
        struct DummyDesktop;
        impl SharedDesktop for DummyDesktop {
            fn begin(&mut self) -> Result<(), DesktopFault> {
                Ok(())
            }
            fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
                Ok(None)
            }
            fn point(&mut self, _: Pointer, _: (u16, u16)) -> Result<(), DesktopFault> {
                Ok(())
            }
            fn end(&mut self) {}
        }

        // Gate check: active only on proxied TCP < 2 Mbps (or datagram->proxied fallback F'),
        // never on >= 2 Mbps, unproxied, steady datagrams, or steady Manual mode.
        assert!(is_narrow_proxied_keyframe_path(
            true, false, false, 1_200_000, false
        ));
        assert!(is_narrow_proxied_keyframe_path(
            true, true, true, 1_200_000, false
        ));
        assert!(is_narrow_proxied_keyframe_path(
            true, true, true, 1_200_000, true
        ));
        assert!(!is_narrow_proxied_keyframe_path(
            true, false, false, 2_000_000, false
        ));
        assert!(!is_narrow_proxied_keyframe_path(
            false, false, false, 1_200_000, false
        ));
        assert!(!is_narrow_proxied_keyframe_path(
            true, true, false, 1_200_000, false
        ));
        assert!(!is_narrow_proxied_keyframe_path(
            true, false, false, 1_200_000, true
        ));

        let recorded = Arc::new(Mutex::new(Vec::new()));
        let (shots_tx, mut shots_rx) = mpsc::channel(8);
        let mut desktop = DummyDesktop;
        let mut run = Running {
            shots: shots_tx,
            held: None,
            buttons: Buttons::NONE,
            keys: BTreeSet::new(),
            kept: None,
            unsent: false,
            source: Some(Box::new(RecordingSource {
                recorded: Arc::clone(&recorded),
                current_rate: None,
                pending_key: None,
            })),
            video_unsent: false,
            key_owed: false,
            keyed: Some(((1280, 720), VideoCodec::H264)),
            rate: None,
            pending: None,
            video_retries: 0,
            cursor_hidden: false,
        };
        let steady = VideoRate {
            bits_per_second: 1_200_000,
            frames_per_second: 20,
            max_qp: 44,
        };
        let mut drive = |frame: u32, key: bool, scale_permille: u16| -> u32 {
            let quality = Quality {
                settings: Settings {
                    scale_permille,
                    ..Settings::guest_default()
                },
                serial: None,
                viewport: None,
            };
            assert!(shoot_video(
                &mut desktop,
                &mut run,
                frame,
                false,
                VideoAsk {
                    codec: VideoCodec::H264,
                    key,
                    settling: false,
                    rate: steady,
                    narrow_keyframe: true,
                },
                quality,
            )
            .is_none());
            publish_video(&mut desktop, &mut run);
            match shots_rx.try_recv().expect("shot published") {
                Shot::Frame { bitrate_kbps, .. } => bitrate_kbps,
                _ => panic!("expected Shot::Frame"),
            }
        };

        // 1. Steady P-frame at 1280x720 keeps normal 1.2 Mbps / max_qp=44.
        let reported_p1 = drive(1, false, 1000);
        // 2. Mid-session tier drop (1000 -> 750 permille) forces a replacement keyframe (starts_stream).
        let reported_tier_drop = drive(2, false, 750);
        // 3. Subsequent P-frame restores normal 1.2 Mbps / max_qp=44 immediately.
        let reported_p2 = drive(3, false, 750);
        // 4. Explicit keyframe (fallback F', tab return, or decoder reset) also applies discipline.
        let reported_explicit_key = drive(4, true, 750);

        // Steady-state reported bitrate_kbps for QualityState must never flicker across keyframes.
        assert_eq!(reported_p1, 1200);
        assert_eq!(reported_tier_drop, 1200);
        assert_eq!(reported_p2, 1200);
        assert_eq!(reported_explicit_key, 1200);

        let calls = recorded.lock().unwrap().clone();
        assert_eq!(calls.len(), 4);
        assert_eq!(
            calls[0],
            (steady, false),
            "steady P-frame keeps normal rate"
        );
        assert!(calls[1].1, "tier drop must submit a keyframe");
        assert_eq!(
            calls[1].0.max_qp,
            pace::NARROW_KEYFRAME_MAX_QP,
            "tier-drop replacement keyframe on narrow proxied TCP must raise max_qp to 48"
        );
        assert!(
            calls[1].0.bits_per_second < steady.bits_per_second,
            "tier-drop replacement keyframe must tighten bitrate below steady rate: {:?}",
            calls[1].0
        );
        assert_eq!(
            calls[2],
            (steady, false),
            "following P-frame must restore steady max_qp=44 and bitrate"
        );
        assert!(calls[3].1, "explicit key ask must submit a keyframe");
        assert_eq!(
            calls[3].0.max_qp,
            pace::NARROW_KEYFRAME_MAX_QP,
            "fallback/reset keyframe on narrow proxied TCP must raise max_qp to 48"
        );
        assert_eq!(calls[3].0.bits_per_second, calls[1].0.bits_per_second);
    }

    #[test]
    fn mic_dedupe_accepts_reused_reset_seq_for_new_utterance_and_dedupes_cross_lane_copy() {
        let frame = |seq: u32, capture_us: u64, reset: bool| MicAudio {
            seq,
            capture_us,
            codec: rdx_guest::MIC_CODEC_OPUS_MONO_20MS,
            reset,
            pause: false,
            opus: vec![0xaa],
        };

        let mut dedupe = MicDedupe::default();
        // Utterance 1 starts at seq = 0 with reset = true and runs 16 frames (< 64-frame window).
        assert!(dedupe.accept(&frame(0, 10_000, true)));
        assert!(
            !dedupe.accept(&frame(0, 10_000, true)),
            "identical cross-lane duplicate of active reset frame must be dropped"
        );
        for seq in 1..16u32 {
            assert!(dedupe.accept(&frame(seq, 10_000 + u64::from(seq) * 20_000, false)));
        }

        // Utterance 2 reuses seq = 0 with reset = true within 64 frames of Utterance 1:
        // must be accepted along with its entire subsequent burst!
        assert!(
            dedupe.accept(&frame(0, 500_000, true)),
            "new utterance reusing seq == last_reset must not be dropped"
        );
        assert!(
            !dedupe.accept(&frame(0, 500_000, true)),
            "duplicate of Utterance 2's reset frame must still be dropped"
        );
        assert!(
            !dedupe.accept(&frame(0, 10_000, true)),
            "delayed stale reset frame from Utterance 1 must not clobber Utterance 2"
        );
        for seq in 1..16u32 {
            assert!(
                dedupe.accept(&frame(seq, 500_000 + u64::from(seq) * 20_000, false)),
                "Utterance 2 seq {seq} must be accepted"
            );
        }

        // Toggling mic_active false -> true resets `MicDedupe`, so even a recreated encoder
        // restarting at (seq=0, capture_us=0, reset=false) is accepted.
        let mut active = true;
        let mut out = Outbox::default();
        apply_mic_state(
            MicState {
                state: MicHostState::HostOff,
                flags: rdx_guest::MicStateFlags::default(),
            },
            &mut active,
            &mut dedupe,
            None,
            &mut out,
        );
        assert!(!active);
        apply_mic_state(
            MicState {
                state: MicHostState::Active,
                flags: rdx_guest::MicStateFlags::default(),
            },
            &mut active,
            &mut dedupe,
            None,
            &mut out,
        );
        assert!(active);
        assert!(
            dedupe.accept(&frame(0, 0, false)),
            "false -> true mic_active transition must reset MicDedupe"
        );
    }

    #[tokio::test]
    async fn serve_without_offer_never_emits_mic_state_and_rejects_mic_request() {
        use futures_util::{SinkExt, StreamExt};
        use rdx_guest::{
            accept, encode, guest::Dial, web_keypair, FrameReader, FrameStep, GuestLink,
            GuestRequest, HostHello, MicRequestFlags, MicRequestState, MicStateFlags, WebKeys,
            WebOpened, NO_PASSWORD,
        };
        use tokio::net::TcpListener;
        use tokio_tungstenite::{accept_async, connect_async, tungstenite::Message};

        struct DummyDesktop;
        impl SharedDesktop for DummyDesktop {
            fn begin(&mut self) -> Result<(), DesktopFault> {
                Ok(())
            }
            fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
                Ok(None)
            }
            fn point(&mut self, _: Pointer, _: (u16, u16)) -> Result<(), DesktopFault> {
                Ok(())
            }
            fn end(&mut self) {}
        }
        struct ActiveSink;
        impl MicSink for ActiveSink {
            fn on_request(&mut self, _: MicRequest) -> Option<MicState> {
                Some(MicState {
                    state: MicHostState::Active,
                    flags: MicStateFlags::default(),
                })
            }
            fn on_audio(&mut self, _: MicAudio) {}
        }

        // Stand up a loopback WebSocket pair and Noise transport channel pair.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            accept_async(crate::wire::Wire::Plain(tcp))
                .await
                .expect("ws accept")
        });
        let (client_ws, _) = connect_async(format!("ws://{addr}"))
            .await
            .expect("ws connect");
        let server_ws = server_task.await.expect("server ws");
        let (host_write, host_read) = server_ws.split();
        let (mut guest_write, mut guest_read) = client_ws.split();

        let (host_priv, host_pub) = web_keypair().expect("host keys");
        let (browser_priv, browser_pub) = web_keypair().expect("browser keys");
        let grant = b"serve-without-offer-test-grant";
        let (dial, msg1) = Dial::start_web(WebKeys {
            own_private: &browser_priv,
            peer_public: &host_pub,
            psk: &NO_PASSWORD,
            grant,
        })
        .expect("start_web");
        let opened = WebOpened::open(
            &msg1,
            WebKeys {
                own_private: &host_priv,
                peer_public: &browser_pub,
                psk: &NO_PASSWORD,
                grant,
            },
        )
        .expect("open");
        let instance: rdx_protocol::HostInstance =
            "0000000000000000000000000000000000000000000000000000000000000001"
                .parse()
                .expect("instance");
        let hello = HostHello::with_capabilities(instance, [1u8; 32], 0);
        let (answering, msg2) = opened.answer(&NO_PASSWORD, &hello).expect("answer");
        let (mut guest_channel, _, msg3) =
            dial.finish(&msg2, GuestRequest::new(true)).expect("finish");
        let (host_channel, _) = answering.confirm(&msg3).expect("confirm");

        let links = crate::links::GuestLinks::new();
        let link_id = GuestLink::mint().expect("mint").id();
        let clock = crate::system_clock();
        links
            .hold_web(link_id, clock(), Duration::from_secs(60))
            .expect("hold_web");
        let mut watch = links.watch(link_id, clock).expect("watch");
        let screen = crate::dial::Screen::new();
        let seat = screen.try_take().expect("seat");
        let mut pipe = GuestPipe::web(
            host_channel,
            (host_write, host_read),
            watch.clone(),
            true,
            true,
            None,
            0,
            seat,
            crate::dial::SeatTexts::direct(),
        );
        let (desktop, desktop_thread) =
            DesktopWorker::start(Box::new(DummyDesktop)).expect("desktop worker");
        let (_shots_tx, shots_rx) = mpsc::channel(2);
        let (_wake_tx, wakes_rx) = mpsc::channel(1);
        let (state_tx, state_rx) = mpsc::channel(4);
        // Queue an async MicState before `serve()` starts with `offer = None`!
        state_tx
            .send(MicState {
                state: MicHostState::Active,
                flags: MicStateFlags::default(),
            })
            .await
            .expect("send state");
        let mut media = FromDesktop {
            shots: shots_rx,
            wakes: wakes_rx,
            sound: None,
            mic: Some(MicFeed::with_states(Box::new(ActiveSink), state_rx)),
            cursor: None,
            input_channel: None,
        };
        let owner_session: crate::OwnerGate = Arc::new(|| false);
        let mut pace = Pace::new_for_route(None, true);
        let mut sizer = Sizer::default();
        let mut tally = Tally::default();

        // Guest sends MicRequest; with `offer = None`, host must NEVER emit tag 37 MicState
        // and must end the session as Damaged on MicRequest.
        let req_bytes = encode(&Media::MicRequest(MicRequest {
            state: MicRequestState::Active,
            flags: MicRequestFlags::default(),
        }))
        .expect("encode req");
        let sealed_req = guest_channel.seal(&req_bytes).expect("seal req");
        let guest_task = tokio::spawn(async move {
            // Give host a chance to wrongly drain `next_mic_state` first.
            tokio::time::sleep(Duration::from_millis(30)).await;
            let _ = guest_write.send(Message::Binary(sealed_req.into())).await;
            let mut reader = FrameReader::default();
            while let Some(Ok(msg)) = guest_read.next().await {
                if let Message::Binary(bytes) = msg {
                    let plain = guest_channel.open(&bytes).expect("open");
                    let step = accept(&mut reader, &plain)
                        .expect("host must never emit malformed tag 37 MicState without OfferExt");
                    assert!(
                        !matches!(step, FrameStep::Media(Media::MicState(_))),
                        "tag 37 MicState must never be sent when offer is None"
                    );
                }
            }
        });

        let end = tokio::time::timeout(
            Duration::from_secs(5),
            serve(
                &mut pipe,
                &desktop,
                &mut watch,
                &mut media,
                None,
                &owner_session,
                (&mut pace, &mut sizer, &mut tally, None),
            ),
        )
        .await
        .expect("serve finished");
        drop(pipe);
        guest_task.await.expect("guest verified zero tag 37 frames");
        desktop.stop();
        let _ = desktop_thread.join();
        assert_eq!(
            end,
            SessionEnd::Damaged,
            "MicRequest without Offer/OfferExt must close as Damaged"
        );
    }
}
