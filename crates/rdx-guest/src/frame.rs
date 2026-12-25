//! The splice carries the sealed bytes and does not decode them.

use crate::datagram::{self, Answer, FromHost, Path, Switch};
use crate::p2p::is_valid_p2p_socket_addr;
use crate::HandshakeError;
use rdx_input::{
    mic::{MicHostState, MicRequest, MicRequestFlags, MicRequestState, MicState, MicStateFlags},
    quality::Settings,
    KeyTransition, PhysicalKey,
};
use std::collections::VecDeque;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// A screen's picture as a desktop hands it over, before the host fits and compresses it.
/// It is never sent as it is: a guest is sent JPEG, or video once it has chosen a codec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    pub width: u16,
    pub height: u16,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pointer {
    pub x: u16,
    pub y: u16,
    pub down: bool,
}

/// One key a guest pressed, let go of or that repeats, by its HID usage, as RDXI's key body
/// carries it (packet kind 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    pub key: PhysicalKey,
    pub transition: KeyTransition,
}

/// The buttons a guest holds: bit 0 primary, bit 1 secondary, bit 2 middle. No other bit is a
/// button, so a set with one is never made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Buttons(u8);

impl Buttons {
    pub const NONE: Self = Self(0);
    pub const PRIMARY: Self = Self(0x01);
    pub const SECONDARY: Self = Self(0x02);
    pub const MIDDLE: Self = Self(0x04);
    const KNOWN: u8 = Self::PRIMARY.0 | Self::SECONDARY.0 | Self::MIDDLE.0;

    /// The set these bits name, or `None` when a bit is not one of the three buttons.
    pub const fn new(bits: u8) -> Option<Self> {
        if bits & !Self::KNOWN != 0 {
            return None;
        }
        Some(Self(bits))
    }

    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Whether every button of `other` is held in this set.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// An absolute pointer and the whole set of buttons held after it, from a guest that was offered
/// [`OFFERS_POINTER`]. Every message carries the whole set, so a lost edge cannot leave a button
/// held: the host works out the presses and releases from the change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ButtonPointer {
    pub x: u16,
    pub y: u16,
    pub buttons: Buttons,
}

/// The most a [`Motion`] moves on either axis. A page splits a larger sum across messages.
pub const MAX_MOTION: i16 = 16_384;

/// Relative movement in the guest's counts, then the whole set of buttons held after it, from a
/// guest that was offered [`OFFERS_POINTER`]. Within [`MAX_MOTION`] on each axis by construction.
/// A movement of nothing is how a button changes while the page holds the pointer locked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Motion {
    dx: i16,
    dy: i16,
    buttons: Buttons,
}

impl Motion {
    /// `None` when either axis moves more than [`MAX_MOTION`], `i16::MIN` among them.
    pub const fn new(dx: i16, dy: i16, buttons: Buttons) -> Option<Self> {
        if dx.unsigned_abs() > MAX_MOTION as u16 || dy.unsigned_abs() > MAX_MOTION as u16 {
            return None;
        }
        Some(Self { dx, dy, buttons })
    }

    pub const fn dx(self) -> i16 {
        self.dx
    }

    pub const fn dy(self) -> i16 {
        self.dy
    }

    pub const fn buttons(self) -> Buttons {
        self.buttons
    }
}

/// The most a [`Wheel`] scrolls on either axis, as RDXI's wheel is bounded (packet kind 7).
pub const MAX_WHEEL: i16 = 4_096;

/// Wheel steps in pixels, applied at the host's current cursor, from a guest that was offered
/// [`OFFERS_POINTER`]. Within [`MAX_WHEEL`] on each axis by construction; a step of nothing is
/// taken, as RDXI takes one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wheel {
    dx: i16,
    dy: i16,
}

impl Wheel {
    /// `None` when either axis scrolls more than [`MAX_WHEEL`].
    pub const fn new(dx: i16, dy: i16) -> Option<Self> {
        if dx.unsigned_abs() > MAX_WHEEL as u16 || dy.unsigned_abs() > MAX_WHEEL as u16 {
            return None;
        }
        Some(Self { dx, dy })
    }

    pub const fn dx(self) -> i16 {
        self.dx
    }

    pub const fn dy(self) -> i16 {
        self.dy
    }
}

/// A compressed desktop frame. This crate frames it and does not decode it: `width` and
/// `height` are what its header says, which a decoder checks against the image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Jpeg {
    pub width: u16,
    pub height: u16,
    /// The number its host gave it (tag 6), or `None` for a frame from an older host (tag 5),
    /// which a page does not say it has shown.
    pub frame: Option<u32>,
    pub bytes: Vec<u8>,
}

/// A video frame, which a page hands its browser's decoder: H.264 and HEVC as an access unit
/// in Annex B, AV1 as one temporal unit of OBUs in the low-overhead format, every OBU with its
/// size field and the sequence header OBU first in every key frame, as a Direct session carries
/// it (docs/direct.md §3.3). This crate frames it and does not decode it: `width` and `height`
/// are what its header says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Video {
    pub width: u16,
    pub height: u16,
    /// The number its host gave it, in the one sequence of the session's JPEG and video frames.
    pub frame: u32,
    /// A frame a decoder can start from. Every other frame depends on the frames before it.
    pub key: bool,
    pub codec: VideoCodec,
    pub bytes: Vec<u8>,
}

/// How a host compresses the frames it sends. JPEG is what every host sends and every page
/// reads; a host offers a video codec only when its desktop can encode it, and sends it only
/// once its guest chose it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Jpeg,
    H264,
    Hevc,
    Av1,
}

impl Codec {
    /// The bit an offer sets for this codec. JPEG needs no offer and has none.
    pub const fn bit(self) -> u8 {
        match self.video() {
            Some(video) => video.bit(),
            None => 0,
        }
    }

    /// Whether a host whose offer was `bits` sends this codec when chosen. Every offer offers
    /// JPEG.
    pub const fn is_offered(self, bits: u8) -> bool {
        match self.video() {
            Some(video) => bits & video.bit() != 0,
            None => true,
        }
    }

    /// A choice's byte: 0 JPEG, 1 H.264, 2 HEVC, 3 AV1.
    pub const fn byte(self) -> u8 {
        match self.video() {
            Some(video) => video.byte(),
            None => 0,
        }
    }

    /// The codec a choice's byte names: 0 JPEG, 1 H.264, 2 HEVC, 3 AV1.
    pub const fn of_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Jpeg),
            _ => match VideoCodec::of_byte(byte) {
                Some(video) => Some(video.codec()),
                None => None,
            },
        }
    }

    /// The video codec this is, or `None` for JPEG.
    pub const fn video(self) -> Option<VideoCodec> {
        match self {
            Self::Jpeg => None,
            Self::H264 => Some(VideoCodec::H264),
            Self::Hevc => Some(VideoCodec::Hevc),
            Self::Av1 => Some(VideoCodec::Av1),
        }
    }
}

/// A codec a video frame is in, which its header names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
}

impl VideoCodec {
    /// Best first: the order a guest chooses in, as a Direct session's host does.
    pub const BEST_FIRST: [Self; 3] = [Self::Av1, Self::Hevc, Self::H264];

    /// The offer's bit: H.264 bit 0, HEVC bit 1, AV1 bit 2, as a Direct session's codec bits
    /// are.
    pub const fn bit(self) -> u8 {
        match self {
            Self::H264 => 0x01,
            Self::Hevc => 0x02,
            Self::Av1 => 0x04,
        }
    }

    /// The byte a choice and a video header carry: 1 H.264, 2 HEVC, 3 AV1, as a Direct
    /// session's codec ids are.
    pub const fn byte(self) -> u8 {
        match self {
            Self::H264 => 1,
            Self::Hevc => 2,
            Self::Av1 => 3,
        }
    }

    pub const fn of_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::H264),
            2 => Some(Self::Hevc),
            3 => Some(Self::Av1),
            _ => None,
        }
    }

    pub const fn codec(self) -> Codec {
        match self {
            Self::H264 => Codec::H264,
            Self::Hevc => Codec::Hevc,
            Self::Av1 => Codec::Av1,
        }
    }
}

/// The offer's bit for sound: a host whose desktop has a sound feed sets it.
pub const OFFERS_SOUND: u8 = 0x80;
pub const OFFERS_QUALITY: u8 = 0x40;
pub const OFFERS_RECEIVE_PROGRESS: u8 = 0x20;
/// The offer's bit for keys: the host's desktop applies a guest's keys and this session lets this
/// guest use them. A guest sends a key only after an offer with it, since a host that did not
/// offer keys ends the session over one.
pub const OFFERS_KEYS: u8 = 0x08;
/// The offer's bit for the pointer's buttons, movement and wheel: the host's desktop applies
/// button sets, movement and the wheel, and this guest was granted input. A guest sends tags 17,
/// 18 and 19 only after an offer with it, since a host that did not offer the pointer ends the
/// session over one.
pub const OFFERS_POINTER: u8 = 0x10;
/// The bits of the video codecs this build knows.
pub const KNOWN_CODECS: u8 =
    VideoCodec::H264.bit() | VideoCodec::Hevc.bit() | VideoCodec::Av1.bit();

/// Magic `x` value inside a host-to-page tag-2 sentinel carrying [`Media::OfferExt`].
pub const OFFER_EXT_MAGIC: u16 = u16::from_be_bytes(*b"RD");
/// Extended host offer bit for 0 ms local OS cursor updates (carried in [`Media::OfferExt`]).
pub const OFFERS_EXT_CURSOR: u16 = 0x0001;
/// Extended host offer bit for opt-in host-to-browser pacing diagnostics (`Media::DiagnosticsMode`
/// and `Media::PaceStats`, carried in [`Media::OfferExt`]).
pub const OFFERS_EXT_DIAGNOSTICS: u16 = 0x0002;
/// Extended host offer bit for viewer-to-host microphone forwarding (`Media::MicRequest`,
/// `Media::MicState`, and `Media::MicAudio`, carried in [`Media::OfferExt`]).
pub const OFFERS_EXT_MICROPHONE: u16 = 0x0004;
/// Maximum physical width or height of a custom cursor PNG in pixels.
pub const MAX_CURSOR_PIXELS: u16 = 256;
/// Maximum CSS width or height of a custom cursor PNG (`pixels.div_ceil(scale)`).
pub const MAX_CURSOR_CSS_PIXELS: u16 = 128;
/// Maximum integer device scale factor for a custom cursor PNG.
pub const MAX_CURSOR_SCALE: u8 = 4;
/// Maximum byte length of a custom cursor PNG payload (fits inside one Noise message).
pub const MAX_CURSOR_PNG_BYTES: usize = 32 * 1024;
/// Number of custom cursor shapes the host retains in its LRU cache for [`CursorUpdate::Use`].
pub const CURSOR_HOST_CACHE_SHAPES: usize = 16;
/// Minimum number of custom cursor shapes a viewer retains in its LRU cache.
pub const CURSOR_VIEWER_CACHE_SHAPES: usize = 32;

/// Whether the viewer renders its own local OS cursor (`Local`, host hides cursor in video) or
/// lets the host draw the cursor into video (`Remote`, legacy default).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorMode {
    Remote,
    Local,
}

impl CursorMode {
    pub const fn byte(self) -> u8 {
        match self {
            Self::Remote => 0,
            Self::Local => 1,
        }
    }

    pub const fn of_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Remote),
            1 => Some(Self::Local),
            _ => None,
        }
    }
}

/// Standard CSS cursor keywords carried on the 1-byte fast path (tag 30).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CursorKeyword {
    Default = 0,
    Text = 1,
    Pointer = 2,
    Crosshair = 3,
    EwResize = 4,
    NsResize = 5,
    NeswResize = 6,
    NwseResize = 7,
    Move = 8,
    Grab = 9,
    Grabbing = 10,
    Wait = 11,
    Progress = 12,
    NotAllowed = 13,
    None = 14,
}

impl CursorKeyword {
    pub const fn byte(self) -> u8 {
        self as u8
    }

    pub const fn of_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Default),
            1 => Some(Self::Text),
            2 => Some(Self::Pointer),
            3 => Some(Self::Crosshair),
            4 => Some(Self::EwResize),
            5 => Some(Self::NsResize),
            6 => Some(Self::NeswResize),
            7 => Some(Self::NwseResize),
            8 => Some(Self::Move),
            9 => Some(Self::Grab),
            10 => Some(Self::Grabbing),
            11 => Some(Self::Wait),
            12 => Some(Self::Progress),
            13 => Some(Self::NotAllowed),
            14 => Some(Self::None),
            _ => None,
        }
    }

    pub const fn css(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Text => "text",
            Self::Pointer => "pointer",
            Self::Crosshair => "crosshair",
            Self::EwResize => "ew-resize",
            Self::NsResize => "ns-resize",
            Self::NeswResize => "nesw-resize",
            Self::NwseResize => "nwse-resize",
            Self::Move => "move",
            Self::Grab => "grab",
            Self::Grabbing => "grabbing",
            Self::Wait => "wait",
            Self::Progress => "progress",
            Self::NotAllowed => "not-allowed",
            Self::None => "none",
        }
    }
}

/// A custom PNG cursor shape (tag 31), bounded to safe dimensions, hotspot, and byte length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorShape {
    pub id: u32,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub scale: u8,
    pub png: Vec<u8>,
}

impl CursorShape {
    /// Validates `id`, `scale`, physical and CSS dimensions, hotspot bounds, PNG byte length,
    /// PNG signature, and `IHDR` dimensions matching `(width, height)`.
    pub fn is_valid(&self) -> bool {
        if self.id == 0
            || !(1..=MAX_CURSOR_SCALE).contains(&self.scale)
            || !(1..=MAX_CURSOR_PIXELS).contains(&self.width)
            || !(1..=MAX_CURSOR_PIXELS).contains(&self.height)
            || self.width.div_ceil(u16::from(self.scale)) > MAX_CURSOR_CSS_PIXELS
            || self.height.div_ceil(u16::from(self.scale)) > MAX_CURSOR_CSS_PIXELS
            || self.hotspot_x >= self.width
            || self.hotspot_y >= self.height
            || self.png.len() < MIN_PNG_BYTES
            || self.png.len() > MAX_CURSOR_PNG_BYTES
        {
            return false;
        }
        png_ihdr_dimensions(&self.png) == Some((u32::from(self.width), u32::from(self.height)))
    }
}

/// One host-to-page cursor update (tags 30-33).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorUpdate {
    Keyword(CursorKeyword),
    Shape(CursorShape),
    Use(u32),
    Hidden,
}

/// Active datagram carrier reported in [`PaceStats`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum PaceLaneKind {
    #[default]
    None = 0,
    Wt = 1,
    Udp = 2,
    WebRtc = 3,
}

impl PaceLaneKind {
    pub const fn of_bits(bits: u8) -> Option<Self> {
        match bits {
            0 => Some(Self::None),
            1 => Some(Self::Wt),
            2 => Some(Self::Udp),
            3 => Some(Self::WebRtc),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Wt => "wt",
            Self::Udp => "udp",
            Self::WebRtc => "webrtc",
        }
    }
}

/// Current primary rate or delivery constraint reported in [`PaceStats`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum PaceBottleneck {
    #[default]
    None = 0,
    Queue = 1,
    Loss = 2,
    Window = 3,
    Outbox = 4,
    Bytes = 5,
    Most = 6,
    Stalled = 7,
    DgHeld = 8,
    Encoder = 9,
    CarryCap = 10,
    Ceiling = 11,
    UserCap = 12,
    Startup = 13,
}

