//! Display messages on the `control` signal of a `direct` session
//! (`docs/superpowers/specs/2026-10-09-display-switch-design.md`, section 4, "Wire").
//!
//! - DISPLAY_SELECT (viewer to host, kind 0x45): the display the viewer asks for,
//!   [`SELECT_LEN`] bytes in version 1.
//! - DISPLAY_READY (viewer to host, kind 0x46): the picture generation the viewer now shows,
//!   [`READY_LEN`] bytes in version 1.
//! - DISPLAY_STATE (host to viewer, kind 0x8a): the host's displays, the one its picture is
//!   of and the answer to the newest select, [`STATE_HEADER_LEN`] bytes and [`ENTRY_LEN`] for
//!   each of at most [`MAX_ENTRIES`] displays in version 1.
//!
//! All start with `RDXI`, wire version 1 and the kind, then `displays_version`; integers are
//! big-endian. A viewer sends only on a session whose host answered the feature `displays`,
//! and a host only on such a session: the session ends for a kind outside the negotiated
//! features. The list carries numbers only, never a display's name.
//!
//! A version-1 message has exactly its length, zero reserved bits and an entry length of 24.
//! A later version may only append bytes and raise `displays_version`: a receiver accepts a
//! higher version of at least the version-1 lengths, reads each entry's version-1 bytes at
//! the entry length the message gives, and ignores every byte past them. The version-1 bytes
//! of a later version keep their version-1 rules, zero reserved bits and ranges included.
//! Anything else is [`Malformed`]: a malformed DISPLAY_SELECT or DISPLAY_READY ends the
//! session on the host (`display_invalid`), a malformed DISPLAY_STATE on the viewer.
//!
//! A later version appends its own header fields after the entries, so every version-1 byte
//! keeps its offset (the spec's "Versioning" rule).

use std::time::Duration;

pub const KIND_DISPLAY_SELECT: u8 = 0x45;
pub const KIND_DISPLAY_READY: u8 = 0x46;
pub const KIND_DISPLAY_STATE: u8 = 0x8a;
/// `displays_version` of the layouts below.
pub const DISPLAYS_VERSION: u8 = 1;
pub const SELECT_LEN: usize = 10;
pub const READY_LEN: usize = 10;
/// DISPLAY_STATE's bytes before its entries.
pub const STATE_HEADER_LEN: usize = 24;
/// One entry of DISPLAY_STATE in version 1.
pub const ENTRY_LEN: usize = 24;
/// The most entries a DISPLAY_STATE lists, at any version.
pub const MAX_ENTRIES: usize = 16;
/// The longest version-1 DISPLAY_STATE: 408 bytes.
pub const MAX_STATE_LEN: usize = STATE_HEADER_LEN + ENTRY_LEN * MAX_ENTRIES;
/// The highest rotation, in quarter turns.
pub const MAX_ROTATION: u8 = 3;

// The state's flags, byte 7. The other bits are reserved and zero.
/// Input is held until a DISPLAY_READY of this picture_gen.
pub const STATE_INPUT_HELD: u8 = 0x01;
/// The host has more than [`MAX_ENTRIES`] displays and lists the first of them.
pub const STATE_MORE_DISPLAYS: u8 = 0x02;

// An entry's flags, its byte 1. The other bits are reserved and zero.
pub const ENTRY_MAIN: u8 = 0x01;
pub const ENTRY_BUILT_IN: u8 = 0x02;
pub const ENTRY_MIRRORED: u8 = 0x04;
/// The host lists the display but will not switch to it.
pub const ENTRY_NOT_SELECTABLE: u8 = 0x08;

/// Each sender of this feature at most this often, four a second: the viewer's
/// DISPLAY_SELECT and DISPLAY_READY, and the host's DISPLAY_STATE (section 4, "Rates").
pub const SEND_INTERVAL: Duration = Duration::from_millis(250);
/// The host applies at most one requested switch this often, the newest request winning.
pub const SWITCH_INTERVAL: Duration = Duration::from_millis(500);

