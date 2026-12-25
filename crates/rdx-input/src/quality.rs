//! Quality messages on the `control` signal of a `direct` session
//! (`docs/superpowers/specs/2026-10-07-quality-controls-design.md`, "Wire").
//!
//! - QUALITY_REQUEST (viewer to host, kind 0x44): the person's settings and the viewer's
//!   receive report, [`REQUEST_LEN`] bytes in version 1.
//! - QUALITY_STATE (host to viewer, kind 0x88): what the host's policy has in force,
//!   [`STATE_LEN`] bytes in version 1.
//!
//! Both start with `RDXI`, wire version 1 and the kind, then `quality_version`; integers are
//! big-endian. Both are whole-state messages: the newest wins and nothing is resent. A viewer
//! sends a request only on a session whose host answered the feature `quality`, and a host
//! sends a state only on such a session: step 1 ends a session for a kind outside the
//! negotiated features.
//!
//! A version-1 message has exactly its length and zero reserved bits. A later version may
//! only append bytes and raise `quality_version`: a receiver accepts a higher version of at
//! least the version-1 length and at most [`MAX_LEN`] bytes and ignores the tail. The
//! version-1 bytes of a later version keep their version-1 rules, zero reserved bits and
//! wire ranges included, because a later version may only append. Anything else is
//! [`Malformed`], and a malformed request ends the session (`quality_invalid`).

pub const KIND_QUALITY_REQUEST: u8 = 0x44;
pub const KIND_QUALITY_STATE: u8 = 0x88;
/// `quality_version` of the layouts below.
pub const QUALITY_VERSION: u8 = 1;
pub const REQUEST_LEN: usize = 32;
pub const STATE_LEN: usize = 40;
/// The longest message of a later version a receiver accepts.
pub const MAX_LEN: usize = 64;

// The request's flags, byte 7. The other bits are reserved and zero.
pub const REQUEST_MANUAL: u8 = 0x01;
pub const REQUEST_NETWORK_EXPENSIVE: u8 = 0x02;
pub const REQUEST_NETWORK_CONSTRAINED: u8 = 0x04;
/// Bytes 20-31 hold the receive report; they are zero when this is clear.
pub const REQUEST_REPORT: u8 = 0x08;
pub const REQUEST_SOUND_MAY_REDUCE: u8 = 0x10;

// The state's flags, byte 7. Bits 5-6 are the policy's sound point; bit 7 is zero.
pub const STATE_MANUAL: u8 = 0x01;
pub const STATE_SIZE_CLAMPED: u8 = 0x02;
pub const STATE_FPS_CLAMPED: u8 = 0x04;
pub const STATE_BITRATE_CLAMPED: u8 = 0x08;
pub const STATE_SIZE_PENDING: u8 = 0x10;
pub const STATE_SOUND_SHIFT: u32 = 5;
pub const STATE_SOUND_MASK: u8 = 0x60;

// The state's live actuators, byte 39. The other bits are zero.
pub const LIVE_SIZE: u8 = 0x01;
pub const LIVE_MAX_QP: u8 = 0x02;
pub const LIVE_FPS: u8 = 0x04;

// The wire ranges of the request's settings ("Controls"). Zero means "no limit" for
// `max_fps` and `max_bitrate_kbps`.
pub const MIN_SCALE_PERMILLE: u16 = 1;
pub const MAX_SCALE_PERMILLE: u16 = 1000;
pub const MAX_PRIORITY: u8 = 4;
pub const MIN_FPS: u8 = 5;
pub const MAX_FPS: u8 = 240;
pub const MIN_BITRATE_KBPS: u32 = 500;

/// Host-independent quality settings shared by Direct and guest sessions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub manual: bool,
    pub scale_permille: u16,
    pub priority: u8,
    pub max_fps: u8,
    pub max_bitrate_kbps: u32,
    pub reduce_audio: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preset {
    Native,
    SharpText,
    SmoothMotion,
    LowBandwidth,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            manual: true,
            scale_permille: 1000,
            priority: 2,
            max_fps: 0,
            max_bitrate_kbps: 0,
            reduce_audio: false,
        }
    }
}