impl PaceBottleneck {
    pub const fn of_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::None),
            1 => Some(Self::Queue),
            2 => Some(Self::Loss),
            3 => Some(Self::Window),
            4 => Some(Self::Outbox),
            5 => Some(Self::Bytes),
            6 => Some(Self::Most),
            7 => Some(Self::Stalled),
            8 => Some(Self::DgHeld),
            9 => Some(Self::Encoder),
            10 => Some(Self::CarryCap),
            11 => Some(Self::Ceiling),
            12 => Some(Self::UserCap),
            13 => Some(Self::Startup),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Queue => "queue",
            Self::Loss => "loss",
            Self::Window => "window",
            Self::Outbox => "outbox",
            Self::Bytes => "bytes",
            Self::Most => "most",
            Self::Stalled => "stalled",
            Self::DgHeld => "dg_held",
            Self::Encoder => "encoder",
            Self::CarryCap => "carry_cap",
            Self::Ceiling => "ceiling",
            Self::UserCap => "user_cap",
            Self::Startup => "startup",
        }
    }
}

/// Most recent reason `Pace` cut its target bitrate, reported in [`PaceStats`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum PaceCutReason {
    #[default]
    None = 0,
    Queue = 1,
    Loss = 2,
    Stall = 3,
    Oversized = 4,
    CarryCap = 5,
    Startup = 6,
    Cap = 7,
}

impl PaceCutReason {
    pub const fn of_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::None),
            1 => Some(Self::Queue),
            2 => Some(Self::Loss),
            3 => Some(Self::Stall),
            4 => Some(Self::Oversized),
            5 => Some(Self::CarryCap),
            6 => Some(Self::Startup),
            7 => Some(Self::Cap),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Queue => "queue",
            Self::Loss => "loss",
            Self::Stall => "stall",
            Self::Oversized => "oversized",
            Self::CarryCap => "carry_cap",
            Self::Startup => "startup",
            Self::Cap => "cap",
        }
    }
}

/// Opt-in host-to-browser pacing and congestion diagnostics snapshot (tag 35, pure numeric/enum
/// telemetry with zero identifiers, addresses, or payloads).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PaceStats {
    pub on_datagrams: bool,
    pub stalled: bool,
    pub dg_held: bool,
    pub proxied: bool,
    pub lane_kind: PaceLaneKind,
    pub bottleneck: PaceBottleneck,
    pub last_cut_reason: PaceCutReason,
    pub max_qp: u8,
    pub target_kbps: u32,
    pub measured_kbps: u32,
    pub carry_cap_kbps: u32,
    pub ceiling_kbps: u32,
    pub rtt_ms: u16,
    pub min_rtt_ms: u16,
    pub jitter_ms: u16,
    pub queue_ms: u16,
    pub fec_overhead_permille: u16,
    pub encode_ms: u16,
    pub sizer_cap_permille: u16,
    pub target_fps: u8,
    pub in_flight: u8,
    pub cuts: u16,
    pub loss_cuts: u16,
    pub stall_cuts: u16,
    pub raises: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualityRequest {
    pub serial: u16,
    pub settings: Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReceiveProgress {
    pub frame: u32,
    pub received: u32,
}

/// A compressed frame's contiguous payload accepted by the reader.
/// [`crate::PageSession`] emits it only after authenticating the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Receiving {
    frame: Option<u32>,
    received: u32,
    total: u32,
}

impl Receiving {
    pub fn frame(&self) -> Option<u32> {
        self.frame
    }

    pub fn received_bytes(&self) -> u32 {
        self.received
    }

    pub fn total_bytes(&self) -> u32 {
        self.total
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QualityAudio {
    Unavailable,
    Full,
    Reduced,
    Paused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualityState {
    pub serial: u16,
    pub native_width: u16,
    pub native_height: u16,
    pub width: u16,
    pub height: u16,
    pub fps: u8,
    pub bitrate_kbps: u32,
    pub audio: QualityAudio,
}

/// The codec a guest chooses of what its host `offered` and it decodes (`decodes`, offer bits):
/// AV1, then HEVC, then H.264, then JPEG, as a Direct session's host chooses.
pub fn choose_codec(offered: u8, decodes: u8) -> Codec {
    VideoCodec::BEST_FIRST
        .into_iter()
        .find(|codec| offered & decodes & codec.bit() != 0)
        .map_or(Codec::Jpeg, VideoCodec::codec)
}

/// One Opus packet of a host's sound: 48 kHz, stereo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sound {
    /// Rises with every packet the host's encoder made; a gap is packets dropped before the wire.
    pub seq: u32,
    /// The host's clock at the packet's first sample.
    pub capture_us: u64,
    /// The encoder was made anew before this packet.
    pub reset: bool,
    /// No packet follows until sound resumes.
    pub pause: bool,
    pub opus: Vec<u8>,
}

/// Wire codec byte for 48 kHz mono 20 ms Opus inside [`MicAudio`] (matches `rdx_direct_audio::CODEC_OPUS_MONO_20MS`).
pub const MIC_CODEC_OPUS_MONO_20MS: u8 = 3;
/// Wire codec byte for 48 kHz mono 10 ms Opus inside [`MicAudio`] (matches `rdx_direct_audio::CODEC_OPUS_MONO_10MS`).
pub const MIC_CODEC_OPUS_MONO_10MS: u8 = 4;

/// One viewer-to-host microphone Opus packet (tag 38, 48 kHz mono, 10 ms or 20 ms).
#[derive(Clone, PartialEq, Eq)]
pub struct MicAudio {
    pub seq: u32,
    pub capture_us: u64,
    pub codec: u8,
    pub reset: bool,
    pub pause: bool,
    pub opus: Vec<u8>,
}

impl fmt::Debug for MicAudio {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("MicAudio")
            .field("seq", &self.seq)
            .field("capture_us", &self.capture_us)
            .field("codec", &self.codec)
            .field("reset", &self.reset)
            .field("pause", &self.pause)
            .field("opus_len", &self.opus.len())
            .finish()
    }
}

/// Maximum candidates carried in one [`P2pCandidates`] message.
pub const MAX_P2P_CANDIDATES: usize = 8;

/// Bilateral Direct UDP P2P consent signal (tag 26), sent encrypted in either direction only when
/// `HOST_CAP_DIRECT_P2P` is negotiated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct P2pConsent {
    pub allow: bool,
    pub can_probe: bool,
}

/// Kind of UDP candidate offered for Direct P2P hole-punching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum P2pCandidateKind {
    HostLan = 1,
    Reflexive = 2,
}

impl P2pCandidateKind {
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::HostLan),
            2 => Some(Self::Reflexive),
            _ => None,
        }
    }
}

/// One UDP endpoint candidate carried inside [`P2pCandidates`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct P2pCandidate {
    pub kind: P2pCandidateKind,
    pub addr: SocketAddr,
}

impl P2pCandidate {
    /// Whether this candidate's address is permitted on the wire (non-zero port, non-unspecified,
    /// non-multicast, non-broadcast, non-link-local, non-IPv4-mapped IPv6).
    pub const fn is_wire_valid(&self) -> bool {
        is_valid_p2p_socket_addr(self.addr)
    }
}

/// Encrypted candidate list for one Direct UDP P2P punch attempt (tag 27), sent in either
/// direction only after bilateral consent is active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct P2pCandidates {
    pub attempt_id: u8,
    pub candidates: Vec<P2pCandidate>,
}

/// Maximum UTF-8 payload length of one [`P2pRtcSignal`] message (tag 28).
pub const MAX_RTC_SIGNAL: usize = 16_384;

/// Kind of encrypted WebRTC signaling message carried in tag 28 ([`P2pRtcSignal`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RtcSignalKind {
    Offer = 1,
    Answer = 2,
    Candidate = 3,
    EndOfCandidates = 4,
}

impl RtcSignalKind {
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Offer),
            2 => Some(Self::Answer),
            3 => Some(Self::Candidate),
            4 => Some(Self::EndOfCandidates),
            _ => None,
        }
    }
}

/// Encrypted WebRTC SDP/ICE signaling message (tag 28), sent in either direction only when
/// `HOST_CAP_WEBRTC_P2P` is negotiated and bilateral consent is active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct P2pRtcSignal {
    pub attempt_id: u8,
    pub kind: RtcSignalKind,
    pub payload: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Media {
    Pointer(Pointer),
    Jpeg(Jpeg),
    /// From a guest only: the page is done with every frame up to and including this number,
    /// drawn or never to be drawn.
    Shown(u32),
    /// From a host only, once, before any frame: the codecs it can send besides JPEG, as bits
    /// ([`Codec::bit`]), and [`OFFERS_SOUND`] when it can send sound. A page keeps the bits it
    /// does not know, so that a later host can offer more without this page ending the session.
    Offer(u8),
    /// From a guest only, and only after its host's offer: send this codec from the next frame
    /// on. A choice of a video codec makes the host's next video frame a key frame, so a page
    /// that could not decode a frame chooses its codec again to start over.
    Choose(Codec),
    Video(Video),
    /// From a host only, to a guest that it offered sound and that listens.
    Sound(Sound),
    /// From a guest only, once, after an offer of sound: send me the sound from here on.
    Listen,
    QualityRequest(QualityRequest),
    QualityState(QualityState),
    ReceiveProgressEnabled,
    ReceiveProgress(ReceiveProgress),
    /// From a guest only, and only after an offer with [`OFFERS_KEYS`].
    Key(Key),
    /// From a guest only, and only after an offer with [`OFFERS_POINTER`].
    ButtonPointer(ButtonPointer),
    /// From a guest only, and only after an offer with [`OFFERS_POINTER`].
    Motion(Motion),
    /// From a guest only, and only after an offer with [`OFFERS_POINTER`].
    Wheel(Wheel),
    /// Bilateral Direct UDP P2P consent (tag 26), sent in either direction.
    P2pConsent(P2pConsent),
    /// Direct UDP P2P punch candidates (tag 27), sent in either direction.
    P2pCandidates(P2pCandidates),
    /// WebRTC DataChannel P2P signaling (tag 28), sent in either direction.
    P2pRtcSignal(P2pRtcSignal),
    /// From a host only, once after [`Media::Offer`] and before any frame: extended host
    /// capability bits (such as [`OFFERS_EXT_CURSOR`]), encoded in a tag-2 sentinel so older
    /// viewers silently ignore it.
    OfferExt(u16),
    /// From a guest only, and only after [`Media::OfferExt`] with [`OFFERS_EXT_CURSOR`].
    CursorMode(CursorMode),
    /// From a host only, to a guest that received [`OFFERS_EXT_CURSOR`] and opted into
    /// [`CursorMode::Local`].
    Cursor(CursorUpdate),
    /// From a guest only, and only after [`Media::OfferExt`] with [`OFFERS_EXT_DIAGNOSTICS`]:
    /// enables (`true`) or pauses (`false`) host [`Media::PaceStats`] snapshots.
    DiagnosticsMode(bool),
    /// From a host only, to a guest that received [`OFFERS_EXT_DIAGNOSTICS`] and opted in via
    /// [`Media::DiagnosticsMode`].
    PaceStats(PaceStats),
    /// From a guest only, and only after [`Media::OfferExt`] with [`OFFERS_EXT_MICROPHONE`] (tag 36).
    MicRequest(MicRequest),
    /// From a host only, after [`Media::OfferExt`] with [`OFFERS_EXT_MICROPHONE`] (tag 37).
    MicState(MicState),
    /// From a guest only, and only after [`Media::OfferExt`] with [`OFFERS_EXT_MICROPHONE`] (tag 38).
    MicAudio(MicAudio),
}

// Tags 1 and 3 were raw pictures; no host sends them, and a page refuses them.
const POINTER: u8 = 2;
const CHUNK: u8 = 4;
/// An older host's JPEG header, which carries no frame number. A page still reads it.
const JPEG: u8 = 5;
/// A JPEG header with its frame's number, which a host sends for every frame.
const NUMBERED_JPEG: u8 = 6;
/// A guest's word that it is done with every frame up to a number.
const SHOWN: u8 = 7;
/// A host's offer of the codecs and the sound it can send. A host with neither sends none.
const OFFER: u8 = 8;
/// A guest's choice of codec. A guest sends it only after an offer, since an older host ends
/// the session over a tag it does not know.
const CHOOSE: u8 = 9;
/// A video frame's header: its size, its length, its number, its flags and its codec.
const VIDEO: u8 = 10;
/// The one flag a video header carries: the frame is a key frame.
const KEY: u8 = 1;
/// A host's sound packet, in one message.
const SOUND: u8 = 11;
/// A guest's word that it listens.
const LISTEN: u8 = 12;
const QUALITY_REQUEST: u8 = 13;
const QUALITY_STATE: u8 = 14;
const RECEIVE_PROGRESS_ENABLED: u8 = 15;
const RECEIVE_PROGRESS: u8 = 16;
const RECEIVE_PROGRESS_VERSION: u8 = 1;
/// A guest's absolute pointer and the buttons held after it: x and y in two bytes each, then
/// the buttons.
const BUTTON_POINTER: u8 = 17;
/// A guest's relative movement: dx and dy, signed, in two bytes each, then the buttons held
/// after it.
const MOTION: u8 = 18;
/// A guest's wheel steps: dx and dy, signed, in two bytes each.
const WHEEL: u8 = 19;
/// A guest's key: the tag, the HID usage in two bytes and the transition, 0 up, 1 down, 2 repeat.
const KEYBOARD: u8 = 20;
/// Bilateral Direct UDP P2P consent (tag 26): `[26, flags]`.
const P2P_CONSENT: u8 = 26;
const P2P_CONSENT_ALLOW: u8 = 0x01;
const P2P_CONSENT_CAN_PROBE: u8 = 0x02;
const P2P_CONSENT_KNOWN: u8 = P2P_CONSENT_ALLOW | P2P_CONSENT_CAN_PROBE;
/// Direct UDP P2P candidate exchange (tag 27): `[27, v=1, attempt_id, count, entries...]`.
const P2P_CANDIDATES: u8 = 27;
const P2P_CANDIDATES_VERSION: u8 = 1;
/// WebRTC P2P signaling (tag 28): `[28, v=1, attempt_id, kind, len_be16, payload_utf8]`.
const P2P_RTC_SIGNAL: u8 = 28;
const P2P_RTC_SIGNAL_VERSION: u8 = 1;
const P2P_FAMILY_IPV4: u8 = 4;
const P2P_FAMILY_IPV6: u8 = 6;
/// A guest's cursor mode choice (tag 29): 0 remote (host draws cursor), 1 local (viewer draws).
const CURSOR_MODE: u8 = 29;
/// A host's standard CSS cursor keyword update (tag 30).
const CURSOR_KEYWORD: u8 = 30;
/// A host's custom PNG cursor shape (tag 31).
const CURSOR_SHAPE: u8 = 31;
/// A host's LRU cache hit selecting a previously sent custom cursor shape by id (tag 32).
const CURSOR_USE: u8 = 32;
/// A host's word that the system cursor is currently hidden (tag 33).
const CURSOR_HIDDEN: u8 = 33;
/// A guest's diagnostics opt-in toggle (tag 34): `[34, 0|1]`.
const DIAGNOSTICS_MODE: u8 = 34;
/// A host's pacing/congestion diagnostics snapshot (tag 35, version 1, fixed 46 bytes).
const PACE_STATS: u8 = 35;
/// A guest's microphone request (tag 36): `[36, version=1, state, flags]`.
const MIC_REQUEST: u8 = 36;
/// A host's microphone state (tag 37): `[37, version=1, state, flags]`.
const MIC_STATE: u8 = 37;
/// A guest's microphone Opus audio packet (tag 38, 17-byte header + Opus payload).
const MIC_AUDIO: u8 = 38;
const MIC_VERSION: u8 = 1;
const MIC_REQUEST_LEN: usize = 4;
const MIC_STATE_LEN: usize = 4;
const MIC_AUDIO_HEADER: usize = 17;
const MIC_FLAG_RESET: u8 = 1;
const MIC_FLAG_PAUSE: u8 = 2;
const PACE_STATS_VERSION: u8 = 1;
const PACE_STATS_LEN: usize = 46;
const PACE_FLAG_ON_DG: u8 = 0x01;
const PACE_FLAG_STALLED: u8 = 0x02;
const PACE_FLAG_DG_HELD: u8 = 0x04;
const PACE_FLAG_PROXIED: u8 = 0x08;
const PACE_FLAG_LANE_SHIFT: u8 = 4;
const PACE_FLAG_LANE_MASK: u8 = 0x30;
const PACE_FLAG_KNOWN: u8 = PACE_FLAG_ON_DG
    | PACE_FLAG_STALLED
    | PACE_FLAG_DG_HELD
    | PACE_FLAG_PROXIED
    | PACE_FLAG_LANE_MASK;