// Kinds below 0x80 flow from the viewer, kinds from 0x81 from the host; none is a kind of
// quality's or audio's.
const _: () = assert!(KIND_DISPLAY_SELECT < 0x80 && KIND_DISPLAY_READY < 0x80);
const _: () = assert!(KIND_DISPLAY_STATE > 0x80);
const _: () = assert!(
    KIND_DISPLAY_SELECT != crate::quality::KIND_QUALITY_REQUEST
        && KIND_DISPLAY_READY != crate::quality::KIND_QUALITY_REQUEST
        && KIND_DISPLAY_STATE != crate::quality::KIND_QUALITY_STATE
        && KIND_DISPLAY_STATE != crate::audio::KIND_AUDIO_STATE
);
// The largest state fits in one `control` message (12313 bytes) with room to spare.
const _: () = assert!(MAX_STATE_LEN == 408);

/// The message is not a display message this version accepts: a wrong header or length,
/// version 0, a reserved bit set, an id or serial of 0, an id twice, more than
/// [`MAX_ENTRIES`] entries, an entry shorter than version 1's, or a rotation above
/// [`MAX_ROTATION`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Malformed;

/// DISPLAY_SELECT: the newest choice wins, and the host skips the serials between.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Select {
    /// The host's id of the display, 1-255.
    pub display: u8,
    /// Incremented at each new choice, wrapping, never 0.
    pub serial: u16,
}

/// DISPLAY_READY: the viewer has shown a frame of this picture generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ready {
    pub picture_gen: u16,
}

/// What became of the newest DISPLAY_SELECT, byte 16 of a state. A number this version does
/// not know is [`Self::Other`], never an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SelectResult {
    /// 0: applied, or no select answered yet.
    Applied,
    /// 1: no such display, or one that is not selectable.
    NoSuchDisplay,
    /// 2: capture failed.
    CaptureFailed,
    /// A number this version does not know. [`Self::from_wire`] never makes one of a known
    /// number.
    Other(u8),
}

/// Why the picture's generation began, byte 17 of a state. A number this version does not
/// know is [`Self::Other`], never an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PictureReason {
    SessionStart,
    Requested,
    DisplayRemoved,
    GeometryChanged,
    CaptureFailed,
    /// A number this version does not know.
    Other(u8),
}

impl SelectResult {
    const KNOWN: &'static [Self] = &[Self::Applied, Self::NoSuchDisplay, Self::CaptureFailed];

    pub fn from_wire(number: u8) -> Self {
        known_from_wire(Self::KNOWN, number).unwrap_or(Self::Other(number))
    }

    pub fn wire(self) -> u8 {
        match self {
            Self::Other(number) => number,
            known => known_wire(Self::KNOWN, known),
        }
    }
}

impl PictureReason {
    const KNOWN: &'static [Self] = &[
        Self::SessionStart,
        Self::Requested,
        Self::DisplayRemoved,
        Self::GeometryChanged,
        Self::CaptureFailed,
    ];

    pub fn from_wire(number: u8) -> Self {
        known_from_wire(Self::KNOWN, number).unwrap_or(Self::Other(number))
    }

    pub fn wire(self) -> u8 {
        match self {
            Self::Other(number) => number,
            known => known_wire(Self::KNOWN, known),
        }
    }
}

/// The known variant whose wire number is `number`: its index in `known`.
fn known_from_wire<T: Copy>(known: &[T], number: u8) -> Option<T> {
    known.get(usize::from(number)).copied()
}

/// The wire number of a known variant: its index in `known`.
fn known_wire<T: PartialEq>(known: &[T], value: T) -> u8 {
    known
        .iter()
        .position(|variant| *variant == value)
        .and_then(|index| u8::try_from(index).ok())
        .expect("a known variant is in the list")
}