impl Settings {
    pub fn guest_default() -> Self {
        Self {
            manual: false,
            reduce_audio: true,
            ..Self::default()
        }
    }

    pub fn preset(preset: Preset) -> Self {
        let (scale_permille, priority, max_fps, max_bitrate_kbps) = match preset {
            Preset::Native => (1000, 4, 0, 0),
            Preset::SharpText => (1000, 4, 60, 0),
            Preset::SmoothMotion => (1000, 0, 0, 0),
            Preset::LowBandwidth => (500, 1, 30, 4000),
        };
        Self {
            scale_permille,
            priority,
            max_fps,
            max_bitrate_kbps,
            ..Self::default()
        }
    }

    pub fn valid(self) -> bool {
        (MIN_SCALE_PERMILLE..=MAX_SCALE_PERMILLE).contains(&self.scale_permille)
            && self.priority <= MAX_PRIORITY
            && (self.max_fps == 0 || (MIN_FPS..=MAX_FPS).contains(&self.max_fps))
            && (self.max_bitrate_kbps == 0 || self.max_bitrate_kbps >= MIN_BITRATE_KBPS)
    }
}

const _: () = assert!(REQUEST_LEN <= MAX_LEN && STATE_LEN <= MAX_LEN);
// Kinds below 0x80 flow from the viewer, kinds from 0x81 from the host; the audio step's
// AUDIO_STATE is 0x89.
const _: () = assert!(KIND_QUALITY_REQUEST < 0x80 && KIND_QUALITY_STATE > 0x80);
const _: () = assert!(KIND_QUALITY_STATE != 0x89);

/// The message is not a quality message this version accepts: a wrong length, version 0,
/// a reserved bit set or a field outside its wire range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Malformed;

/// QUALITY_REQUEST. The priority selects the same row of the priority table in both modes;
/// `manual` decides only who chooses the size, the person or the policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub manual: bool,
    pub network_expensive: bool,
    pub network_constrained: bool,
    /// The person allows the policy to reduce sound ("Sound").
    pub sound_may_reduce: bool,
    /// Incremented at each change of the settings below, wrapping.
    pub serial: u16,
    /// Of the host display's native long edge, [`MIN_SCALE_PERMILLE`] to
    /// [`MAX_SCALE_PERMILLE`].
    pub scale_permille: u16,
    /// 0 (performance) to [`MAX_PRIORITY`] (quality).
    pub priority: u8,
    /// 0 for none, or [`MIN_FPS`] to [`MAX_FPS`].
    pub max_fps: u8,
    /// 0 for none, or at least [`MIN_BITRATE_KBPS`].
    pub max_bitrate_kbps: u32,
    /// Bytes 20-31 with [`REQUEST_REPORT`] set; None when the flag is clear.
    pub report: Option<Report>,
}

/// The viewer's receive report, bytes 20-31 of a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    /// 0 when unknown.
    pub display_refresh_hz: u8,
    pub tailscale_route: TailscaleRoute,
    /// Receive to decoded, p90, in units of 100 µs, saturating.
    pub decode_p90: u16,
    /// Decoded to presented, p90, in units of 100 µs, saturating.
    pub present_p90: u16,
    pub frames_decoded: u16,
    pub frames_presented: u16,
    pub interval_ms: u16,
}

/// Byte 21 of a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TailscaleRoute {
    /// 0: unknown, or no Tailscale route.
    Unknown,
    Direct,
    Relayed,
    PeerRelay,
}