/// Header bytes before the PNG payload of [`CURSOR_SHAPE`]: tag, id, width, height, hotspot_x,
/// hotspot_y, scale, png_len.
const CURSOR_SHAPE_HEADER: usize = 16;
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
/// Minimum PNG length: 8-byte signature + 25-byte IHDR chunk (4 len + 4 type + 13 data + 4 CRC).
const MIN_PNG_BYTES: usize = 8 + 4 + 4 + 13 + 4;
const FRAME_CHUNK_PAYLOAD: usize = 4096;
/// Chunk payload size used at or above 2 Mbps: cuts per-chunk AEAD and WebSocket framing overhead
/// 4x on fast links while keeping [`FRAME_CHUNK_PAYLOAD`] below 2 Mbps for fine audio preemption
/// and receive-progress granularity on slow links.
const HIGH_RATE_CHUNK_PAYLOAD: usize = 16_384;
const HIGH_RATE_THRESHOLD_BPS: u32 = 2_000_000;
/// Largest chunk payload that fits one Noise message (`MAX_MESSAGE` minus 16-byte AEAD tag and
/// 5-byte chunk header).
pub const MAX_CHUNK_PAYLOAD: usize = crate::MAX_MESSAGE - 16 - 5;
const QUALITY_VERSION: u8 = 1;
const QUALITY_REQUEST_LEN: usize = 15;
const QUALITY_STATE_LEN: usize = 19;
/// A sound packet's codec byte: Opus, 48 kHz, stereo.
const SOUND_OPUS: u8 = 1;
/// A sound packet's flags: the encoder was made anew, and no packet follows until sound resumes.
const SOUND_RESET: u8 = 1;
const SOUND_PAUSE: u8 = 2;
/// A sound packet's bytes before its Opus packet: tag, seq, capture time, codec, flags, length.
const SOUND_HEADER: usize = 17;

/// The most a page allocates for one compressed frame, and the most a host sends.
pub const MAX_JPEG: usize = 2 * 1024 * 1024;
/// The most a page allocates for one video frame, and the most a host sends. A key frame of a
/// fitted screen is far smaller than its JPEG.
pub const MAX_VIDEO: usize = MAX_JPEG;
/// The most bytes of Opus a sound packet carries: the largest frame Opus makes (RFC 6716 §3.4).
pub const MAX_SOUND: usize = 1275;
/// The most bytes of mono Opus a [`MicAudio`] packet carries (matches `rdx_direct_audio::MAX_OPUS_LEN`).
pub const MAX_MIC_AUDIO: usize = 400;

/// What a guest sends: a pointer, [`Media::Shown`] in exactly five bytes, tag 7 and the
/// frame's number, [`Media::Choose`] in exactly two, tag 9 and the codec, [`Media::Listen`]
/// in exactly one, tag 12, [`Media::ButtonPointer`] and [`Media::Motion`] in exactly six, tag 17
/// or 18, two fields of two bytes and the buttons, [`Media::Wheel`] in exactly five, tag 19 and
/// two fields of two bytes, or [`Media::Key`] in exactly four, tag 20, the usage and the
/// transition.
pub fn encode(media: &Media) -> Result<Vec<u8>, HandshakeError> {
    match media {
        Media::Pointer(pointer) => Ok(encode_pointer(*pointer)),
        Media::Shown(frame) => Ok([&[SHOWN][..], &frame.to_be_bytes()].concat()),
        Media::Choose(codec) => Ok(vec![CHOOSE, codec.byte()]),
        Media::Listen => Ok(vec![LISTEN]),
        Media::QualityRequest(request) => encode_quality_request(*request),
        Media::ReceiveProgressEnabled => {
            Ok(vec![RECEIVE_PROGRESS_ENABLED, RECEIVE_PROGRESS_VERSION])
        }
        Media::ReceiveProgress(progress) => {
            if progress.frame == 0 || progress.received == 0 {
                return Err(HandshakeError::Malformed);
            }
            Ok([
                &[RECEIVE_PROGRESS, RECEIVE_PROGRESS_VERSION][..],
                &progress.frame.to_be_bytes(),
                &progress.received.to_be_bytes(),
            ]
            .concat())
        }
        Media::ButtonPointer(pointer) => Ok(encode_button_pointer(*pointer)),
        Media::Motion(motion) => Ok(encode_motion(*motion)),
        Media::Wheel(wheel) => Ok(encode_wheel(*wheel)),
        Media::Key(key) => Ok(encode_key(*key)),
        Media::P2pConsent(consent) => Ok(encode_p2p_consent(*consent)),
        Media::P2pCandidates(candidates) => encode_p2p_candidates(candidates),
        Media::P2pRtcSignal(signal) => encode_p2p_rtc_signal(signal),
        Media::CursorMode(mode) => Ok(encode_cursor_mode(*mode)),
        Media::DiagnosticsMode(enabled) => Ok(encode_diagnostics_mode(*enabled)),
        Media::MicRequest(request) => Ok(encode_mic_request(*request)),
        Media::MicAudio(audio) => encode_mic_audio(audio),
        // A host's offer is `encode_offer`/`encode_offer_ext`, its sound `encode_sound`, its
        // cursor updates `encode_cursor`, its pacing stats `encode_pace_stats`, its mic state
        // `encode_mic_state`, and a compressed frame is a header and chunks: `encode_jpeg` and
        // `encode_video`.
        Media::Jpeg(_)
        | Media::Offer(_)
        | Media::OfferExt(_)
        | Media::Video(_)
        | Media::Sound(_)
        | Media::QualityState(_)
        | Media::Cursor(_)
        | Media::PaceStats(_)
        | Media::MicState(_) => Err(HandshakeError::Malformed),
    }
}

/// What a host reads from its guest. Anything but a pointer, a shown, a choice of a codec this
/// crate knows, a listen, a pointer with buttons, a movement or a wheel within their bounds and
/// with no bit that is not a button, or a key RDXI carries, each of exactly its length, is
/// malformed. A shown, a choice, a listen, the pointer's three and a key are only framed here:
/// whether a shown's number may be taken is [`InFlight::shown`]'s, and whether a codec may be
/// chosen, sound listened to, the pointer or a key sent is the session's, which knows what it
/// offered.
pub fn decode(bytes: &[u8]) -> Result<Media, HandshakeError> {
    match bytes {
        [POINTER, ..] => decode_pointer(bytes).map(Media::Pointer),
        [SHOWN, ..] => decode_shown(bytes).map(Media::Shown),
        [CHOOSE, codec] => Codec::of_byte(*codec)
            .map(Media::Choose)
            .ok_or(HandshakeError::Malformed),
        [LISTEN] => Ok(Media::Listen),
        [KEYBOARD, high, low, transition] => {
            decode_key(u16::from_be_bytes([*high, *low]), *transition)
        }
        [BUTTON_POINTER, x0, x1, y0, y1, buttons] => Ok(Media::ButtonPointer(ButtonPointer {
            x: u16::from_be_bytes([*x0, *x1]),
            y: u16::from_be_bytes([*y0, *y1]),
            buttons: Buttons::new(*buttons).ok_or(HandshakeError::Malformed)?,
        })),
        [MOTION, x0, x1, y0, y1, buttons] => Motion::new(
            i16::from_be_bytes([*x0, *x1]),
            i16::from_be_bytes([*y0, *y1]),
            Buttons::new(*buttons).ok_or(HandshakeError::Malformed)?,
        )
        .map(Media::Motion)
        .ok_or(HandshakeError::Malformed),
        [WHEEL, x0, x1, y0, y1] => Wheel::new(
            i16::from_be_bytes([*x0, *x1]),
            i16::from_be_bytes([*y0, *y1]),
        )
        .map(Media::Wheel)
        .ok_or(HandshakeError::Malformed),
        [QUALITY_REQUEST, ..] => decode_quality_request(bytes).map(Media::QualityRequest),
        [RECEIVE_PROGRESS_ENABLED, RECEIVE_PROGRESS_VERSION] => Ok(Media::ReceiveProgressEnabled),
        [RECEIVE_PROGRESS, RECEIVE_PROGRESS_VERSION, a, b, c, d, e, f, g, h] => {
            let frame = u32::from_be_bytes([*a, *b, *c, *d]);
            let received = u32::from_be_bytes([*e, *f, *g, *h]);
            if frame == 0 || received == 0 {
                return Err(HandshakeError::Malformed);
            }
            Ok(Media::ReceiveProgress(ReceiveProgress { frame, received }))
        }
        [P2P_CONSENT, ..] => decode_p2p_consent(bytes).map(Media::P2pConsent),
        [P2P_CANDIDATES, ..] => decode_p2p_candidates(bytes).map(Media::P2pCandidates),
        [P2P_RTC_SIGNAL, ..] => decode_p2p_rtc_signal(bytes).map(Media::P2pRtcSignal),
        [CURSOR_MODE, mode] => CursorMode::of_byte(*mode)
            .map(Media::CursorMode)
            .ok_or(HandshakeError::Malformed),
        [DIAGNOSTICS_MODE, 0] => Ok(Media::DiagnosticsMode(false)),
        [DIAGNOSTICS_MODE, 1] => Ok(Media::DiagnosticsMode(true)),
        [MIC_REQUEST, ..] => decode_mic_request(bytes).map(Media::MicRequest),
        [MIC_AUDIO, ..] => decode_mic_audio(bytes).map(Media::MicAudio),
        _ => Err(HandshakeError::Malformed),
    }
}

/// What a host reads from its guest: a [`Media`] message, or the datagram lane's HELLO or SILENT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuestMessage {
    Media(Media),
    Datagram(datagram::FromPage),
}

/// [`decode`], and the lane's HELLO and SILENT exactly as they are laid out (§3.1, §3.5). Whether either may come
/// now is the session's [`datagram::HostLane`]'s.
pub fn decode_message(bytes: &[u8]) -> Result<GuestMessage, HandshakeError> {
    match datagram::decode_from_page(bytes) {
        Some(message) => message.map(GuestMessage::Datagram),
        None => decode(bytes).map(GuestMessage::Media),
    }
}

fn encode_key(key: Key) -> Vec<u8> {
    let [high, low] = key.key.usage().to_be_bytes();
    let transition = match key.transition {
        KeyTransition::Up => 0,
        KeyTransition::Down => 1,
        KeyTransition::Repeat => 2,
    };
    vec![KEYBOARD, high, low, transition]
}

/// A key whose usage RDXI carries ([`PhysicalKey::new`]) and whose transition is one it knows.
fn decode_key(usage: u16, transition: u8) -> Result<Media, HandshakeError> {
    let key = PhysicalKey::new(usage).ok_or(HandshakeError::Malformed)?;
    let transition = match transition {
        0 => KeyTransition::Up,
        1 => KeyTransition::Down,
        2 => KeyTransition::Repeat,
        _ => return Err(HandshakeError::Malformed),
    };
    Ok(Media::Key(Key { key, transition }))
}

fn encode_button_pointer(pointer: ButtonPointer) -> Vec<u8> {
    let [x0, x1] = pointer.x.to_be_bytes();
    let [y0, y1] = pointer.y.to_be_bytes();
    vec![BUTTON_POINTER, x0, x1, y0, y1, pointer.buttons.bits()]
}

fn encode_motion(motion: Motion) -> Vec<u8> {
    let [x0, x1] = motion.dx.to_be_bytes();
    let [y0, y1] = motion.dy.to_be_bytes();
    vec![MOTION, x0, x1, y0, y1, motion.buttons.bits()]
}

fn encode_wheel(wheel: Wheel) -> Vec<u8> {
    let [x0, x1] = wheel.dx.to_be_bytes();
    let [y0, y1] = wheel.dy.to_be_bytes();
    vec![WHEEL, x0, x1, y0, y1]
}

fn encode_p2p_consent(consent: P2pConsent) -> Vec<u8> {
    let flags = (if consent.allow { P2P_CONSENT_ALLOW } else { 0 })
        | (if consent.can_probe {
            P2P_CONSENT_CAN_PROBE
        } else {
            0
        });
    vec![P2P_CONSENT, flags]
}

fn decode_p2p_consent(bytes: &[u8]) -> Result<P2pConsent, HandshakeError> {
    let &[P2P_CONSENT, flags] = bytes else {
        return Err(HandshakeError::Malformed);
    };
    if flags & !P2P_CONSENT_KNOWN != 0 {
        return Err(HandshakeError::Malformed);
    }
    Ok(P2pConsent {
        allow: flags & P2P_CONSENT_ALLOW != 0,
        can_probe: flags & P2P_CONSENT_CAN_PROBE != 0,
    })
}

fn encode_p2p_candidates(list: &P2pCandidates) -> Result<Vec<u8>, HandshakeError> {
    if list.candidates.len() > MAX_P2P_CANDIDATES {
        return Err(HandshakeError::Malformed);
    }
    let mut out = Vec::with_capacity(4 + list.candidates.len() * 20);
    out.push(P2P_CANDIDATES);
    out.push(P2P_CANDIDATES_VERSION);
    out.push(list.attempt_id);
    out.push(list.candidates.len() as u8);
    for candidate in &list.candidates {
        if !candidate.is_wire_valid() {
            return Err(HandshakeError::Malformed);
        }
        out.push(candidate.kind as u8);
        match candidate.addr.ip() {
            IpAddr::V4(ip) => {
                out.push(P2P_FAMILY_IPV4);
                out.extend_from_slice(&ip.octets());
            }
            IpAddr::V6(ip) => {
                out.push(P2P_FAMILY_IPV6);
                out.extend_from_slice(&ip.octets());
            }
        }
        out.extend_from_slice(&candidate.addr.port().to_be_bytes());
    }
    Ok(out)
}