/// One display of DISPLAY_STATE: numbers only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The host's number for the display in this session, 1-255, never reused.
    pub id: u8,
    /// Flag bit 0: the host's main display now.
    pub is_main: bool,
    /// Flag bit 1: the computer's own panel.
    pub is_built_in: bool,
    /// Flag bit 2: other displays show this one's picture.
    pub is_mirrored: bool,
    /// Flag bit 3 clear: the host will switch to it.
    pub is_selectable: bool,
    /// Native backing pixels in the current rotation.
    pub pixel_width: u16,
    pub pixel_height: u16,
    /// Backing pixels per point in hundredths, 0 unknown.
    pub scale_percent: u16,
    /// The display's rectangle in points, the main display's top-left at 0, 0.
    pub x: i32,
    pub y: i32,
    pub width: u16,
    pub height: u16,
    /// 0 unknown.
    pub refresh_hz: u16,
    /// Quarter turns, 0 to [`MAX_ROTATION`].
    pub rotation: u8,
}

/// DISPLAY_STATE: the host's whole state, which replaces what the viewer held.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    /// Flag bit 0: input is held until a DISPLAY_READY of `picture_gen`.
    pub is_input_held: bool,
    /// Flag bit 1: the host has more than [`MAX_ENTRIES`] displays and lists the first.
    pub has_more_displays: bool,
    /// Incremented when any entry changes.
    pub list_rev: u16,
    /// Starts at 1, incremented each time capture is pointed at a display or that display's
    /// geometry changes.
    pub picture_gen: u16,
    /// The Direct `layout_gen` of the first frame of `picture_gen`.
    pub layout_gen: u16,
    /// The newest DISPLAY_SELECT answered, 0 before any.
    pub select_serial: u16,
    pub select_result: SelectResult,
    pub reason: PictureReason,
    /// The display the picture is of, 0 when the host has none to show.
    pub current_display: u8,
    /// At most [`MAX_ENTRIES`], main display first.
    pub displays: Vec<Entry>,
}

const MAGIC: &[u8; 4] = b"RDXI";
const WIRE_VERSION: u8 = 1;
const HEADER_LEN: usize = 6;
const VERSION_AT: usize = 6;
/// The state's flags; DISPLAY_READY's reserved byte; DISPLAY_SELECT's display id.
const BYTE_7: usize = 7;
const STATE_FLAGS: u8 = STATE_INPUT_HELD | STATE_MORE_DISPLAYS;
const ENTRY_FLAGS: u8 = ENTRY_MAIN | ENTRY_BUILT_IN | ENTRY_MIRRORED | ENTRY_NOT_SELECTABLE;
const COUNT_AT: usize = 19;
const ENTRY_LEN_AT: usize = 20;

fn header(kind: u8) -> [u8; HEADER_LEN] {
    [MAGIC[0], MAGIC[1], MAGIC[2], MAGIC[3], WIRE_VERSION, kind]
}

/// The version-1 prefix of a message of `kind` whose version-1 length is `N`: version 1 has
/// exactly that length, a later version at least it, and its tail is ignored.
fn versioned_prefix<const N: usize>(bytes: &[u8], kind: u8) -> Result<&[u8; N], Malformed> {
    let prefix: &[u8; N] = bytes
        .get(..N)
        .and_then(|prefix| prefix.try_into().ok())
        .ok_or(Malformed)?;
    let is_length_right = match prefix[VERSION_AT] {
        0 => false,
        DISPLAYS_VERSION => bytes.len() == N,
        _ => true,
    };
    if prefix[..HEADER_LEN] == header(kind) && is_length_right {
        Ok(prefix)
    } else {
        Err(Malformed)
    }
}