/// QUALITY_STATE: what the host has in force for the newest request it applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct State {
    /// Flag bit 0: manual is in effect.
    pub manual: bool,
    pub size_clamped: bool,
    pub fps_clamped: bool,
    pub bitrate_clamped: bool,
    pub size_change_pending: bool,
    /// Flag bits 5-6. None is their value 3: no sound point reported, which the host sends
    /// in step 3 since it has no audio lane yet (the spec's "Wire" table says "never sent").
    /// A decoder reads 3 as None and an encoder writes None as 3; neither refuses it.
    pub sound: Option<SoundPoint>,
    /// Serial of the newest request applied, 0 before any.
    pub serial: u16,
    pub native_width: u16,
    pub native_height: u16,
    pub capture_width: u16,
    pub capture_height: u16,
    pub fps_cap: u8,
    pub max_qp: u8,
    pub target_bitrate_kbps: u32,
    pub ceiling_kbps: u32,
    /// Non-key FEC ratio, percent.
    pub fec_percent: u8,
    pub condition: Condition,
    pub last_change: Change,
    pub last_reason: Reason,
    /// Age of the last change, ms, saturating.
    pub last_change_age_ms: u32,
    /// The host's floor of the long edge.
    pub floor_long_edge: u16,
    /// The host's frame-rate bound.
    pub fps_bound: u8,
    /// Byte 39: which actuators the host can move.
    pub live_size: bool,
    pub live_max_qp: bool,
    pub live_fps: bool,
}

/// The policy's sound point (the audio step's three operating points), flag bits 5-6 of a
/// state: 0 full, 1 reduced, 2 paused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoundPoint {
    Full,
    Reduced,
    Paused,
}

/// What the host's policy found, byte 29 of a state ("Stats and reasons"). A number this
/// version does not know is [`Self::Other`], never an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Condition {
    Good,
    BandwidthLimited,
    Lossy,
    HighJitter,
    Relayed,
    HostBusy,
    ViewerBusy,
    Metered,
    /// A number this version does not know. [`Self::from_wire`] never makes one of a known
    /// number.
    Other(u8),
}

/// What the policy last changed, byte 30 of a state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Change {
    None,
    SizeDown,
    SizeUp,
    FpsDown,
    FpsUp,
    Sharper,
    Softer,
    CeilingDown,
    CeilingUp,
    /// A number this version does not know.
    Other(u8),
}

/// Why the policy last changed something, byte 31 of a state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reason {
    None,
    Requested,
    Window,
    Bandwidth,
    Loss,
    Relay,
    EncoderSlow,
    DecoderSlow,
    DisplayRate,
    Metered,
    Recovered,
    ProbeFailed,
    HostLimit,
    /// A number this version does not know.
    Other(u8),
}

/// The variants of one open enum in wire order, the number of each being its index.
macro_rules! wire_numbers {
    ($ty:ident: $($variant:ident),+ $(,)?) => {
        impl $ty {
            const KNOWN: &'static [$ty] = &[$($ty::$variant),+];

            pub fn from_wire(number: u8) -> Self {
                Self::KNOWN
                    .get(usize::from(number))
                    .copied()
                    .unwrap_or(Self::Other(number))
            }

            pub fn wire(self) -> u8 {
                match self {
                    Self::Other(number) => number,
                    known => Self::KNOWN
                        .iter()
                        .position(|variant| *variant == known)
                        .and_then(|index| u8::try_from(index).ok())
                        .expect("a known variant is in the list"),
                }
            }
        }
    };
}

wire_numbers!(Condition: Good, BandwidthLimited, Lossy, HighJitter, Relayed, HostBusy, ViewerBusy,
    Metered);
wire_numbers!(Change: None, SizeDown, SizeUp, FpsDown, FpsUp, Sharper, Softer, CeilingDown,
    CeilingUp);
wire_numbers!(Reason: None, Requested, Window, Bandwidth, Loss, Relay, EncoderSlow, DecoderSlow,
    DisplayRate, Metered, Recovered, ProbeFailed, HostLimit);

const MAGIC: &[u8; 4] = b"RDXI";
const WIRE_VERSION: u8 = 1;
const HEADER_LEN: usize = 6;
const VERSION_AT: usize = 6;
const FLAGS_AT: usize = 7;
/// The request's receive report, bytes 20-31.
const REPORT_AT: usize = 20;
const REQUEST_FLAGS: u8 = REQUEST_MANUAL
    | REQUEST_NETWORK_EXPENSIVE
    | REQUEST_NETWORK_CONSTRAINED
    | REQUEST_REPORT
    | REQUEST_SOUND_MAY_REDUCE;