fn decode_p2p_candidates(bytes: &[u8]) -> Result<P2pCandidates, HandshakeError> {
    if bytes.len() < 4 || bytes[0] != P2P_CANDIDATES || bytes[1] != P2P_CANDIDATES_VERSION {
        return Err(HandshakeError::Malformed);
    }
    let attempt_id = bytes[2];
    let count = usize::from(bytes[3]);
    if count > MAX_P2P_CANDIDATES {
        return Err(HandshakeError::Malformed);
    }
    let mut offset = 4usize;
    let mut candidates = Vec::with_capacity(count);
    for _ in 0..count {
        let kind_byte = *bytes.get(offset).ok_or(HandshakeError::Malformed)?;
        let family = *bytes.get(offset + 1).ok_or(HandshakeError::Malformed)?;
        offset += 2;
        let kind = P2pCandidateKind::from_byte(kind_byte).ok_or(HandshakeError::Malformed)?;
        let ip = match family {
            P2P_FAMILY_IPV4 => {
                let raw: [u8; 4] = bytes
                    .get(offset..offset + 4)
                    .ok_or(HandshakeError::Malformed)?
                    .try_into()
                    .map_err(|_| HandshakeError::Malformed)?;
                offset += 4;
                IpAddr::V4(Ipv4Addr::from(raw))
            }
            P2P_FAMILY_IPV6 => {
                let raw: [u8; 16] = bytes
                    .get(offset..offset + 16)
                    .ok_or(HandshakeError::Malformed)?
                    .try_into()
                    .map_err(|_| HandshakeError::Malformed)?;
                offset += 16;
                IpAddr::V6(Ipv6Addr::from(raw))
            }
            _ => return Err(HandshakeError::Malformed),
        };
        let port_bytes: [u8; 2] = bytes
            .get(offset..offset + 2)
            .ok_or(HandshakeError::Malformed)?
            .try_into()
            .map_err(|_| HandshakeError::Malformed)?;
        offset += 2;
        let candidate = P2pCandidate {
            kind,
            addr: SocketAddr::new(ip, u16::from_be_bytes(port_bytes)),
        };
        if !candidate.is_wire_valid() {
            return Err(HandshakeError::Malformed);
        }
        candidates.push(candidate);
    }
    if offset != bytes.len() {
        return Err(HandshakeError::Malformed);
    }
    Ok(P2pCandidates {
        attempt_id,
        candidates,
    })
}