/// A version-1 message of `kind` and `N` bytes with every other byte zero.
fn blank<const N: usize>(kind: u8) -> [u8; N] {
    let mut bytes = [0; N];
    bytes[..HEADER_LEN].copy_from_slice(&header(kind));
    bytes[VERSION_AT] = DISPLAYS_VERSION;
    bytes
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

fn i32_at(bytes: &[u8], at: usize) -> i32 {
    i32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn put_u16(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_be_bytes());
}

fn put_i32(bytes: &mut [u8], at: usize, value: i32) {
    bytes[at..at + 4].copy_from_slice(&value.to_be_bytes());
}

fn bit(is_set: bool, flag: u8) -> u8 {
    if is_set {
        flag
    } else {
        0
    }
}

/// The [`SELECT_LEN`] bytes of `select`, or [`Malformed`] for a display id or serial of 0.
pub fn encode_select(select: Select) -> Result<[u8; SELECT_LEN], Malformed> {
    if select.display == 0 || select.serial == 0 {
        return Err(Malformed);
    }
    let mut bytes = blank::<SELECT_LEN>(KIND_DISPLAY_SELECT);
    bytes[BYTE_7] = select.display;
    put_u16(&mut bytes, 8, select.serial);
    Ok(bytes)
}

/// A DISPLAY_SELECT as received, or [`Malformed`]: a wrong header or length, version 0, or a
/// display id or serial of 0. An id the host does not list is not malformed: a removal can
/// cross it, and the next state answers it.
pub fn decode_select(bytes: &[u8]) -> Result<Select, Malformed> {
    let bytes = versioned_prefix::<SELECT_LEN>(bytes, KIND_DISPLAY_SELECT)?;
    let select = Select {
        display: bytes[BYTE_7],
        serial: u16_at(bytes, 8),
    };
    if select.display == 0 || select.serial == 0 {
        return Err(Malformed);
    }
    Ok(select)
}

/// The [`READY_LEN`] bytes of `ready`. Every picture_gen has them, so this never fails.
pub fn encode_ready(ready: Ready) -> Result<[u8; READY_LEN], Malformed> {
    let mut bytes = blank::<READY_LEN>(KIND_DISPLAY_READY);
    put_u16(&mut bytes, 8, ready.picture_gen);
    Ok(bytes)
}

/// A DISPLAY_READY as received, or [`Malformed`]: a wrong header or length, version 0, or a
/// reserved byte that is not zero. One for a picture_gen that is not the current one is for
/// the host to ignore, not malformed.
pub fn decode_ready(bytes: &[u8]) -> Result<Ready, Malformed> {
    let bytes = versioned_prefix::<READY_LEN>(bytes, KIND_DISPLAY_READY)?;
    if bytes[BYTE_7] != 0 {
        return Err(Malformed);
    }
    Ok(Ready {
        picture_gen: u16_at(bytes, 8),
    })
}

/// The bytes of `state`: [`STATE_HEADER_LEN`] and [`ENTRY_LEN`] for each display. Or
/// [`Malformed`] for a value the layout cannot carry: more than [`MAX_ENTRIES`] displays, an
/// id of 0 or one id twice, a rotation above [`MAX_ROTATION`], or an [`SelectResult::Other`] or
/// [`PictureReason::Other`] of a known number, which a receiver would read as the known one.
pub fn encode_state(state: &State) -> Result<Vec<u8>, Malformed> {
    let is_carried = state.displays.len() <= MAX_ENTRIES
        && SelectResult::from_wire(state.select_result.wire()) == state.select_result
        && PictureReason::from_wire(state.reason.wire()) == state.reason
        && state.displays.iter().all(is_entry_carried)
        && are_ids_distinct(state.displays.iter().map(|entry| entry.id));
    if !is_carried {
        return Err(Malformed);
    }
    let mut header = blank::<STATE_HEADER_LEN>(KIND_DISPLAY_STATE);
    header[BYTE_7] = bit(state.is_input_held, STATE_INPUT_HELD)
        | bit(state.has_more_displays, STATE_MORE_DISPLAYS);
    put_u16(&mut header, 8, state.list_rev);
    put_u16(&mut header, 10, state.picture_gen);
    put_u16(&mut header, 12, state.layout_gen);
    put_u16(&mut header, 14, state.select_serial);
    header[16] = state.select_result.wire();
    header[17] = state.reason.wire();
    header[18] = state.current_display;
    header[COUNT_AT] = u8::try_from(state.displays.len()).map_err(|_| Malformed)?;
    header[ENTRY_LEN_AT] = ENTRY_LEN as u8;
    let mut bytes = header.to_vec();
    for entry in &state.displays {
        bytes.extend_from_slice(&encode_entry(entry));
    }
    Ok(bytes)
}

/// Whether no id comes twice, by a set of the 256 ids.
fn are_ids_distinct(ids: impl Iterator<Item = u8>) -> bool {
    let mut seen = [0u64; 4];
    for id in ids {
        let (word, bit) = (usize::from(id / 64), 1u64 << (id % 64));
        if seen[word] & bit != 0 {
            return false;
        }
        seen[word] |= bit;
    }
    true
}

fn is_entry_carried(entry: &Entry) -> bool {
    entry.id != 0 && entry.rotation <= MAX_ROTATION
}

fn encode_entry(entry: &Entry) -> [u8; ENTRY_LEN] {
    let mut bytes = [0; ENTRY_LEN];
    bytes[0] = entry.id;
    bytes[1] = bit(entry.is_main, ENTRY_MAIN)
        | bit(entry.is_built_in, ENTRY_BUILT_IN)
        | bit(entry.is_mirrored, ENTRY_MIRRORED)
        | bit(!entry.is_selectable, ENTRY_NOT_SELECTABLE);
    put_u16(&mut bytes, 2, entry.pixel_width);
    put_u16(&mut bytes, 4, entry.pixel_height);
    put_u16(&mut bytes, 6, entry.scale_percent);
    put_i32(&mut bytes, 8, entry.x);
    put_i32(&mut bytes, 12, entry.y);
    put_u16(&mut bytes, 16, entry.width);
    put_u16(&mut bytes, 18, entry.height);
    put_u16(&mut bytes, 20, entry.refresh_hz);
    bytes[22] = entry.rotation;
    bytes
}

/// A DISPLAY_STATE as received, or [`Malformed`]: a wrong header, version 0, a reserved bit
/// or byte not zero, more than [`MAX_ENTRIES`] entries, an entry length other than 24 in
/// version 1 or below it later, a length that does not hold the entries (other than exactly
/// them in version 1), an entry with id 0, a reserved bit or byte set or a rotation above
/// [`MAX_ROTATION`], or an id twice. An unknown select result or reason is its `Other`, never an error.
pub fn decode_state(bytes: &[u8]) -> Result<State, Malformed> {
    let header = state_header(bytes)?;
    let flags = header[BYTE_7];
    let count = usize::from(header[COUNT_AT]);
    let entry_len = usize::from(header[ENTRY_LEN_AT]);
    let is_version_1 = header[VERSION_AT] == DISPLAYS_VERSION;
    let entries_len = count.checked_mul(entry_len).ok_or(Malformed)?;
    let is_length_right = if is_version_1 {
        entry_len == ENTRY_LEN && bytes.len() == STATE_HEADER_LEN + entries_len
    } else {
        entry_len >= ENTRY_LEN && bytes.len() >= STATE_HEADER_LEN + entries_len
    };
    if !is_length_right
        || count > MAX_ENTRIES
        || flags & !STATE_FLAGS != 0
        || header[21..] != [0; 3]
    {
        return Err(Malformed);
    }
    let displays = bytes[STATE_HEADER_LEN..STATE_HEADER_LEN + entries_len]
        .chunks_exact(entry_len)
        .map(|entry| decode_entry(&entry[..ENTRY_LEN]))
        .collect::<Result<Vec<_>, _>>()?;
    if !are_ids_distinct(displays.iter().map(|entry| entry.id)) {
        return Err(Malformed);
    }
    Ok(State {
        is_input_held: flags & STATE_INPUT_HELD != 0,
        has_more_displays: flags & STATE_MORE_DISPLAYS != 0,
        list_rev: u16_at(header, 8),
        picture_gen: u16_at(header, 10),
        layout_gen: u16_at(header, 12),
        select_serial: u16_at(header, 14),
        select_result: SelectResult::from_wire(header[16]),
        reason: PictureReason::from_wire(header[17]),
        current_display: header[18],
        displays,
    })
}

/// The first [`STATE_HEADER_LEN`] bytes of a DISPLAY_STATE of any version but 0. Its length
/// as a whole depends on the count and entry length they give, so the caller checks it.
fn state_header(bytes: &[u8]) -> Result<&[u8; STATE_HEADER_LEN], Malformed> {
    let prefix: &[u8; STATE_HEADER_LEN] = bytes
        .get(..STATE_HEADER_LEN)
        .and_then(|prefix| prefix.try_into().ok())
        .ok_or(Malformed)?;
    if prefix[..HEADER_LEN] == header(KIND_DISPLAY_STATE) && prefix[VERSION_AT] != 0 {
        Ok(prefix)
    } else {
        Err(Malformed)
    }
}

fn decode_entry(bytes: &[u8]) -> Result<Entry, Malformed> {
    let (id, flags, rotation, reserved) = (bytes[0], bytes[1], bytes[22], bytes[23]);
    if id == 0 || flags & !ENTRY_FLAGS != 0 || rotation > MAX_ROTATION || reserved != 0 {
        return Err(Malformed);
    }
    Ok(Entry {
        id,
        is_main: flags & ENTRY_MAIN != 0,
        is_built_in: flags & ENTRY_BUILT_IN != 0,
        is_mirrored: flags & ENTRY_MIRRORED != 0,
        is_selectable: flags & ENTRY_NOT_SELECTABLE == 0,
        pixel_width: u16_at(bytes, 2),
        pixel_height: u16_at(bytes, 4),
        scale_percent: u16_at(bytes, 6),
        x: i32_at(bytes, 8),
        y: i32_at(bytes, 12),
        width: u16_at(bytes, 16),
        height: u16_at(bytes, 18),
        refresh_hz: u16_at(bytes, 20),
        rotation,
    })
}

/// "At or after" for the 16-bit counters (list_rev, picture_gen, layout_gen, serials):
/// `(a - b) mod 65536 < 32768`.
pub fn is_at_or_after(a: u16, b: u16) -> bool {
    a.wrapping_sub(b) < 0x8000
}

/// The newest value wins, and values go at most once an `interval`: the first at once, a
/// later one when the interval has passed since the one before was taken. A pure rule on any
/// monotonic clock: the viewer spaces its DISPLAY_SELECT and DISPLAY_READY by
/// [`SEND_INTERVAL`], the host its requested switches by [`SWITCH_INTERVAL`].
pub struct Spacing<T> {
    interval: Duration,
    owed: Option<T>,
    /// When the last value was taken.
    taken_at: Option<Duration>,
}

impl<T: Copy> Spacing<T> {
    pub const fn new(interval: Duration) -> Self {
        Self {
            interval,
            owed: None,
            taken_at: None,
        }
    }

    /// `value` replaces any value still owed.
    pub fn offer(&mut self, value: T) {
        self.owed = Some(value);
    }

    /// When the owed value may go; None when nothing is owed.
    pub fn due_at(&self) -> Option<Duration> {
        self.owed?;
        Some(
            self.taken_at
                .map_or(Duration::ZERO, |at| at + self.interval),
        )
    }

    /// The owed value if it may go at `now`. It stays owed until [`Self::take`], so one that
    /// could not go out (a full lane) is offered again without spending the interval.
    pub fn due(&self, now: Duration) -> Option<T> {
        self.due_at().filter(|at| now >= *at).and(self.owed)
    }

    /// The owed value if it may go at `now`, which is then no longer owed and starts the
    /// interval.
    pub fn take(&mut self, now: Duration) -> Option<T> {
        let value = self.due(now)?;
        self.owed = None;
        self.taken_at = Some(now);
        Some(value)
    }
}

#[cfg(test)]
mod tests;