const STATE_FLAGS: u8 = STATE_MANUAL
    | STATE_SIZE_CLAMPED
    | STATE_FPS_CLAMPED
    | STATE_BITRATE_CLAMPED
    | STATE_SIZE_PENDING
    | STATE_SOUND_MASK;
const LIVE_AT: usize = 39;
const LIVE_FLAGS: u8 = LIVE_SIZE | LIVE_MAX_QP | LIVE_FPS;
/// Flag bits 5-6 of a state when the host reports no sound point.
const SOUND_NONE: u8 = 3;

fn header(kind: u8) -> [u8; HEADER_LEN] {
    [MAGIC[0], MAGIC[1], MAGIC[2], MAGIC[3], WIRE_VERSION, kind]
}

/// A version-1 message of `kind` with every other byte zero.
fn blank<const N: usize>(kind: u8) -> [u8; N] {
    let mut bytes = [0; N];
    bytes[..HEADER_LEN].copy_from_slice(&header(kind));
    bytes[VERSION_AT] = QUALITY_VERSION;
    bytes
}

/// The version-1 prefix of a message of `kind` whose version-1 length is `N`.
///
/// Version 1 has exactly that length. A later version has at least it and at most
/// [`MAX_LEN`] bytes, and its tail is ignored. Since a later version may only append bytes,
/// its prefix keeps every version-1 rule, zero reserved bits included: the decoders check
/// the prefix the same way at every version.
fn versioned_prefix<const N: usize>(bytes: &[u8], kind: u8) -> Result<&[u8; N], Malformed> {
    let prefix: &[u8; N] = bytes
        .get(..N)
        .and_then(|prefix| prefix.try_into().ok())
        .ok_or(Malformed)?;
    let is_length_right = match prefix[VERSION_AT] {
        0 => false,
        QUALITY_VERSION => bytes.len() == N,
        _ => bytes.len() <= MAX_LEN,
    };
    if prefix[..HEADER_LEN] == header(kind) && is_length_right {
        Ok(prefix)
    } else {
        Err(Malformed)
    }
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn put_u16(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_be_bytes());
}

fn put_u32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_be_bytes());
}

fn bit(is_set: bool, flag: u8) -> u8 {
    if is_set {
        flag
    } else {
        0
    }
}

fn is_in_range(request: &Request) -> bool {
    (MIN_SCALE_PERMILLE..=MAX_SCALE_PERMILLE).contains(&request.scale_permille)
        && request.priority <= MAX_PRIORITY
        && (request.max_fps == 0 || (MIN_FPS..=MAX_FPS).contains(&request.max_fps))
        && (request.max_bitrate_kbps == 0 || request.max_bitrate_kbps >= MIN_BITRATE_KBPS)
}

fn route_wire(route: TailscaleRoute) -> u8 {
    match route {
        TailscaleRoute::Unknown => 0,
        TailscaleRoute::Direct => 1,
        TailscaleRoute::Relayed => 2,
        TailscaleRoute::PeerRelay => 3,
    }
}

fn route_from_wire(number: u8) -> Result<TailscaleRoute, Malformed> {
    match number {
        0 => Ok(TailscaleRoute::Unknown),
        1 => Ok(TailscaleRoute::Direct),
        2 => Ok(TailscaleRoute::Relayed),
        3 => Ok(TailscaleRoute::PeerRelay),
        _ => Err(Malformed),
    }
}

fn sound_wire(sound: Option<SoundPoint>) -> u8 {
    match sound {
        Some(SoundPoint::Full) => 0,
        Some(SoundPoint::Reduced) => 1,
        Some(SoundPoint::Paused) => 2,
        None => SOUND_NONE,
    }
}

/// Bits 5-6 of a state's flags; their value 3 is no sound point, never an error.
fn sound_from_flags(flags: u8) -> Option<SoundPoint> {
    match (flags & STATE_SOUND_MASK) >> STATE_SOUND_SHIFT {
        0 => Some(SoundPoint::Full),
        1 => Some(SoundPoint::Reduced),
        2 => Some(SoundPoint::Paused),
        _ => None,
    }
}