fn encode_p2p_rtc_signal(signal: &P2pRtcSignal) -> Result<Vec<u8>, HandshakeError> {
    let payload = signal.payload.as_bytes();
    let is_end = signal.kind == RtcSignalKind::EndOfCandidates;
    if payload.len() > MAX_RTC_SIGNAL || is_end != payload.is_empty() {
        return Err(HandshakeError::Malformed);
    }
    let len = u16::try_from(payload.len()).map_err(|_| HandshakeError::Malformed)?;
    let mut out = Vec::with_capacity(6 + payload.len());
    out.push(P2P_RTC_SIGNAL);
    out.push(P2P_RTC_SIGNAL_VERSION);
    out.push(signal.attempt_id);
    out.push(signal.kind as u8);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

fn decode_p2p_rtc_signal(bytes: &[u8]) -> Result<P2pRtcSignal, HandshakeError> {
    if bytes.len() < 6 || bytes[0] != P2P_RTC_SIGNAL || bytes[1] != P2P_RTC_SIGNAL_VERSION {
        return Err(HandshakeError::Malformed);
    }
    let attempt_id = bytes[2];
    let kind = RtcSignalKind::from_byte(bytes[3]).ok_or(HandshakeError::Malformed)?;
    let len = usize::from(u16::from_be_bytes([bytes[4], bytes[5]]));
    let is_end = kind == RtcSignalKind::EndOfCandidates;
    if len > MAX_RTC_SIGNAL || bytes.len() != 6 + len || is_end != (len == 0) {
        return Err(HandshakeError::Malformed);
    }
    let payload = std::str::from_utf8(&bytes[6..])
        .map_err(|_| HandshakeError::Malformed)?
        .to_owned();
    Ok(P2pRtcSignal {
        attempt_id,
        kind,
        payload,
    })
}

fn encode_quality_request(request: QualityRequest) -> Result<Vec<u8>, HandshakeError> {
    if !request.settings.valid() {
        return Err(HandshakeError::Malformed);
    }
    let mut bytes = Vec::with_capacity(QUALITY_REQUEST_LEN);
    bytes.extend_from_slice(&[QUALITY_REQUEST, QUALITY_VERSION]);
    bytes.push(u8::from(request.settings.manual) | (u8::from(request.settings.reduce_audio) << 1));
    bytes.extend_from_slice(&request.serial.to_be_bytes());
    bytes.extend_from_slice(&request.settings.scale_permille.to_be_bytes());
    bytes.push(request.settings.priority);
    bytes.push(request.settings.max_fps);
    bytes.extend_from_slice(&request.settings.max_bitrate_kbps.to_be_bytes());
    bytes.extend_from_slice(&[0, 0]);
    Ok(bytes)
}

fn decode_quality_request(bytes: &[u8]) -> Result<QualityRequest, HandshakeError> {
    if bytes.len() != QUALITY_REQUEST_LEN || bytes[1] != QUALITY_VERSION || bytes[2] & !0x03 != 0 {
        return Err(HandshakeError::Malformed);
    }
    let settings = Settings {
        manual: bytes[2] & 1 != 0,
        reduce_audio: bytes[2] & 2 != 0,
        scale_permille: u16::from_be_bytes([bytes[5], bytes[6]]),
        priority: bytes[7],
        max_fps: bytes[8],
        max_bitrate_kbps: u32::from_be_bytes(bytes[9..13].try_into().unwrap()),
    };
    if bytes[13..] != [0, 0] || !settings.valid() {
        return Err(HandshakeError::Malformed);
    }
    Ok(QualityRequest {
        serial: u16::from_be_bytes([bytes[3], bytes[4]]),
        settings,
    })
}

pub fn encode_quality_state(state: QualityState) -> Result<Vec<u8>, HandshakeError> {
    if !valid_quality_state(state) {
        return Err(HandshakeError::Malformed);
    }
    let mut bytes = Vec::with_capacity(QUALITY_STATE_LEN);
    bytes.extend_from_slice(&[QUALITY_STATE, QUALITY_VERSION]);
    bytes.extend_from_slice(&state.serial.to_be_bytes());
    bytes.extend_from_slice(&state.native_width.to_be_bytes());
    bytes.extend_from_slice(&state.native_height.to_be_bytes());
    bytes.extend_from_slice(&state.width.to_be_bytes());
    bytes.extend_from_slice(&state.height.to_be_bytes());
    bytes.push(state.fps);
    bytes.extend_from_slice(&state.bitrate_kbps.to_be_bytes());
    bytes.push(match state.audio {
        QualityAudio::Unavailable => 0,
        QualityAudio::Full => 1,
        QualityAudio::Reduced => 2,
        QualityAudio::Paused => 3,
    });
    bytes.push(0);
    Ok(bytes)
}

fn decode_quality_state(bytes: &[u8]) -> Result<QualityState, HandshakeError> {
    if bytes.len() != QUALITY_STATE_LEN || bytes[1] != QUALITY_VERSION || bytes[18] != 0 {
        return Err(HandshakeError::Malformed);
    }
    let u16_at = |at| u16::from_be_bytes([bytes[at], bytes[at + 1]]);
    let state = QualityState {
        serial: u16_at(2),
        native_width: u16_at(4),
        native_height: u16_at(6),
        width: u16_at(8),
        height: u16_at(10),
        fps: bytes[12],
        bitrate_kbps: u32::from_be_bytes(bytes[13..17].try_into().unwrap()),
        audio: match bytes[17] {
            0 => QualityAudio::Unavailable,
            1 => QualityAudio::Full,
            2 => QualityAudio::Reduced,
            3 => QualityAudio::Paused,
            _ => return Err(HandshakeError::Malformed),
        },
    };
    valid_quality_state(state)
        .then_some(state)
        .ok_or(HandshakeError::Malformed)
}

fn valid_quality_state(state: QualityState) -> bool {
    state.native_width > 0
        && state.native_height > 0
        && state.width > 0
        && state.height > 0
        && state.width <= state.native_width
        && state.height <= state.native_height
        && state.fps > 0
}

/// A host's sound packet (tag 11): its seq, capture time, codec 1 (Opus), flags, the length of
/// its Opus packet and that packet, in one message. A packet of no Opus bytes or more than
/// [`MAX_SOUND`] is refused.
pub fn encode_sound(sound: &Sound) -> Result<Vec<u8>, HandshakeError> {
    let len = u16::try_from(sound.opus.len()).map_err(|_| HandshakeError::Malformed)?;
    if sound.opus.is_empty() || sound.opus.len() > MAX_SOUND {
        return Err(HandshakeError::Malformed);
    }
    let flags =
        (if sound.reset { SOUND_RESET } else { 0 }) | (if sound.pause { SOUND_PAUSE } else { 0 });
    let mut message = Vec::with_capacity(SOUND_HEADER + sound.opus.len());
    message.push(SOUND);
    message.extend_from_slice(&sound.seq.to_be_bytes());
    message.extend_from_slice(&sound.capture_us.to_be_bytes());
    message.extend_from_slice(&[SOUND_OPUS, flags]);
    message.extend_from_slice(&len.to_be_bytes());
    message.extend_from_slice(&sound.opus);
    Ok(message)
}

/// A sound packet laid out as [`encode_sound`] lays it out, exactly its length, of Opus, with no
/// flag this crate does not know and between 1 and [`MAX_SOUND`] bytes of Opus.
pub(crate) fn decode_sound(bytes: &[u8]) -> Result<Sound, HandshakeError> {
    let header = bytes.get(..SOUND_HEADER).ok_or(HandshakeError::Malformed)?;
    let codec = header[13];
    let flags = header[14];
    let len = usize::from(u16::from_be_bytes([header[15], header[16]]));
    let known = SOUND_RESET | SOUND_PAUSE;
    if codec != SOUND_OPUS
        || flags & !known != 0
        || len == 0
        || len > MAX_SOUND
        || bytes.len() != SOUND_HEADER + len
    {
        return Err(HandshakeError::Malformed);
    }
    Ok(Sound {
        seq: u32::from_be_bytes([header[1], header[2], header[3], header[4]]),
        capture_us: u64::from_be_bytes(header[5..13].try_into().expect("eight bytes")),
        reset: flags & SOUND_RESET != 0,
        pause: flags & SOUND_PAUSE != 0,
        opus: bytes[SOUND_HEADER..].to_vec(),
    })
}

/// A host's offer: tag 8 and the bits of the codecs it can send besides JPEG, with
/// [`OFFERS_SOUND`] when it can send sound. An offer of nothing is no offer, and a host with
/// neither video nor sound sends none.
pub fn encode_offer(bits: u8) -> Result<Vec<u8>, HandshakeError> {
    if bits == 0 {
        return Err(HandshakeError::Malformed);
    }
    Ok(vec![OFFER, bits])
}

/// A host's extended offer: 16 capability bits (such as [`OFFERS_EXT_CURSOR`]), encoded in a
/// tag-2 sentinel so older viewers silently ignore it while newer viewers recognize it after
/// [`encode_offer`] and before frame 1. Refused for `bits == 0`.
pub fn encode_offer_ext(bits: u16) -> Result<Vec<u8>, HandshakeError> {
    if bits == 0 {
        return Err(HandshakeError::Malformed);
    }
    let [m0, m1] = OFFER_EXT_MAGIC.to_be_bytes();
    let [b0, b1] = bits.to_be_bytes();
    Ok(vec![POINTER, m0, m1, b0, b1, 0])
}

/// A guest's cursor mode choice (tag 29): 0 remote (host draws cursor), 1 local (viewer draws).
pub fn encode_cursor_mode(mode: CursorMode) -> Vec<u8> {
    vec![CURSOR_MODE, mode.byte()]
}

/// A guest's diagnostics opt-in toggle (tag 34): `[34, 0|1]`.
pub fn encode_diagnostics_mode(enabled: bool) -> Vec<u8> {
    vec![DIAGNOSTICS_MODE, u8::from(enabled)]
}

fn encode_mic_request(request: MicRequest) -> Vec<u8> {
    vec![
        MIC_REQUEST,
        MIC_VERSION,
        request.state.wire(),
        request.flags.bits(),
    ]
}

fn decode_mic_request(bytes: &[u8]) -> Result<MicRequest, HandshakeError> {
    if bytes.len() != MIC_REQUEST_LEN || bytes[0] != MIC_REQUEST || bytes[1] != MIC_VERSION {
        return Err(HandshakeError::Malformed);
    }
    let state = MicRequestState::from_wire(bytes[2]).map_err(|_| HandshakeError::Malformed)?;
    let flags = MicRequestFlags::from_bits(bytes[3]).map_err(|_| HandshakeError::Malformed)?;
    Ok(MicRequest { state, flags })
}

/// Encodes one host-to-guest [`MicState`] update (tag 37, version 1, fixed 4 bytes).
pub fn encode_mic_state(state: MicState) -> Vec<u8> {
    vec![
        MIC_STATE,
        MIC_VERSION,
        state.state.wire(),
        state.flags.bits(),
    ]
}

fn decode_mic_state(bytes: &[u8]) -> Result<MicState, HandshakeError> {
    if bytes.len() != MIC_STATE_LEN || bytes[0] != MIC_STATE || bytes[1] != MIC_VERSION {
        return Err(HandshakeError::Malformed);
    }
    let state = MicHostState::from_wire(bytes[2]).map_err(|_| HandshakeError::Malformed)?;
    let flags = MicStateFlags::from_bits(bytes[3]).map_err(|_| HandshakeError::Malformed)?;
    Ok(MicState { state, flags })
}

/// Encodes one guest-to-host [`MicAudio`] packet (tag 38, 17-byte header matching tag 11 plus
/// 1..=[`MAX_MIC_AUDIO`] bytes of mono Opus).
pub fn encode_mic_audio(audio: &MicAudio) -> Result<Vec<u8>, HandshakeError> {
    if !matches!(
        audio.codec,
        MIC_CODEC_OPUS_MONO_20MS | MIC_CODEC_OPUS_MONO_10MS
    ) || audio.opus.is_empty()
        || audio.opus.len() > MAX_MIC_AUDIO
    {
        return Err(HandshakeError::Malformed);
    }
    let len = u16::try_from(audio.opus.len()).map_err(|_| HandshakeError::Malformed)?;
    let flags = (if audio.reset { MIC_FLAG_RESET } else { 0 })
        | (if audio.pause { MIC_FLAG_PAUSE } else { 0 });
    let mut message = Vec::with_capacity(MIC_AUDIO_HEADER + audio.opus.len());
    message.push(MIC_AUDIO);
    message.extend_from_slice(&audio.seq.to_be_bytes());
    message.extend_from_slice(&audio.capture_us.to_be_bytes());
    message.extend_from_slice(&[audio.codec, flags]);
    message.extend_from_slice(&len.to_be_bytes());
    message.extend_from_slice(&audio.opus);
    Ok(message)
}

/// Decodes one guest-to-host [`MicAudio`] packet (tag 38), rejecting stereo/unknown codecs,
/// reserved flag bits, empty or oversized payloads, and trailing bytes.
pub fn decode_mic_audio(bytes: &[u8]) -> Result<MicAudio, HandshakeError> {
    let header = bytes
        .get(..MIC_AUDIO_HEADER)
        .ok_or(HandshakeError::Malformed)?;
    if header[0] != MIC_AUDIO {
        return Err(HandshakeError::Malformed);
    }
    let codec = header[13];
    let flags = header[14];
    let len = usize::from(u16::from_be_bytes([header[15], header[16]]));
    let known = MIC_FLAG_RESET | MIC_FLAG_PAUSE;
    if !matches!(codec, MIC_CODEC_OPUS_MONO_20MS | MIC_CODEC_OPUS_MONO_10MS)
        || flags & !known != 0
        || len == 0
        || len > MAX_MIC_AUDIO
        || bytes.len() != MIC_AUDIO_HEADER + len
    {
        return Err(HandshakeError::Malformed);
    }
    Ok(MicAudio {
        seq: u32::from_be_bytes([header[1], header[2], header[3], header[4]]),
        capture_us: u64::from_be_bytes(header[5..13].try_into().expect("eight bytes")),
        codec,
        reset: flags & MIC_FLAG_RESET != 0,
        pause: flags & MIC_FLAG_PAUSE != 0,
        opus: bytes[MIC_AUDIO_HEADER..].to_vec(),
    })
}

/// Encodes one host-to-browser [`PaceStats`] snapshot (tag 35, version 1, fixed 46 bytes).
pub fn encode_pace_stats(stats: &PaceStats) -> Vec<u8> {
    let flags = (if stats.on_datagrams {
        PACE_FLAG_ON_DG
    } else {
        0
    }) | (if stats.stalled { PACE_FLAG_STALLED } else { 0 })
        | (if stats.dg_held { PACE_FLAG_DG_HELD } else { 0 })
        | (if stats.proxied { PACE_FLAG_PROXIED } else { 0 })
        | ((stats.lane_kind as u8) << PACE_FLAG_LANE_SHIFT);
    let mut out = Vec::with_capacity(PACE_STATS_LEN);
    out.push(PACE_STATS);
    out.push(PACE_STATS_VERSION);
    out.push(flags);
    out.push(stats.bottleneck as u8);
    out.push(stats.last_cut_reason as u8);
    out.push(stats.max_qp);
    out.extend_from_slice(&stats.target_kbps.to_be_bytes());
    out.extend_from_slice(&stats.measured_kbps.to_be_bytes());
    out.extend_from_slice(&stats.carry_cap_kbps.to_be_bytes());
    out.extend_from_slice(&stats.ceiling_kbps.to_be_bytes());
    out.extend_from_slice(&stats.rtt_ms.to_be_bytes());
    out.extend_from_slice(&stats.min_rtt_ms.to_be_bytes());
    out.extend_from_slice(&stats.jitter_ms.to_be_bytes());
    out.extend_from_slice(&stats.queue_ms.to_be_bytes());
    out.extend_from_slice(&stats.fec_overhead_permille.to_be_bytes());
    out.extend_from_slice(&stats.encode_ms.to_be_bytes());
    out.extend_from_slice(&stats.sizer_cap_permille.to_be_bytes());
    out.push(stats.target_fps);
    out.push(stats.in_flight);
    out.extend_from_slice(&stats.cuts.to_be_bytes());
    out.extend_from_slice(&stats.loss_cuts.to_be_bytes());
    out.extend_from_slice(&stats.stall_cuts.to_be_bytes());
    out.extend_from_slice(&stats.raises.to_be_bytes());
    debug_assert_eq!(out.len(), PACE_STATS_LEN);
    out
}

fn decode_pace_stats(bytes: &[u8]) -> Result<PaceStats, HandshakeError> {
    if bytes.len() != PACE_STATS_LEN || bytes[0] != PACE_STATS || bytes[1] != PACE_STATS_VERSION {
        return Err(HandshakeError::Malformed);
    }
    let flags = bytes[2];
    if flags & !PACE_FLAG_KNOWN != 0 {
        return Err(HandshakeError::Malformed);
    }
    let lane_kind = PaceLaneKind::of_bits((flags & PACE_FLAG_LANE_MASK) >> PACE_FLAG_LANE_SHIFT)
        .ok_or(HandshakeError::Malformed)?;
    let bottleneck = PaceBottleneck::of_byte(bytes[3]).ok_or(HandshakeError::Malformed)?;
    let last_cut_reason = PaceCutReason::of_byte(bytes[4]).ok_or(HandshakeError::Malformed)?;
    let u32_at =
        |at: usize| u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    let u16_at = |at: usize| u16::from_be_bytes([bytes[at], bytes[at + 1]]);
    Ok(PaceStats {
        on_datagrams: flags & PACE_FLAG_ON_DG != 0,
        stalled: flags & PACE_FLAG_STALLED != 0,
        dg_held: flags & PACE_FLAG_DG_HELD != 0,
        proxied: flags & PACE_FLAG_PROXIED != 0,
        lane_kind,
        bottleneck,
        last_cut_reason,
        max_qp: bytes[5],
        target_kbps: u32_at(6),
        measured_kbps: u32_at(10),
        carry_cap_kbps: u32_at(14),
        ceiling_kbps: u32_at(18),
        rtt_ms: u16_at(22),
        min_rtt_ms: u16_at(24),
        jitter_ms: u16_at(26),
        queue_ms: u16_at(28),
        fec_overhead_permille: u16_at(30),
        encode_ms: u16_at(32),
        sizer_cap_permille: u16_at(34),
        target_fps: bytes[36],
        in_flight: bytes[37],
        cuts: u16_at(38),
        loss_cuts: u16_at(40),
        stall_cuts: u16_at(42),
        raises: u16_at(44),
    })
}

/// Encodes one host-to-page cursor update (tags 30-33). Refuses invalid shapes or `Use(0)`.
pub fn encode_cursor(update: &CursorUpdate) -> Result<Vec<u8>, HandshakeError> {
    match update {
        CursorUpdate::Keyword(keyword) => Ok(vec![CURSOR_KEYWORD, keyword.byte()]),
        CursorUpdate::Shape(shape) => {
            if !shape.is_valid() {
                return Err(HandshakeError::Malformed);
            }
            let len = u16::try_from(shape.png.len()).map_err(|_| HandshakeError::Malformed)?;
            let mut out = Vec::with_capacity(CURSOR_SHAPE_HEADER + shape.png.len());
            out.push(CURSOR_SHAPE);
            out.extend_from_slice(&shape.id.to_be_bytes());
            out.extend_from_slice(&shape.width.to_be_bytes());
            out.extend_from_slice(&shape.height.to_be_bytes());
            out.extend_from_slice(&shape.hotspot_x.to_be_bytes());
            out.extend_from_slice(&shape.hotspot_y.to_be_bytes());
            out.push(shape.scale);
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(&shape.png);
            Ok(out)
        }
        CursorUpdate::Use(id) => {
            if *id == 0 {
                return Err(HandshakeError::Malformed);
            }
            let mut out = Vec::with_capacity(5);
            out.push(CURSOR_USE);
            out.extend_from_slice(&id.to_be_bytes());
            Ok(out)
        }
        CursorUpdate::Hidden => Ok(vec![CURSOR_HIDDEN]),
    }
}

fn png_ihdr_dimensions(png: &[u8]) -> Option<(u32, u32)> {
    if png.len() < MIN_PNG_BYTES || &png[..8] != PNG_SIGNATURE {
        return None;
    }
    if png[8..12] != [0, 0, 0, 13] || &png[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
    let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
    Some((width, height))
}

fn decode_cursor(bytes: &[u8]) -> Result<CursorUpdate, HandshakeError> {
    match bytes {
        [CURSOR_KEYWORD, code] => CursorKeyword::of_byte(*code)
            .map(CursorUpdate::Keyword)
            .ok_or(HandshakeError::Malformed),
        [CURSOR_USE, a, b, c, d] => {
            let id = u32::from_be_bytes([*a, *b, *c, *d]);
            if id == 0 {
                return Err(HandshakeError::Malformed);
            }
            Ok(CursorUpdate::Use(id))
        }
        [CURSOR_HIDDEN] => Ok(CursorUpdate::Hidden),
        [CURSOR_SHAPE, ..] => {
            let header = bytes
                .get(..CURSOR_SHAPE_HEADER)
                .ok_or(HandshakeError::Malformed)?;
            let png_len = usize::from(u16::from_be_bytes([header[14], header[15]]));
            if png_len > MAX_CURSOR_PNG_BYTES || bytes.len() != CURSOR_SHAPE_HEADER + png_len {
                return Err(HandshakeError::Malformed);
            }
            let shape = CursorShape {
                id: u32::from_be_bytes([header[1], header[2], header[3], header[4]]),
                width: u16::from_be_bytes([header[5], header[6]]),
                height: u16::from_be_bytes([header[7], header[8]]),
                hotspot_x: u16::from_be_bytes([header[9], header[10]]),
                hotspot_y: u16::from_be_bytes([header[11], header[12]]),
                scale: header[13],
                png: bytes[CURSOR_SHAPE_HEADER..].to_vec(),
            };
            if !shape.is_valid() {
                return Err(HandshakeError::Malformed);
            }
            Ok(CursorUpdate::Shape(shape))
        }
        _ => Err(HandshakeError::Malformed),
    }
}

fn decode_shown(bytes: &[u8]) -> Result<u32, HandshakeError> {
    match bytes {
        [SHOWN, number @ ..] => number
            .try_into()
            .map(u32::from_be_bytes)
            .map_err(|_| HandshakeError::Malformed),
        _ => Err(HandshakeError::Malformed),
    }
}

fn encode_pointer(pointer: Pointer) -> Vec<u8> {
    let mut out = [0u8; 6];
    out[0] = POINTER;
    out[1..3].copy_from_slice(&pointer.x.to_be_bytes());
    out[3..5].copy_from_slice(&pointer.y.to_be_bytes());
    out[5] = u8::from(pointer.down);
    out.to_vec()
}

fn decode_pointer(bytes: &[u8]) -> Result<Pointer, HandshakeError> {
    if bytes.len() != 6 {
        return Err(HandshakeError::Malformed);
    }
    let down = match bytes[5] {
        0 => false,
        1 => true,
        _ => return Err(HandshakeError::Malformed),
    };
    Ok(Pointer {
        x: u16::from_be_bytes([bytes[1], bytes[2]]),
        y: u16::from_be_bytes([bytes[3], bytes[4]]),
        down,
    })
}

/// The frames a host has sent one guest and the frames that guest has said it is done with.
/// Frames are numbered from 1, one more for each frame sent; a number is used only once its
/// frame is sent, so a picture that is not sent takes none.
#[derive(Debug, Default)]
pub struct InFlight {
    sent: u32,
    shown: u32,
}

impl InFlight {
    /// The number the next frame sent carries. `None` once `u32::MAX` frames were sent, which
    /// at 25 frames a second takes over five years: a host then sends no more.
    pub fn next(&self) -> Option<u32> {
        self.sent.checked_add(1)
    }

    /// Counts the frame [`next`](Self::next) numbered as sent.
    pub fn sent(&mut self) {
        if let Some(next) = self.next() {
            self.sent = next;
        }
    }

    /// Takes a guest's word that it is done with every frame up to and including `frame`.
    /// Refused, and the session ended, for a frame not sent yet and for one at or below the
    /// last taken: a page says each number once, only rising, so the same number twice is
    /// refused too.
    pub fn shown(&mut self, frame: u32) -> Result<(), HandshakeError> {
        if frame <= self.shown || frame > self.sent {
            return Err(HandshakeError::Malformed);
        }
        self.shown = frame;
        Ok(())
    }

    /// How many frames were sent and not yet shown.
    pub fn unshown(&self) -> u32 {
        self.sent - self.shown
    }
}

/// A compressed frame as a header (tag 6: its size, its length the compressed size, and its
/// number, from 1) and chunks of up to [`FRAME_CHUNK_PAYLOAD`] bytes.
pub fn encode_jpeg(
    width: u16,
    height: u16,
    frame: u32,
    jpeg: &[u8],
) -> Result<Vec<Vec<u8>>, HandshakeError> {
    encode_jpeg_chunked(width, height, frame, jpeg, FRAME_CHUNK_PAYLOAD)
}

/// As [`encode_jpeg`], splitting the payload into chunks of at most `chunk_payload` bytes (clamped
/// to `1..=MAX_CHUNK_PAYLOAD`, always accepted by [`FrameReader`]).
pub fn encode_jpeg_chunked(
    width: u16,
    height: u16,
    frame: u32,
    jpeg: &[u8],
    chunk_payload: usize,
) -> Result<Vec<Vec<u8>>, HandshakeError> {
    Jpeg::encode_with_chunk_payload(width, height, frame, jpeg, chunk_payload)
}

impl Jpeg {
    /// Like [`encode_jpeg`], splitting `jpeg` into chunks of at most `chunk_payload` bytes
    /// (clamped to `1..=MAX_CHUNK_PAYLOAD` so every chunk fits a Noise message with its tag).
    pub fn encode_with_chunk_payload(
        width: u16,
        height: u16,
        frame: u32,
        jpeg: &[u8],
        chunk_payload: usize,
    ) -> Result<Vec<Vec<u8>>, HandshakeError> {
        if width == 0 || height == 0 || frame == 0 || jpeg.is_empty() || jpeg.len() > MAX_JPEG {
            return Err(HandshakeError::Malformed);
        }
        let step = chunk_payload.clamp(1, MAX_CHUNK_PAYLOAD);
        let mut header = Vec::with_capacity(13);
        header.push(NUMBERED_JPEG);
        header.extend_from_slice(&width.to_be_bytes());
        header.extend_from_slice(&height.to_be_bytes());
        header.extend_from_slice(&(jpeg.len() as u32).to_be_bytes());
        header.extend_from_slice(&frame.to_be_bytes());
        let mut messages = Vec::with_capacity(1 + jpeg.len().div_ceil(step));
        messages.push(header);
        messages.extend(chunks(jpeg, step));
        Ok(messages)
    }
}

/// An H.264 or HEVC frame in Annex B as a header (tag 10: its size, its length, its number in
/// the session's one sequence, 1 for a key frame or 0, and its codec's byte) and chunks of up to
/// [`FRAME_CHUNK_PAYLOAD`] bytes.
pub fn encode_video(
    width: u16,
    height: u16,
    frame: u32,
    key: bool,
    codec: VideoCodec,
    annex_b: &[u8],
) -> Result<Vec<Vec<u8>>, HandshakeError> {
    Video::encode_with_chunk_payload(
        width,
        height,
        frame,
        key,
        codec,
        annex_b,
        FRAME_CHUNK_PAYLOAD,
    )
}

/// As [`encode_video`], splitting the payload into chunks of at most `chunk_payload` bytes (clamped
/// to `1..=MAX_CHUNK_PAYLOAD`, always accepted by [`FrameReader`]).
pub fn encode_video_chunked(
    width: u16,
    height: u16,
    frame: u32,
    key: bool,
    codec: VideoCodec,
    annex_b: &[u8],
    chunk_payload: usize,
) -> Result<Vec<Vec<u8>>, HandshakeError> {
    Video::encode_with_chunk_payload(width, height, frame, key, codec, annex_b, chunk_payload)
}

impl Video {
    /// Selects the video chunk payload size for `rate_bps`: 16 KiB at or above 2 Mbps, 4 KiB
    /// below.
    pub const fn chunk_payload_for_rate(rate_bps: u32) -> usize {
        if rate_bps >= HIGH_RATE_THRESHOLD_BPS {
            HIGH_RATE_CHUNK_PAYLOAD
        } else {
            FRAME_CHUNK_PAYLOAD
        }
    }

    /// Like [`encode_video`], splitting `annex_b` into chunks of at most `chunk_payload` bytes
    /// (clamped to `1..=MAX_CHUNK_PAYLOAD` so every chunk fits a Noise message with its tag).
    pub fn encode_with_chunk_payload(
        width: u16,
        height: u16,
        frame: u32,
        key: bool,
        codec: VideoCodec,
        annex_b: &[u8],
        chunk_payload: usize,
    ) -> Result<Vec<Vec<u8>>, HandshakeError> {
        if width == 0
            || height == 0
            || frame == 0
            || annex_b.is_empty()
            || annex_b.len() > MAX_VIDEO
        {
            return Err(HandshakeError::Malformed);
        }
        let step = chunk_payload.clamp(1, MAX_CHUNK_PAYLOAD);
        let mut header = Vec::with_capacity(15);
        header.push(VIDEO);
        header.extend_from_slice(&width.to_be_bytes());
        header.extend_from_slice(&height.to_be_bytes());
        header.extend_from_slice(&(annex_b.len() as u32).to_be_bytes());
        header.extend_from_slice(&frame.to_be_bytes());
        header.push(if key { KEY } else { 0 });
        header.push(codec.byte());
        let mut messages = Vec::with_capacity(1 + annex_b.len().div_ceil(step));
        messages.push(header);
        messages.extend(chunks(annex_b, step));
        Ok(messages)
    }
}

fn chunks(bytes: &[u8], step: usize) -> impl Iterator<Item = Vec<u8>> + '_ {
    bytes.chunks(step).enumerate().map(move |(index, part)| {
        let mut chunk = Vec::with_capacity(5 + part.len());
        chunk.push(CHUNK);
        chunk.extend_from_slice(&((index * step) as u32).to_be_bytes());
        chunk.extend_from_slice(part);
        chunk
    })
}

struct Assembly {
    width: u16,
    height: u16,
    kind: Kind,
    bytes: Vec<u8>,
    filled: usize,
}

#[derive(Clone, Copy)]
enum Kind {
    /// A JPEG frame, with its number unless it is from an older host.
    Jpeg(Option<u32>),
    Video {
        frame: u32,
        key: bool,
        codec: VideoCodec,
    },
}

impl Kind {
    fn frame(self) -> Option<u32> {
        match self {
            Self::Jpeg(frame) => frame,
            Self::Video { frame, .. } => Some(frame),
        }
    }
}

/// What a page has read of its host's frames: the one it is putting together, how the host
/// numbers them, what it offered, and what the page chose and whether it listens. A host
/// numbers every frame of a session, 1 first and one more each frame, JPEG and video in one
/// sequence, or none of them (an older host); a page refuses a number out of that order, and a
/// session that mixes the two. A host offers once, before any frame. It sends a video frame only
/// in a codec it offered: in the codec of the stream the page is reading, or as a key frame in a
/// codec the page chose that the host may not yet have answered, which starts the stream anew in
/// that codec. It sends sound only after offering it to a page that listens, each packet's seq
/// above the last.
#[derive(Default)]
pub struct FrameReader {
    assembly: Option<Assembly>,
    numbering: Numbering,
    offer: Option<u8>,
    offer_ext: Option<u16>,
    /// The video codecs the page chose that its host may not have answered yet, in the order
    /// chosen, with no codec twice in a row: from the first choice of the stream's codec since the
    /// stream began (the earliest choice the key frame that began it can answer), or every one
    /// before the first stream. A choice of JPEG is not kept: it allows no video frame.
    unanswered: Vec<VideoCodec>,
    /// The codec of the last video frame read.
    stream: Option<VideoCodec>,
    is_listening: bool,
    /// Whether the page opted into local OS cursor updates at least once.
    cursor_requested: bool,
    /// Whether the page opted into host pacing diagnostics at least once.
    diagnostics_requested: bool,
    /// The seq of the last sound packet read on the stream; sound by datagram never moves it (§5.7).
    sound_seq: Option<u32>,
    quality_serials: VecDeque<u16>,
    lane: Lane,
}

/// What the reader knows of the datagram lane's attempts (§3): the HELLO waiting for its ANSWER, and the accepted
/// attempt not yet ended.
#[derive(Debug, Default)]
struct Lane {
    /// The outstanding HELLO: its attempt and size.
    hello: Option<(u8, u16)>,
    open: Option<Open>,
    /// The newest datagram frame taken since the SWITCH to datagrams.
    newest: u32,
}

#[derive(Debug, Clone, Copy)]
struct Open {
    attempt: u8,
    is_switched: bool,
}

impl FrameReader {
    /// Tells the reader what its page sent: what it reads after a choice or a listen depends on
    /// them. [`crate::PageSession::seal`] tells it everything it seals. A choice is taken as
    /// made whether or not it was offered: a host ends the session over one it did not offer,
    /// and a frame of a codec it did not offer is refused anyway.
    pub fn said(&mut self, media: &Media) {
        match media {
            Media::Choose(codec) => {
                if let Some(video) = codec.video() {
                    if self.unanswered.last() != Some(&video) {
                        self.unanswered.push(video);
                    }
                }
            }
            Media::Listen => self.is_listening = true,
            Media::CursorMode(CursorMode::Local) => self.cursor_requested = true,
            Media::DiagnosticsMode(true) => self.diagnostics_requested = true,
            Media::QualityRequest(request) => {
                self.quality_serials
                    .retain(|serial| *serial != request.serial);
                self.quality_serials.push_back(request.serial);
            }
            _ => {}
        }
    }

    /// Takes a video frame's codec, or refuses it: see the type's rule.
    fn take_video(&mut self, codec: VideoCodec, key: bool) -> Result<(), HandshakeError> {
        let is_offered = self.offer.is_some_and(|bits| bits & codec.bit() != 0);
        if !is_offered {
            return Err(HandshakeError::Malformed);
        }
        if self.stream == Some(codec) {
            return Ok(());
        }
        let answered = self.unanswered.iter().position(|chosen| *chosen == codec);
        match answered {
            Some(first) if key => {
                // A host reads choices in order, so once it answers this one it sends nothing
                // more for those the page made before it.
                self.unanswered.drain(..first);
                self.stream = Some(codec);
                Ok(())
            }
            _ => Err(HandshakeError::Malformed),
        }
    }

    /// Takes a sound packet, or refuses it: see the type's rule.
    fn take_sound(&mut self, bytes: &[u8]) -> Result<Sound, HandshakeError> {
        let is_offered = self.offer.is_some_and(|bits| bits & OFFERS_SOUND != 0);
        if !is_offered || !self.is_listening {
            return Err(HandshakeError::Malformed);
        }
        let sound = decode_sound(bytes)?;
        if self.sound_seq.is_some_and(|last| sound.seq <= last) {
            return Err(HandshakeError::Malformed);
        }
        self.sound_seq = Some(sound.seq);
        Ok(sound)
    }

    /// Takes a host cursor update only when the host offered [`OFFERS_EXT_CURSOR`] and this page
    /// opted into [`CursorMode::Local`].
    fn take_cursor(&self, bytes: &[u8]) -> Result<CursorUpdate, HandshakeError> {
        let is_offered = self
            .offer_ext
            .is_some_and(|bits| bits & OFFERS_EXT_CURSOR != 0);
        if !is_offered || !self.cursor_requested {
            return Err(HandshakeError::Malformed);
        }
        decode_cursor(bytes)
    }

    /// Takes a host pacing diagnostics snapshot only when the host offered
    /// [`OFFERS_EXT_DIAGNOSTICS`] and this page opted in via `Media::DiagnosticsMode(true)`.
    fn take_pace_stats(&self, bytes: &[u8]) -> Result<PaceStats, HandshakeError> {
        let is_offered = self
            .offer_ext
            .is_some_and(|bits| bits & OFFERS_EXT_DIAGNOSTICS != 0);
        if !is_offered || !self.diagnostics_requested {
            return Err(HandshakeError::Malformed);
        }
        decode_pace_stats(bytes)
    }

    fn take_mic_state(&self, bytes: &[u8]) -> Result<MicState, HandshakeError> {
        let is_offered = self
            .offer_ext
            .is_some_and(|bits| bits & OFFERS_EXT_MICROPHONE != 0);
        if !is_offered {
            return Err(HandshakeError::Malformed);
        }
        decode_mic_state(bytes)
    }

    /// Whether the page may send a HELLO now (§3.1): the host's offer was read, a video codec was chosen, and no
    /// attempt is outstanding or open.
    pub(crate) fn may_hello(&self) -> bool {
        let has_video = !self.unanswered.is_empty() || self.stream.is_some();
        self.offer.is_some() && has_video && self.lane.hello.is_none() && self.lane.open.is_none()
    }

    /// The page sent the HELLO of `attempt` for datagrams of at most `size`.
    pub(crate) fn said_hello(&mut self, attempt: u8, size: u16) {
        self.lane.hello = Some((attempt, size));
    }

    /// The attempt whose HELLO no ANSWER has answered yet.
    pub(crate) fn unanswered_hello(&self) -> Option<u8> {
        self.lane.hello.map(|(attempt, _)| attempt)
    }

    /// The accepted attempt that has not ended, if any.
    pub(crate) fn open_attempt(&self) -> Option<u8> {
        self.lane.open.map(|open| open.attempt)
    }

    /// Takes ANSWER, SWITCH or OVER, or refuses it (§3, §12.1).
    fn take_lane(&mut self, message: &FromHost) -> Result<(), HandshakeError> {
        if self.assembly.is_some() {
            return Err(HandshakeError::Malformed);
        }
        let open = self.lane.open;
        let is_open = |attempt: u8, is_switched: bool| {
            open.is_some_and(|open| open.attempt == attempt && open.is_switched == is_switched)
        };
        match *message {
            FromHost::Answer(answer) => {
                let Some((attempt, size)) = self.lane.hello else {
                    return Err(HandshakeError::Malformed);
                };
                let is_too_large =
                    matches!(answer, Answer::Accepted { size: answered, .. } if answered > size);
                if attempt != answer.attempt() || is_too_large {
                    return Err(HandshakeError::Malformed);
                }
                self.lane.hello = None;
                if let Answer::Accepted { attempt, .. } = answer {
                    self.lane.open = Some(Open {
                        attempt,
                        is_switched: false,
                    });
                }
            }
            FromHost::Switch(Switch {
                attempt,
                to: Path::Datagrams,
                from,
            }) => {
                let next = match self.numbering {
                    Numbering::NoFrameYet => Some(1),
                    Numbering::Numbered(last) => last.checked_add(1),
                    _ => None,
                };
                if !is_open(attempt, false) || next != Some(from) {
                    return Err(HandshakeError::Malformed);
                }
                self.numbering = Numbering::Elsewhere { from };
                self.lane.open = Some(Open {
                    attempt,
                    is_switched: true,
                });
                self.lane.newest = from - 1;
            }
            FromHost::Switch(Switch {
                attempt,
                to: Path::Stream(_),
                from,
            }) => {
                let away = match self.numbering {
                    Numbering::Elsewhere { from } => from,
                    _ => return Err(HandshakeError::Malformed),
                };
                if !is_open(attempt, true) || from <= away || from <= self.lane.newest {
                    return Err(HandshakeError::Malformed);
                }
                self.numbering = Numbering::Expect(from);
                self.lane.open = None;
            }
            FromHost::Over(over) => {
                if !is_open(over.attempt, false) {
                    return Err(HandshakeError::Malformed);
                }
                self.lane.open = None;
            }
        }
        Ok(())
    }

    /// Takes a frame that came by datagram (§12.2): only while video is on datagrams, numbered from the SWITCH's
    /// frame on and above the newest taken, and in a codec the stream's rule allows (§6.3). A refusal ends the
    /// attempt, never the session.
    pub(crate) fn take_datagram_frame(
        &mut self,
        frame: u32,
        codec: VideoCodec,
        key: bool,
    ) -> Result<(), HandshakeError> {
        let Numbering::Elsewhere { from } = self.numbering else {
            return Err(HandshakeError::Malformed);
        };
        if frame < from || frame <= self.lane.newest {
            return Err(HandshakeError::Malformed);
        }
        self.take_video(codec, key)?;
        self.lane.newest = frame;
        Ok(())
    }

    /// Takes a sound packet that came by datagram (§5.7): sound offered, the page listens, and the packet parses;
    /// its seq is the page's playout's to order, never the reader's.
    pub(crate) fn take_datagram_sound(&mut self, bytes: &[u8]) -> Result<Sound, HandshakeError> {
        let is_offered = self.offer.is_some_and(|bits| bits & OFFERS_SOUND != 0);
        if !is_offered || !self.is_listening {
            return Err(HandshakeError::Malformed);
        }
        decode_sound(bytes)
    }
}

#[derive(Debug, Clone, Copy, Default)]
enum Numbering {
    #[default]
    NoFrameYet,
    Unnumbered,
    /// The number of the last frame header read.
    Numbered(u32),
    /// Video goes by datagram from this frame on: no frame header may come on the stream (§12.1).
    Elsewhere {
        from: u32,
    },
    /// Video is back on the stream from this frame, the one jump the SWITCH announced.
    Expect(u32),
}

impl Numbering {
    /// The numbering after a frame header numbered `frame`, which `starts` a picture (a key video frame or a JPEG
    /// frame): the next number, or at a return to the stream exactly the announced one.
    fn then(self, frame: Option<u32>, starts: bool) -> Result<Self, HandshakeError> {
        match (self, frame) {
            (Self::NoFrameYet | Self::Unnumbered, None) => Ok(Self::Unnumbered),
            (Self::NoFrameYet, Some(1)) => Ok(Self::Numbered(1)),
            (Self::Numbered(last), Some(frame)) if last.checked_add(1) == Some(frame) => {
                Ok(Self::Numbered(frame))
            }
            (Self::Expect(expected), Some(frame)) if frame == expected && starts => {
                Ok(Self::Numbered(frame))
            }
            _ => Err(HandshakeError::Malformed),
        }
    }
}

pub enum FrameStep {
    Media(Media),
    Receiving(Receiving),
    Pending,
    /// ANSWER, SWITCH or OVER of the datagram lane, which the reader has taken (§3).
    Datagram(FromHost),
}

pub fn accept(reader: &mut FrameReader, bytes: &[u8]) -> Result<FrameStep, HandshakeError> {
    match bytes.first().copied() {
        Some(POINTER) => {
            let pointer = decode_pointer(bytes)?;
            if pointer.x == OFFER_EXT_MAGIC
                && !pointer.down
                && pointer.y != 0
                && reader.offer.is_some()
                && reader.offer_ext.is_none()
                && matches!(reader.numbering, Numbering::NoFrameYet)
            {
                reader.offer_ext = Some(pointer.y);
                Ok(FrameStep::Media(Media::OfferExt(pointer.y)))
            } else {
                Ok(FrameStep::Media(Media::Pointer(pointer)))
            }
        }
        Some(OFFER) => {
            let codecs = match bytes {
                [OFFER, codecs] if *codecs != 0 => *codecs,
                _ => return Err(HandshakeError::Malformed),
            };
            if reader.offer.is_some() || !matches!(reader.numbering, Numbering::NoFrameYet) {
                return Err(HandshakeError::Malformed);
            }
            reader.offer = Some(codecs);
            Ok(FrameStep::Media(Media::Offer(codecs)))
        }
        Some(JPEG | NUMBERED_JPEG | VIDEO) => {
            if reader.assembly.is_some() {
                return Err(HandshakeError::Malformed);
            }
            let assembly = begin_frame(bytes)?;
            let starts = !matches!(assembly.kind, Kind::Video { key: false, .. });
            let next_numbering = reader.numbering.then(assembly.kind.frame(), starts)?;
            if let Kind::Video { key, codec, .. } = assembly.kind {
                reader.take_video(codec, key)?;
            }
            reader.numbering = next_numbering;
            reader.assembly = Some(assembly);
            Ok(FrameStep::Pending)
        }
        Some(CHUNK) => push(&mut reader.assembly, bytes),
        Some(datagram::ANSWER | datagram::SWITCH | datagram::OVER) => {
            let message = datagram::decode_from_host(bytes).expect("a lane tag")?;
            reader.take_lane(&message)?;
            Ok(FrameStep::Datagram(message))
        }
        // Sound is one message, so it may come between the chunks of a frame.
        Some(SOUND) => reader
            .take_sound(bytes)
            .map(|sound| FrameStep::Media(Media::Sound(sound))),
        // Cursor updates are single messages and may interleave between chunks of a frame.
        Some(CURSOR_KEYWORD | CURSOR_SHAPE | CURSOR_USE | CURSOR_HIDDEN) => reader
            .take_cursor(bytes)
            .map(|update| FrameStep::Media(Media::Cursor(update))),
        // PaceStats snapshots are single messages and may interleave between chunks of a frame.
        Some(PACE_STATS) => reader
            .take_pace_stats(bytes)
            .map(|stats| FrameStep::Media(Media::PaceStats(stats))),
        // MicState updates are single messages and may interleave between chunks of a frame.
        Some(MIC_STATE) => reader
            .take_mic_state(bytes)
            .map(|state| FrameStep::Media(Media::MicState(state))),
        Some(QUALITY_STATE) => {
            let state = decode_quality_state(bytes)?;
            if reader.offer.is_none_or(|bits| bits & OFFERS_QUALITY == 0) {
                return Err(HandshakeError::Malformed);
            }
            let Some(index) = reader
                .quality_serials
                .iter()
                .position(|serial| *serial == state.serial)
            else {
                return Err(HandshakeError::Malformed);
            };
            reader.quality_serials.drain(..index);
            Ok(if reader.quality_serials.len() == 1 {
                FrameStep::Media(Media::QualityState(state))
            } else {
                FrameStep::Pending
            })
        }
        Some(P2P_CONSENT) => {
            decode_p2p_consent(bytes).map(|consent| FrameStep::Media(Media::P2pConsent(consent)))
        }
        Some(P2P_CANDIDATES) => decode_p2p_candidates(bytes)
            .map(|candidates| FrameStep::Media(Media::P2pCandidates(candidates))),
        Some(P2P_RTC_SIGNAL) => {
            decode_p2p_rtc_signal(bytes).map(|signal| FrameStep::Media(Media::P2pRtcSignal(signal)))
        }
        _ => Err(HandshakeError::Malformed),
    }
}

/// The page allocates the declared length, so it is held to `MAX_JPEG` or `MAX_VIDEO` before
/// anything is.
fn begin_frame(bytes: &[u8]) -> Result<Assembly, HandshakeError> {
    let number = || u32::from_be_bytes([bytes[9], bytes[10], bytes[11], bytes[12]]);
    let video = |key| match VideoCodec::of_byte(bytes[14]) {
        Some(codec) => Ok(Kind::Video {
            frame: number(),
            key,
            codec,
        }),
        None => Err(HandshakeError::Malformed),
    };
    let (kind, max) = match (bytes[0], bytes.len()) {
        (JPEG, 9) => (Kind::Jpeg(None), MAX_JPEG),
        (NUMBERED_JPEG, 13) => (Kind::Jpeg(Some(number())), MAX_JPEG),
        (VIDEO, 15) => match bytes[13] {
            0 => (video(false)?, MAX_VIDEO),
            KEY => (video(true)?, MAX_VIDEO),
            _ => return Err(HandshakeError::Malformed),
        },
        _ => return Err(HandshakeError::Malformed),
    };
    let width = u16::from_be_bytes([bytes[1], bytes[2]]);
    let height = u16::from_be_bytes([bytes[3], bytes[4]]);
    let declared = u32::from_be_bytes([bytes[5], bytes[6], bytes[7], bytes[8]]) as usize;
    if width == 0 || height == 0 || declared == 0 || declared > max {
        return Err(HandshakeError::Malformed);
    }
    Ok(Assembly {
        width,
        height,
        kind,
        bytes: vec![0; declared],
        filled: 0,
    })
}
fn push(slot: &mut Option<Assembly>, bytes: &[u8]) -> Result<FrameStep, HandshakeError> {
    if bytes.len() < 5 {
        return Err(HandshakeError::Malformed);
    }
    let offset = u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]) as usize;
    let payload = &bytes[5..];
    {
        let Some(assembly) = slot.as_mut() else {
            return Err(HandshakeError::Malformed);
        };
        if offset != assembly.filled
            || payload.is_empty()
            || offset + payload.len() > assembly.bytes.len()
        {
            return Err(HandshakeError::Malformed);
        }
        assembly.bytes[offset..offset + payload.len()].copy_from_slice(payload);
        assembly.filled += payload.len();
        if assembly.filled < assembly.bytes.len() {
            return Ok(FrameStep::Receiving(Receiving {
                frame: assembly.kind.frame(),
                received: assembly.filled as u32,
                total: assembly.bytes.len() as u32,
            }));
        }
    }
    let assembly = slot.take().expect("the frame was just completed");
    let media = match assembly.kind {
        Kind::Jpeg(frame) => Media::Jpeg(Jpeg {
            width: assembly.width,
            height: assembly.height,
            frame,
            bytes: assembly.bytes,
        }),
        Kind::Video { frame, key, codec } => Media::Video(Video {
            width: assembly.width,
            height: assembly.height,
            frame,
            key,
            codec,
            bytes: assembly.bytes,
        }),
    };
    Ok(FrameStep::Media(media))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Adaptive chunk sizing uses 4 KiB below 2 Mbps and 16 KiB at or above 2 Mbps, stays within
    /// `MAX_MESSAGE`, and round-trips through `FrameReader`.
    #[test]
    fn adaptive_video_chunking_round_trips_within_noise_limit() {
        assert_eq!(Video::chunk_payload_for_rate(1_999_999), 4096);
        assert_eq!(Video::chunk_payload_for_rate(2_000_000), 16_384);

        let payload: Vec<u8> = (0..40_000).map(|i| (i % 251) as u8).collect();
        let messages = Video::encode_with_chunk_payload(
            1280,
            720,
            1,
            true,
            VideoCodec::H264,
            &payload,
            Video::chunk_payload_for_rate(4_000_000),
        )
        .expect("encoded");
        // Header + 3 chunks (16384 + 16384 + 7232 = 40000).
        assert_eq!(messages.len(), 4);
        assert!(messages[1..]
            .iter()
            .all(|msg| msg.len() <= HIGH_RATE_CHUNK_PAYLOAD + 5
                && msg.len() + 16 <= crate::MAX_MESSAGE));

        let mut reader = FrameReader::default();
        assert!(matches!(
            accept(&mut reader, &encode_offer(VideoCodec::H264.bit()).unwrap()),
            Ok(FrameStep::Media(Media::Offer(bits))) if bits == VideoCodec::H264.bit()
        ));
        reader.said(&Media::Choose(Codec::H264));
        let mut decoded = None;
        for msg in &messages {
            if let FrameStep::Media(Media::Video(video)) = accept(&mut reader, msg).expect("chunk")
            {
                decoded = Some(video);
            }
        }
        let video = decoded.expect("complete video frame");
        assert_eq!(video.bytes, payload);
        assert_eq!(
            (video.width, video.height, video.frame, video.key),
            (1280, 720, 1, true)
        );
    }

    /// Tag 28 (`P2pRtcSignal`) enforces exact wire layout `[28, 1, attempt_id, kind, len_be16, utf8]`,
    /// round-trips all four kinds through both `decode` and `FrameReader::accept`, and rejects
    /// malformed versions, kinds, lengths, invalid UTF-8, and emptiness mismatches.
    #[test]
    fn p2p_rtc_signal_round_trip_and_malformed_rejection() {
        let cases = [
            P2pRtcSignal {
                attempt_id: 1,
                kind: RtcSignalKind::Offer,
                payload: "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\n".into(),
            },
            P2pRtcSignal {
                attempt_id: 2,
                kind: RtcSignalKind::Answer,
                payload: "v=0\r\ns=-\r\n".into(),
            },
            P2pRtcSignal {
                attempt_id: 7,
                kind: RtcSignalKind::Candidate,
                payload: "candidate:1 1 udp 2122260223 192.0.2.1 54321 typ host".into(),
            },
            P2pRtcSignal {
                attempt_id: 9,
                kind: RtcSignalKind::EndOfCandidates,
                payload: String::new(),
            },
        ];
        let mut reader = FrameReader::default();
        for signal in cases {
            let wire = encode(&Media::P2pRtcSignal(signal.clone())).expect("encode signal");
            assert_eq!(wire[0], P2P_RTC_SIGNAL);
            assert_eq!(wire[1], P2P_RTC_SIGNAL_VERSION);
            assert_eq!(wire[2], signal.attempt_id);
            assert_eq!(wire[3], signal.kind as u8);
            assert_eq!(
                usize::from(u16::from_be_bytes([wire[4], wire[5]])),
                signal.payload.len()
            );
            assert_eq!(
                decode(&wire).expect("decode"),
                Media::P2pRtcSignal(signal.clone())
            );
            assert!(matches!(
                accept(&mut reader, &wire),
                Ok(FrameStep::Media(Media::P2pRtcSignal(seen))) if seen == signal
            ));
        }

        // Empty Offer/Answer/Candidate and non-empty EndOfCandidates are rejected on encode & decode.
        for bad in [
            P2pRtcSignal {
                attempt_id: 1,
                kind: RtcSignalKind::Offer,
                payload: String::new(),
            },
            P2pRtcSignal {
                attempt_id: 1,
                kind: RtcSignalKind::EndOfCandidates,
                payload: "extra".into(),
            },
            P2pRtcSignal {
                attempt_id: 1,
                kind: RtcSignalKind::Offer,
                payload: "a".repeat(MAX_RTC_SIGNAL + 1),
            },
        ] {
            assert_eq!(
                encode(&Media::P2pRtcSignal(bad)),
                Err(HandshakeError::Malformed)
            );
        }

        let valid = encode(&Media::P2pRtcSignal(P2pRtcSignal {
            attempt_id: 1,
            kind: RtcSignalKind::Offer,
            payload: "v=0".into(),
        }))
        .unwrap();
        let mut bad_ver = valid.clone();
        bad_ver[1] = 2;
        let mut bad_kind = valid.clone();
        bad_kind[3] = 5;
        let mut trailing = valid.clone();
        trailing.push(0);
        let truncated = valid[..valid.len() - 1].to_vec();
        let mut bad_utf8 = valid.clone();
        bad_utf8[6] = 0xff;
        let mut over_max = vec![P2P_RTC_SIGNAL, P2P_RTC_SIGNAL_VERSION, 1, 1];
        over_max.extend_from_slice(&((MAX_RTC_SIGNAL as u16) + 1).to_be_bytes());
        over_max.resize(6 + MAX_RTC_SIGNAL + 1, b'a');

        for raw in [
            vec![P2P_RTC_SIGNAL, 1, 1, 1, 0],
            bad_ver,
            bad_kind,
            trailing,
            truncated,
            bad_utf8,
            over_max,
        ] {
            assert_eq!(decode(&raw), Err(HandshakeError::Malformed));
            assert!(matches!(
                accept(&mut reader, &raw),
                Err(HandshakeError::Malformed)
            ));
        }
    }

    /// `encode_jpeg_chunked` / `Jpeg::encode_with_chunk_payload` and `encode_video_chunked` clamp
    /// requested chunk sizes to `1..=MAX_CHUNK_PAYLOAD` (no zero-chunk panic, every chunk fits one
    /// Noise message) and round-trip through `FrameReader`.
    #[test]
    fn chunked_jpeg_and_video_clamp_bounds_and_round_trip() {
        let small = [0xff, 0xd8, 0xaa, 0xbb, 0xff, 0xd9];
        let one_byte_chunks =
            encode_jpeg_chunked(64, 48, 1, &small, 0).expect("chunk_payload=0 clamps to 1");
        assert_eq!(one_byte_chunks.len(), 1 + small.len());
        let mut reader = FrameReader::default();
        let mut decoded = None;
        for msg in &one_byte_chunks {
            if let FrameStep::Media(Media::Jpeg(jpeg)) = accept(&mut reader, msg).expect("chunk") {
                decoded = Some(jpeg);
            }
        }
        assert_eq!(decoded.expect("jpeg").bytes, small);

        let big: Vec<u8> = (0..(MAX_CHUNK_PAYLOAD + 100))
            .map(|i| (i % 251) as u8)
            .collect();
        let clamped_jpeg =
            Jpeg::encode_with_chunk_payload(320, 240, 2, &big, MAX_CHUNK_PAYLOAD + 4096)
                .expect("clamped jpeg");
        assert_eq!(clamped_jpeg.len(), 3);
        assert!(clamped_jpeg[1..]
            .iter()
            .all(|msg| msg.len() <= MAX_CHUNK_PAYLOAD + 5 && msg.len() + 16 <= crate::MAX_MESSAGE));

        let clamped_video = encode_video_chunked(
            320,
            240,
            1,
            true,
            VideoCodec::H264,
            &big,
            MAX_CHUNK_PAYLOAD + 4096,
        )
        .expect("clamped video");
        assert_eq!(clamped_video.len(), 3);
        assert!(clamped_video[1..]
            .iter()
            .all(|msg| msg.len() <= MAX_CHUNK_PAYLOAD + 5 && msg.len() + 16 <= crate::MAX_MESSAGE));
    }

    /// Tag-2 `OfferExt` sentinel only triggers once after `Offer` and before frame 1, with
    /// `x == OFFER_EXT_MAGIC`, `down == false`, and `y != 0`; any other tag-2 message stays a
    /// normal `Media::Pointer` and never overwrites `offer_ext`.
    #[test]
    fn offer_ext_sentinel_only_triggers_once_after_offer_and_before_frame_1() {
        let ext = encode_offer_ext(OFFERS_EXT_CURSOR).expect("ext");
        let ext_second = encode_offer_ext(0x0002).expect("second ext");
        let down_pointer = encode_pointer(Pointer {
            x: OFFER_EXT_MAGIC,
            y: OFFERS_EXT_CURSOR,
            down: true,
        });
        let zero_bits = encode_pointer(Pointer {
            x: OFFER_EXT_MAGIC,
            y: 0,
            down: false,
        });

        // Before Offer: sentinel is parsed as a normal Pointer and does not enable cursor offer.
        let mut before_offer = FrameReader::default();
        assert!(matches!(
            accept(&mut before_offer, &ext),
            Ok(FrameStep::Media(Media::Pointer(p))) if p.x == OFFER_EXT_MAGIC && p.y == OFFERS_EXT_CURSOR && !p.down
        ));

        // After Offer: down=true and y=0 remain Pointers; valid sentinel triggers once; a second
        // sentinel stays a Pointer and does not overwrite the first bits.
        let mut reader = FrameReader::default();
        assert!(matches!(
            accept(&mut reader, &encode_offer(OFFERS_POINTER).unwrap()),
            Ok(FrameStep::Media(Media::Offer(OFFERS_POINTER)))
        ));
        assert!(matches!(
            accept(&mut reader, &down_pointer),
            Ok(FrameStep::Media(Media::Pointer(_)))
        ));
        assert!(matches!(
            accept(&mut reader, &zero_bits),
            Ok(FrameStep::Media(Media::Pointer(_)))
        ));
        assert!(matches!(
            accept(&mut reader, &ext),
            Ok(FrameStep::Media(Media::OfferExt(OFFERS_EXT_CURSOR)))
        ));
        assert!(matches!(
            accept(&mut reader, &ext_second),
            Ok(FrameStep::Media(Media::Pointer(p))) if p.y == 0x0002
        ));
        reader.said(&Media::CursorMode(CursorMode::Local));
        assert!(matches!(
            accept(&mut reader, &encode_cursor(&CursorUpdate::Hidden).unwrap()),
            Ok(FrameStep::Media(Media::Cursor(CursorUpdate::Hidden)))
        ));

        // After frame 1 has started, sentinel is no longer recognized as OfferExt.
        let mut after_frame = FrameReader::default();
        accept(&mut after_frame, &encode_offer(OFFERS_POINTER).unwrap()).unwrap();
        let jpeg = encode_jpeg(8, 8, 1, &[0xff, 0xd8]).unwrap();
        for msg in &jpeg {
            accept(&mut after_frame, msg).unwrap();
        }
        assert!(matches!(
            accept(&mut after_frame, &ext),
            Ok(FrameStep::Media(Media::Pointer(_)))
        ));
    }

    /// Tag 34 (`DiagnosticsMode`) and tag 35 (`PaceStats`, fixed 46 bytes) round-trip every enum
    /// variant and numeric field, reject malformed layouts/flags/enums, require
    /// `OFFERS_EXT_DIAGNOSTICS` + opt-in before acceptance, and interleave safely between frame
    /// chunks.
    #[test]
    fn pace_stats_wire_round_trip_gating_and_chunk_interleaving() {
        assert_eq!(encode(&Media::DiagnosticsMode(false)), Ok(vec![34, 0]));
        assert_eq!(encode(&Media::DiagnosticsMode(true)), Ok(vec![34, 1]));
        assert_eq!(decode(&[34, 0]), Ok(Media::DiagnosticsMode(false)));
        assert_eq!(decode(&[34, 1]), Ok(Media::DiagnosticsMode(true)));
        for bad in [&[34][..], &[34, 2][..], &[34, 1, 0][..]] {
            assert_eq!(decode(bad), Err(HandshakeError::Malformed));
        }

        let sample = PaceStats {
            on_datagrams: true,
            stalled: false,
            dg_held: true,
            proxied: true,
            lane_kind: PaceLaneKind::WebRtc,
            bottleneck: PaceBottleneck::CarryCap,
            last_cut_reason: PaceCutReason::Loss,
            max_qp: 36,
            target_kbps: 15_400,
            measured_kbps: 24_800,
            carry_cap_kbps: 32_000,
            ceiling_kbps: 40_000,
            rtt_ms: 48,
            min_rtt_ms: 39,
            jitter_ms: 7,
            queue_ms: 12,
            fec_overhead_permille: 150,
            encode_ms: 4,
            sizer_cap_permille: 1000,
            target_fps: 60,
            in_flight: 5,
            cuts: 3,
            loss_cuts: 2,
            stall_cuts: 1,
            raises: 11,
        };
        let wire = encode_pace_stats(&sample);
        assert_eq!(wire.len(), PACE_STATS_LEN);
        assert_eq!(wire[0], PACE_STATS);
        assert_eq!(wire[1], PACE_STATS_VERSION);

        // Unsolicited PaceStats before OfferExt or before DiagnosticsMode(true) is rejected.
        let mut unoffered = FrameReader::default();
        accept(&mut unoffered, &encode_offer(OFFERS_QUALITY).unwrap()).unwrap();
        assert!(matches!(
            accept(&mut unoffered, &wire),
            Err(HandshakeError::Malformed)
        ));

        let mut unopted = FrameReader::default();
        accept(&mut unopted, &encode_offer(OFFERS_QUALITY).unwrap()).unwrap();
        accept(
            &mut unopted,
            &encode_offer_ext(OFFERS_EXT_DIAGNOSTICS).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            accept(&mut unopted, &wire),
            Err(HandshakeError::Malformed)
        ));

        // After OfferExt(OFFERS_EXT_DIAGNOSTICS) + DiagnosticsMode(true), PaceStats decodes
        // cleanly even interleaved mid-frame between chunks, and tolerates in-flight messages
        // after DiagnosticsMode(false).
        let mut reader = FrameReader::default();
        accept(&mut reader, &encode_offer(OFFERS_QUALITY).unwrap()).unwrap();
        assert!(matches!(
            accept(
                &mut reader,
                &encode_offer_ext(OFFERS_EXT_CURSOR | OFFERS_EXT_DIAGNOSTICS).unwrap()
            ),
            Ok(FrameStep::Media(Media::OfferExt(bits)))
                if bits == (OFFERS_EXT_CURSOR | OFFERS_EXT_DIAGNOSTICS)
        ));
        reader.said(&Media::DiagnosticsMode(true));

        let jpeg = encode_jpeg_chunked(8, 8, 1, &[0xff, 0xd8, 0xaa, 0xbb], 2).unwrap();
        accept(&mut reader, &jpeg[0]).unwrap();
        accept(&mut reader, &jpeg[1]).unwrap();
        assert!(matches!(
            accept(&mut reader, &wire),
            Ok(FrameStep::Media(Media::PaceStats(got))) if got == sample
        ));
        assert!(matches!(
            accept(&mut reader, &jpeg[2]),
            Ok(FrameStep::Media(Media::Jpeg(_)))
        ));

        // All lane kinds, bottlenecks, and cut reasons round-trip cleanly.
        for lane_kind in [
            PaceLaneKind::None,
            PaceLaneKind::Wt,
            PaceLaneKind::Udp,
            PaceLaneKind::WebRtc,
        ] {
            for b in 0..=13u8 {
                let bottleneck = PaceBottleneck::of_byte(b).expect("valid bottleneck");
                let last_cut_reason = PaceCutReason::of_byte(b % 8).expect("valid cut reason");
                let s = PaceStats {
                    lane_kind,
                    bottleneck,
                    last_cut_reason,
                    ..sample
                };
                let encoded = encode_pace_stats(&s);
                assert!(matches!(
                    accept(&mut reader, &encoded),
                    Ok(FrameStep::Media(Media::PaceStats(got))) if got == s
                ));
            }
        }

        // Switching DiagnosticsMode(false) keeps accepting in-flight snapshots.
        reader.said(&Media::DiagnosticsMode(false));
        assert!(matches!(
            accept(&mut reader, &wire),
            Ok(FrameStep::Media(Media::PaceStats(got))) if got == sample
        ));

        // Malformed lengths, versions, reserved flags, and out-of-range enums fail closed.
        let mut bad_ver = wire.clone();
        bad_ver[1] = 2;
        let mut bad_flags = wire.clone();
        bad_flags[2] |= 0x40;
        let mut bad_bottleneck = wire.clone();
        bad_bottleneck[3] = 14;
        let mut bad_cut = wire.clone();
        bad_cut[4] = 8;
        let truncated = wire[..wire.len() - 1].to_vec();
        let mut extra = wire.clone();
        extra.push(0);
        for bad in [
            bad_ver,
            bad_flags,
            bad_bottleneck,
            bad_cut,
            truncated,
            extra,
        ] {
            assert!(matches!(
                accept(&mut reader, &bad),
                Err(HandshakeError::Malformed)
            ));
        }
    }

    #[test]
    fn switch_to_stream_rejects_frame_not_above_newest_datagram_frame() {
        let mut reader = FrameReader::default();
        accept(&mut reader, &encode_offer(VideoCodec::H264.bit()).unwrap()).unwrap();
        reader.said(&Media::Choose(Codec::H264));
        reader.said_hello(1, 1148);
        reader
            .take_lane(&FromHost::Answer(Answer::Accepted {
                attempt: 1,
                channel: 7,
                size: 1148,
                public: [0x11; 32],
            }))
            .unwrap();
        reader
            .take_lane(&FromHost::Switch(Switch {
                attempt: 1,
                to: Path::Datagrams,
                from: 1,
            }))
            .unwrap();
        reader
            .take_datagram_frame(1, VideoCodec::H264, true)
            .unwrap();
        reader
            .take_datagram_frame(5, VideoCodec::H264, false)
            .unwrap();

        // `from` <= `newest` (5) must be rejected even though `from > away` (1).
        for backward in [1u32, 2, 5] {
            assert_eq!(
                reader.take_lane(&FromHost::Switch(Switch {
                    attempt: 1,
                    to: Path::Stream(datagram::Fallback::Quiet),
                    from: backward,
                })),
                Err(HandshakeError::Malformed),
                "from={backward}"
            );
        }
        // `from = 6` (> newest = 5) is accepted.
        assert!(reader
            .take_lane(&FromHost::Switch(Switch {
                attempt: 1,
                to: Path::Stream(datagram::Fallback::Quiet),
                from: 6,
            }))
            .is_ok());
    }

    #[test]
    fn new_frame_header_while_assembly_is_in_progress_is_rejected() {
        let mut reader = FrameReader::default();
        accept(&mut reader, &encode_offer(VideoCodec::H264.bit()).unwrap()).unwrap();
        reader.said(&Media::Choose(Codec::H264));

        // Send only the header of a keyframe (leaving `assembly` in progress).
        let key_msgs =
            encode_video_chunked(64, 48, 1, true, VideoCodec::H264, &[1, 2, 3, 4], 2).unwrap();
        assert!(matches!(
            accept(&mut reader, &key_msgs[0]),
            Ok(FrameStep::Pending)
        ));

        // A new delta video header or JPEG header arriving mid-assembly must fail closed.
        let delta_msgs =
            encode_video_chunked(64, 48, 2, false, VideoCodec::H264, &[5, 6], 2).unwrap();
        assert!(matches!(
            accept(&mut reader, &delta_msgs[0]),
            Err(HandshakeError::Malformed)
        ));
        let jpeg_msgs = encode_jpeg_chunked(64, 48, 2, &[0xff, 0xd8], 2).unwrap();
        assert!(matches!(
            accept(&mut reader, &jpeg_msgs[0]),
            Err(HandshakeError::Malformed)
        ));
    }

    #[test]
    fn mic_frames_round_trip_and_enforce_strict_bounds_and_offer_ext() {
        let req = MicRequest {
            state: MicRequestState::PushToTalk,
            flags: MicRequestFlags {
                prefer_10ms: true,
                viewer_aec_active: true,
            },
        };
        let wire_req = encode(&Media::MicRequest(req)).unwrap();
        assert_eq!(wire_req, [36, 1, 2, 0x03]);
        assert_eq!(decode(&wire_req).unwrap(), Media::MicRequest(req));
        // Bad version, state, reserved flags, or trailing byte fail closed.
        assert_eq!(decode(&[36, 2, 1, 0]), Err(HandshakeError::Malformed));
        assert_eq!(decode(&[36, 1, 3, 0]), Err(HandshakeError::Malformed));
        assert_eq!(decode(&[36, 1, 1, 0x04]), Err(HandshakeError::Malformed));
        assert_eq!(decode(&[36, 1, 1, 0, 0]), Err(HandshakeError::Malformed));

        let state = MicState {
            state: MicHostState::Active,
            flags: MicStateFlags { accepts_10ms: true },
        };
        let wire_state = encode_mic_state(state);
        assert_eq!(wire_state, [37, 1, 1, 0x01]);
        assert_eq!(
            encode(&Media::MicState(state)),
            Err(HandshakeError::Malformed)
        );
        // FrameReader rejects MicState unless OFFERS_EXT_MICROPHONE was offered.
        let mut reader = FrameReader::default();
        accept(&mut reader, &encode_offer(VideoCodec::H264.bit()).unwrap()).unwrap();
        assert_eq!(
            accept(&mut reader, &wire_state).err(),
            Some(HandshakeError::Malformed)
        );
        accept(
            &mut reader,
            &encode_offer_ext(OFFERS_EXT_MICROPHONE).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            accept(&mut reader, &wire_state),
            Ok(FrameStep::Media(Media::MicState(seen))) if seen == state
        ));
        assert_eq!(
            accept(&mut reader, &[37, 1, 7, 0]).err(),
            Some(HandshakeError::Malformed)
        );
        assert_eq!(
            accept(&mut reader, &[37, 1, 0, 0x02]).err(),
            Some(HandshakeError::Malformed)
        );

        let audio = MicAudio {
            seq: 42,
            capture_us: 1_234_567,
            codec: MIC_CODEC_OPUS_MONO_20MS,
            reset: true,
            pause: false,
            opus: vec![0xab; 80],
        };
        let wire_audio = encode(&Media::MicAudio(audio.clone())).unwrap();
        assert_eq!(wire_audio.len(), MIC_AUDIO_HEADER + 80);
        assert_eq!(decode(&wire_audio).unwrap(), Media::MicAudio(audio.clone()));

        // Reject stereo codec 1, empty payload, oversized payload, reserved flags, length mismatch.
        assert_eq!(
            encode_mic_audio(&MicAudio {
                codec: 1,
                ..audio.clone()
            }),
            Err(HandshakeError::Malformed)
        );
        assert_eq!(
            encode_mic_audio(&MicAudio {
                opus: Vec::new(),
                ..audio.clone()
            }),
            Err(HandshakeError::Malformed)
        );
        assert_eq!(
            encode_mic_audio(&MicAudio {
                opus: vec![1; MAX_MIC_AUDIO + 1],
                ..audio.clone()
            }),
            Err(HandshakeError::Malformed)
        );
        let mut bad_flags = wire_audio.clone();
        bad_flags[14] = 0x04;
        assert_eq!(decode(&bad_flags), Err(HandshakeError::Malformed));
        let mut trailing = wire_audio;
        trailing.push(0);
        assert_eq!(decode(&trailing), Err(HandshakeError::Malformed));
    }

    #[test]
    fn mic_audio_debug_prints_metadata_and_length_without_leaking_opus_bytes() {
        let audio = MicAudio {
            seq: 7,
            capture_us: 90_000,
            codec: MIC_CODEC_OPUS_MONO_20MS,
            reset: true,
            pause: false,
            opus: vec![211, 212, 213, 214],
        };
        let printed = format!("{audio:?}");
        let wrapped = format!("{:?}", Media::MicAudio(audio));
        for text in [&printed, &wrapped] {
            assert!(
                text.contains("opus_len: 4"),
                "Debug output must report opus_len: {text}"
            );
            for sentinel in ["211", "212", "213", "214", "d3", "d4"] {
                assert!(
                    !text.contains(sentinel),
                    "Debug output must never leak Opus payload byte {sentinel}: {text}"
                );
            }
        }
    }
}