/// The [`REQUEST_LEN`] bytes of `request`, or [`Malformed`] for a setting outside its wire
/// range. Without a report, bytes 20-31 are zero and the report flag is clear.
pub fn encode_request(request: Request) -> Result<[u8; REQUEST_LEN], Malformed> {
    if !is_in_range(&request) {
        return Err(Malformed);
    }
    let mut bytes = blank::<REQUEST_LEN>(KIND_QUALITY_REQUEST);
    bytes[FLAGS_AT] = bit(request.manual, REQUEST_MANUAL)
        | bit(request.network_expensive, REQUEST_NETWORK_EXPENSIVE)
        | bit(request.network_constrained, REQUEST_NETWORK_CONSTRAINED)
        | bit(request.report.is_some(), REQUEST_REPORT)
        | bit(request.sound_may_reduce, REQUEST_SOUND_MAY_REDUCE);
    put_u16(&mut bytes, 8, request.serial);
    put_u16(&mut bytes, 10, request.scale_permille);
    bytes[12] = request.priority;
    bytes[13] = request.max_fps;
    put_u32(&mut bytes, 14, request.max_bitrate_kbps);
    if let Some(report) = request.report {
        bytes[REPORT_AT] = report.display_refresh_hz;
        bytes[21] = route_wire(report.tailscale_route);
        put_u16(&mut bytes, 22, report.decode_p90);
        put_u16(&mut bytes, 24, report.present_p90);
        put_u16(&mut bytes, 26, report.frames_decoded);
        put_u16(&mut bytes, 28, report.frames_presented);
        put_u16(&mut bytes, 30, report.interval_ms);
    }
    Ok(bytes)
}

/// A QUALITY_REQUEST as received, or [`Malformed`]: a wrong header or length, version 0, a
/// reserved bit or byte not zero, report bytes without the report flag, a route above 3, or
/// a setting outside its wire range.
pub fn decode_request(bytes: &[u8]) -> Result<Request, Malformed> {
    let bytes = versioned_prefix::<REQUEST_LEN>(bytes, KIND_QUALITY_REQUEST)?;
    let flags = bytes[FLAGS_AT];
    if flags & !REQUEST_FLAGS != 0 || u16_at(bytes, 18) != 0 {
        return Err(Malformed);
    }
    let report = if flags & REQUEST_REPORT != 0 {
        Some(decode_report(bytes)?)
    } else if bytes[REPORT_AT..].iter().any(|byte| *byte != 0) {
        return Err(Malformed);
    } else {
        None
    };
    let request = Request {
        manual: flags & REQUEST_MANUAL != 0,
        network_expensive: flags & REQUEST_NETWORK_EXPENSIVE != 0,
        network_constrained: flags & REQUEST_NETWORK_CONSTRAINED != 0,
        sound_may_reduce: flags & REQUEST_SOUND_MAY_REDUCE != 0,
        serial: u16_at(bytes, 8),
        scale_permille: u16_at(bytes, 10),
        priority: bytes[12],
        max_fps: bytes[13],
        max_bitrate_kbps: u32_at(bytes, 14),
        report,
    };
    if is_in_range(&request) {
        Ok(request)
    } else {
        Err(Malformed)
    }
}

fn decode_report(bytes: &[u8; REQUEST_LEN]) -> Result<Report, Malformed> {
    Ok(Report {
        display_refresh_hz: bytes[REPORT_AT],
        tailscale_route: route_from_wire(bytes[21])?,
        decode_p90: u16_at(bytes, 22),
        present_p90: u16_at(bytes, 24),
        frames_decoded: u16_at(bytes, 26),
        frames_presented: u16_at(bytes, 28),
        interval_ms: u16_at(bytes, 30),
    })
}

/// The [`STATE_LEN`] bytes of `state`, or [`Malformed`] for a value the layout cannot carry:
/// an [`Condition::Other`], [`Change::Other`] or [`Reason::Other`] of a known number, which
/// a receiver would read as the known variant. No sound point (None) is written as 3.
pub fn encode_state(state: State) -> Result<[u8; STATE_LEN], Malformed> {
    let is_carried = Condition::from_wire(state.condition.wire()) == state.condition
        && Change::from_wire(state.last_change.wire()) == state.last_change
        && Reason::from_wire(state.last_reason.wire()) == state.last_reason;
    if !is_carried {
        return Err(Malformed);
    }
    let mut bytes = blank::<STATE_LEN>(KIND_QUALITY_STATE);
    bytes[FLAGS_AT] = bit(state.manual, STATE_MANUAL)
        | bit(state.size_clamped, STATE_SIZE_CLAMPED)
        | bit(state.fps_clamped, STATE_FPS_CLAMPED)
        | bit(state.bitrate_clamped, STATE_BITRATE_CLAMPED)
        | bit(state.size_change_pending, STATE_SIZE_PENDING)
        | (sound_wire(state.sound) << STATE_SOUND_SHIFT);
    put_u16(&mut bytes, 8, state.serial);
    put_u16(&mut bytes, 10, state.native_width);
    put_u16(&mut bytes, 12, state.native_height);
    put_u16(&mut bytes, 14, state.capture_width);
    put_u16(&mut bytes, 16, state.capture_height);
    bytes[18] = state.fps_cap;
    bytes[19] = state.max_qp;
    put_u32(&mut bytes, 20, state.target_bitrate_kbps);
    put_u32(&mut bytes, 24, state.ceiling_kbps);
    bytes[28] = state.fec_percent;
    bytes[29] = state.condition.wire();
    bytes[30] = state.last_change.wire();
    bytes[31] = state.last_reason.wire();
    put_u32(&mut bytes, 32, state.last_change_age_ms);
    put_u16(&mut bytes, 36, state.floor_long_edge);
    bytes[38] = state.fps_bound;
    bytes[LIVE_AT] = bit(state.live_size, LIVE_SIZE)
        | bit(state.live_max_qp, LIVE_MAX_QP)
        | bit(state.live_fps, LIVE_FPS);
    Ok(bytes)
}

/// A QUALITY_STATE as received, or [`Malformed`]: a wrong header or length, version 0, or
/// flag bit 7 or a reserved bit of byte 39 set. An unknown condition, change or reason is
/// its `Other`, and sound bits 3 are no sound point; neither is an error. A serial of 0
/// says the host has applied no request yet.
pub fn decode_state(bytes: &[u8]) -> Result<State, Malformed> {
    let bytes = versioned_prefix::<STATE_LEN>(bytes, KIND_QUALITY_STATE)?;
    let (flags, live) = (bytes[FLAGS_AT], bytes[LIVE_AT]);
    if flags & !STATE_FLAGS != 0 || live & !LIVE_FLAGS != 0 {
        return Err(Malformed);
    }
    Ok(State {
        manual: flags & STATE_MANUAL != 0,
        size_clamped: flags & STATE_SIZE_CLAMPED != 0,
        fps_clamped: flags & STATE_FPS_CLAMPED != 0,
        bitrate_clamped: flags & STATE_BITRATE_CLAMPED != 0,
        size_change_pending: flags & STATE_SIZE_PENDING != 0,
        sound: sound_from_flags(flags),
        serial: u16_at(bytes, 8),
        native_width: u16_at(bytes, 10),
        native_height: u16_at(bytes, 12),
        capture_width: u16_at(bytes, 14),
        capture_height: u16_at(bytes, 16),
        fps_cap: bytes[18],
        max_qp: bytes[19],
        target_bitrate_kbps: u32_at(bytes, 20),
        ceiling_kbps: u32_at(bytes, 24),
        fec_percent: bytes[28],
        condition: Condition::from_wire(bytes[29]),
        last_change: Change::from_wire(bytes[30]),
        last_reason: Reason::from_wire(bytes[31]),
        last_change_age_ms: u32_at(bytes, 32),
        floor_long_edge: u16_at(bytes, 36),
        fps_bound: bytes[38],
        live_size: live & LIVE_SIZE != 0,
        live_max_qp: live & LIVE_MAX_QP != 0,
        live_fps: live & LIVE_FPS != 0,
    })
}

#[cfg(test)]
mod tests;
